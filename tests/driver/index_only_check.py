"""Index-only scans: random changes and queries, in transactions with old
snapshots, savepoints and rollbacks. Each query has to give the same rows
through an index alone, from the table, and in PostgreSQL.

usage: python3 index_only_check.py REF_PORT OXIDE_PORT [SEED [STEPS]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 400
R = random.Random(seed)
SETUP = """drop table if exists io_t, io_p
create table io_t (id int primary key, a int, b text, m numeric, d date)
create index io_ab on io_t (a, b)
create index io_m on io_t (m, a)
create index io_part on io_t (b, d) where a > 5
create index io_expr on io_t (d, lower(b), a)
create table io_p (id int, a int, b text) partition by range (id)
create table io_p1 partition of io_p for values from (0) to (150)
create table io_p2 (b text, id int, a int)
alter table io_p attach partition io_p2 for values from (150) to (100000)
create index on io_p (a, id)
insert into io_t select i, nullif(i % 12, 4), 'b' || i % 9, (i % 7)::numeric, date '2024-01-01' + i % 20 from generate_series(1, 300) i
insert into io_p select i, i % 10, 'p' || i % 5 from generate_series(1, 300) i
vacuum analyze io_t
vacuum analyze io_p""".split("\n")
QUERIES = [
    "select a, b from io_t where a = {x} order by a, b, id",
    "select a from io_t where a > {x} order by a desc limit {y}",
    "select a, b from io_t order by a nulls last, b limit {y}",
    "select count(*), count(a), sum(a) from io_t",
    "select id from io_t where id between {x} and {x} * 20 order by id desc",
    "select m, a from io_t where m >= {x} order by m, a, id",
    "select m::text, count(*) from io_t where m in ({x}, 3) group by 1 order by 1",
    "select b, d from io_t where a > 5 and b >= 'b{x}' order by b, d, id",
    "select count(*) from io_t where a > 5 and b = 'b{x}'",
    "select d, a from io_t where d < date '2024-01-01' + {x} order by d, a, id",
    "select count(*) from io_t t join io_t u on u.a = t.id where t.id < {x} * 3",
    "select t.id, u.b from io_t t left join io_t u on u.a = t.id where t.id < {x} order by 1, 2",
    "select id, exists (select 1 from io_t u where u.a = t.id) from io_t t where id < {y} order by id",
    "select a, id from io_p where a = {x} order by a, id",
    "select count(*), sum(id) from io_p where a < {x}",
    "select a from io_p where id > 140 and a in (1, {x}) order by a",
]
CHANGES = [
    "insert into io_t select max(id) + 1, {x}, 'b{y}', {x} + 0.{y}, '2024-02-01' from io_t",
    "update io_t set a = a + 1 where id % 17 = {x}",
    "update io_t set m = m + 0.00 where id % 5 = 0",
    "update io_t set m = m + 0.000 where a = {x}",
    "update io_t set b = 'b' || (id + {x}) % 9 where a = {y}",
    "delete from io_t where id % 40 = {x}",
    "update io_t set id = id + 1000 where id % 60 = {x} and id < 1000",
    "insert into io_p select {x} * 30 + {y} + coalesce(max(id), 0) % 100, {x}, 'new' from io_p",
    "update io_p set a = {y} where id % 23 = {x}",
    "update io_p set id = id + 150 where id < 150 and id % 31 = {x}",
    "delete from io_p where a = {x} and id % 3 = 0",
    "vacuum io_t",
    "vacuum analyze io_p",
]
WAYS = [
    "set enable_seqscan = off; set enable_bitmapscan = off; set enable_indexscan = on",
    "set enable_seqscan = on; set enable_bitmapscan = off; set enable_indexscan = off",
]


class Side:
    def __init__(self, port):
        # one that changes, one with a snapshot that gets old
        self.port, self.c, self.old = port, self.connect(port), self.connect(port)
        for q in SETUP:
            self.c.execute(q)
        self.old_open = False

    def connect(self, port):
        c = psycopg.connect(host="localhost", port=port, user="postgres", dbname="postgres", autocommit=True)
        c.execute("set client_min_messages = error")
        return c

    def run(self, c, q):
        try:
            cur = c.execute(q)
            return cur.fetchall() if cur.description else cur.statusmessage
        except psycopg.Error as e:
            return e.sqlstate

    def query(self, c, q):
        got = []
        for w in WAYS:
            for x in w.split("; "):
                self.run(c, x)
            got.append(self.run(c, q))
        return got


ref, new = Side(sys.argv[1]), Side(sys.argv[2])
bad = compared = only = 0
block = False
for step in range(n):
    x, y = R.randint(0, 11), R.randint(1, 9)
    r = R.random()
    if r < 0.45:
        q = R.choice(CHANGES).format(x=x, y=y)
        if block and q.startswith("vacuum"):
            continue
        a, b = (s.run(s.c, q) for s in (ref, new))
        if a != b:
            bad += 1
            print("DIFFERS", q, a, b)
        if block and a[0].isdigit():
            [s.run(s.c, "rollback to s") for s in (ref, new)]
    elif r < 0.55:
        cmd = ["begin", "savepoint s"] if not block else R.choice([["commit"], ["rollback"], ["rollback to s"], ["savepoint s"]])
        for q in cmd:
            [s.run(s.c, q) for s in (ref, new)]
        block = cmd[0] not in ("commit", "rollback")
    elif r < 0.6:
        for s in (ref, new):
            s.run(s.old, "commit" if s.old_open else "begin isolation level repeatable read")
            if not s.old_open:
                s.run(s.old, "select count(*) from io_t")
            s.old_open = not s.old_open
    else:
        q = R.choice(QUERIES).format(x=x, y=y)
        for which in ("c", "old"):
            a, b = (s.query(getattr(s, which), q) for s in (ref, new))
            compared += 1
            only += "Index Only Scan" in str(new.run(new.c, WAYS[0]) and new.run(new.c, "explain " + q))
            if not a[0] == a[1] == b[0] == b[1]:
                bad += 1
                print("DIFFERS", which, q, "\n  reference:", str(a[0])[:200], "\n  index:    ", str(b[0])[:200], "\n  table:    ", str(b[1])[:200])
for s in (ref, new):
    s.run(s.old, "rollback")
    s.run(s.c, "rollback")
    s.run(s.c, "drop table io_t, io_p")
print(f"{compared} queries, {only} by index-only scans, {bad} differ (seed {seed})")
sys.exit(bool(bad) or not only)
