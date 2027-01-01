#!/usr/bin/env python3
"""Table locks, advisory locks and timeouts between sessions: every scenario
runs on a reference PostgreSQL 19 and on rustyelephant, and must block the
same steps, give the same results and leave the same rows. Then sessions use
the locks to protect a counter, and nothing may be lost.

  python3 tests/driver/table_lock_check.py 5433 5440
"""
import itertools, random, sys, threading, time
import psycopg
from settled import stuck

T = "create table t(id int primary key, n int); insert into t values (1, 0), (2, 0); create table o(id int primary key, t int references t); create view v as select * from t"
MODES = ["access share", "row share", "row exclusive", "share update exclusive", "share", "share row exclusive", "exclusive", "access exclusive"]
STATEMENTS = {
    "select": "select * from t order by id",
    "view": "select count(*) from v",
    "for share": "select id from t where id = 1 for share",
    "insert": "insert into t values (9, 9)",
    "update": "update t set n = 5 where id = 1",
    "delete nothing": "delete from t where false",
    "merge": "merge into t using (values (1)) x(i) on id = i when matched then update set n = 7",
    "reference": "insert into o values (1, 1)",
    "create index": "create index on t(n)",
    "add column": "alter table t add column z int",
    "truncate": "truncate t, o",
    "drop": "drop table t cascade",
    "copy": "copy (select id from t) to stdout",
    "function": "do $$ begin perform * from t; end $$",
}

S = []
for x, y in itertools.product(MODES, MODES):
    S.append((f"{x} / {y}", ["a lock t in %s mode" % x, "b lock t in %s mode" % y, "a commit", "b commit"]))
    S.append((f"{x} / {y} nowait", ["a lock t in %s mode" % x, "b lock t in %s mode nowait" % y]))
for x, (name, y) in itertools.product(MODES, STATEMENTS.items()):
    if name != "copy":
        S.append((f"{x} / {name}", ["a lock t in %s mode" % x, "c " + y, "a commit"]))
    S.append((f"{name} / {x}", ["a " + y, "b lock t in %s mode" % x, "a rollback", "b commit"]) if name != "copy" else (f"select / {x} again", ["a select 1 from t", "a commit", "b lock t in %s mode nowait" % x]))
S += [
    ("first come, first served", ["a select * from t", "b lock t", "c select * from t", "a commit", "b commit"]),
    ("a queue lets through who has a lock", ["a select * from t", "d select * from t", "b lock t", "d insert into t values (5, 5)", "a commit", "d commit", "b commit"]),
    ("upgrade past the queue", ["a lock t in share mode", "b lock t in exclusive mode", "a insert into t values (7, 7)", "a commit", "b commit"]),
    ("savepoint gives back", ["a savepoint s", "a lock t", "c select count(*) from t", "a rollback to s", "a commit"]),
    ("the table is gone", ["a drop table t cascade", "c select * from t", "b lock t", "a commit"]),
    ("the table has a new column", ["a alter table t add column z int default 3", "c select * from t order by id", "c insert into t values (4, 4, 4)", "a commit"]),
    ("the table is another one", ["a drop table t cascade", "a create table t(x text)", "a insert into t values ('new')", "c select * from t", "a commit"]),
    ("sees what was done before the lock", ["b select 1", "a insert into t values (3, 3)", "b lock t in share mode", "a commit", "b select * from t order by id", "b commit"]),
    ("in a function", ["a insert into t values (3, 3)", "c do $$ begin lock t in share mode; if (select count(*) from t) <> 3 then raise 'stale'; end if; end $$", "a commit"]),
    ("repeatable read", ["r select 1", "a insert into t values (3, 3)", "a commit", "r lock t", "r select count(*) from t", "r commit"]),
    ("repeatable read, lock first", ["r lock t in share mode", "a insert into t values (3, 3)", "r select count(*) from t", "r commit", "a commit"]),
    ("several tables", ["a lock t in share mode", "b lock o, t in row exclusive mode", "c lock o", "a commit", "b commit"]),
    ("view", ["a lock v in share row exclusive mode", "c insert into t values (3, 3)", "a commit"]),
    ("lock_timeout", ["b set local lock_timeout = '100ms'", "a lock t", "b select * from t", "b rollback", "a rollback"]),
    ("lock_timeout, a row", ["b set local lock_timeout = '100ms'", "a update t set n = 1", "b update t set n = 2", "b rollback", "a rollback"]),
    ("statement_timeout", ["b set local statement_timeout = '100ms'", "a lock t", "b select * from t", "b rollback", "a rollback"]),
    ("advisory", ["a select pg_advisory_xact_lock(1)", "b select pg_try_advisory_xact_lock(1), pg_try_advisory_xact_lock(1, 1)", "b select pg_advisory_xact_lock(1)", "a commit", "b commit"]),
    ("advisory, shared", ["a select pg_advisory_xact_lock_shared(1)", "b select pg_try_advisory_xact_lock_shared(1), pg_try_advisory_xact_lock(1)", "c select pg_advisory_xact_lock(1)", "a commit", "b commit"]),
    ("advisory, session", ["a select pg_advisory_lock(1)", "a rollback", "b select pg_try_advisory_lock(1)", "b select pg_advisory_lock(1)", "a select pg_advisory_unlock(1)", "b select pg_advisory_unlock(1)"]),
    ("advisory, given back twice", ["a select pg_advisory_lock(1), pg_advisory_lock(1)", "b select pg_advisory_lock(1)", "a select pg_advisory_unlock(1)", "a select pg_advisory_unlock(1)", "b select pg_advisory_unlock_all()"]),
    ("advisory, the session ends", ["a select pg_advisory_lock(1)", "b select pg_advisory_lock_shared(1)", "a close"]),
    ("advisory, in a condition", ["a select pg_advisory_xact_lock(2)", "b select id, pg_advisory_xact_lock(id) from t order by id", "c update t set n = 3 where id = 1", "a commit", "b commit"]),
    ("advisory, a row changes meanwhile", ["a select pg_advisory_xact_lock(1)", "c select * from t where id = 1 and pg_advisory_xact_lock(1) is not null for update", "b update t set n = 8 where id = 1", "b commit", "a commit"]),
]


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


class Sess:
    def __init__(self, port, level):
        self.k = connect(port)
        self.pid = self.k.info.backend_pid
        self.k.execute("set client_min_messages = error")
        if level:
            self.k.execute("begin isolation level " + level)
        self.t, self.out = None, None

    def run(self, sql, wait):
        self.join()
        self.out = None

        def go():
            try:
                if sql == "close":
                    self.k.close()
                    self.out = "closed"
                    return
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
                raise stuck(self.k)


def waits(k, s):
    """Is the session blocked? Asked of the server, not of the clock"""
    return bool(k.execute("select pg_blocking_pids(%s)", (s.pid,)).fetchone()[0])


def scenario(k, steps):
    port = k.info.port
    for s in T.split("; "):
        k.execute(s)
    ss = {n: Sess(port, lv) for n, lv in {"a": "read committed", "b": "read committed", "d": "read committed", "r": "repeatable read", "c": None}.items() if any(st[0] == n for st in steps)}
    log, waiting = [], []
    try:
        for st in steps:
            who, sql = st.split(" ", 1)
            # (a timeout is to be over before anybody looks)
            blocked = ss[who].run(sql, 5 if any("_timeout" in s for s in steps) else 0.05)
            while blocked and not (waits(k, ss[who])):
                ss[who].t.join(0.02)
                blocked = ss[who].t.is_alive()
            log.append((st, "waits" if blocked else ss[who].out))
            if blocked:
                waiting.append(who)
            for w in list(waiting):
                if w == who and blocked:
                    continue
                for _ in range(50):
                    ss[w].t.join(0.03)
                    if not ss[w].t.is_alive() or waits(k, ss[w]):
                        break
                if not ss[w].t.is_alive():
                    log.append((w, "then", ss[w].out))
                    waiting.remove(w)
    except RuntimeError as e:
        log.append(("", str(e)))
    for s in ss.values():
        s.k.close()
    left = k.execute("select to_regclass('t') is not null").fetchone()[0] and k.execute("select * from t order by 1").fetchall()
    k.execute("drop view if exists v; drop table if exists o, t cascade")
    return log, left


def deadlock(port, how):
    """Two sessions, each with what the other one wants: one gives up"""
    with connect(port) as k:
        k.execute("create table x(i int); create table y(i int)")
        one, two = {"tables": ("lock x", "lock y"), "advisory": ("select pg_advisory_xact_lock(1)", "select pg_advisory_xact_lock(2)"),
                    "upgrade": ("lock x in share mode", None), "both": ("lock x", "select pg_advisory_xact_lock(3)")}[how]
        ss = [Sess(port, "read committed") for _ in range(2)]
        if two is None:
            [s.run(one, 5) for s in ss]
            [s.run("insert into x values (1)", 0.1) for s in ss]
        else:
            ss[0].run(one, 5), ss[1].run(two, 5)
            ss[0].run(two, 0.1), ss[1].run(one, 0.1)
        for _ in range(100):
            failed = [s for s in ss if not s.t.is_alive() and s.out[0] == "40P01"]
            if failed:
                break
            time.sleep(0.1)
        for s in failed:
            s.run("rollback", 5)
        for s in ss:
            s.run("commit", 5)
        good = sum(s.out == ("COMMIT", None) for s in ss)
        for s in ss:
            s.k.close()
        k.execute("drop table x, y")
    return len(failed) == 1 and good == 2, f"deadlock, {how}: {len(failed)} session gave up"


def soft_deadlock(port):
    """Only the order of a queue is in the way (deadlock-soft of PostgreSQL's
    isolation tests): nobody has to give up"""
    with connect(port) as k:
        k.execute("create table x(i int); create table y(i int)")
        a, b, c, d = ss = [Sess(port, "read committed") for _ in range(4)]
        a.run("lock x in access share mode", 5), b.run("lock y in access share mode", 5)
        c.run("lock x", 0.1)
        d.run("lock y", 0.1)
        a.run("lock y in access share mode", 0.1)
        b.run("lock x in access share mode", 0.1)
        got, open_ = 0, list(ss)
        end = time.time() + 10
        while open_ and time.time() < end:
            for s in [s for s in open_ if not s.t.is_alive()]:
                got += s.out[0] == "LOCK TABLE"
                s.run("commit", 5)
                open_.remove(s)
            time.sleep(0.02)
        for s in ss:
            s.join()
            s.k.close()
        k.execute("drop table x, y")
    return got == 4, f"deadlock that a queue can solve: {got} of 4 sessions got their locks"


def counter(port, how, secs=2, threads=8):
    with connect(port) as k:
        k.execute("create table acc(n int); insert into acc values (0)")
    stop, done, errs = time.time() + secs, [0] * threads, set()
    lock = {"table": "lock acc in exclusive mode", "advisory": "select pg_advisory_xact_lock(42)", "session": "select pg_advisory_lock(43)"}[how]

    def work(i):
        with connect(port) as k:
            while time.time() < stop:
                try:
                    if how == "session":
                        k.execute(lock)
                        n = k.execute("select n from acc").fetchone()[0]
                        k.execute("update acc set n = %s", (n + 1,))
                        k.execute("select pg_advisory_unlock(43)")
                    else:
                        with k.transaction():
                            k.execute(lock)
                            n = k.execute("select n from acc").fetchone()[0]
                            k.execute("update acc set n = %s", (n + 1,))
                    done[i] += 1
                except psycopg.Error as e:
                    errs.add((e.sqlstate, str(e)))
    ts = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(threads)]
    [t.start() for t in ts]
    [t.join(secs + 20) for t in ts]
    with connect(port) as k:
        total = k.execute("select n from acc").fetchone()[0]
        k.execute("drop table acc")
        left = k.execute("select count(*) from pg_locks where locktype = 'advisory'").fetchone()[0]
    return total == sum(done) and total > 0 and not errs and not left, f"counter, {how} lock: {sum(done)} steps, {total} counted, errors {sorted(errs)}, locks left {left}"


if __name__ == "__main__":
    REF, NEW = int(sys.argv[1]), int(sys.argv[2])
    only = sys.argv[3] if len(sys.argv) > 3 else ""
    bad = n = 0
    with connect(REF) as kr, connect(NEW) as kn:
        for k in (kr, kn):
            k.execute("set client_min_messages = error")
        for name, steps in S:
            if only not in name:
                continue
            n += 1
            res = [None, None]
            ts = [threading.Thread(target=lambda i=i, k=k: res.__setitem__(i, scenario(k, steps))) for i, k in enumerate((kr, kn))]
            [t.start() for t in ts]
            [t.join() for t in ts]
            if res[0] != res[1] or res[0] is None:
                bad += 1
                print("DIFF ", name)
                for side, r in zip(("ref", "new"), res):
                    print(f"   {side}: {r}")
        print(f"{n - bad} of {n} scenarios identical")
    if not only:
        for p in (REF, NEW):
            for f in [lambda p, h=h: deadlock(p, h) for h in ("tables", "advisory", "upgrade", "both")] + [soft_deadlock] + [lambda p, h=h: counter(p, h) for h in ("table", "advisory", "session")]:
                ok, what = f(p)
                bad += not ok
                print("ok   " if ok else "FAIL ", p, what)
    sys.exit(bad > 0)
