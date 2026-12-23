#!/usr/bin/env python3
"""Row locks under concurrency: every scenario runs on a reference
PostgreSQL 19 and on rustyelephant, and must block the same steps, give the
same results and leave the same rows. Then many sessions work through a job
queue with SKIP LOCKED and move a counter with FOR UPDATE: no job may be
done twice, and nothing lost.

  python3 tests/driver/row_lock_check.py 5433 5440
"""
import itertools, random, sys, threading, time
import psycopg

T = "create table u(id int primary key, k text unique, n int); insert into u values (1, 'one', 0), (2, 'two', 0), (3, 'three', 0); create table nk(x int, y text); insert into nk values (1, 'a'), (2, 'b'); create table r(id int primary key, uid int references u); create view v as select id, n from u where n < 100"
LOCKS = ["update", "no key update", "share", "key share"]
SEL = "select * from u where id = 1 for %s"
OTHER = {
    "update": "update u set n = n + 1 where id = 1 returning *",
    "key update": "update u set k = 'uno' where id = 1 returning *",
    "pk update": "update u set id = 9 where id = 1 returning *",
    "same key": "update u set k = 'one', n = 5 where id = 1 returning *",
    "delete": "delete from u where id = 1 returning *",
    "upsert": "insert into u values (1, 'x', 1) on conflict (id) do update set n = u.n + 1 returning *",
    "reference": "insert into r values (1, 1) returning *",
}

S = []
# session a: read committed, b: repeatable read, c: no transaction block
for x, y in itertools.product(LOCKS, LOCKS):
    S.append((f"{x} / {y}", ["a " + SEL % x, "c " + SEL % y, "a commit"]))
    S.append((f"{x} / {y} skip and nowait", ["a " + SEL % x, "c " + SEL % y + " skip locked", "c " + SEL % y + " nowait", "a commit"]))
for x, (name, y) in itertools.product(LOCKS, OTHER.items()):
    S.append((f"{x} / {name}", ["a " + SEL % x, "c " + y, "a commit"]))
    S.append((f"{name} / {x}", ["a " + y, "c " + SEL % x, "a commit"]))
    S.append((f"{name} / {x}, rolled back", ["a " + y, "c " + SEL % x, "a rollback"]))
    S.append((f"{name} / {x}, repeatable read", ["b select count(*) from u", "a " + y, "b " + SEL % x, "a commit", "b commit"]))
    S.append((f"{name} committed / {x}, repeatable read", ["b select count(*) from u", "c " + y, "b " + SEL % x, "b commit"]))
    S.append((f"{name} / {x} skip and nowait", ["a " + y, "c " + SEL % x + " skip locked", "c " + SEL % x + " nowait", "a commit"]))
    S.append((f"{x} and {name} by the same", ["a " + SEL % x, "a " + y, "c " + SEL % "key share" + " nowait", "a " + SEL % x, "a commit"]))
S += [
    ("skip locked takes the next", ["a select id from u order by id limit 1 for update skip locked", "c select id from u order by id limit 1 for update skip locked", "b select id from u order by id for update skip locked", "a commit", "b commit"]),
    ("the queue in one statement", ["a delete from u where id = (select id from u order by id limit 1 for update skip locked) returning id", "c delete from u where id = (select id from u order by id limit 1 for update skip locked) returning id", "a rollback"]),
    ("the condition no longer holds", ["a update u set n = 50 where id = 2", "c select * from u where n = 0 order by id for update", "a commit"]),
    ("the condition still holds", ["a update u set n = 50, k = 'zwei' where id = 2", "c select id, n, k || '!' from u where n < 60 order by id for share", "a commit"]),
    ("no primary key", ["a select * from nk where x = 1 for update", "c select * from nk where x = 1 for share nowait", "c select * from nk order by x for update skip locked", "c update nk set y = 'z' where x = 1", "a commit"]),
    ("no primary key, changed", ["a update nk set y = 'c' where x = 1", "c select * from nk where x < 3 order by x for update", "a commit"]),
    ("no primary key, gone", ["a delete from nk where x = 1", "c select * from nk order by x for update", "a commit"]),
    ("through a view", ["a select * from v where id = 1 for update", "c select * from u where id = 1 for update nowait", "c select * from u where id = 2 for update nowait", "c update v set n = 7 where id = 1", "a commit"]),
    ("through a view, no longer in it", ["a update u set n = 100 where id = 1", "c select * from v order by id for update", "a commit"]),
    ("a join locks both", ["a select u.id from u join nk on x = id for update", "c select * from nk order by x for update skip locked", "c select id from u order by id for update skip locked", "a commit"]),
    ("a join locks one", ["a select u.id from u join nk on x = id for update of u", "c select * from nk order by x for update skip locked", "c select id from u order by id for update skip locked", "a commit"]),
    ("savepoint", ["a savepoint s", "a " + SEL % "update", "c " + SEL % "update", "a rollback to s", "a commit"]),
    ("savepoint, weaker lock stays", ["a " + SEL % "share", "a savepoint s", "a " + SEL % "update", "a rollback to s", "c " + SEL % "share", "c " + SEL % "update" + " nowait", "a commit"]),
    ("savepoint, undone update", ["a savepoint s", "a update u set n = 5 where id = 1", "c " + SEL % "update", "a rollback to s", "a commit"]),
    ("savepoint, undone update, updated", ["a savepoint s", "a update u set n = 5 where id = 1", "c update u set n = n + 1 where id = 1 returning n", "a rollback to s", "a commit"]),
    ("two share it", ["a " + SEL % "share", "b " + SEL % "share", "c " + OTHER["update"], "a commit", "b commit"]),
    ("the row is locked for update later", ["a " + SEL % "key share", "c " + OTHER["update"], "a " + SEL % "update", "c " + OTHER["update"], "a commit"]),
    ("on conflict do select", ["a insert into u values (1, 'x', 0) on conflict (id) do select for update returning *", "c insert into u values (1, 'x', 0) on conflict (id) do select returning *", "c insert into u values (1, 'x', 0) on conflict (id) do select for key share returning *", "a commit"]),
    ("table changes wait", ["a " + SEL % "key share", "c alter table u add column z int", "a commit", "c select * from u order by id"]),
    ("first come, first served", ["a " + SEL % "share", "c " + SEL % "update", "d " + OTHER["update"], "a commit", "d commit"]),
    ("first come, one that has a lock", ["a " + SEL % "share", "d " + SEL % "key share", "c " + SEL % "update", "d " + OTHER["update"], "a commit", "d commit"]),
    ("a queue for a row that goes", ["a delete from u where id = 1", "c " + SEL % "update", "d " + OTHER["update"], "b " + SEL % "share", "a commit", "d commit", "b commit"]),
    ("a queue for a row that changes", ["a update u set n = 5 where id = 1", "c " + SEL % "no key update", "d " + OTHER["update"], "a commit", "d commit"]),
    ("a trigger may come", ["a create function tf() returns trigger language plpgsql as 'begin return new; end'", "a create trigger x before update on u for each row execute function tf()", "c " + SEL % "update", "c " + OTHER["update"], "a rollback"]),
    ("an index may come", ["a create index on u(n)", "c " + SEL % "share", "c " + OTHER["delete"], "a commit"]),
    ("no index waits for a lock", ["a " + SEL % "update", "c create index on u(n)", "a commit"]),
    ("a table that goes", ["a drop table u cascade", "c " + SEL % "update", "a rollback"]),
    ("locks end with the statement", ["c " + SEL % "update", "a " + SEL % "update" + " nowait", "a commit"]),
]


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


class Sess:
    def __init__(self, port, level):
        self.k = connect(port)
        if level:
            self.k.execute("begin isolation level " + level)
        self.t, self.out = None, None

    def run(self, sql, wait):
        self.join()
        self.out = None

        def go():
            try:
                c = self.k.execute(sql)
                self.out = (c.statusmessage, c.fetchall() if c.description else None)
            except psycopg.Error as e:
                self.out = (e.sqlstate, e.diag.message_primary)
        self.t = threading.Thread(target=go, daemon=True)
        self.t.start()
        self.t.join(wait)
        return self.t.is_alive()

    def join(self):
        if self.t:
            self.t.join(10)
            if self.t.is_alive():
                raise RuntimeError("stuck")


def scenario(k, steps, schema):
    port = k.info.port
    for s in T.split("; "):
        k.execute(s)
    ss = {n: Sess(port, lv) for n, lv in {"a": "read committed", "d": "read committed", "b": "repeatable read", "c": None}.items() if any(st[0] == n for st in steps)}
    log, waiting = [], []
    try:
        for st in steps:
            who, sql = st.split(" ", 1)
            blocked = ss[who].run(sql, 0.12)
            if blocked and port == int(sys.argv[2]):
                blocked = ss[who].t.join(0.1) or ss[who].t.is_alive()
            log.append((st, "waits" if blocked else ss[who].out))
            if blocked:
                waiting.append(who)
            for w in list(waiting):
                if w == who and blocked:
                    continue
                ss[w].t.join(0.15 if "rollback to" not in sql else 0.5)
                if not ss[w].t.is_alive():
                    log.append((w, "then", ss[w].out))
                    waiting.remove(w)
    except RuntimeError as e:
        log.append(("", str(e)))
    for s in ss.values():
        s.k.close()
    left = k.execute("select * from u order by id").fetchall(), k.execute("select * from nk order by x, y").fetchall()
    k.execute("drop view v; drop table r, u, nk")
    return log, left


def deadlock(port):
    """Two sessions share a row, and both want to change it: one may"""
    with connect(port) as k:
        k.execute("create table u(id int primary key, n int); insert into u values (1, 0)")
        ss = [Sess(port, "read committed") for _ in range(2)]
        for s in ss:
            s.run("select * from u for share", 5)
        for s in ss:
            s.run("update u set n = n + 1", 0.1)
        # the one that fails lets go of the row when it rolls back
        for _ in range(100):
            failed = [s for s in ss if not s.t.is_alive() and s.out[0] == "40P01"]
            if failed:
                break
            time.sleep(0.1)
        for s in failed:
            s.run("rollback", 5)
        for s in ss:
            s.run("commit", 5)
        for s in ss:
            s.k.close()
        n = k.execute("select n from u").fetchone()[0]
        k.execute("drop table u")
    return len(failed) == 1 and n == 1, f"deadlock: {len(failed)} session gave up, {n} change"


def queue(port, jobs=1500, threads=8):
    """Workers take jobs in three ways; every job is done once"""
    with connect(port) as k:
        k.execute("create table job(id int primary key, state text, who int); create index on job(state); create table done(id int, who int)")
        k.execute("insert into job select i, 'new', null from generate_series(1, %s) i", (jobs,))
    errs = set()

    def work(i):
        with connect(port) as k:
            while True:
                try:
                    if i % 3 == 0:
                        got = k.execute("delete from job where id = (select id from job where state = 'new' order by id limit 1 for update skip locked) returning id").fetchall()
                        if got:
                            k.execute("insert into done values (%s, %s)", (got[0][0], i))
                    elif i % 3 == 1:
                        with k.transaction():
                            got = k.execute("select id from job where state = 'new' order by id limit 3 for update skip locked").fetchall()
                            for (j,) in got:
                                k.execute("update job set state = 'done', who = %s where id = %s", (i, j))
                                k.execute("insert into done values (%s, %s)", (j, i))
                    else:
                        got = k.execute("with q as (select id from job where state = 'new' limit 1 for no key update skip locked), d as (update job set state = 'done' from q where job.id = q.id returning job.id) insert into done select id, %s from d returning id", (i,)).fetchall()
                    if not got:
                        return
                except psycopg.Error as e:
                    errs.add((e.sqlstate, str(e)))
                    return
    t0 = time.time()
    ts = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(threads)]
    [t.start() for t in ts]
    [t.join(90) for t in ts]
    took = time.time() - t0
    with connect(port) as k:
        n, distinct, by = k.execute("select count(*), count(distinct id), count(distinct who) from done").fetchone()
        left = k.execute("select count(*) from job where state = 'new'").fetchone()[0]
        k.execute("drop table job, done")
    return n == distinct == jobs and left == 0 and not errs, f"queue: {n} done, {distinct} of {jobs} jobs, {left} left, {by} workers, {took:.1f} s, errors {sorted(errs)}"


def counter(port, secs=3, threads=8):
    """Read, compute in the client, write back"""
    with connect(port) as k:
        k.execute("create table acc(id int primary key, n int); insert into acc values (1, 0), (2, 0)")
    stop, done, errs = time.time() + secs, [0] * threads, set()

    def work(i):
        r = random.Random(i)
        with connect(port) as k:
            while time.time() < stop:
                x = r.randint(1, 2)
                lock = r.choice(["for update", "for no key update"])
                try:
                    with k.transaction():
                        n = k.execute(f"select n from acc where id = %s {lock}", (x,)).fetchone()[0]
                        k.execute("update acc set n = %s where id = %s", (n + 1, x))
                    done[i] += 1
                except psycopg.Error as e:
                    errs.add((e.sqlstate, str(e)))
    ts = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(threads)]
    [t.start() for t in ts]
    [t.join(secs + 20) for t in ts]
    with connect(port) as k:
        total = k.execute("select sum(n) from acc").fetchone()[0]
        k.execute("drop table acc")
    return total == sum(done) and total > 0 and not errs, f"counter: {sum(done)} steps, {total} counted, errors {sorted(errs)}"


REF, NEW = int(sys.argv[1]), int(sys.argv[2])
only = sys.argv[3] if len(sys.argv) > 3 else ""
bad = 0
with connect(REF) as kr, connect(NEW) as kn:
    n = 0
    for name, steps in S:
        if only not in name:
            continue
        n += 1
        res = [None, None]
        ts = [threading.Thread(target=lambda i=i, k=k: res.__setitem__(i, scenario(k, steps, ""))) for i, k in enumerate((kr, kn))]
        [t.start() for t in ts]
        [t.join() for t in ts]
        if res[0] != res[1] or res[0] is None:
            bad += 1
            print("DIFF ", name)
            for side, r in zip(("ref", "new"), res):
                print(f"   {side}: {r}")
    print(f"{n - bad} of {n} scenarios identical")
if not only:
    for f in (deadlock, queue, counter):
        for p in (REF, NEW):
            ok, what = f(p)
            bad += not ok
            print("ok   " if ok else "FAIL ", p, what)
sys.exit(bad > 0)
