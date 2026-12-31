"""Tables that are left out because of their CHECK constraints, or because the
conditions of a query contradict each other (constraint_exclusion). Random
constraints and conditions have to give the same rows as in PostgreSQL, and
the same tables have to be left out.

usage: python3 refute_check.py REF_PORT PORT [SEED [QUERIES]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 1500
show = "-v" in sys.argv
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in sys.argv[1:3]]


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
    if isinstance(b, tuple) or isinstance(a, tuple):
        sys.exit(f"{q}\n  {a}\n  {b}")


def number():
    return r.choice([str(r.randrange(8)), str(r.randrange(8)), str(r.randrange(8)), "null", f"{r.randrange(8)}::bigint", f"{r.randrange(8)}.5"])


def atom():
    k = r.randrange(16)
    c = r.choice("aabbd")
    op = r.choice(["=", "<", ">", "<=", ">=", "<>"])
    if k < 6:
        return f"{c} {op} {number()}"
    if k == 6:
        return f"{number()} {op} {c}"
    if k == 7:
        return f"{c} is {r.choice(['', 'not '])}null"
    if k == 8:
        return f"{c} {r.choice(['', 'not '])}in ({r.randrange(8)}, {number()})"
    if k == 9:
        return f"{c} between {r.randrange(8)} and {r.randrange(8)}"
    if k == 10:
        return f"a {op} b"
    if k == 11:
        return f"b {op} a"
    if k == 12:
        return f"c {op} '{r.choice('uvw')}'"
    if k == 13:
        return r.choice(["f", "not f", "f is true", "f is not true", "f is false", "f is unknown", "f is not false"])
    if k == 14:
        return f"({c} {op} {r.randrange(8)}) is {r.choice(['', 'not '])}{r.choice(['true', 'false', 'unknown'])}"
    return f"{c} {op} {r.choice(['any', 'all'])} (array[{r.randrange(8)}, {r.randrange(8)}])"


def condition(depth=2):
    k = r.random()
    if depth == 0 or k < 0.45:
        return atom()
    if k < 0.7:
        return f"({condition(depth - 1)} and {condition(depth - 1)})"
    if k < 0.9:
        return f"({condition(depth - 1)} or {condition(depth - 1)})"
    return f"not ({condition(depth - 1)})"


def fresh():
    must("drop table if exists rfp cascade")
    must("create table rfp (a int, b int, c text, d bigint, f bool)")
    for i in range(5):
        checks = "".join(f", check ({condition()})" for _ in range(r.randrange(1, 3)))
        null = r.choice(["", "", ", not null a", ", not null b"])
        must(f"create table rfp{i} (like rfp{null}{checks})")
        # (rows that the constraints let in)
        must(f"do $$ declare x record; begin for x in select a, b, chr(116 + c) c, d, f from (values (null), (0), (1), (3), (4), (7)) a(a), (values (null), (0), (2), (3), (6)) b(b), generate_series(1, 3) c, (values (null::bigint), (2), (5)) d(d), (values (true), (false), (null)) f(f) loop begin insert into rfp{i} values (x.a, x.b, x.c, x.d, x.f); exception when check_violation or not_null_violation then null; end; end loop; end $$")
        must(f"alter table rfp{i} inherit rfp")
        must(f"analyze rfp{i}")


bad = plans = same = left = 0
i = 0
while i < n:
    if i % 60 == 0:
        fresh()
    mode = r.choice(["partition", "partition", "on", "off"])
    must(f"set constraint_exclusion = {mode}")
    w = " and ".join(condition() for _ in range(r.randrange(1, 4)))
    t = r.choice(["rfp", "rfp", f"rfp{r.randrange(5)}"])
    q = f"select count(*), count(a), sum(b), sum(d), min(c) from {t} where {w}"
    a, b = run(q)
    i += 1
    if a != b and not (isinstance(a, tuple) and isinstance(b, tuple) and a[1] == b[1]):
        bad += 1
        print(f"--- {i}: {q}\n    {mode}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
        if bad >= 5:
            break
    x, y = run(f"explain (costs off) {q}")
    if isinstance(x, list) and isinstance(y, list):
        scans = lambda p: sorted(l[0].split("Scan on ")[1].split()[0] for l in p if "Seq Scan on" in l[0])
        plans += 1
        same += scans(x) == scans(y)
        left += len(scans(x)) < (6 if t == "rfp" else 1)
        if show and scans(x) != scans(y):
            print(f"=== {i}: {q}\n    {mode}: PostgreSQL {scans(x)}, here {scans(y)}")
            print("\n".join(l[0] for l in run(f"select conrelid::regclass || ' ' || pg_get_constraintdef(oid) from pg_constraint where conrelid::regclass::text like 'rfp%' order by 1")[0]))
must("drop table if exists rfp cascade")
print(f"seed {seed}: {i} queries, {bad} differences; {same} of {plans} read the same tables, {left} leave some out")
sys.exit(bad > 0)
