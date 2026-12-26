#!/usr/bin/env python3
"""COMMIT and ROLLBACK in procedures, between sessions: what others see and
when, waiting for locks, conflicts, and random procedures on both servers.

  python3 tests/driver/procedure_check.py REF_PORT OXIDE_PORT [SEED [ROUNDS]]
"""
import random, sys, threading, time
import psycopg

REF, OUR = int(sys.argv[1]), int(sys.argv[2])
SEED = int(sys.argv[3]) if len(sys.argv) > 3 else 1
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 150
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
        # (which row it was is not told here, and with a cached plan
        # PostgreSQL does not name an assignment)
        lines = (e.diag.context or "").split("\n")
        return (e.sqlstate, e.diag.message_primary, [l for l in lines if not l.startswith(("waiting for ", "while ", "PL/pgSQL assignment "))])


def later(f):
    out = []
    t = threading.Thread(target=lambda: out.append(caught(f)))
    t.start()
    return t, out


def until(c, q, want=True):
    for _ in range(500):
        if one(c, q) == want:
            return True
        time.sleep(0.01)
    return False


def sessions(port):
    out = []
    log = lambda what, x: out.append((what, x))
    with connect(port) as a, connect(port) as b:
        a.execute("DROP TABLE IF EXISTS pq; CREATE TABLE pq (id int PRIMARY KEY, n int); INSERT INTO pq VALUES (1, 0), (2, 0), (3, 0)")
        rows = lambda: b.execute("SELECT id, n FROM pq ORDER BY id").fetchall()
        # what is committed can be seen while the procedure goes on, and it
        # sees what others commit
        t, r = later(lambda: a.execute("""DO $$ DECLARE v int; BEGIN
            UPDATE pq SET n = 1 WHERE id = 1; COMMIT;
            UPDATE pq SET n = 1 WHERE id = 2;
            LOOP SELECT n INTO v FROM pq WHERE id = 3; EXIT WHEN v = 7; PERFORM pg_sleep(0.005); END LOOP;
            ROLLBACK; UPDATE pq SET n = v + 1 WHERE id = 3; END $$""").statusmessage)
        log("seen", until(b, "SELECT n = 1 FROM pq WHERE id = 1"))
        log("not seen", rows())
        b.execute("UPDATE pq SET n = 7 WHERE id = 3")
        t.join(20)
        log("done", (r, rows()))
        # it waits for a row after its first COMMIT, and does not start over
        a.execute("CREATE OR REPLACE PROCEDURE waits() LANGUAGE plpgsql AS $$ BEGIN UPDATE pq SET n = n + 100 WHERE id = 1; COMMIT; UPDATE pq SET n = n + 100 WHERE id = 2; COMMIT; END $$")
        b.execute("BEGIN; UPDATE pq SET n = 50 WHERE id = 2")
        t, r = later(lambda: a.execute("CALL waits()").statusmessage)
        with connect(port) as c:
            log("first part", until(c, "SELECT n >= 100 FROM pq WHERE id = 1"))
            log("waits", until(c, f"SELECT pg_blocking_pids({a.info.backend_pid}) = ARRAY[{b.info.backend_pid}]"))
        b.execute("COMMIT")
        t.join(20)
        log("then", (r, rows()))
        # with lock_timeout; the handler can go on
        b.execute("BEGIN; UPDATE pq SET n = 0 WHERE id = 2")
        log("timeout", caught(lambda: a.execute("DO $$ BEGIN SET lock_timeout = '50ms'; UPDATE pq SET n = 5 WHERE id = 1; COMMIT; UPDATE pq SET n = 5 WHERE id = 2; END $$")))
        log("setting stays", one(a, "SHOW lock_timeout"))
        a.execute("""CREATE TABLE IF NOT EXISTS pq_log (t text); TRUNCATE pq_log""")
        log("caught", caught(lambda: a.execute("""DO $$ BEGIN
            FOR i IN 1..3 LOOP
              BEGIN UPDATE pq SET n = 6 WHERE id = i; INSERT INTO pq_log VALUES ('did ' || i);
              EXCEPTION WHEN lock_not_available THEN INSERT INTO pq_log VALUES ('skipped ' || i); END;
              COMMIT;
            END LOOP; END $$""").statusmessage))
        log("log", a.execute("SELECT t FROM pq_log ORDER BY t").fetchall())
        b.execute("ROLLBACK")
        a.execute("RESET lock_timeout")
        # repeatable read: each transaction has its snapshot
        b.execute("UPDATE pq SET n = 0")
        t, r = later(lambda: a.execute("""DO $$ DECLARE v int; w int; BEGIN
            COMMIT; SET TRANSACTION ISOLATION LEVEL REPEATABLE READ;
            SELECT n INTO v FROM pq WHERE id = 1; INSERT INTO pq_log VALUES ('x');
            PERFORM pg_advisory_lock(77); PERFORM pg_advisory_unlock(77);
            SELECT n INTO w FROM pq WHERE id = 1;
            IF v <> w THEN RAISE 'changed'; END IF;
            COMMIT AND CHAIN; SELECT n INTO w FROM pq WHERE id = 1;
            RAISE EXCEPTION 'before %, after %', v, w; END $$"""))
        t.join(20)
        log("snapshots", r)
        b.execute("SELECT pg_advisory_lock(77)")
        t, r = later(lambda: a.execute("""DO $$ DECLARE v int; w int; x int; BEGIN
            COMMIT; SET TRANSACTION ISOLATION LEVEL REPEATABLE READ;
            SELECT n INTO v FROM pq WHERE id = 1;
            PERFORM pg_advisory_lock(77); PERFORM pg_advisory_unlock(77);
            SELECT n INTO w FROM pq WHERE id = 1;
            COMMIT AND CHAIN; SELECT n INTO x FROM pq WHERE id = 1;
            RAISE EXCEPTION '% % %', v, w, x; END $$"""))
        with connect(port) as c:
            log("waits", until(c, "SELECT count(*) = 1 FROM pg_locks WHERE NOT granted"))
            c.execute("UPDATE pq SET n = 9 WHERE id = 1")
        b.execute("SELECT pg_advisory_unlock(77)")
        t.join(20)
        log("snapshots 2", r)
        # a cursor loop goes on over the old rows
        b.execute("SELECT pg_advisory_lock(77)")
        a.execute("TRUNCATE pq_log")
        t, r = later(lambda: a.execute("""DO $$ DECLARE r record; BEGIN
            FOR r IN SELECT id, n FROM pq ORDER BY id LOOP
              INSERT INTO pq_log VALUES (r.id || ' ' || r.n); COMMIT;
              IF r.id = 1 THEN PERFORM pg_advisory_lock(77); PERFORM pg_advisory_unlock(77); END IF;
            END LOOP; END $$""").statusmessage)
        with connect(port) as c:
            until(c, "SELECT count(*) = 1 FROM pg_locks WHERE NOT granted")
            c.execute("UPDATE pq SET n = 1000")
        b.execute("SELECT pg_advisory_unlock(77)")
        t.join(20)
        log("loop", (r, b.execute("SELECT t FROM pq_log ORDER BY t").fetchall()))
        # DDL of others between the transactions
        t, r = later(lambda: a.execute("""DO $$ DECLARE v text; BEGIN
            COMMIT;
            LOOP EXIT WHEN EXISTS (SELECT FROM pg_attribute WHERE attrelid = 'pq'::regclass AND attname = 'extra'); COMMIT; PERFORM pg_sleep(0.005); END LOOP;
            SELECT pq::text INTO v FROM pq WHERE id = 1; RAISE EXCEPTION '%', v; END $$"""))
        time.sleep(0.05)
        b.execute("ALTER TABLE pq ADD COLUMN extra int DEFAULT 4")
        t.join(20)
        log("new column", r)
        # the extended protocol, alone and in a pipeline
        a.execute("TRUNCATE pq_log")
        a.execute("CREATE OR REPLACE PROCEDURE logs(t text) LANGUAGE plpgsql AS $$ BEGIN INSERT INTO pq_log VALUES (t); COMMIT; INSERT INTO pq_log VALUES (t || ' lost'); ROLLBACK; END $$")
        log("parameters", caught(lambda: a.execute("CALL logs(%s)", ("p",)).statusmessage))

        def pipeline(*qs):
            with a.pipeline():
                cs = [a.execute(q) for q in qs]
            return [c.statusmessage for c in cs]

        log("first of a pipeline", caught(lambda: pipeline("CALL logs('q')", "SELECT 1")))
        log("second of a pipeline", caught(lambda: pipeline("INSERT INTO pq_log VALUES ('r')", "CALL logs('s')")))
        log("log", a.execute("SELECT t FROM pq_log ORDER BY t").fetchall())
        with connect(port) as c:
            c.autocommit = False
            log("in a block", caught(lambda: c.execute("CALL logs('t')")))
        # cancelled after a COMMIT
        t, r = later(lambda: a.execute("DO $$ BEGIN INSERT INTO pq_log VALUES ('kept'); COMMIT; INSERT INTO pq_log VALUES ('not'); PERFORM pg_sleep(20); END $$"))
        log("runs", until(b, "SELECT count(*) = 1 FROM pq_log WHERE t = 'kept'"))
        a.cancel()
        t.join(10)
        log("cancelled", (r, b.execute("SELECT t FROM pq_log WHERE t IN ('kept', 'not')").fetchall()))
        # NOTIFY goes out at each COMMIT
        b.execute("LISTEN pq_ch")
        t, r = later(lambda: a.execute("DO $$ BEGIN NOTIFY pq_ch, '1'; COMMIT; NOTIFY pq_ch, '2'; ROLLBACK; NOTIFY pq_ch, '3'; COMMIT; PERFORM pg_sleep(0.6); NOTIFY pq_ch, '4'; END $$"))
        log("messages", [n.payload for n in b.notifies(timeout=0.4)])
        t.join(10)
        log("messages at the end", [n.payload for n in b.notifies(timeout=0.3)])
        # statistics
        a.execute("SELECT pg_stat_force_next_flush()")
        time.sleep(1.2)
        a.execute("SELECT 1")
        s0 = b.execute("SELECT xact_commit, xact_rollback FROM pg_stat_database WHERE datname = 'postgres'").fetchone()
        a.execute("DO $$ BEGIN FOR i IN 1..100 LOOP PERFORM count(*) FROM pq; IF i % 4 = 0 THEN ROLLBACK; ELSE COMMIT; END IF; END LOOP; PERFORM pg_stat_force_next_flush(); END $$")
        a.execute("SELECT 1")
        time.sleep(1.2)
        a.execute("SELECT 1")
        s1 = b.execute("SELECT xact_commit, xact_rollback FROM pg_stat_database WHERE datname = 'postgres'").fetchone()
        log("counted", (75 <= s1[0] - s0[0] < 100, 25 <= s1[1] - s0[1] < 30))
        a.execute("DROP TABLE pq, pq_log; DROP PROCEDURE waits, logs")
    return out


def statement(rnd, depth, inner):
    """A random statement of PL/pgSQL"""
    ind = "  " * depth
    k = rnd.random()
    v = rnd.randrange(12)
    if k < 0.28:
        return f"{ind}INSERT INTO rp VALUES ({v}, n) ON CONFLICT (a) DO UPDATE SET b = rp.b + excluded.b;\n"
    if k < 0.36:
        return f"{ind}DELETE FROM rp WHERE a = {v};\n"
    if k < 0.44:
        return f"{ind}INSERT INTO rp VALUES ({v}, {v});\n"
    if k < 0.50:
        return f"{ind}n := (SELECT coalesce(sum(a * b), 0) FROM rp) + {v};\n"
    if k < 0.56:
        return f"{ind}RAISE NOTICE '% %', n, (SELECT count(*) FROM rp);\n"
    if k < 0.70:
        return ind + rnd.choice(["COMMIT", "COMMIT", "ROLLBACK", "COMMIT AND CHAIN", "ROLLBACK AND CHAIN"]) + ";\n"
    if k < 0.74:
        return f"{ind}SET {rnd.choice(['', 'LOCAL '])}work_mem = '{rnd.randrange(100, 200)}kB';\n"
    if k < 0.77:
        return f"{ind}RAISE NOTICE '%', current_setting('work_mem');\n"
    if k < 0.80:
        return f"{ind}n := n / {rnd.randrange(2)};\n"
    if k < 0.83 and not inner:
        return f"{ind}CALL rq({rnd.randrange(3)}, n);\n"
    if k < 0.85:
        return f"{ind}INSERT INTO rf VALUES ({v});\n"
    if depth > 3:
        return f"{ind}n := n + 1;\n"
    body = lambda: "".join(statement(rnd, depth + 1, inner) for _ in range(rnd.randrange(1, 5)))
    if k < 0.90:
        q = rnd.choice(["SELECT a, b FROM rp ORDER BY a", "SELECT g AS a, g AS b FROM generate_series(1, 3) g", "SELECT g AS a, 6 / (3 - g) AS b FROM generate_series(1, 4) g", "UPDATE rp SET b = b + 1 WHERE a = 1 RETURNING a, b"])
        return f"{ind}FOR r{depth} IN {q} LOOP\n{ind}  n := n + r{depth}.b;\n{body()}{ind}END LOOP;\n"
    if k < 0.94:
        return f"{ind}IF n % 2 = 0 THEN\n{body()}{ind}ELSE\n{body()}{ind}END IF;\n"
    return f"{ind}BEGIN\n{body()}{ind}EXCEPTION WHEN {rnd.choice(['OTHERS', 'division_by_zero', 'unique_violation', 'invalid_transaction_termination'])} THEN\n{ind}  RAISE NOTICE 'caught %', SQLERRM;\n{body()}{ind}END;\n"


def rounds(cons, seed):
    rnd = random.Random(seed)
    dec = "DECLARE n int := 1; r1 record; r2 record; r3 record; r4 record;\n"
    inner = dec + "BEGIN\n" + "".join(statement(rnd, 1, True) for _ in range(rnd.randrange(1, 5))) + "  m := n;\nEND"
    outer = dec + "BEGIN\n" + "".join(statement(rnd, 2, False) for _ in range(rnd.randrange(3, 12))) + "END"
    res = []
    for c, said in cons:
        said.clear()
        c.execute("DROP TABLE IF EXISTS rf, rp; CREATE TABLE rp (a int PRIMARY KEY, b bigint); INSERT INTO rp VALUES (1, 1), (2, 2); CREATE TABLE rf (a int REFERENCES rp DEFERRABLE INITIALLY DEFERRED); RESET work_mem")
        c.execute(f"DROP PROCEDURE IF EXISTS rq; CREATE PROCEDURE rq(k int, INOUT m int) LANGUAGE plpgsql AS $x${inner}$x$")
        r = caught(lambda: c.execute(f"DO $x${outer}$x$").statusmessage)
        res.append((r, list(said), c.execute("SELECT * FROM rp ORDER BY a").fetchall(), c.execute("SELECT * FROM rf ORDER BY a").fetchall(), one(c, "SHOW work_mem"), one(c, "SELECT count(*) FROM pg_cursors")))
    # with two loops in the way of a COMMIT, either error may come first
    def which(r):
        return "loop" if r[0] in ("55000", "22012") and r[2][0].endswith(("at COMMIT", "at ROLLBACK")) else r

    res = [(which(x[0]), *x[1:]) for x in res]
    if res[0] != res[1]:
        diff = [f"\n   reference {p}\n   ours      {q}" for p, q in zip(*res) if p != q]
        check(f"seed {seed}", False, "".join(diff) + f"\n--- rq\n{inner}\n--- DO\n{outer}")
        return False
    return res[0][0] == "DO"


x, y = sessions(REF), sessions(OUR)
for p, q in zip(x, y):
    check(p[0], p == q, f"\n   reference {p}\n   ours      {q}")
with connect(REF) as a, connect(OUR) as b:
    cons = []
    for c in (a, b):
        said = []
        c.add_notice_handler(lambda d, said=said: said.append((d.severity, d.message_primary)))
        cons.append((c, said))
    before = bad
    good = sum(rounds(cons, SEED * 100000 + n) for n in range(ROUNDS))
    check(f"{ROUNDS} random procedures, {good} without an error", bad == before)
    for c, _ in cons:
        c.execute("DROP TABLE rf, rp; DROP PROCEDURE rq")


# many sessions move money in batches, each batch a transaction of one
# procedure that never starts over
def money(port):
    W, B, N = 6, 40, 8
    with connect(port) as c:
        c.execute("DROP TABLE IF EXISTS acc, moves; CREATE TABLE acc (id int PRIMARY KEY, n int); INSERT INTO acc SELECT g, 100 FROM generate_series(1, 10) g; CREATE TABLE moves (w int, i int)")
        c.execute("""CREATE OR REPLACE PROCEDURE batch(w int, k int) LANGUAGE plpgsql AS $$
            DECLARE x int; y int; BEGIN FOR i IN 1..k LOOP
              x := 1 + floor(random() * 10); y := 1 + floor(random() * 10);
              UPDATE acc SET n = n - 1 WHERE id = least(x, y); UPDATE acc SET n = n + 1 WHERE id = greatest(x, y);
              INSERT INTO moves VALUES (w, i);
              IF i % 5 = 0 THEN ROLLBACK; ELSE COMMIT; END IF;
            END LOOP; END $$""")
    errs = []

    def work(w):
        with connect(port) as c:
            for k in range(N):
                r = caught(lambda: c.execute("CALL batch(%s, %s)", (w * 100 + k, B)).statusmessage)
                if r != "CALL":
                    errs.append(r)

    ts = [threading.Thread(target=work, args=(w,)) for w in range(W)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as c:
        check("busy procedures: no errors", not errs, errs[:3])
        check("the sum is right", one(c, "SELECT sum(n) FROM acc") == 1000)
        want = W * N * (B - B // 5)
        got = c.execute("SELECT count(*), count(DISTINCT (w, i)) FROM moves").fetchone()
        check("each batch ran once", got == (want, want), (got, want))
        c.execute("DROP TABLE acc, moves; DROP PROCEDURE batch")


money(OUR)
sys.exit(bad > 0)
