#!/usr/bin/env python3
"""SERIALIZABLE between sessions: random transactions at the same time, whose
results have to be those of some order one after the other; safe snapshots,
exported snapshots, a busy table and an old transaction next to many others.

  python3 tests/driver/serializable_check.py REF_PORT OXIDE_PORT [SEED [ROUNDS]]
"""
import itertools, random, sys, threading, time
import psycopg

REF, OUR = int(sys.argv[1]), int(sys.argv[2])
SEED = int(sys.argv[3]) if len(sys.argv) > 3 else 1
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 400
FAILURES = ("40001", "40P01")
bad = 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


def one(c, q, *a):
    return c.execute(q, *a).fetchone()[0]


def caught(f):
    try:
        return f()
    except psycopg.Error as e:
        return (e.sqlstate, e.diag.message_primary, e.diag.message_hint)


def later(f):
    out = []
    t = threading.Thread(target=lambda: out.append(caught(f)))
    t.start()
    return t, out


# ----------------------------------------------------------------------
# Random transactions. Each statement has its SQL, and what it does to a
# table that is a dict {id: (g, v)}; both return the same rows


def statement(r):
    i, g, h, n = r.randint(1, 8), r.randint(0, 3), r.randint(0, 3), r.randint(1, 9)

    def change(where, to):
        def f(t):
            rows = sorted(k for k, x in t.items() if where(k, *x))
            for k in rows:
                t[k] = to(*t[k])
            return [(k, *t[k]) for k in rows]
        return f

    def insert(t):
        if i in t:
            return []
        t[i] = (g, n)
        return [(i, g, n)]

    def upsert(t):
        t[i] = (t[i][0], t[i][1] + n) if i in t else (g, n)
        return [(i, *t[i])]

    def copy(t):
        s = sum(x[1] for x in t.values() if x[0] == h)
        if i not in t:
            return []
        t[i] = (t[i][0], s % 1000)
        return [(i, *t[i])]

    def delete(t):
        return [(i, *t.pop(i))] if i in t else []

    R = "RETURNING id, g, v"
    return r.choice([
        (f"SELECT id, g, v FROM ser WHERE id = {i}", lambda t: [(i, *t[i])] if i in t else []),
        (f"SELECT id, g, v FROM ser WHERE id = {i}", lambda t: [(i, *t[i])] if i in t else []),
        (f"SELECT id, g, v FROM ser WHERE g = {g}", lambda t: sorted((k, *x) for k, x in t.items() if x[0] == g)),
        (f"SELECT id, g, v FROM ser WHERE g >= {g} AND g <= {h}", lambda t: sorted((k, *x) for k, x in t.items() if g <= x[0] <= h)),
        (f"SELECT id, g, v FROM ser WHERE id > {i} ORDER BY id LIMIT 1", lambda t: sorted((k, *x) for k, x in t.items() if k > i)[:1]),
        (f"SELECT max(id) FROM ser WHERE id < {i}", lambda t: [(max([k for k in t if k < i], default=None),)]),
        ("SELECT count(*), coalesce(sum(v), 0) FROM ser", lambda t: [(len(t), sum(x[1] for x in t.values()))]),
        (f"SELECT count(*) FROM ser a JOIN ser b ON a.v = b.v AND a.id < b.id WHERE a.g = {g}",
         lambda t: [(sum(1 for a, x in t.items() for b, y in t.items() if x[1] == y[1] and a < b and x[0] == g),)]),
        (f"UPDATE ser SET v = v + {n} WHERE id = {i} {R}", change(lambda k, a, b: k == i, lambda a, b: (a, b + n))),
        (f"UPDATE ser SET v = {n} WHERE id = {i} {R}", change(lambda k, a, b: k == i, lambda a, b: (a, n))),
        (f"UPDATE ser SET g = {h} WHERE id = {i} {R}", change(lambda k, a, b: k == i, lambda a, b: (h, b))),
        (f"UPDATE ser SET g = {h} WHERE g = {g} AND v < {n} {R}", change(lambda k, a, b: a == g and b < n, lambda a, b: (h, b))),
        (f"UPDATE ser SET v = (SELECT coalesce(sum(v), 0) % 1000 FROM ser WHERE g = {h}) WHERE id = {i} {R}", copy),
        (f"INSERT INTO ser VALUES ({i}, {g}, {n}) ON CONFLICT DO NOTHING {R}", insert),
        (f"INSERT INTO ser VALUES ({i}, {g}, {n}) ON CONFLICT (id) DO UPDATE SET v = ser.v + {n} {R}", upsert),
        (f"DELETE FROM ser WHERE id = {i} {R}", delete),
    ])


def play(start, transactions):
    """Is there an order in which they do what they have done? (its end)"""
    ends = []
    for order in itertools.permutations(transactions):
        t = dict(start)
        if all(do(t) == got for x in order for (_, do), got in x):
            ends.append(t)
    return ends


def rounds(port, level, n):
    """(how many were serial, committed, failed, other errors)"""
    r = random.Random(SEED)
    serial = done = failed = 0
    other = []
    with connect(port) as c:
        c.execute("DROP TABLE IF EXISTS ser; CREATE TABLE ser (id int PRIMARY KEY, g int, v int); CREATE INDEX ON ser (g)")
        cs = [connect(port) for _ in range(5)]
        for x in cs:
            x.execute("SET deadlock_timeout = '20ms'")
        for k in range(n):
            start = {i: (r.randint(0, 3), r.randint(1, 5)) for i in range(1, 9) if r.random() < 0.6}
            c.execute("TRUNCATE ser")
            for i, x in start.items():
                c.execute(f"INSERT INTO ser VALUES ({i}, {x[0]}, {x[1]})")
            if k % 20 == 0:
                for x in cs:
                    x.execute(f"SET enable_seqscan = {'off' if r.random() < 0.6 else 'on'}")
                    x.execute(f"SET enable_bitmapscan = {'off' if r.random() < 0.5 else 'on'}")
            texts = [[statement(r) for _ in range(r.randint(1, 4))] for _ in range(r.randint(2, 5))]
            ro = [all(s.startswith("SELECT") for s, _ in t) and r.random() < 0.7 for t in texts]
            naps = [[r.random() * 0.002 for _ in t] for t in texts]
            results = [None] * len(texts)
            barrier = threading.Barrier(len(texts))

            def run(i):
                x, out = cs[i], []
                barrier.wait()
                try:
                    x.execute(f"BEGIN ISOLATION LEVEL {level}{' READ ONLY' if ro[i] else ''}")
                    for (sql, do), nap in zip(texts[i], naps[i]):
                        rows = x.execute(sql).fetchall()
                        out.append(((sql, do), sorted(rows) if len(rows) > 1 else rows))
                        time.sleep(nap)
                    x.execute("COMMIT")
                    results[i] = out
                except psycopg.Error as e:
                    results[i] = e.sqlstate
                    if e.sqlstate not in FAILURES:
                        other.append(str(e))
                    x.execute("ROLLBACK")

            ts = [threading.Thread(target=run, args=(i,)) for i in range(len(texts))]
            [t.start() for t in ts]
            [t.join() for t in ts]
            good = [x for x in results if isinstance(x, list)]
            done += len(good)
            failed += len(results) - len(good)
            end = {i: (g, v) for i, g, v in c.execute("SELECT id, g, v FROM ser").fetchall()}
            if end in play(start, good):
                serial += 1
            elif level == "SERIALIZABLE" and serial + 3 > k:
                print("  not serial:", start, [[(s, got) for (s, _), got in x] for x in good], end)
        left = 1
        for _ in range(100):
            left = one(c, "SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock'")
            if left == 0:
                break
            time.sleep(0.01)
        [x.close() for x in cs]
        c.execute("DROP TABLE ser")
    return serial, done, failed, other, left


for port, name in ((OUR, "ours"), (REF, "PostgreSQL")):
    s, done, failed, other, left = rounds(port, "SERIALIZABLE", ROUNDS)
    check(f"{name}: {ROUNDS} rounds are serial", s == ROUNDS, f"{s}")
    check(f"{name}: no other errors", not other, other[:3])
    check(f"{name}: no locks are left", left == 0, left)
    print(f"      {done} committed, {failed} failed")
    if name == "ours":
        mine = failed / (done + failed)
    else:
        check("ours do not fail more often", mine < failed / (done + failed) + 0.05, (mine, failed / (done + failed)))
s, done, failed, other, _ = rounds(OUR, "REPEATABLE READ", ROUNDS)
check("REPEATABLE READ lets some through that are not", s < ROUNDS and not other, (s, other[:3]))
print(f"      {ROUNDS - s} rounds not serial, {failed} failed")


# ----------------------------------------------------------------------
# The same steps on both servers


def steps(port):
    out = []
    log = lambda *x: out.append(x)
    ser = "BEGIN ISOLATION LEVEL SERIALIZABLE"
    waits = lambda c, pid: next((True for _ in range(300) if one(c, "SELECT wait_event_type IS NOT NULL AND state = 'active' FROM pg_stat_activity WHERE pid = %s", (pid,)) or time.sleep(0.01)), False)
    with connect(port) as a, connect(port) as b, connect(port) as c, connect(port) as d:
        a.execute("DROP TABLE IF EXISTS sa, sb; CREATE TABLE sa (id int PRIMARY KEY, v int); CREATE TABLE sb (id int PRIMARY KEY, v int); INSERT INTO sa SELECT g, 0 FROM generate_series(1, 10) g; INSERT INTO sb SELECT * FROM sa")
        # write skew: at COMMIT, by a write, by a read
        for how in ("commit", "write", "read"):
            a.execute(ser), b.execute(ser)
            log(how, one(a, "SELECT sum(v) FROM sa"), one(b, "SELECT sum(v) FROM sb"))
            a.execute("UPDATE sb SET v = v + 1 WHERE id = 1")
            if how != "write":
                b.execute("UPDATE sa SET v = v + 1 WHERE id = 1")
            log(caught(lambda: a.execute("COMMIT").statusmessage))
            if how == "write":
                log(caught(lambda: b.execute("UPDATE sa SET v = v + 1 WHERE id = 1").statusmessage))
            if how == "read":
                log(caught(lambda: one(b, "SELECT count(*) FROM sa")))
            log(caught(lambda: b.execute("COMMIT").statusmessage))
        # a failed transaction is one; a savepoint does not help
        a.execute(ser), b.execute(ser)
        a.execute("SELECT * FROM sa"), b.execute("SELECT * FROM sb")
        a.execute("UPDATE sb SET v = 5 WHERE id = 2"), a.execute("COMMIT")
        b.execute("SAVEPOINT x")
        log(caught(lambda: b.execute("UPDATE sa SET v = 5 WHERE id = 2")))
        b.execute("ROLLBACK TO x")
        log(caught(lambda: b.execute("UPDATE sa SET v = 5 WHERE id = 3")))
        log(b.execute("ROLLBACK").statusmessage)
        # an exception handler in PL/pgSQL does not either
        a.execute(ser), b.execute(ser)
        a.execute("SELECT * FROM sa"), b.execute("SELECT * FROM sb")
        a.execute("UPDATE sb SET v = 6 WHERE id = 2"), a.execute("COMMIT")
        log(caught(lambda: b.execute("DO $$ BEGIN UPDATE sa SET v = 6 WHERE id = 2; EXCEPTION WHEN serialization_failure THEN RAISE NOTICE 'caught'; END $$").statusmessage))
        log(caught(lambda: b.execute("COMMIT").statusmessage))
        # READ ONLY DEFERRABLE waits until its snapshot is safe
        a.execute(ser), a.execute("SELECT * FROM sa"), a.execute("UPDATE sb SET v = 7 WHERE id = 3")
        c.execute("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE")
        t, r = later(lambda: one(c, "SELECT sum(v) FROM sb"))
        log("waits", waits(d, c.info.backend_pid), one(d, "SELECT pg_blocking_pids(%s)", (c.info.backend_pid,)) == [a.info.backend_pid],
            one(d, "SELECT pg_safe_snapshot_blocking_pids(%s)", (c.info.backend_pid,)) == [a.info.backend_pid],
            one(d, "SELECT wait_event FROM pg_stat_activity WHERE pid = %s", (c.info.backend_pid,)))
        a.execute("COMMIT"), t.join(5)
        log(r, c.execute("COMMIT").statusmessage)
        # it can be told to stop
        a.execute(ser), a.execute("SELECT * FROM sa"), a.execute("UPDATE sb SET v = 8 WHERE id = 3")
        c.execute("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE"), c.execute("SET LOCAL statement_timeout = '100ms'")
        log(caught(lambda: one(c, "SELECT sum(v) FROM sb")), c.execute("ROLLBACK").statusmessage)
        a.execute("ROLLBACK")
        # a snapshot of another transaction
        a.execute(ser)
        s = one(a, "SELECT pg_export_snapshot()")
        b.execute("INSERT INTO sa VALUES (100, 100)")
        c.execute(ser), c.execute(f"SET TRANSACTION SNAPSHOT '{s}'")
        log(one(c, "SELECT count(*) FROM sa"), c.execute("COMMIT").statusmessage)
        c.execute("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE")
        log(caught(lambda: c.execute(f"SET TRANSACTION SNAPSHOT '{s}'").statusmessage), c.execute("ROLLBACK").statusmessage)
        a.execute("COMMIT"), a.execute("BEGIN ISOLATION LEVEL REPEATABLE READ")
        s = one(a, "SELECT pg_export_snapshot()")
        c.execute(ser)
        log(caught(lambda: c.execute(f"SET TRANSACTION SNAPSHOT '{s}'").statusmessage), c.execute("ROLLBACK").statusmessage)
        a.execute("COMMIT")
        # emptying a table that another one has read
        a.execute(ser), b.execute(ser)
        a.execute("SELECT * FROM sb"), b.execute("SELECT * FROM sa WHERE id = 1")
        a.execute("UPDATE sa SET v = 9 WHERE id = 1")
        a.execute("COMMIT")
        log(caught(lambda: b.execute("TRUNCATE sb").statusmessage), b.execute("ROLLBACK").statusmessage)
        # statements on their own
        a.execute("SET default_transaction_isolation = 'serializable'")
        b.execute(ser), b.execute("SELECT * FROM sb"), b.execute("UPDATE sa SET v = 10 WHERE id = 4")
        log(one(a, "SELECT v FROM sa WHERE id = 4"), a.execute("UPDATE sb SET v = 10 WHERE id = 4").statusmessage)
        log(caught(lambda: b.execute("COMMIT").statusmessage))
        a.execute("DROP TABLE sa, sb")
    return out


x, y = steps(REF), steps(OUR)
check("the same steps", x == y, [(i, p, q) for i, (p, q) in enumerate(itertools.zip_longest(x, y)) if p != q][:4])


# ----------------------------------------------------------------------
# Transfers and checks of a sum, with retries, and an old transaction
# that keeps what is known of the others


def busy(port, seconds, old):
    counts = {"done": 0, "failed": 0}
    wrong = []
    with connect(port) as c:
        c.execute("DROP TABLE IF EXISTS acc; CREATE TABLE acc (id int PRIMARY KEY, person int, v int); CREATE INDEX ON acc (person); INSERT INTO acc SELECT g, g / 2, 100 FROM generate_series(0, 39) g")
        if old:
            c.execute("BEGIN ISOLATION LEVEL SERIALIZABLE")
            c.execute("SELECT count(*) FROM acc")
        stop = time.time() + seconds

        def work(seed):
            r = random.Random(seed)
            with connect(port) as x:
                while time.time() < stop:
                    p, n = r.randint(0, 19), r.randint(50, 150)
                    try:
                        x.execute("BEGIN ISOLATION LEVEL SERIALIZABLE")
                        # both accounts of a person together must not go below 0
                        s = one(x, f"SELECT sum(v) FROM acc WHERE person = {p}")
                        if s < 0:
                            wrong.append(s)
                        if s >= n:
                            x.execute(f"UPDATE acc SET v = v - {n} WHERE id = {p * 2 + r.randint(0, 1)}")
                        else:
                            x.execute(f"UPDATE acc SET v = v + 60 WHERE id = {p * 2 + r.randint(0, 1)}")
                        x.execute("COMMIT")
                        counts["done"] += 1
                    except psycopg.Error as e:
                        x.execute("ROLLBACK")
                        counts["failed"] += 1
                        if e.sqlstate not in FAILURES:
                            wrong.append(str(e))

        ts = [threading.Thread(target=work, args=(SEED * 100 + i,)) for i in range(6)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        if old:
            if one(c, "SELECT sum(v) FROM acc") != 4000:
                wrong.append("the old transaction sees changes")
            c.execute("COMMIT")
        if one(c, "SELECT count(*) FROM (SELECT person FROM acc GROUP BY person HAVING sum(v) < 0)"):
            wrong.append("below 0")
        c.execute("DROP TABLE acc")
    return counts, wrong


for old in (False, True):
    for port, name in ((OUR, "ours"), (REF, "PostgreSQL")):
        counts, wrong = busy(port, 5, old)
        check(f"{name}: accounts{', with an old transaction' if old else ''}", not wrong and counts["done"] > 100, (counts, wrong[:3]))
        print("     ", counts)
print("all ok" if not bad else f"{bad} failed")
sys.exit(bad > 0)
