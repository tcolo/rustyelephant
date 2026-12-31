"""UNION ALL in FROM and in views: conditions, lookups, orders and min/max go
into its arms, which may read the same table twice, swap its columns, hold
constants or no rows at all. Random queries have to give the same rows as in
PostgreSQL.

usage: python3 union_all_check.py REF_PORT PORT [SEED [QUERIES]] [-v]
"""

import random
import sys

import psycopg

args = [a for a in sys.argv[1:] if a != "-v"]
seed = int(args[2]) if len(args) > 2 else 1
n = int(args[3]) if len(args) > 3 else 800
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


TABLES = ["uac1", "uac2", "uac3", "uacp", "uaci"]


def fresh():
    must("drop view if exists uacv; drop table if exists uac1, uac2, uac3, uacp, uaci, uaco cascade")
    must("create table uac1 (a int primary key, b int, c text)")
    must("create table uac2 (a int, b int, c text); create index on uac2 (a); create index on uac2 (b, a)")
    must("create table uac3 (x int, c text, b int, a int); alter table uac3 drop column x; create index on uac3 (a desc)")
    must("create table uacp (a int, b int, c text) partition by range (a); create index on uacp (a)")
    must("create table uacp1 partition of uacp for values from (minvalue) to (100); create table uacp2 partition of uacp default")
    must("create table uaci (a int, b int, c text); create table uaci1 () inherits (uaci); create index on uaci (a); create index on uaci1 (a)")
    must("create table uaco (k int, l int)")
    for t in TABLES + ["uaci1"]:
        m = r.choice([0, 3, 50, 1000, 1000])
        null = "i" if t == "uac1" else f"nullif(i % {r.choice([7, 90, 5000])}, {r.randrange(9)})"
        must(f"insert into {t} (a, b, c) select {null}, nullif((i * 7) % {r.choice([5, 60, 3000])}, 3), 't' || i % 4 from generate_series(1, {m}) i")
        must(f"analyze {t}")
    must("insert into uaco select nullif(i * 3 % 11, 5), i * 13 from generate_series(1, 12) i; analyze uaco")
    must(f"create view uacv as {union()}")


def arm():
    k = r.randrange(12)
    t = r.choice(TABLES)
    if k < 5:
        return f"select a, b, c from {t}"
    if k < 7:
        return f"select b as a, a as b, c from {t}"
    if k == 7:
        return f"select a, a as b, c from {t}"
    if k == 8:
        return f"select a, {r.randrange(4)} as b, c from {t}"
    if k == 9:
        return f"select a, b, c from {t} where {condition('')}"
    if k == 10:
        return f"select {r.randrange(9)} as a, {r.choice(['null::int', '4'])} as b, 't1' as c"
    return f"select a + 1 as a, b, c || 'x' as c from {t}"


def union():
    return " union all ".join(arm() for _ in range(r.randrange(2, 5)))


def value():
    return r.choice([str(r.randrange(12)), str(r.randrange(1100)), "(select 5)", "(select min(l) from uaco)"])


def condition(p):
    k = r.randrange(8)
    if k < 3:
        return f"{p}{r.choice('ab')} {r.choice(['=', '=', '<', '>', '<=', '>=', '<>'])} {value()}"
    if k == 3:
        return f"{p}{r.choice('ab')} is {r.choice(['', 'not '])}null"
    if k == 4:
        return f"{p}a in ({value()}, {value()})"
    if k == 5:
        return f"({p}a = {value()} or {p}b = {value()})"
    if k == 6:
        return f"{p}c = 't{r.randrange(5)}'"
    return f"{p}a between {r.randrange(5)} and {r.randrange(40)}"


def where(p):
    return " and ".join(condition(p) for _ in range(r.randrange(1, 3)))


def query():
    u = r.choice(["uacv", f"({union()})"])
    k = r.randrange(9)
    if k == 0:
        return f"select * from {u} x where {where('x.')}"
    if k == 1:
        return f"select min(x.a), max(x.a) from {u} x" + r.choice(["", f" where {where('x.')}"])
    if k == 2:
        d = r.choice(["", " desc", " nulls first", " desc nulls last"])
        return f"select x.a from {u} x order by x.a{d} limit {r.randrange(1, 30)}"
    if k in (3, 4):
        j = r.choice(["join", "left join"])
        more = r.choice(["", f" and {condition('x.')}", " and x.b < o.l"])
        return f"select * from uaco o {j} {u} x on x.{r.choice('ab')} = o.{r.choice('kl')}{more}"
    if k == 5:
        return f"select * from uaco o where {r.choice(['', 'not '])}exists (select 1 from {u} x where x.a = o.{r.choice('kl')} and {condition('x.')})"
    if k == 6:
        return f"select o.k, (select {r.choice(['min', 'max'])}(x.a) from {u} x where x.a {r.choice('<>')} o.{r.choice('kl')}) from uaco o"
    if k == 7:
        return f"select x.b, count(*), sum(x.a) from {u} x where {where('x.')} group by x.b"
    return f"select x.*, y.c from {u} x join {r.choice(TABLES)} y on x.a = y.a and x.b = y.b where {where('x.')}"


bad = i = errors = same = plans = rows = 0
while i < n and bad < 5:
    if i % 40 == 0:
        fresh()
    q = query()
    ordered = " order by x.a" in q
    a, b = run(q)
    i += 1
    if isinstance(a, tuple) and isinstance(b, tuple) and a[1] == b[1]:
        errors += 1
        continue
    if isinstance(a, list) and isinstance(b, list):
        rows += len(a)
        key = lambda t: [(v is None, str(v)) for v in t]
        if not ordered:
            a, b = sorted(a, key=key), sorted(b, key=key)
    if a != b:
        bad += 1
        print(f"--- {i}: {q}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
        print("    uacv: " + run("select pg_get_viewdef('uacv')")[0][0][0].replace("\n", " "))
        continue
    x, y = run(f"explain (costs off) {q}")
    if isinstance(x, list) and isinstance(y, list):
        plans += 1
        same += x == y
        if show and x != y:
            print(f"=== {i}: {q}\n" + "\n".join("P " + l[0] for l in x) + "\n" + "\n".join("R " + l[0] for l in y))
must("drop view if exists uacv; drop table if exists uac1, uac2, uac3, uacp, uaci, uaco cascade")
print(f"seed {seed}: {i} queries ({rows} rows, {errors} errors on both), {bad} differences; {same} of {plans} plans are the same")
sys.exit(bad > 0)
