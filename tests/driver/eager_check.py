"""Partial aggregates below joins (eager aggregation) and by partition: random
queries with GROUP BY over inner, outer, semi- and anti-joins have to give the
rows that PostgreSQL gives.

usage: python3 eager_check.py REF_PORT PORT [SEED [QUERIES]] [-v]
"""

import math
import random
import sys

import psycopg

args = [a for a in sys.argv[1:] if a != "-v"]
seed = int(args[2]) if len(args) > 2 else 1
n = int(args[3]) if len(args) > 3 else 1000
show = "-v" in sys.argv
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in args[:2]]


def run(q):
    out = []
    for c in servers:
        try:
            cur = c.execute(q)
            out.append(cur.fetchall() if cur.description else cur.rowcount)
        except psycopg.Error as e:
            out.append(("error", e.sqlstate, str(e).split("\n")[0]))
    return out


def must(q):
    a, b = run(q)
    if isinstance(a, tuple) or isinstance(b, tuple):
        sys.exit(f"{q}\n  {a}\n  {b}")


TABLES = ["ea1", "ea2", "ea3"]
# columns to group and join by, and to aggregate
KEYS = ["a", "b", "c"]
VALUES = {"a": "int", "b": "int", "n": "numeric", "f": "float8", "l": "bigint", "s": "smallint", "i": "interval", "d": "text", "o": "bool", "t": "date", "v": "bit"}


def fresh():
    must("drop table if exists ea1, ea2, ea3")
    for t in TABLES:
        pk = r.choice(["primary key", "primary key", ""])
        part = r.random() < 0.4
        must(
            f"create table {t} (id int {'' if part else pk}, a int, b int, c text, n numeric, f float8, l bigint, s smallint, i interval, d text, o bool, t date, v bit(5))"
            + (" partition by range (a)" if part else "")
        )
        if part:
            must(f"create table {t}_1 partition of {t} for values from (minvalue) to (4)")
            must(f"create table {t}_2 partition of {t} for values from (4) to (12)")
            must(f"create table {t}_3 partition of {t} default")
        m = r.choice([0, 1, 30, 120, 300, 300])
        x, y, z = r.choice([3, 20]), r.choice([5, 40]), r.choice([2, 7, 30])
        must(
            f"insert into {t} select g, nullif(g % {x}, 2), nullif(g * 7 % {y}, 4), case when g % 11 <> 0 then 'k' || g % {z} end,"
            f" case when g % 97 = 5 then 'NaN' when g % 13 <> 0 then (g % 50) / 4.0 end, case when g % 17 <> 0 then (g % 40) * 0.5 end, nullif(g * 1000003::bigint, 3000009), (g % 90)::int2,"
            f" case when g % 7 <> 0 then g % 60 * interval '1 hour' end, nullif('t' || g % 25, 't5'), nullif(g % 5, 3) > 1, date '2024-01-01' + g % 77, (g % 32)::bit(5) from generate_series(1, {m}) g"
        )
        if r.random() < 0.5:
            must(f"create index on {t} ({r.choice(['a', 'b', 'b, a', 'c'])})")
        must(f"analyze {t}")


def aggregate(tabs):
    x = r.choice(tabs)
    k = r.randrange(20)
    y = r.choice(tabs) if r.random() < 0.15 else x
    filt = f" filter (where {x}.{r.choice(['a > 1', 'b < 9', 'o', 's % 3 = 0', 'c is not null'])})" if r.random() < 0.2 else ""
    v = r.choice(["a", "b", "l", "s", "n", "f"])
    if k < 3:
        e = "count(*)"
        filt = filt if r.random() < 0.3 else ""
    elif k < 5:
        e = f"count({x}.{r.choice(list(VALUES))})"
    elif k < 9:
        e = f"sum({x}.{v})" if y == x else f"sum({x}.a + {y}.b)"
    elif k < 12:
        e = f"avg({x}.{v})" if y == x else f"avg({x}.f * {y}.s)"
    elif k < 14:
        e = f"{r.choice(['min', 'max'])}({x}.{r.choice(['a', 'n', 'f', 'd', 't', 'i', 'c', 'l'])})"
    elif k == 14:
        e = f"{r.choice(['stddev', 'variance', 'var_pop', 'stddev_pop'])}({x}.{r.choice(['a', 's', 'l', 'n', 'f'])})"
    elif k == 15:
        e = f"{r.choice(['sum', 'avg'])}({x}.i)"
    elif k == 16:
        e = f"{r.choice(['bool_and', 'bool_or', 'every'])}({x}.o)"
    elif k == 17:
        e = f"{r.choice(['bit_and', 'bit_or', 'bit_xor'])}({x}.{r.choice(['a', 's', 'l', 'v'])})"
    elif k == 18:
        e = f"{r.choice(['regr_count', 'regr_sxx', 'regr_avgx', 'covar_pop', 'corr', 'regr_slope'])}({x}.f, {x}.s)"
    else:
        e = r.choice([f"count(distinct {x}.b)", f"string_agg({x}.d, ',' order by {x}.d, {x}.id)", f"array_agg({x}.a order by {x}.a)"])
    return e + filt


def query():
    k = r.choice([2, 2, 2, 3])
    tabs = [f"t{i}" for i in range(k)]
    q = f"{r.choice(TABLES)} t0"
    seen = ["t0"]
    joins = []
    for t in tabs[1:]:
        o = r.choice(seen)
        how = r.choice(["join", "join", "join", "left join", "right join", "full join"])
        key = r.choice(KEYS)
        on = f"{o}.{key} = {t}.{key if key == 'c' else r.choice(['a', 'b'])}"
        if r.random() < 0.15 and how != "full join":
            on += f" and {o}.{r.choice(['a', 'b'])} {r.choice(['<', '<>', '='])} {t}.{r.choice(['a', 'b'])}"
        q += f" {how} {r.choice(TABLES)} {t} on {on}"
        seen.append(t)
        joins.append((o, t, key))
    where = []
    if r.random() < 0.3:
        where.append(f"{r.choice(tabs)}.{r.choice(['a < 9', 'b > 2', 's < 60', 'c is not null', 'o'])}")
    if r.random() < 0.2:
        where.append(f"{r.choice(['', 'not '])}exists (select 1 from {r.choice(TABLES)} x where x.{r.choice(['a', 'b'])} = {r.choice(tabs)}.{r.choice(['a', 'b'])})")
    keys = [f"{r.choice(tabs)}.{r.choice(['a', 'b', 'c', 'c', 't', 'n'] if r.random() < 0.2 else KEYS)}" for _ in range(r.choice([1, 1, 2]))]
    if r.random() < 0.08:
        keys = [f"{r.choice(tabs)}.id"]
    aggs = [aggregate(tabs) for _ in range(r.choice([1, 1, 2, 3]))]
    if r.random() < 0.6:
        # (only one side has them)
        t = r.choice(tabs)
        aggs = [aggregate([t]) for _ in aggs]
    q = f"select {', '.join(keys + aggs)} from {q}" + (" where " + " and ".join(where) if where else "") + f" group by {', '.join(keys)}"
    if r.random() < 0.2:
        q += f" having {r.choice(['count(*) > 5', aggs[0] + ' is not null'])}"
    if r.random() < 0.5:
        q += f" order by {', '.join(str(i + 1) for i in range(len(keys)))}"
    return q


def plain(v):
    if isinstance(v, float):
        return "NaN" if math.isnan(v) else f"{v * (1 + 3e-11):.7g}" if abs(v) > 1e-9 else "0"  # (no ties)
    return str(v)


bad = i = errors = same = plans = partial = rows = 0
for q in ["set max_parallel_workers_per_gather = 0"]:
    must(q)
while i < n and bad < 5:
    if i % 30 == 0:
        fresh()
        must(f"set min_eager_agg_group_size = {r.choice([0, 0, 1, 8])}")
        for s in ["partitionwise_join", "partitionwise_aggregate"]:
            must(f"set enable_{s} = {r.choice(['on', 'off'])}")
    i += 1
    if r.random() < 0.3:
        must(f"set enable_{r.choice(['hashagg', 'hashjoin', 'mergejoin', 'nestloop', 'sort', 'incremental_sort'])} = {r.choice(['on', 'on', 'off'])}")
    q = query()
    a, b = run(q)
    if isinstance(a, tuple) and isinstance(b, tuple) and a[1] == b[1]:
        errors += 1
        continue
    if isinstance(a, list) and isinstance(b, list):
        rows += len(a)
        a, b = ([tuple(plain(v) for v in t) for t in x] for x in (a, b))
        if " order by " in q.split(" group by ")[1]:
            k = q[7:].split(" from ")[0].count(",")
            keys = q.split(" group by ")[1].split(" order by ")[0].split(" having ")[0].count(",") + 1
            if [t[:keys] for t in a] != [t[:keys] for t in b]:
                a.append("the order")
        a, b = sorted(a, key=str), sorted(b, key=str)
    if a != b:
        bad += 1
        print(f"--- {i}: {q}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
        if isinstance(a, list) and isinstance(b, list):
            print("    only there", [x for x in a if x not in b][:3], "\n    only here ", [x for x in b if x not in a][:3])
        p = run(f"explain (costs off) {q}")[1]
        print(*[f"    {x[0]}" for x in p] if isinstance(p, list) else p, sep="\n")
        continue
    x, y = run(f"explain (costs off) {q}")
    if isinstance(x, list) and isinstance(y, list):
        plans += 1
        same += x == y
        partial += any("Partial " in l[0] for l in y)
        if show and x != y:
            print(f"=== {i}: {q}\n" + "\n".join("P " + l[0] for l in x) + "\n" + "\n".join("R " + l[0] for l in y))
must("drop table if exists ea1, ea2, ea3")
print(f"seed {seed}: {i} queries ({rows} rows, {errors} errors on both), {bad} differences; {same} of {plans} plans are the same, {partial} aggregate in part")
sys.exit(bad > 0)
