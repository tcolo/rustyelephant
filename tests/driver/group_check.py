"""Random GROUP BY, DISTINCT, DISTINCT ON and window functions over tables with
indexes, under different enable_... settings: both servers have to give the
same rows, and in the same order where the query says so.

usage: python3 group_check.py REF_PORT OXIDE_PORT [SEED [QUERIES]]
"""

import platform
import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 500
R = random.Random(seed)
setup = """set client_min_messages=error; drop table if exists k1, k2;
create table k1(id int primary key, a int, b int, c text, d bigint);
create table k2(a int, b int, c text);
insert into k1 select i, nullif(i % 23, 5), nullif(i * 7 % 11, 3), 'x' || (i % 6), i * 7919 % 101 from generate_series(1, 900) i;
insert into k2 select nullif(i % 30, 7), i % 4, case when i % 5 <> 0 then 'x' || (i % 8) end from generate_series(1, 120) i;
create index on k1(a, b); create index on k1(b); create index on k1(d desc, a); create index on k1(c, b) where a > 3;
create index on k2(a, c); create index on k2((a + b));
delete from k1 where id % 17 = 0; update k1 set b = b + 1 where a = 4;
vacuum analyze k1; vacuum analyze k2;
"""
# ordered-set aggregates, over what is never ambiguous
SETS = ["percentile_cont(0.3) within group (order by d)", "percentile_cont(array[0.9, 0, null, 0.45]) within group (order by b desc)", "percentile_disc(0.6) within group (order by c)", "percentile_disc(array[0.2, 1]) within group (order by d desc nulls last)", "mode() within group (order by b)",
        "mode() within group (order by c desc nulls first)", "percentile_disc(0.5) within group (order by b) filter (where a > 3)", "rank(4) within group (order by b nulls first)", "dense_rank(4, 50) within group (order by b desc, d)", "percent_rank('x3') within group (order by c)", "cume_dist('x2', 7) within group (order by c desc, b)",
        "cume_dist(null) within group (order by b)"]
AGGS = SETS + ["count(*)", "sum(id)", "max(d)", "min(c)", "count(b)", "count(distinct b)", "sum(distinct d)", "string_agg(c, ',' order by c)", "string_agg(c, ',' order by d desc, c)", "count(*) filter (where b > 4)", "array_agg(d order by d, id)"]
FROM = [("k1", "abcd"), ("k1", "abcd"), ("k1 where a > 5", "abcd"), ("k1 where b = 4", "abcd"), ("k1 where a = 6 and b is not null", "abcd"), ("(select * from k1 order by b) s", "abcd"), ("(select * from k1 order by a, d limit 200) s", "abcd")]


def direction():
    return R.choice(["", "", "", " desc", " nulls first", " desc nulls last"])


def grouped():
    f, cols = R.choice(FROM)
    keys = R.sample(cols, R.randint(1, 3))
    if R.random() < 0.15:
        f, keys = R.choice(["k1 join k2 on k1.a = k2.a", "k1 left join k2 on k1.b = k2.b and k2.a < 3"]), [f"k1.{k}" for k in keys]
        aggs = ["count(*)", "sum(k1.id)", "count(k2.c)", "max(k2.a)", "count(distinct k2.a)"]
    else:
        if R.random() < 0.15:
            keys.append(R.choice(["a + b", "d % 5", "upper(c)"]))
        aggs = AGGS
    aggs = R.sample(aggs, R.randint(0, 3))
    out = keys + aggs
    by = keys[:]
    R.shuffle(by)
    q = f"select {', '.join(out)} from {f} group by {', '.join(by)}"
    if R.random() < 0.2:
        q += f" having count(*) > {R.randint(1, 9)}"
    return finish(q, out, len(keys))


def finish(q, out, keys):
    """an order of all rows with LIMIT, or none"""
    r = R.random()
    if r < 0.3:
        return q, False
    order = list(range(1, keys + 1))
    R.shuffle(order)
    if r < 0.45 and keys < len(out):
        order.insert(R.randint(0, len(order)), R.randint(keys + 1, len(out)))
    q += " order by " + ", ".join(f"{k}{direction()}" for k in order)
    if R.random() < 0.6:
        q += f" limit {R.randint(1, 40)}" + (f" offset {R.randint(1, 20)}" if R.random() < 0.3 else "")
    return q, True


def distinct():
    f, cols = R.choice(FROM)
    keys = R.sample(cols, R.randint(1, 3))
    return finish(f"select distinct {', '.join(keys)} from {f}", keys, len(keys))


def distinct_on():
    f, cols = R.choice(FROM)
    keys = R.sample(cols, R.randint(1, 3))
    order = keys[:]
    R.shuffle(order)
    rest = R.sample([c for c in cols if c not in keys], 1) + ["id"]
    order = [f"{k}{direction()}" for k in order + rest]
    q = f"select distinct on ({', '.join(keys)}) a, b, c, d, id from {f} order by {', '.join(order)}"
    return q + (f" limit {R.randint(1, 30)}" if R.random() < 0.5 else ""), True


def window():
    f, cols = R.choice(FROM)
    funcs = []
    for _ in range(R.randint(1, 3)):
        part = R.sample(cols, R.randint(0, 2))
        order = [f"{k}{direction()}" for k in R.sample(cols, R.randint(0, 2)) + ["id"]]
        w = (f"partition by {', '.join(part)} " if part else "") + f"order by {', '.join(order)}"
        fn = R.choice(["row_number()", "rank()", "sum(d)", "lag(id)", "count(*)", "last_value(b)", "ntile(3)"])
        frame = R.choice(["", "", " rows between 2 preceding and current row", " range between current row and unbounded following"]) if fn not in ("ntile(3)",) else ""
        funcs.append(f"{fn} over ({w}{frame})")
    q = f"select a, b, id, {', '.join(funcs)} from {f}"
    r = R.random()
    if r < 0.4:
        return q, False
    return q + " order by " + ", ".join(R.sample(["a", "b", "4"], R.randint(0, 2)) + ["id"]) + (f" limit {R.randint(1, 50)}" if r < 0.8 else ""), True


SETTINGS = [
    "",
    "",
    "set enable_hashagg=off;",
    "set enable_seqscan=off;",
    "set enable_sort=off;",
    "set enable_incremental_sort=off;",
    "set enable_hashagg=off;set enable_seqscan=off;",
    "set enable_group_by_reordering=off;set enable_distinct_reordering=off;set enable_hashagg=off;",
    "set enable_indexscan=off;set enable_indexonlyscan=off;",
    "set work_mem='64kB';",
    "set work_mem='64kB';set enable_sort=off;set enable_indexscan=off;",
]


def connect(port):
    c = psycopg.connect(host="localhost", port=port, user="postgres", dbname="postgres", autocommit=True)
    for q in setup.split(";"):
        if q.strip():
            c.execute(q)
    return c


def rows(c, settings, q, ordered):
    c.execute("reset all")
    for s in settings.split(";"):
        if s:
            c.execute(s)
    try:
        r = c.execute(q).fetchall()
        return r if ordered else sorted(r, key=str)
    except psycopg.Error as e:
        return e.sqlstate


def rounded(v):
    """PostgreSQL's compiler joins a multiplication and an addition where the
    processor can (as ARM's): the last digit may be another one"""
    if isinstance(v, float):
        return float(f"{v:.13g}")
    return type(v)(map(rounded, v)) if isinstance(v, (list, tuple)) else v


ref, ours = connect(sys.argv[1]), connect(sys.argv[2])
bad = failed = 0
for _ in range(n):
    q, ordered = R.choice([grouped, grouped, distinct, distinct_on, window])()
    s = R.choice(SETTINGS)
    a, b = rows(ref, s, q, ordered), rows(ours, s, q, ordered)
    failed += isinstance(a, str)
    if platform.machine().lower() in ("arm64", "aarch64"):
        a, b = rounded(a), rounded(b)
    if a != b:
        bad += 1
        print("DIFFERS", s, q, "\n  reference:", str(a)[:300], "\n  ours:", str(b)[:300])
for c in (ref, ours):
    c.execute("reset all")
    c.execute("drop table k1, k2")
print(f"{n} random groupings, {bad} differ, {failed} are errors (seed {seed})")
sys.exit(bool(bad))
