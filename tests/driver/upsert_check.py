#!/usr/bin/env python3
"""INSERT ... ON CONFLICT under concurrency: every scenario runs on a
reference PostgreSQL 19 and on rustyelephant, and must block the same steps,
give the same results and leave the same rows. Then many sessions upsert the
same few rows, and no update may be lost.

  python3 tests/driver/upsert_check.py 5433 5440

Transaction blocks run at repeatable read, the level rustyelephant
implements; single statements run at the default level.
"""
import random, sys, threading, time
import psycopg
from settled import settled

T = "create table u(id int primary key, k text unique, n int); insert into u values (1, 'one', 0)"
UP = "insert into u values (%d, %s, 1) on conflict (id) do update set n = u.n + 1 returning id, n"
S = [
    # name, steps (session, sql); session c has no transaction block
    ("same new key, first commits", ["a " + UP % (5, "'a'"), "c " + UP % (5, "'b'"), "a commit"]),
    ("same new key, first rolls back", ["a " + UP % (5, "'a'"), "c " + UP % (5, "'b'"), "a rollback"]),
    ("same new key, in blocks", ["b select 1", "a " + UP % (5, "'a'"), "b " + UP % (5, "'b'"), "a commit", "b commit"]),
    ("same old row, first commits", ["a " + UP % (1, "'a'"), "c " + UP % (1, "'b'"), "a commit"]),
    ("same old row, first rolls back", ["a " + UP % (1, "'a'"), "c " + UP % (1, "'b'"), "a rollback"]),
    ("same old row, in blocks", ["b select 1", "a " + UP % (1, "'a'"), "b " + UP % (1, "'b'"), "a commit", "b commit"]),
    ("do nothing waits for the insert", ["a insert into u values (5, 'a', 1)", "c insert into u values (5, 'b', 2) on conflict do nothing returning id", "a commit"]),
    ("do nothing inserts after a rollback", ["a insert into u values (5, 'a', 1)", "c insert into u values (5, 'b', 2) on conflict do nothing returning id", "a rollback"]),
    ("do nothing, another index", ["a insert into u values (5, 'a', 1)", "c insert into u values (6, 'a', 2) on conflict (k) do nothing returning id", "a commit"]),
    ("the row in the way is deleted", ["a delete from u where id=1", "c " + UP % (1, "'b'"), "a commit"]),
    ("the row in the way stays", ["a delete from u where id=1", "c " + UP % (1, "'b'"), "a rollback"]),
    ("the key moves away", ["a update u set id=9, k='nine' where id=1", "c " + UP % (1, "'b'"), "a commit"]),
    ("the key arrives", ["a update u set id=9 where id=1", "c " + UP % (9, "'b'"), "a commit"]),
    ("a snapshot too old", ["b select count(*) from u", "c insert into u values (5, 'a', 1)", "b " + UP % (5, "'b'"), "b commit"]),
    ("a snapshot too old, do nothing", ["b select count(*) from u", "c insert into u values (5, 'a', 1)", "b insert into u values (5, 'b', 1) on conflict do nothing", "b commit"]),
    ("not an arbiter", ["a insert into u values (5, 'a', 1)", "c insert into u values (6, 'a', 2) on conflict (id) do nothing", "a commit"]),
]


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


class Sess:
    def __init__(self, port, block):
        self.k = connect(port)
        if block:
            self.k.execute("begin isolation level repeatable read")
        self.t, self.out = None, None

    def run(self, sql):
        self.join()
        self.out = None

        def go():
            try:
                c = self.k.execute(sql)
                self.out = (c.statusmessage, c.fetchall() if c.description else None)
            except psycopg.Error as e:
                self.out = e.sqlstate
        self.t = threading.Thread(target=go, daemon=True)
        self.t.start()
        return not settled(self.k, self.t, 0.25)

    def join(self):
        if self.t:
            self.t.join(10)
            if self.t.is_alive():
                raise RuntimeError("stuck")


def reset(port, setup):
    with connect(port) as k:
        k.execute("drop table if exists u")
        for s in setup.split(";"):
            k.execute(s)


def scenario(port, steps):
    reset(port, T)
    ss = {n: Sess(port, n != "c") for n in "abc"}
    log, waiting = [], []
    try:
        for st in steps:
            who, sql = st.split(" ", 1)
            blocked = ss[who].run(sql)
            log.append((st, "waits" if blocked else ss[who].out))
            if blocked:
                waiting.append(who)
                continue
            for w in list(waiting):
                if settled(ss[w].k, ss[w].t, 0.5):
                    log.append((w, "then", ss[w].out))
                    waiting.remove(w)
    except RuntimeError as e:
        log.append(("", str(e)))
    for s in ss.values():
        s.k.close()
    with connect(port) as k:
        return log, k.execute("select * from u order by id").fetchall()


def stress(port, secs=4, threads=8):
    """Each statement adds 1 to one of three rows, which come and go"""
    reset(port, "create table u(id int primary key, n int)")
    stop, errs, done, gone = time.time() + secs, set(), [0] * threads, [0] * threads

    def work(i):
        r = random.Random(i)
        with connect(port) as k:
            while time.time() < stop:
                x = r.randint(1, 3)
                try:
                    if r.random() < 0.05:
                        gone[i] += sum(n for n, in k.execute("delete from u where id = %s returning n", (x,)).fetchall())
                    else:
                        k.execute("insert into u values (%s, 1) on conflict (id) do update set n = u.n + excluded.n", (x,))
                        done[i] += 1
                except psycopg.Error as e:
                    errs.add(f"{e.sqlstate} {e.diag.message_detail or ''} (this is {k.info.backend_pid}, row {x})")
    ts = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(threads)]
    [t.start() for t in ts]
    [t.join(secs + 20) for t in ts]
    with connect(port) as k:
        left = k.execute("select coalesce(sum(n), 0) from u").fetchone()[0]
    return sum(done), sum(gone) + left, sorted(errs)


REF, NEW = int(sys.argv[1]), int(sys.argv[2])
bad = 0
for name, steps in S:
    ref, new = scenario(REF, steps), scenario(NEW, steps)
    ok = ref == new
    bad += not ok
    print("ok   " if ok else "DIFF ", name, "" if ok else f"\n   ref: {ref}\n   new: {new}")
did, found, errs = stress(NEW)
ok = did == found and did > 0 and not errs
bad += not ok
print("ok   " if ok else "FAIL ", f"stress: {did} upserts, {found} counted, errors {errs}")
for p in (REF, NEW):
    with connect(p) as k:
        k.execute("drop table if exists u")
sys.exit(bad > 0)
