"""Nested loops that look up the rows of partitioned tables by an index of
each partition, and partitions that are left out when the statement runs: by
the values of the outer row, of subqueries, and of the parameters of prepared
statements. Random tables and statements have to give the same rows as in
PostgreSQL. Tells how many plans are the same, and how many have such a
lookup.

usage: python3 part_lookup_check.py REF_PORT PORT [SEED [STATEMENTS]]
"""

import random
import re
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 600
show = "-v" in sys.argv
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True, prepare_threshold=None) for p in sys.argv[1:3]]
TOP = 100


def run(q):
    out = []
    for c in servers:
        try:
            cur = c.execute(q)
            while cur.nextset():
                pass
            out.append(cur.fetchall() if cur.description else cur.rowcount)
        except psycopg.Error as e:
            out.append(("error", e.sqlstate, str(e).split("\n")[0]))
    return out


def must(q):
    a, b = run(q)
    if isinstance(b, tuple) or isinstance(a, tuple):
        sys.exit(f"{q}\n  {a}\n  {b}")


def bounds(kind):
    if kind == "hash":
        m = r.choice([2, 3])
        return [f"for values with (modulus {m}, remainder {i})" for i in range(m)]
    if kind == "list":
        k = r.randrange(2, 5)
        all = list(range(10))
        r.shuffle(all)
        return ["for values in (" + ", ".join(map(str, all[i::k])) + (", null" if i == 0 and r.random() < 0.5 else "") + ")" for i in range(k)] + ["default"]
    points = ["minvalue"] + sorted(r.sample(range(1, TOP), r.randrange(1, 5))) + ["maxvalue"]
    parts = [f"for values from ({a}) to ({b})" for a, b in zip(points, points[1:])]
    if r.random() < 0.4:
        parts[r.randrange(len(parts))] = "default"
    elif r.random() < 0.5:
        parts.append("default")
    return parts


def create(name, kind):
    must(f"drop table if exists {name}")
    key = "b" if kind == "list" else "a"
    must(f"create table {name} (a int, b int, c text) partition by {kind} ({key})")
    for i, b in enumerate(bounds(kind), 1):
        k = r.random()
        if k < 0.25:
            sub, one = ("b", "for values from (minvalue) to (5)") if kind != "list" else ("a", "for values from (minvalue) to (50)")
            must(f"create table {name}_{i} partition of {name} {b} partition by range ({sub})")
            must(f"create table {name}_{i}_1 partition of {name}_{i} {one}")
            must(f"create table {name}_{i}_2 partition of {name}_{i} default")
        elif k < 0.5:
            must(f"create table {name}_{i} (x int, c text, b int, a int)")
            must(f"alter table {name}_{i} drop column x")
            must(f"alter table {name} attach partition {name}_{i} {b}")
        else:
            must(f"create table {name}_{i} partition of {name} {b}")
    rows = r.choice([200, 1000, 3000])
    must(f"insert into {name} select (i * 7) % {TOP}, i % 10, 'c' || i % 23 from generate_series(1, {rows}) i where i % 31 <> 0 and i % 17 <> 0")
    # (there may be no partition for NULL)
    must(f"do $$ declare i int; begin for i in select x from generate_series(1, {rows}) x where x % 31 = 0 or x % 17 = 0 loop begin insert into {name} values (case when i % 31 <> 0 then (i * 7) % {TOP} end, case when i % 17 <> 0 then i % 10 end, 'c' || i % 23); exception when check_violation then null; end; end loop; end $$")
    for x in r.sample(["(a)", "(b)", "(a, b)", "(b, a)", "(c)", "(a) where b > 3", "((a + b))"], r.randrange(1, 4)):
        if r.random() < 0.8:
            must(f"create index on {name} {x}")
        else:
            # not every partition has it
            must(f"create index on {name}_1 {x}")
    must(f"analyze {name}")


def fresh():
    for i, kind in enumerate(["range", "list", "hash"]):
        create(f"pl{i}", kind)
    for i in range(2):
        must(f"drop table if exists ol{i}")
        must(f"create table ol{i} (id int, a int, b int, c text)")
        must(f"insert into ol{i} select i, case when i % 11 <> 0 then (i * 13) % {TOP + 10} end, (i * 3) % 12, 'c' || i % 40 from generate_series(1, {r.choice([3, 20, 100])}) i")
        if r.random() < 0.5:
            must(f"create index on ol{i} (id)")
        must(f"analyze ol{i}")


SETTINGS = ["enable_hashjoin", "enable_mergejoin", "enable_seqscan", "enable_indexscan", "enable_bitmapscan", "enable_memoize", "enable_material", "enable_partition_pruning", "enable_indexonlyscan"]


def on(o, t):
    k = r.randrange(12)
    if k < 4:
        return f"{t}.a = {o}.a"
    if k == 4:
        return f"{o}.b = {t}.b"
    if k == 5:
        return f"{t}.a = {o}.a and {t}.b = {o}.b"
    if k == 6:
        return f"{t}.a = {o}.a and {t}.b {r.choice(['<', '>', '<>'])} {o}.b"
    if k == 7:
        return f"{t}.a > {o}.a and {t}.a <= {o}.a + {r.randrange(4)}"
    if k == 8:
        return f"({t}.a = {o}.a or {t}.a = {o}.id)"
    if k == 9:
        return f"{t}.a = {o}.a + {r.randrange(3)} and {t}.c <> {o}.c"
    if k == 10:
        return f"{t}.a between {o}.id and {o}.id + 2"
    return f"{t}.c = {o}.c and {t}.a = {o}.a"


def value():
    k = r.randrange(5)
    if k == 0:
        return f"(select max(id) from ol{r.randrange(2)} where id < {r.randrange(60)})"
    if k == 1:
        return f"(select {r.randrange(TOP)})"
    if k == 2:
        return f"(select b from ol0 where id = {r.randrange(1, 4)})"
    if k == 3:
        return str(r.randrange(TOP))
    return r.choice(["(select null::int)", "(select min(a) from ol1)"])


def condition(t):
    k = r.randrange(6)
    if k < 3:
        return f"{t}.{r.choice('aab')} {r.choice(['=', '=', '=', '<', '>='])} {value()}"
    if k == 3:
        return f"{t}.a in ({value()}, {value()})"
    if k == 4:
        return f"{t}.b = {r.randrange(10)}"
    return f"{t}.b is {r.choice(['', 'not '])}null"


def query():
    k = r.random()
    p = f"pl{r.randrange(3)}"
    if k < 0.15:
        return f"select * from {p} t where {condition('t')} and {condition('t')}", []
    if k < 0.3:
        # of a prepared statement
        op = lambda: r.choice(["=", "=", "=", "<=", ">", ">="])
        w = r.choice([f"t.a {op()} $1", f"t.a {op()} $1 and t.b {op()} $2", "t.a in ($1, $2)", f"t.b {op()} $2", f"t.a {op()} $1 and t.b = {value()}"])
        pick = r.choice(["*", "count(*), min(c)", "a, b, tableoid::regclass"])
        return f"select {pick} from {p} t where {w}", [str(r.choice([r.randrange(TOP), "null"])), str(r.randrange(12))]
    w = [f"o.id {r.choice(['<', '>', '='])} {r.randrange(1, 40)}"] if r.random() < 0.6 else []
    if r.random() < 0.2:
        w.append(condition("t"))
    where = f" where {' and '.join(w)}" if w else ""
    cols = r.choice(["o.id, t.*", "o.*, t.b", "t.c, o.c", "t.tableoid::regclass, o.id, t.a", "count(*), sum(t.a), min(o.id)", "t, o.id"])
    k = r.random()
    if k < 0.35:
        return f"select {cols} from ol0 o join {p} t on {on('o', 't')}{where}", []
    if k < 0.5:
        where = f" where {w[0]}" if w and w[0].startswith("o") else ""
        return f"select {cols} from ol0 o left join {p} t on {on('o', 't')}{where}", []
    if k < 0.65:
        w = [x for x in w if x.startswith("o")] + [f"{r.choice(['', 'not '])}exists (select 1 from {p} t where {on('o', 't')})"]
        return f"select * from ol0 o where {' and '.join(w)}", []
    if k < 0.75:
        return f"select o.id, (select count(*) from {p} t where {on('o', 't')}) from ol0 o", []
    if k < 0.9:
        q = f"pl{r.randrange(3)}"
        where += (" and " if where else " where ") + f"q.a = {r.choice('ot')}.a and q.b = {r.choice('ot')}.b"
        return f"select o.id, t.a, t.b, q.c from ol0 o join {p} t on {on('o', 't')}, {q} q{where}", []
    return f"select o.id, m.id, t.* from ol0 o join ol1 m on m.id = o.b join {p} t on t.a = {r.choice('om')}.a and t.b {r.choice(['=', '<'])} {r.choice('om')}.b{where}", []


def change():
    p = f"pl{r.randrange(3)}"
    k = r.randrange(4)
    if k == 0:
        return f"update {p} set c = c || '!' where {condition(p)} returning *"
    if k == 1:
        return f"delete from {p} where {condition(p)} and {condition(p)} returning a, b, c"
    if k == 2:
        return f"update {p} t set c = o.c from ol0 o where {on('o', 't')} and o.id = 3 returning t.*"
    return f"delete from ol0 where id = {value()} returning *"


bad = same = plans = looks = 0
i = 0
while i < n:
    if i % 40 == 0:
        fresh()
    off = r.sample(SETTINGS, r.randrange(0, 5))
    if r.random() < 0.5:
        off += ["enable_hashjoin", "enable_mergejoin"]
    generic = r.random() < 0.7
    for s in SETTINGS:
        must(f"set {s} = {'off' if s in off else 'on'}")
    must(f"set plan_cache_mode = {'force_generic_plan' if generic else 'auto'}")
    if r.random() < 0.12:
        q = change()
        must("begin")
        a, b = run(q)
        must("rollback")
    else:
        q, args = query()
        if args:
            types = " (int, int)"
            must(f"prepare s{types} as {q}")
            e = f"execute s({', '.join(args)})"
        else:
            e = q
        a, b = run(e)
        x, y = run(f"explain (costs off) {e}")
        plans += 1
        same += x == y
        if show and x != y:
            print(f"=== {q} {args}\n    off: {off}, generic: {generic}")
            print("\n".join(l[0] for l in x) + "\n--- here\n" + ("\n".join(l[0] for l in y) if isinstance(y, list) else str(y)))
        if isinstance(y, list) and re.search(r"Nested Loop.*?\n( +)->[^\n]*\n(?:\1 [^\n]*\n)*\1->  (?:Memoize|Append)", "\n".join(l[0] for l in y)):
            looks += 1
        if args:
            must("deallocate s")
    i += 1
    if isinstance(a, list) and isinstance(b, list):
        a, b = sorted(map(repr, a)), sorted(map(repr, b))
    elif isinstance(a, tuple) and isinstance(b, tuple):
        a, b = a[1], b[1]
    if a != b:
        bad += 1
        print(f"--- {i}: {q}\n    off: {off}, generic: {generic}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
        if bad >= 5:
            break
for t in ["pl0", "pl1", "pl2", "ol0", "ol1"]:
    must(f"drop table if exists {t}")
print(f"seed {seed}: {i} statements, {bad} differences; {same} of {plans} plans are the same, {looks} with a lookup in partitions")
sys.exit(bad > 0)
