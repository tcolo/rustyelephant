#!/usr/bin/env python3
"""Partitioned tables and inheritance between sessions: every scenario runs on
a reference PostgreSQL 19 and on rustyelephant, and must block the same steps,
give the same results and leave the same rows. Then sessions insert, move and
delete rows while partitions come and go, and no row may be lost, doubled or
in the wrong partition.

  python3 tests/driver/partition_check.py 5433 5440
"""
import random, sys, threading, time
import psycopg
import table_lock_check as L
from table_lock_check import connect

L.T = ("create table t(id int, p int, n int default 0, primary key (id, p)) partition by list (p); create table t1 partition of t for values in (1); "
       "create table t2 partition of t for values in (2); create table t3(p int not null, id int not null, n int); insert into t3 values (3, 30, 3); "
       "insert into t values (1, 1), (2, 2); create table o(id int); create view v as select 1")
# (dropped with t, or by name)
ATTACH = "alter table t attach partition t3 for values in (3)"
S = [
    ("attach waits for a writer of the new partition", ["a insert into t3 values (3, 31)", "b " + ATTACH, "a commit", "b commit"]),
    ("attach rolled back", ["a " + ATTACH, "a rollback", "c insert into t values (33, 3)"]),
    ("a row for a new default partition", ["a create table t4 partition of t default", "c insert into t values (5, 5)", "a commit"]),
    ("a row in the default partition first", ["c create table t4 partition of t default", "a insert into t values (3, 3)", "b " + ATTACH, "a commit", "b rollback"]),
    ("detach waits for readers", ["a select * from t", "b alter table t detach partition t2", "c select * from t order by 1", "a commit", "b commit"]),
    ("detach and an insert", ["a alter table t detach partition t2", "c insert into t values (7, 2)", "a commit"]),
    ("drop a partition", ["a drop table t2", "c select * from t order by 1", "a commit"]),
    ("drop a partition that is read", ["a select * from t1", "b drop table t2", "b commit", "a commit"]),
    ("create one while others write", ["a insert into t values (8, 1)", "b create table t5 partition of t for values in (5)", "b commit", "a commit"]),
    ("a row moves, rolled back", ["a update t set p = 2 where id = 1", "b update t set n = 5 where id = 1", "a rollback", "b commit"]),
    ("a row moves, repeatable read", ["r select 1 from t", "a update t set p = 2 where id = 1", "a commit", "r select * from t order by 1", "r update t set n = 1 where id = 1"]),
    ("a changed row stays", ["a update t set n = 4 where id = 1", "b update t set n = n + 1 where id = 1 returning *", "a commit", "b commit"]),
    ("a changed row moves then", ["a update t set n = 4 where id = 1", "b update t set p = 2 where id = 1 returning *", "a commit", "b commit"]),
    ("deleted, then moved", ["a delete from t where id = 1", "b update t set p = 2 where id = 1", "a commit", "b commit"]),
    ("two of the same key", ["a insert into t values (9, 1)", "b insert into t1 values (9, 1)", "a commit", "b rollback"]),
    ("on conflict waits", ["a insert into t values (9, 1)", "b insert into t values (9, 1, 6) on conflict (id, p) do update set n = excluded.n returning *", "a commit", "b commit"]),
    ("lock goes to the partitions", ["a lock t in share mode", "b insert into t1 values (11, 1)", "a commit", "b commit"]),
    ("lock only", ["a lock only t in share mode", "b insert into t1 values (11, 1)", "a commit", "b commit"]),
    ("add a column", ["a alter table t add column z int default 7", "c select * from t1", "a commit"]),
    ("an index on all", ["a create index on t (n)", "b update t1 set n = 9", "a commit", "b commit"]),
    ("truncate", ["a insert into t1 values (12, 1)", "b truncate t", "a commit", "b commit"]),
    ("no inherit", ["c create table o1 () inherits (o)", "a insert into o1 values (1)", "b alter table o1 no inherit o", "a commit", "b commit", "c select count(*) from o", "c drop table o1"]),
]

# On purpose not as in PostgreSQL: ATTACH and CREATE TABLE ... INHERITS lock the
# parent out (PostgreSQL: SHARE UPDATE EXCLUSIVE), and a statement that waited
# for a row that moved to another partition finds it there (PostgreSQL: 40001,
# "tuple to be locked was already moved to another partition"). What the
# waiting step gives, and the rows that are left.
OWN = [
    ("an insert waits for attach", ["a " + ATTACH, "c insert into t values (33, 3)", "a commit"], ("INSERT 0 1", None), [(1, 1, 0), (2, 2, 0), (30, 3, 3), (33, 3, 0)]),
    ("a row moves, the other update waits", ["a update t set p = 2 where id = 1", "b update t set n = 5 where id = 1", "a commit", "b commit"], ("UPDATE 1", None), [(1, 2, 5), (2, 2, 0)]),
    ("a row moves, a delete waits", ["a update t set p = 2 where id = 1", "b delete from t where id = 1", "a commit", "b commit"], ("DELETE 1", None), [(2, 2, 0)]),
    ("a row moves, a lock waits", ["a update t set p = 2 where id = 1", "b select * from t where id = 1 for update", "a commit", "b commit"], ("SELECT 1", [(1, 2, 0)]), [(1, 2, 0), (2, 2, 0)]),
    ("inherit waits for a writer", ["a insert into o values (1)", "b create table o1 () inherits (o)", "a commit", "b drop table o1", "b commit"], ("CREATE TABLE", None), [(1, 1, 0), (2, 2, 0)]),
]


def stress(port, seconds=6):
    """Writers move rows between partitions while others are attached, detached
    and split off; the sum of what is in the table never changes"""
    with connect(port) as k:
        k.execute("create table s(id int, p int, n int, primary key (id, p)) partition by range (p)")
        for i in range(4):
            k.execute(f"create table s{i} partition of s for values from ({i * 10}) to ({i * 10 + 10})")
        k.execute("create index s_n on s (n)")
        k.execute("insert into s select g, g % 40, 1 from generate_series(1, 400) g")
    end, errors, done = time.time() + seconds, [], [0, 0, 0]
    fine = {"40P01", "40001", "23514", "42P01", "P0002"}

    def mover(seed):
        r = random.Random(seed)
        with connect(port) as c:
            while time.time() < end:
                try:
                    if r.random() < 0.5:
                        c.execute("update s set p = %s, n = n where id = %s", (r.randrange(40), r.randrange(1, 401)))
                    else:
                        with c.transaction():
                            a, b = r.sample(range(1, 401), 2)
                            c.execute("update s set n = n - 1, p = (p + 7) %% 40 where id = %s", (a,))
                            c.execute("update s set n = n + 1 where id = %s", (b,))
                    done[0] += 1
                except psycopg.Error as e:
                    if e.sqlstate not in fine:
                        errors.append(f"{e.sqlstate} {e}")
                        return

    def reader():
        with connect(port) as c:
            while time.time() < end:
                n, ids = c.execute("select count(*), count(distinct id) from s").fetchone()
                if n != 400 or ids != 400:
                    errors.append(f"a reader saw {n} rows, {ids} ids")
                    return
                done[1] += 1

    def ddl():
        with connect(port) as c:
            while time.time() < end:
                try:
                    with c.transaction():
                        c.execute("alter table s detach partition s3")
                        c.execute("alter table s attach partition s3 for values from (30) to (40)")
                    c.execute("create table s9 partition of s for values from (90) to (100)")
                    c.execute("create index extra on s (p)")
                    c.execute("drop index extra")
                    c.execute("drop table s9")
                    done[2] += 1
                except psycopg.Error as e:
                    if e.sqlstate not in fine:
                        errors.append(f"{e.sqlstate} {e}")
                        return
                    for q in ("drop table if exists s9", "drop index if exists extra"):
                        try:
                            c.execute(q)
                        except psycopg.Error:
                            pass
                time.sleep(0.02)
    ts = [threading.Thread(target=mover, args=(i,)) for i in range(4)] + [threading.Thread(target=reader), threading.Thread(target=ddl)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as k:
        got = k.execute("select count(*), count(distinct id), count(*) filter (where p / 10 <> right(tableoid::regclass::text, 1)::int) from s").fetchone()
        inside = k.execute("select sum(n) from s").fetchone()[0]
        k.execute("set enable_seqscan = off")
        found = k.execute("select count(*) from s where n > -1000000").fetchone()[0]
        attached = k.execute("select count(*) from pg_inherits where inhparent in ('s'::regclass, 's_n'::regclass, 's_pkey'::regclass)").fetchone()[0]
        k.execute("drop table s")
    good = not errors and got == (400, 400, 0) and inside == 400 and found == 400 and attached == 12 and min(done) > 0
    return good, f"stress: {done[0]} updates, {done[1]} reads, {done[2]} rounds of DDL; {got}, sum {inside}, {attached} attached {errors[:3]}"


def index_attach(port):
    """CREATE INDEX ON ONLY and ATTACH PARTITION from several sessions, while
    a primary key is added (a parallel pg_restore)"""
    lost = 0
    for _ in range(10):
        with connect(port) as k:
            k.execute("create table s(a int not null, b int) partition by list (a)")
            for i in range(6):
                k.execute(f"create table s{i} partition of s for values in ({i})")
                k.execute(f"create index s{i}_b on s{i} (b)")
            k.execute("create index s_b on only s (b)")

        def run(i):
            with connect(port) as c:
                for q in [f"alter index s_b attach partition s{i}_b"] if i < 6 else ["alter table only s add primary key (a)"]:
                    while True:
                        try:
                            c.execute(q)
                            break
                        except psycopg.Error as e:
                            if e.sqlstate != "40P01":
                                raise
        ts = [threading.Thread(target=run, args=(i,)) for i in range(7)]
        [t.start() for t in ts]
        [t.join() for t in ts]
        with connect(port) as k:
            n = k.execute("select count(*) from pg_inherits where inhparent = 's_b'::regclass").fetchone()[0]
            v = k.execute("select indisvalid from pg_index where indexrelid = 's_b'::regclass").fetchone()[0]
            lost += (n, v) != (6, True)
            k.execute("drop table s")
    return not lost, f"indexes attached from several sessions: {lost} of 10 runs lost one"


FK_SETUP = ("drop table if exists pfk, pfk1, pfk2, ppk, ppk1 cascade; create table ppk(a int primary key) partition by list (a); "
            "create table ppk1 partition of ppk for values in (1); insert into ppk values (1); "
            "create table pfk(a int not null %s) partition by list (a); create table pfk1 partition of pfk for values in (1); "
            "create table pfk2(a int not null); ")
FK = {
    "attach / delete": ("references ppk", "alter table pfk detach partition pfk1; insert into pfk2 values (1)", "delete from ppk1", "alter table pfk attach partition pfk2 for values in (1)"),
    "add / delete": ("", "insert into pfk values (1)", "delete from ppk1", "alter table pfk add foreign key (a) references ppk"),
    "add / insert": ("", "delete from ppk", "insert into pfk1 values (1)", "alter table pfk add foreign key (a) references ppk"),
    "enforce / delete": ("constraint k references ppk not enforced", "insert into pfk values (1)", "delete from ppk1", "alter table pfk alter constraint k enforced"),
    "detach the referenced / insert": ("references ppk", "select 1", "insert into pfk values (1)", "alter table ppk detach partition ppk1"),
    "drop the referenced / insert": ("references ppk", "select 1", "insert into pfk values (1)", "drop table ppk1"),
}


def fk_race(port):
    """A change of rows and a change of the tables that would break a foreign
    key together: one of the two has to fail, whichever comes first"""
    broken = []
    for (name, (fk, prep, dml, ddl)), flip in ((c, f) for c in FK.items() for f in (False, True)):
        with connect(port) as k:
            k.execute("set client_min_messages = error")
            k.execute(FK_SETUP % fk + prep)
            ss = [psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres") for _ in range(2)]
            jobs = list(zip(ss, (dml, ddl)))
            if flip:
                jobs.reverse()
            failed = []

            def run(s, q):
                try:
                    s.execute(q)
                except psycopg.Error as e:
                    failed.append(e.sqlstate)
                    s.rollback()
            run(*jobs[0])
            t = threading.Thread(target=run, args=jobs[1])
            t.start()
            t.join(0.3)
            for s, _ in jobs:
                try:
                    s.commit()
                except psycopg.Error as e:
                    failed.append(e.sqlstate)
                t.join()
                s.close()
            if len(failed) != 1 or failed[0] not in ("23503", "2BP01"):
                broken.append((name, "DDL first" if flip else "rows first", failed))
            k.execute("drop table if exists pfk, pfk1, pfk2, ppk, ppk1 cascade")
    return not broken, f"foreign keys while tables change: {2 * len(FK)} races, broken: {broken}"


def main():
    ref, own = int(sys.argv[1]), int(sys.argv[2])
    bad = 0
    with connect(ref) as r, connect(own) as o:
        for k in (r, o):
            k.execute("set client_min_messages = error; drop view if exists v; drop table if exists o, t, t3 cascade")
        for name, steps in S:
            out = []
            for k in (r, o):
                out.append(L.scenario(k, steps))
                k.execute("drop table if exists t2, t3")
            if out[0] != out[1]:
                bad += 1
                print(f"DIFF  {name}")
                for x, y in zip(*[m[0] + [("left", m[1])] for m in out]):
                    if x != y:
                        print("   PostgreSQL:   ", x)
                        print("   rustyelephant:", y)
        for name, steps, then, left in OWN:
            log, rows = L.scenario(o, steps)
            o.execute("drop table if exists t2, t3")
            if [x[2] for x in log if x[1] == "then"] != [then] or rows != left:
                bad += 1
                print(f"FAIL  {name}: {log}, left {rows}")
        for port in (ref, own):
            good, text = fk_race(port)
            print("ok   " if good else "FAIL ", port, text)
            bad += not good
        for check in (index_attach, stress):
            good, text = check(own)
            print("ok   " if good else "FAIL ", text)
            bad += not good
    print(f"{len(S) + len(OWN)} scenarios, {bad} problems")
    sys.exit(bool(bad))


main()
