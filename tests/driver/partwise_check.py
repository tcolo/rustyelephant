"""Joins of partitioned tables by partition, grouping by partition, and
Appends whose rows have an order. Random tables (lists, ranges and hashes,
partitions of partitions, default partitions, bounds that do not match) and
random queries, under different enable_... settings, have to give the same
rows as in PostgreSQL, in the order that they ask for. Tells how many plans
are the same, too.

usage: python3 partwise_check.py REF_PORT PORT [SEED [QUERIES]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 600
show = "-v" in sys.argv
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in sys.argv[1:3]]
TOP = 60


def run(q, all=True):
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


tables = {}


def split(points, key):
    """Ranges between some of these points, and maybe a default partition"""
    parts = [f"for values from ({a}) to ({b})" for a, b in zip(points, points[1:]) if r.random() < 0.93]
    return parts


def bounds(kind, near):
    if kind == "range":
        if near and r.random() < 0.6:
            points = [0, 20, 40, 60]
        else:
            points = sorted(r.sample(range(1, TOP), r.randrange(1, 4)))
            points = [r.choice(["minvalue", 0])] + points + [r.choice(["maxvalue", TOP])]
        parts = split(points, "a")
    elif kind == "list":
        values = ["a", "b", "c", "d", "e", "f"]
        if near and r.random() < 0.6:
            groups = [["a", "b"], ["c"], ["d", "e", "f"]]
        else:
            r.shuffle(values)
            groups, k = [], r.randrange(2, 5)
            for i in range(k):
                groups.append(values[i::k])
        if r.random() < 0.5:
            r.choice(groups).append(None)
        parts = ["for values in (" + ", ".join("null" if v is None else f"'{v}'" for v in g) + ")" for g in groups if r.random() < 0.93]
    else:
        m = r.choice([2, 3, 3, 4])
        return [f"for values with (modulus {m}, remainder {i})" for i in range(m)]
    if r.random() < 0.7:
        parts.append("default")
    return parts


def create(name, kind, near=True):
    must(f"drop table if exists {name}")
    key = "c" if kind == "list" else "a"
    must(f"create table {name} (a int, b int, c text) partition by {kind} ({key})")
    i = 0
    for b in bounds(kind, near):
        i += 1
        k = r.random()
        if k < 0.2:
            # partitions of a partition
            must(f"create table {name}_{i} partition of {name} {b} partition by range (b)")
            must(f"create table {name}_{i}_1 partition of {name}_{i} for values from (minvalue) to (10)")
            must(f"create table {name}_{i}_2 partition of {name}_{i} default")
        elif k < 0.5:
            # its columns are in other places
            must(f"create table {name}_{i} (x int, c text, b int, a int)")
            must(f"alter table {name}_{i} drop column x")
            must(f"alter table {name} attach partition {name}_{i} {b}")
        else:
            must(f"create table {name}_{i} partition of {name} {b}")
    rows = r.choice([40, 150, 400])
    for a, b in [("i % 60", "i % 7"), ("(i * 7) % 60", "(i * 5) % 23"), ("case when i % 9 <> 0 then i % 60 end", "i % 3")][: r.randrange(1, 4)]:
        # (what no partition has goes nowhere)
        q = f"insert into {name} select {a}, {b}, case when i % 13 <> 0 then chr(97 + i % 6) end from generate_series(1, {rows}) i"
        x = run(f"do $$ declare x record; begin for x in select {a} a, {b} b, case when i % 13 <> 0 then chr(97 + i % 6) end c from generate_series(1, {rows}) i loop begin insert into {name} values (x.a, x.b, x.c); exception when check_violation then null; end; end loop; end $$")
        if x[0] != x[1]:
            sys.exit(f"{q} {x}")
    for x in r.sample(["(a)", "(b)", "(c)", "(a, b)", "(c, a)"], r.randrange(0, 3)):
        must(f"create index on {name} {x}")
    must(f"analyze {name}")
    tables[name] = key


def fresh():
    kinds = ["range", "list", "hash"]
    for i, kind in enumerate(kinds):
        for j in range(3):
            create(f"pw{i}{j}", kind)


SETTINGS = ["enable_hashjoin", "enable_mergejoin", "enable_nestloop", "enable_seqscan", "enable_indexscan", "enable_sort", "enable_hashagg", "enable_material", "enable_memoize", "enable_incremental_sort"]


def condition(t):
    k = r.randrange(7)
    op = r.choice(["=", "<", ">", "<=", ">="])
    if k < 2:
        return f"{t}.a {op} {r.randrange(TOP)}"
    if k < 4:
        return f"{t}.b {op} {r.randrange(20)}"
    if k == 4:
        return f"{t}.c {op} '{r.choice('abcdef')}'"
    if k == 5:
        return f"{t}.c in ('a', '{r.choice('bcdef')}')"
    return f"{t}.{r.choice('abc')} is {r.choice(['', 'not '])}null"


def query():
    group = r.randrange(3)
    m = r.choice([1, 2, 2, 2, 3, 3])
    names = [f"pw{group if r.random() < 0.9 else r.randrange(3)}{r.randrange(3)}" for _ in range(m)]
    key = tables[names[0]]
    frm, seen, full = f"{names[0]} t0", ["t0"], False
    where = []
    for i in range(1, m):
        t, o = f"t{i}", r.choice(seen)
        on = f"{o}.{key} = {t}.{key}"
        if r.random() < 0.3:
            on += f" and {o}.b = {t}.b"
        if r.random() < 0.15:
            on = f"{o}.b = {t}.b"
        if r.random() < 0.2:
            on += f" and {condition(t)}"
        k = r.random()
        if k < 0.35:
            frm += f" join {names[i]} {t} on {on}"
        elif k < 0.6:
            frm += f" left join {names[i]} {t} on {on}"
        elif k < 0.7:
            frm += f" right join {names[i]} {t} on {on}"
        elif k < 0.78:
            frm += f" full join {names[i]} {t} on {on.split(' and t')[0]}"
        elif k < 0.9:
            where.append(f"{r.choice(['', 'not '])}exists (select 1 from {names[i]} {t} where {on})")
            continue
        else:
            frm = f"{frm} join (select * from {names[i]} where {condition(names[i])}) {t} on {on}"
        seen.append(t)
    for t in seen:
        if r.random() < 0.35:
            where.append(condition(t))
    cols = [f"{t}.{c}" for t in seen for c in "abc"]
    w = f" where {' and '.join(where)}" if where else ""
    k = r.random()
    if k < 0.3:
        by = r.sample(cols, r.randrange(1, 3))
        if r.random() < 0.6:
            by = [f"{seen[0]}.{key}"] + [c for c in by if c != f"{seen[0]}.{key}"][:1]
        x = r.choice(cols)
        aggs = f"count(*), sum({r.choice(seen)}.b), min({x}), avg({r.choice(seen)}.a), max({r.choice(cols)}), count({r.choice(['distinct ', ''])}{r.choice(cols)})"
        having = f" having count(*) > {r.randrange(1, 30)}" if r.random() < 0.3 else ""
        order, desc = by, r.choice(["", " desc"])
        q = f"select {', '.join(by)}, {aggs} from {frm}{w} group by {', '.join(by)}{having}"
        if r.random() < 0.6:
            return q + " order by " + ", ".join(c + desc for c in order), len(order)
        return q, 0
    if k < 0.4:
        return f"select count(*), sum({r.choice(seen)}.a), max({r.choice(cols)}), count({r.choice(cols)}) from {frm}{w}", 0
    pick = r.sample(cols, r.randrange(1, min(5, len(cols)) + 1))
    order = [] if r.random() < 0.4 else pick[: r.randrange(1, 3)]
    if r.random() < 0.1:
        pick.append(f"{r.choice(seen)}.tableoid::regclass::text")
    q = f"select {r.choice(['distinct ', '', '', '', ''])}{', '.join(pick)} from {frm}{w}"
    if order:
        desc = r.choice(["", "", " desc", " nulls first"])
        q += " order by " + ", ".join(c + desc for c in order)
        if len(order) == len(pick) and r.random() < 0.5:
            q += f" limit {r.choice([1, 5, 20, 150])}"
            if r.random() < 0.3:
                q += f" offset {r.choice([3, 40])}"
    return q, len(order)


def text(rows):
    return sorted(map(repr, rows))


for c in servers:
    c.execute("set enable_partitionwise_join = on")
    c.execute("set enable_partitionwise_aggregate = on")
    c.execute("set max_parallel_workers_per_gather = 0")
    c.execute("set statement_timeout = '20s'")
    c.execute("set client_min_messages = warning")
wrong = same = planned = slow = 0
off = set()
for i in range(n):
    if i % 60 == 0:
        fresh()
    if i % 5 == 0:
        for s in off:
            must(f"set {s} = on")
        off = set(r.sample(SETTINGS, r.randrange(0, 4))) if r.random() < 0.6 else set()
        for s in off:
            must(f"set {s} = off")
    q, keys = query()
    a, b = run(q)
    plans = run("explain (costs off) " + q)
    planned += 1
    same += plans[0] == plans[1]
    if any(isinstance(x, tuple) and x[1] == "57014" for x in (a, b)):
        slow += 1
        continue
    ok = (a[:2] == b[:2]) if isinstance(a, tuple) or isinstance(b, tuple) else (text(a) == text(b) and [x[:keys] for x in a] == [x[:keys] for x in b])
    if not ok:
        wrong += 1
        if wrong < 6:
            print(f"query {i} (off: {sorted(off)}):\n  {q}\n  {str(a[:3])[:300]} ({len(a)})\n  {str(b[:3])[:300]} ({len(b)})")
    elif show and plans[0] != plans[1]:
        print("\n".join([f"-- {i} {sorted(off)}", q, "--- pg"] + [x[0] for x in plans[0]] + ["--- ours"] + [x[0] for x in plans[1]]))
for t in tables:
    must(f"drop table {t}")
print(f"seed {seed}: {n} queries, {wrong} differences, {slow} took too long; {same} of {planned} plans are the same")
sys.exit(wrong > 0)
