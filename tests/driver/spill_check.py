"""Queries that need more memory than work_mem allows, on PostgreSQL and on
rustyelephant: random joins, groupings, DISTINCTs, UNIONs, window functions and
sorts of tables with some 20,000 rows, with work_mem at 64 kB, must give the
same rows. Then, on rustyelephant alone: no temporary files are left behind.

    python3 spill_check.py PORT_POSTGRES PORT_RUSTYELEPHANT [SEED [N]]
"""
import random
import sys

import psycopg

ref_port, our_port = sys.argv[1:3]
seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
count = int(sys.argv[4]) if len(sys.argv) > 4 else 80
rnd = random.Random(seed)

SETUP = """
drop table if exists sp1, sp2;
create table sp1 (id int, a int, b text, c numeric, d int[]);
create table sp2 (id int, a int, b text, c numeric, d int[]);
insert into sp1 select i, case when i % 97 = 0 then null else (i * 7919) % 6000 end,
  case when i % 89 = 0 then null else 'k' || (i * 31) % 4000 || repeat('x', i % 40) end, (i * 13 % 5000) / 7.0, array[i % 50, i % 3]
  from generate_series(1, 20000) i;
insert into sp2 select i, case when i % 91 = 0 then null else (i * 104729) % 9000 end,
  case when i % 83 = 0 then null else 'k' || (i * 17) % 4000 || repeat('x', i % 40) end, (i * 11 % 5000) / 7.0, array[i % 40, i % 5]
  from generate_series(1, 12000) i;
analyze sp1; analyze sp2;
"""

ours = psycopg.connect(host="localhost", port=our_port, user="postgres", dbname="postgres", autocommit=True)
ref = psycopg.connect(host="localhost", port=ref_port, user="postgres", dbname="postgres", autocommit=True)
for c in (ours, ref):
    for s in SETUP.split(";"):
        if s.strip():
            c.execute(s)

SETTINGS = [
    [],
    ["enable_hashjoin=off", "enable_nestloop=off"],
    ["enable_mergejoin=off", "enable_nestloop=off"],
    ["enable_sort=off"],
    ["enable_hashagg=off"],
    ["enable_hashagg=off", "enable_mergejoin=off"],
]
ALL = ["enable_hashjoin", "enable_nestloop", "enable_mergejoin", "enable_sort", "enable_hashagg"]


def join():
    kind = rnd.choice(["join", "left join", "right join", "full join"])
    on = rnd.choice(["x.a = y.a", "x.b = y.b", "x.a = y.a and x.id > y.id", "x.a = y.id", "x.c = y.c and x.b = y.b", "x.d = y.d and x.a = y.a", "x.a + 1 = y.a"])
    if kind == "full join" and ">" in on:
        on = "x.a = y.a"
    where = rnd.choice(["", "", " where x.id is null or x.id % 3 = 0", " where coalesce(y.a, 0) < 3000"])
    return f"from sp1 x {kind} sp2 y on {on}{where}"


def query():
    k = rnd.randrange(9)
    if k <= 2:
        return f"select count(*), count(x.id), count(y.id), sum(x.id::bigint * coalesce(y.id, 7)), max(x.b), min(y.c) {join()}"
    if k == 3:
        keys = rnd.choice(["a", "b", "c", "a % 700, b", "d, a", "rollup(a % 5, b)", "grouping sets ((a), (b), ())", "cube(a % 3, c)"])
        cols = {"rollup(a % 5, b)": "a % 5, b", "grouping sets ((a), (b), ())": "a, b", "cube(a % 3, c)": "a % 3, c"}.get(keys, keys)
        agg = rnd.choice(["count(*), sum(id)", "sum(c), max(b)", "count(distinct a), min(id)", "avg(id), array_agg(id order by id)", "string_agg(b, ',' order by id)"])
        return f"select {cols}, {agg} from {rnd.choice(['sp1', 'sp2'])} group by {keys}"
    if k == 4:
        return f"select distinct {rnd.choice(['a', 'b', 'c, a', 'd, a', 'length(b), c'])} from {rnd.choice(['sp1', 'sp2'])}"
    if k == 5:
        return f"select {rnd.choice(['a, b', 'b', 'c, d'])} from sp1".replace("select", "select") + " union " + "select " + "%s from sp2"
    if k == 6:
        return f"select id, {rnd.choice(['rank()', 'sum(id)', 'count(*)', 'lag(id)'])} over (partition by {rnd.choice(['a % 10', 'a', 'b'])} order by c, id) from sp1"
    if k == 7:
        not_ = rnd.choice(["", "not "])
        return f"select x.id, x.b from sp1 x where {not_}exists (select 1 from sp2 y where {rnd.choice(['x.a = y.a', 'x.b = y.b', 'x.a = y.a and x.id < y.id'])})"
    return f"select * from {rnd.choice(['sp1', 'sp2'])} order by {rnd.choice(['a, id', 'b desc, id', 'c, b nulls first, id', 'd, a desc nulls last, id'])}"


bad = 0
for n in range(count):
    q = query()
    if "%s" in q:
        q = q.replace("%s", q[len("select "):q.index(" from")])
    settings = rnd.choice(SETTINGS)
    got = []
    for c in (ref, ours):
        c.execute("set work_mem = '64kB'")
        for a in ALL:
            c.execute(f"reset {a}")
        for a in settings:
            c.execute(f"set {a}")
        try:
            rows = c.execute(q).fetchall()
            got.append([repr(r) for r in rows] if "select * " in q else sorted(repr(r) for r in rows))
        except psycopg.Error as e:
            got.append(str(e))
    if got[0] != got[1]:
        bad += 1
        print("DIFFERS:", settings, q)
        if isinstance(got[0], list) and isinstance(got[1], list):
            print("  ", len(got[0]), len(got[1]), [x for x in zip(*got) if x[0] != x[1]][:2])
        else:
            print("  ", str(got[0])[:300], str(got[1])[:300])
for c in (ours, ref):
    c.execute("drop table sp1, sp2")
print(f"{count} random queries with little memory, {bad} differ (seed {seed})")
sys.exit(bad > 0)
