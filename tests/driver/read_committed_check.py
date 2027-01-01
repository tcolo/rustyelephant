#!/usr/bin/env python3
"""READ COMMITTED transaction blocks under concurrency: every scenario runs
on a reference PostgreSQL 19 and on rustyelephant, and must block the same
steps, give the same results and leave the same rows. Then sessions move
amounts between accounts and count; nothing may be lost.

  python3 tests/driver/read_committed_check.py 5433 5440
"""
import random, sys, threading, time
import psycopg
from settled import settled, stuck

T = ("create table t(id int primary key, k text unique, n int); insert into t values (1, 'one', 10), (2, 'two', 20), (3, 'three', 30);"
     "create table p(id int primary key); insert into p values (1); create table c(id int primary key, pid int references p deferrable)")
S = [
    # name, steps (session, sql); each session is in a block, except z
    ("each statement sees what is committed", ["a select n from t where id=1", "z update t set n=11 where id=1", "a select n from t where id=1", "a commit"]),
    ("inserts and deletes appear", ["a select count(*) from t", "z insert into t values (4, 'four', 40)", "a select count(*) from t", "z delete from t", "a select count(*) from t", "a commit"]),
    ("update waits, and adds to the new value", ["a update t set n=n+1 where id=1", "b update t set n=n+1 where id=1 returning n", "a commit", "b select n from t where id=1", "b commit"]),
    ("update waits, first rolls back", ["a update t set n=n+1 where id=1", "b update t set n=n+1 where id=1 returning n", "a rollback", "b commit"]),
    ("update after a commit does not wait", ["a select 1", "z update t set n=99 where id=1", "a update t set n=n+1 where id=1 returning n", "a commit"]),
    ("the row no longer qualifies", ["a update t set n=100 where id=1", "b update t set k='x' where n=10 returning id", "a commit", "b commit"]),
    ("the row is gone", ["a delete from t where id=1", "b update t set n=0 where id=1 returning id", "a commit", "b commit"]),
    ("delete waits", ["a update t set n=n+1 where id=1", "b delete from t where id=1 returning n", "a commit", "b commit"]),
    ("delete, the row no longer qualifies", ["a update t set n=1000 where id=1", "b delete from t where n < 25 returning id, n", "a commit", "b commit"]),
    ("earlier statements stay done", ["b insert into t values (9, 'nine', 9)", "a update t set n=0 where id=2", "b update t set n=n+1 where id=2 returning n", "a commit", "b select * from t order by id", "b commit"]),
    ("own savepoints survive the wait", ["b savepoint s", "b update t set n=5 where id=3", "a update t set n=0 where id=2", "b update t set n=n+1 where id=2 returning n", "a commit", "b rollback to s", "b select id, n from t order by id", "b commit"]),
    ("insert waits for the same key", ["a insert into t values (5, 'five', 5)", "b insert into t values (5, 'V', 5)", "a commit", "b rollback"]),
    ("insert goes on after a rollback", ["a insert into t values (5, 'five', 5)", "b insert into t values (5, 'V', 5)", "a rollback", "b commit"]),
    ("upsert of a row the block has not seen", ["b select count(*) from t", "z insert into t values (5, 'five', 5)", "b insert into t values (5, 'V', 1) on conflict (id) do update set n = t.n + excluded.n returning *", "b commit"]),
    ("upsert waits", ["a insert into t values (5, 'five', 5)", "b insert into t values (5, 'V', 1) on conflict (id) do update set n = t.n + excluded.n returning *", "a commit", "b commit"]),
    ("do nothing waits", ["a insert into t values (5, 'five', 5)", "b insert into t values (5, 'V', 1) on conflict do nothing returning id", "a commit", "b select k from t where id=5", "b commit"]),
    ("child of a parent committed meanwhile", ["b select 1", "z insert into p values (7)", "b insert into c values (1, 7)", "b commit"]),
    ("child of a parent deleted meanwhile", ["b select 1", "z delete from p where id=1", "b insert into c values (1, 1)", "b commit"]),
    ("child waits for the parent's delete", ["a delete from p where id=1", "b insert into c values (1, 1)", "a rollback", "b commit"]),
    ("parent waits for the child", ["a insert into c values (1, 1)", "b delete from p where id=1", "a commit", "b rollback"]),
    ("deferred check at commit sees a late parent", ["b set constraints all deferred", "b insert into c values (1, 8)", "z insert into p values (8)", "b commit"]),
    ("deferred check at commit fails", ["b set constraints all deferred", "b insert into c values (1, 8)", "z insert into p values (9)", "b commit"]),
    ("tables made meanwhile", ["b select 1", "z create table late(x int)", "b insert into late values (1) returning x", "b commit", "z drop table late"]),
    ("columns added meanwhile", ["b select 1", "z alter table t add extra int default 3", "b update t set extra = extra + 1 where id=1 returning extra", "b commit"]),
    ("a unique index made meanwhile", ["b insert into p values (50)", "z create unique index on t (n)", "b insert into t values (6, 'six', 10)", "b rollback"]),
    ("a cursor keeps its snapshot", ["b declare q cursor for select n from t order by id", "z update t set n=0", "b fetch all from q", "b select sum(n) from t", "b commit"]),
    ("update from waits", ["a update t set n=100 where id=1", "b update t set n=t.n+p.id from p where t.id=p.id returning t.n", "a commit", "b commit"]),
    ("delete using waits", ["a update p set id=2 where id=1", "b delete from t using p where t.id=p.id returning t.id", "a rollback", "b commit"]),
    ("data-modifying WITH waits", ["a update t set n=100 where id=1", "b with d as (delete from t where id=1 returning n) insert into t select 7, 'seven', n from d returning n", "a commit", "b commit"]),
    ("data-modifying WITH, the row is gone", ["a delete from t where id=1", "b with d as (delete from t where id=1 returning n) insert into t select 7, 'seven', n from d returning n", "a commit", "b commit"]),
    ("merge waits, and adds to the new value", ["a update t set n=n+1 where id=1", "b merge into t using (values (1, 'one', 5), (7, 'seven', 7)) v(id, k, n) on t.id = v.id when matched and t.n > 50 then delete when matched then update set n = t.n + v.n when not matched then insert values (v.id, v.k, v.n) returning merge_action(), t.*", "a commit", "b select * from t order by id", "b commit"]),
    ("merge waits, another action applies", ["a update t set n=100 where id=1", "b merge into t using (values (1, 'one', 5), (7, 'seven', 7)) v(id, k, n) on t.id = v.id when matched and t.n > 50 then delete when matched then update set n = t.n + v.n when not matched then insert values (v.id, v.k, v.n) returning merge_action(), t.*", "a commit", "b select * from t order by id", "b commit"]),
    ("merge waits, the row is gone", ["a delete from t where id=1", "b merge into t using (values (1, 'one', 5), (7, 'seven', 7)) v(id, k, n) on t.id = v.id when matched and t.n > 50 then delete when matched then update set n = t.n + v.n when not matched then insert values (v.id, v.k, v.n) returning merge_action(), t.*", "a commit", "b select * from t order by id", "b commit"]),
    ("merge waits, first rolls back", ["a delete from t where id=1", "b merge into t using (values (1, 'one', 5), (7, 'seven', 7)) v(id, k, n) on t.id = v.id when matched and t.n > 50 then delete when matched then update set n = t.n + v.n when not matched then insert values (v.id, v.k, v.n) returning merge_action(), t.*", "a rollback", "b select * from t order by id", "b commit"]),
    ("repeatable read merge fails", ["r select 1 from t", "z update t set n=11 where id=1", "r merge into t using (values (1, 'one', 5), (7, 'seven', 7)) v(id, k, n) on t.id = v.id when matched and t.n > 50 then delete when matched then update set n = t.n + v.n when not matched then insert values (v.id, v.k, v.n) returning merge_action(), t.*", "r rollback"]),
    ("deadlock", ["a update t set n=1 where id=1", "b update t set n=2 where id=2", "a update t set n=1 where id=2", "b update t set n=2 where id=1", "a rollback", "b rollback"]),
    ("repeatable read keeps its snapshot", ["r select n from t where id=1", "z update t set n=11 where id=1", "r select n from t where id=1", "r update t set n=n+1 where id=1", "r rollback"]),
    ("repeatable read takes it at the first query", ["z update t set n=11 where id=1", "r select n from t where id=1", "r update t set n=n+1 where id=1 returning n", "r commit"]),
    ("subqueries see the same new state", ["a update t set n=n+1", "b update t set n=(select sum(n) from t) where id=3 returning n", "a rollback", "b commit"]),
]


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


class Sess:
    def __init__(self, port, who):
        self.k = connect(port)
        if who == "r":
            self.k.execute("begin isolation level repeatable read")
        elif who != "z":
            self.k.execute("begin")
        self.t, self.out, self.victim = None, None, False

    def run(self, sql):
        self.join()
        # (nobody may have looked at that one yet)
        self.victim |= self.out == "40P01"
        self.out = None

        def go():
            try:
                c = self.k.execute(sql)
                self.out = (c.statusmessage, sorted(c.fetchall()) if c.description else None)
            except psycopg.Error as e:
                self.out = e.sqlstate
        self.t = threading.Thread(target=go, daemon=True)
        self.t.start()
        return not settled(self.k, self.t, 0.25)

    def join(self):
        if self.t:
            self.t.join(10)
            if self.t.is_alive():
                raise stuck(self.k)


def reset(port, setup):
    with connect(port) as k:
        k.execute("drop table if exists c, p, t, late, acct, hits")
        for s in setup.split(";"):
            k.execute(s)


def scenario(port, steps):
    reset(port, T)
    ss = {}
    log, waiting = [], []
    try:
        for n in sorted({s.split(" ", 1)[0] for s in steps}):
            ss[n] = Sess(port, n)
        for st in steps:
            who, sql = st.split(" ", 1)
            blocked = ss[who].run(sql)
            log.append((st, "waits" if blocked else ss[who].out))
            if blocked:
                waiting.append(who)
            for w in list(waiting):
                if w == who:
                    continue
                if settled(ss[w].k, ss[w].t, 0.5):
                    log.append((w, "then", ss[w].out))
                    waiting.remove(w)
    except RuntimeError as e:
        log.append(("", str(e)))
    if victims := sum(s.victim or s.out == "40P01" for s in ss.values()):
        log.append(("victims", victims))
    for s in ss.values():
        s.k.close()
    with connect(port) as k:
        return log, [k.execute(f"select * from {t} order by 1").fetchall() for t in "tpc"]


def deadlock_found(log):
    """which side is the victim is not defined, nor when"""
    return ("victims", 1) in log and ("", "stuck") not in log


def stress(port, secs=5, threads=8):
    reset(port, "create table acct(id int primary key, bal int); insert into acct select g, 1000 from generate_series(1, 5) g;"
                "create table hits(id int primary key, n int); insert into hits values (1, 0)")
    stop, errs, done = time.time() + secs, {}, [0] * threads
    off = [0]

    def work(i):
        r = random.Random(i)
        with connect(port) as k:
            while time.time() < stop:
                a, b, x = r.randint(1, 5), r.randint(1, 5), r.randint(1, 50)
                try:
                    k.execute("begin")
                    k.execute("update acct set bal = bal - %s where id = %s", (x, a))
                    k.execute("update acct set bal = bal + %s where id = %s", (x, b))
                    k.execute("update hits set n = n + 1 where id = 1")
                    if r.random() < 0.1:
                        k.execute("rollback")
                        continue
                    k.execute("commit")
                    done[i] += 1
                except psycopg.Error as e:
                    errs[e.sqlstate] = errs.get(e.sqlstate, 0) + 1
                    k.execute("rollback")

    def watch():
        with connect(port) as k:
            while time.time() < stop:
                off[0] += k.execute("select sum(bal) from acct").fetchone()[0] != 5000
    ts = [threading.Thread(target=f, args=a, daemon=True) for f, a in [(work, (i,)) for i in range(threads)] + [(watch, ())]]
    [t.start() for t in ts]
    [t.join(secs + 20) for t in ts]
    with connect(port) as k:
        total, n = k.execute("select sum(bal), (select n from hits) from acct").fetchone()
    return sum(done), n, total, off[0], errs


def ddl_stress(port, secs=5, threads=6):
    """Blocks of several statements write a table whose indexes and columns
    come and go; every index has to match the table at the end"""
    reset(port, "create table t(id serial primary key, k int, n int)")
    stop, errs, rows = time.time() + secs, {}, [0] * threads

    def work(i):
        r = random.Random(i)
        with connect(port) as k:
            while time.time() < stop:
                try:
                    k.execute("begin")
                    n = 0
                    for _ in range(r.randint(1, 4)):
                        k.execute("select count(*) from t where k = %s", (r.randint(1, 50),))
                        k.execute("insert into t (k, n) values (%s, 0)", (r.randint(1, 50),))
                        n += 1
                        k.execute("update t set k = k + 1, n = n + 1 where id = (select max(id) from t where k = %s)", (r.randint(1, 50),))
                    k.execute("commit")
                    rows[i] += n
                except psycopg.Error as e:
                    errs[e.sqlstate] = errs.get(e.sqlstate, 0) + 1
                    k.execute("rollback")

    def ddl():
        n = 0
        with connect(port) as k:
            while time.time() < stop:
                n += 1
                try:
                    k.execute(f"create index ix{n} on t (k)")
                    if n > 2:
                        k.execute(f"drop index ix{n - 2}")
                    if n % 5 == 0:
                        k.execute(f"alter table t add column c{n} int default 1")
                except psycopg.Error as e:
                    errs["ddl " + e.sqlstate] = errs.get("ddl " + e.sqlstate, 0) + 1
                time.sleep(0.02)
        done.append(n)
    done = []
    ts = [threading.Thread(target=f, args=a, daemon=True) for f, a in [(work, (i,)) for i in range(threads)] + [(ddl, ())]]
    [t.start() for t in ts]
    [t.join(secs + 30) for t in ts]
    with connect(port) as k:
        total = k.execute("select count(*) from t").fetchone()[0]
        by = []
        for on in ("on", "off"):
            k.execute(f"set enable_seqscan = {'off' if on == 'on' else 'on'}")
            k.execute(f"set enable_indexscan = {on}")
            k.execute(f"set enable_bitmapscan = {on}")
            by.append([k.execute(f"select count(*), sum(id) from t where k = {v}").fetchone() for v in range(1, 60)])
        left = [x for x, in k.execute("select indexname from pg_indexes where tablename = 't' and indexname like 'ix%'").fetchall()]
        # each index by itself
        for x in left[1:]:
            k.execute(f"drop index {left.pop(0)}")
            k.execute("set enable_seqscan = off")
            k.execute("set enable_indexscan = on")
            by.append([k.execute(f"select count(*), sum(id) from t where k = {v}").fetchone() for v in range(1, 60)])
    return sum(rows), total, all(b == by[1] for b in by), done[0], errs


REF, NEW = int(sys.argv[1]), int(sys.argv[2])
bad = 0
for name, steps in S:
    ref, new = scenario(REF, steps), scenario(NEW, steps)
    ok = ref == new or (name == "deadlock" and deadlock_found(ref[0]) and deadlock_found(new[0]) and ref[1] == new[1])
    bad += not ok
    print("ok   " if ok else "DIFF ", name, "" if ok else f"\n   ref: {ref}\n   new: {new}")
did, n, total, off, errs = stress(NEW)
# deadlocks are part of the game, as in PostgreSQL
ok = did == n and did > 0 and total == 5000 and off == 0 and set(errs) <= {"40P01"}
bad += not ok
print("ok   " if ok else "FAIL ", f"stress: {did} transactions, {n} counted, balances {total}, wrong sums {off}, errors {errs}")
did, total, same, n, errs = ddl_stress(NEW)
ok = did == total and did > 0 and same and n > 3 and set(errs) <= {"40P01"}
bad += not ok
print("ok   " if ok else "FAIL ", f"index changes under blocks: {did} rows written, {total} found, indexes match: {same}, {n} indexes made, errors {errs}")
for p in (REF, NEW):
    with connect(p) as k:
        k.execute("drop table if exists c, p, t, late, acct, hits")
sys.exit(bad > 0)
