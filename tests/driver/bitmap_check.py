"""Bitmap scans by several indexes: random conditions with AND and OR over a
table with btree, partial, GiST, GIN, BRIN and hash indexes have to find,
change and delete the same rows as in PostgreSQL; joins by an OR, too.

usage: python3 bitmap_check.py REF_PORT PORT [SEED [QUERIES]] [-v]
"""

import random
import sys

import psycopg

args = [a for a in sys.argv[1:] if a != "-v"]
seed = int(args[2]) if len(args) > 2 else 1
n = int(args[3]) if len(args) > 3 else 1000
show = "-v" in sys.argv
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in args[:2]]


def run(q, p=None):
    out = []
    for c in servers:
        try:
            cur = c.execute(q, p)
            out.append(cur.fetchall() if cur.description else cur.rowcount)
        except psycopg.Error as e:
            out.append(("error", e.sqlstate, str(e).split("\n")[0]))
    return out


def must(q):
    a, b = run(q)
    if isinstance(a, tuple) or isinstance(b, tuple):
        sys.exit(f"{q}\n  {a}\n  {b}")


INDEXES = [
    "(a)", "(b)", "(a, b)", "(b, c)", "(c, d)", "(d)", "(d, a desc)", "(a) where b < 5", "(b) where c = 1", "(d) where a > 100", "using hash (b)",
    "using gin (arr)", "using brin (id) with (pages_per_range = 1)", "using gist (r)", "((a + b))", "(lower(d))", "(c) where d is null",
]


def fresh():
    must("drop table if exists bmc, bmj")
    pk = r.choice(["primary key", "primary key", ""])
    must(f"create table bmc (id int {pk}, a int, b int, c int, d text, arr int[], r int4range)")
    m = r.choice([200, 2000, 6000])
    must(
        f"insert into bmc select i, nullif(i * 7 % {r.choice([50, 900, 5000])}, 3), nullif(i % {r.choice([10, 200, 1500])}, 4), i % {r.choice([3, 40])},"
        f" case when i % 9 <> 0 then 'x' || i % {r.choice([5, 300])} end, array[i % 11, i % 400], int4range(i % 700, i % 700 + i % 5) from generate_series(1, {m}) i"
    )
    for x in r.sample(INDEXES, r.randrange(2, 8)):
        must(f"create index on bmc {x}")
    must("create table bmj (x int, y int)")
    must(f"insert into bmj select nullif(i * 3 % 60, 6), i * 11 % 300 from generate_series(1, {r.choice([3, 40])}) i")
    must("analyze bmc")
    must("analyze bmj")


def number(c):
    return str(r.randrange({"a": 900, "b": 200, "c": 6, "id": 2500}[c]))


def atom(p=""):
    k = r.randrange(16)
    c = r.choice(["a", "a", "b", "b", "c", "id"])
    if k < 6:
        return f"{p}{c} = {number(c)}"
    if k < 9:
        return f"{p}{c} {r.choice(['<', '>', '<=', '>='])} {number(c)}"
    if k == 9:
        return f"{p}{c} in ({number(c)}, {number(c)}, {number(c)})"
    if k == 10:
        lo = int(number(c))
        return f"{p}{c} between {lo} and {lo + r.randrange(40)}"
    if k == 11:
        return f"{p}{r.choice(['a', 'b', 'd'])} is {r.choice(['', 'not '])}null"
    if k == 12:
        return f"{p}d {r.choice(['=', '=', '<', '>'])} 'x{r.randrange(300)}'"
    if k == 13:
        return f"{p}arr @> array[{r.randrange(400)}]"
    if k == 14:
        return f"{p}r && int4range({r.randrange(700)}, {r.randrange(700, 760)})" if r.random() < 0.3 else f"{p}r @> {r.randrange(700)}"
    return r.choice([f"{p}a + {p}b = {r.randrange(900)}", f"lower({p}d) = 'x{r.randrange(300)}'", f"({p}a = {number('a')}) is true", f"not ({p}c = 1)"])


def cond(depth=0, p=""):
    k = r.random()
    if depth > 2 or k < 0.3:
        return atom(p)
    op = " or " if r.random() < 0.6 else " and "
    return "(" + op.join(cond(depth + 1, p) for _ in range(r.choice([2, 2, 3, 4]))) + ")"


bad = i = errors = same = plans = combined = rows = 0
while i < n and bad < 5:
    if i % 40 == 0:
        fresh()
    i += 1
    w = cond()
    k = r.randrange(12)
    q = f"select id, a, b, c, d from bmc where {w}"
    if k == 0:
        q = f"select count(*), sum(a), max(d) from bmc where {w}"
    elif k == 1:
        q = f"select id from bmc where {w} order by a, id limit 7"
    elif k == 2:
        x = r.choice(["b.a = j.x or b.b = j.y", "b.a = j.x or b.id = j.y", "(b.a = j.x and b.c = 1) or b.b = j.y", "b.a = j.x and b.b = j.y", "b.a = j.x or b.a = j.y", "b.a = j.x or b.b < 2", "b.b = j.x and b.c = 2"])
        q = f"select j.x, j.y, b.id from bmj j {r.choice(['join', 'left join'])} bmc b on {x}" + r.choice(["", f" and {atom('b.')}", f" and {cond(2, 'b.')}"])
    elif k == 3:
        q = f"select x, (select count(*) from bmc b where b.a = j.x or b.b = j.y) from bmj j"
    if r.random() < 0.3:
        must(f"set enable_{r.choice(['seqscan', 'indexscan', 'bitmapscan', 'indexonlyscan'])} = {r.choice(['on', 'on', 'off'])}")
    a, b = run(q)
    if isinstance(a, tuple) and isinstance(b, tuple) and a[1] == b[1]:
        errors += 1
        continue
    if isinstance(a, list) and isinstance(b, list):
        rows += len(a)
        if " order by " not in q:
            key = lambda t: [(v is None, str(v)) for v in t]
            a, b = sorted(a, key=key), sorted(b, key=key)
    if a != b:
        bad += 1
        print(f"--- {i}: {q}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
        print("   ", [x[0] for x in run("select indexdef from pg_indexes where tablename = 'bmc'")[1]])
        continue
    x, y = run(f"explain (costs off) {q}")
    if isinstance(x, list) and isinstance(y, list):
        plans += 1
        same += x == y
        combined += any("BitmapOr" in l[0] or "BitmapAnd" in l[0] for l in y)
        if show and x != y:
            print(f"=== {i}: {q}\n" + "\n".join("P " + l[0] for l in x) + "\n" + "\n".join("R " + l[0] for l in y))
    # and what changes them
    if r.random() < 0.2:
        q = r.choice([f"update bmc set c = c + 1, a = a + 1 where {w} returning id, a, c", f"delete from bmc where ({w}) and id % 5 = 0 returning id"])
        a, b = run(q)
        if isinstance(a, list) and isinstance(b, list):
            a, b = sorted(a, key=str), sorted(b, key=str)
        if a != b and not (isinstance(a, tuple) and isinstance(b, tuple) and a[1] == b[1]):
            bad += 1
            print(f"--- {i}: {q}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
must("drop table if exists bmc, bmj")
print(f"seed {seed}: {i} queries ({rows} rows, {errors} errors on both), {bad} differences; {same} of {plans} plans are the same, {combined} combine indexes")
sys.exit(bad > 0)
