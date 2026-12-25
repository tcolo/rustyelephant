"""Random queries with aggregates in nested subqueries, whose arguments have
columns of several query levels, also inside subqueries of their own: both
servers have to give the same rows, or an error of the same kind (which of several is found first can
differ).

usage: python3 aggregate_level_check.py REF_PORT OXIDE_PORT [SEED [QUERIES]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 500
R = random.Random(seed)
setup = """set client_min_messages=error; drop table if exists al1, al2;
create table al1(a int, b int); create table al2(a int, c int);
insert into al1 select i, nullif(i * 7 % 5, 3) from generate_series(1, 6) i;
insert into al2 select i % 4, i * 3 % 7 from generate_series(1, 5) i;
analyze al1; analyze al2;"""


def column(levels):
    t, cols = R.choice(levels[-3:])
    return f"{t}.{R.choice(cols)}"


def expr(levels, depth):
    r = R.random()
    if depth <= 0 or r < 0.3:
        return column(levels) if levels and R.random() < 0.9 else str(R.randint(0, 5))
    if r < 0.45:
        return f"({expr(levels, depth - 1)} {R.choice('+-')} {expr(levels, depth - 1)})"
    if r < 0.6:
        return aggregate(levels, depth)
    if r < 0.68:
        return f"(select {expr(levels, depth - 1)} limit 1)"
    if r < 0.74:
        return f"case when {predicate(levels, depth - 1)} then {expr(levels, depth - 1)} end"
    return "(" + query(levels, depth - 1, True) + ")"


def aggregate(levels, depth):
    f = R.choice(["sum", "max", "min", "count", "sum(distinct", "percentile", "string"])
    e = expr(levels, depth - 1)
    if f == "percentile":
        q = f"percentile_disc(0.5) within group (order by {e})"
    elif f == "string":
        q = f"length(string_agg({e}::text, ',' order by {expr(levels, 0)}))"
        return q
    else:
        q = f"{f}{' ' if '(' in f else '('}{e})"
    if R.random() < 0.15:
        q += f" filter (where {predicate(levels, depth - 1)})"
    return q + "::int"


def predicate(levels, depth):
    if depth > 0 and R.random() < 0.3:
        return f"exists ({query(levels, depth - 1, True)})"
    return f"{expr(levels, depth)} {R.choice(['<', '>', '<>'])} {expr(levels, 0)}"


names = iter(range(10**9))


def query(levels, depth, scalar):
    t = f"t{next(names)}"
    source, cols = R.choice([("al1", "ab"), ("al2", "ac")])
    if depth > 0 and levels and R.random() < 0.15:
        source, cols = f"(select {expr(levels, depth - 1)} as a, {expr(levels, 0)} as b)", "ab"
    inner = levels + [(t, cols)]
    q = f"select {expr(inner, depth)}"
    if not scalar and R.random() < 0.4:
        q += f", {expr(inner, depth)}"
    q += f" from {source} {t}"
    if R.random() < 0.3:
        q += f" where {predicate(inner, depth - 1)}"
    if R.random() < 0.15:
        q += f" group by {t}.{R.choice(cols)}"
        if R.random() < 0.3:
            q += f" having {predicate(inner, depth - 1)}"
    # (PostgreSQL does not always look for more than one row: not where
    # nothing reads the value)
    if scalar:
        q += " order by 1 limit 1"
    return q


conns = [psycopg.connect(host="localhost", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in sys.argv[1:3]]
for c in conns:
    c.execute(setup)


def run(c, q):
    try:
        return "ok", sorted(map(repr, c.execute(q).fetchall()))
    except psycopg.Error as e:
        return e.sqlstate, e.diag.message_primary


differ = errors = 0
for i in range(n):
    q = query([], R.randint(2, 4), False)
    a, b = (run(c, q) for c in conns)
    errors += a[0] != "ok"
    if a != b if a[0] == "ok" else a[0] != b[0]:
        differ += 1
        if differ <= 5:
            print(f"DIFF {q}\n  {str(a)[:300]}\n  {str(b)[:300]}")
for c in conns:
    c.execute("drop table al1, al2")
print(f"{n} random queries, {differ} differ, {errors} are errors (seed {seed})")
sys.exit(1 if differ else 0)
