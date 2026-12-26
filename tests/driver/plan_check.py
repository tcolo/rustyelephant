"""What the planner concludes from conditions: index conditions on any column
of a btree index, rows and arrays, NULLs, NOT NULL columns, conditions that
are never true, outer joins, windows that stop early, and GROUP BY of columns
that depend on others. Random queries, under different enable_... settings
and between random changes, have to give the same rows as in PostgreSQL.

usage: python3 plan_check.py REF_PORT PORT [SEED [QUERIES]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 1500
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in sys.argv[1:3]]


def run(q):
    out = []
    for c in servers:
        try:
            cur = c.execute(q)
            out.append(sorted(map(repr, cur.fetchall())) if cur.description else cur.rowcount)
        except psycopg.Error as e:
            out.append(("error", e.sqlstate))
    return out


def number(top=12):
    return r.choice(["null"] + [str(r.randrange(-1, top))] * 12)


def array():
    return "'{" + ",".join(number() for _ in range(r.randrange(0, 5))) + "}'::" + r.choice(["int", "bigint"]) + "[]"


def condition(t, depth=0):
    c = lambda: t + "." + r.choice("abcd")
    op = lambda: r.choice(["=", "=", "<", "<=", ">", ">=", "<>"])
    k = r.randrange(18)
    if k < 6:
        return f"{c()} {op()} {number()}"
    if k == 6:
        return f"{number()} {op()} {c()}"
    if k == 7:
        return f"{c()} {r.choice(['', 'not '])}in ({', '.join(number() for _ in range(r.randrange(1, 5)))})"
    if k == 8:
        return f"{c()} {op()} any ({array()})"
    if k == 9:
        m = r.randrange(2, 4)
        row, values = ", ".join(t + "." + x for x in r.sample("abcd", m)), ", ".join(number() for _ in range(m))
        o = r.choice(["<", "<=", ">", ">=", "=", "<>"])
        return f"({row}) {o} ({values})" if r.random() < 0.7 else f"({values}) {o} ({row})"
    if k == 10:
        return f"{c()} is {r.choice(['', 'not '])}null"
    if k == 11:
        return f"{c()} is {r.choice(['', 'not '])}distinct from {r.choice([number(), c()])}"
    if k == 12:
        return f"coalesce({c()}, {r.choice([c(), number()])}) {op()} {number()}"
    if k == 13:
        return f"({c()} {op()} {number()}) is {r.choice(['', 'not '])}{r.choice(['true', 'false', 'unknown'])}"
    if k == 14:
        return r.choice(["true", "false", "null::bool", f"{t}.a = {t}.a", f"{t}.c = {t}.c"])
    if k == 16 and r.random() < 0.5:
        # (a volatile function)
        return f"plan_even({c()})"
    if k == 15 and depth < 2:
        return f"not ({condition(t, depth + 1)})"
    if depth < 2:
        return f"({condition(t, depth + 1)} {r.choice(['or', 'and'])} {condition(t, depth + 1)})"
    return f"{c()} {op()} {c()}"


def where(ts, most=3):
    q = [condition(r.choice(ts)) for _ in range(r.randrange(0, most + 1))]
    return " where " + " and ".join(q) if q else ""


def query():
    k = r.randrange(12)
    if k < 4:
        return "select " + r.choice(["*", "a, b", "b, c", "count(*), sum(d), min(b), max(c)", "count(a), count(c), count(b)"]) + " from t1" + where(["t1"], 4)
    if k < 7:
        ts, q = ["x"], r.choice(["t1", "t2", "t3"]) + " x"
        for name in "yz"[: r.randrange(1, 3)]:
            on = [f"{r.choice(ts)}.{r.choice('abcd')} = {name}.{r.choice('abcd')}"] if r.random() < 0.85 else []
            ts.append(name)
            on += [condition(r.choice(ts)) for _ in range(r.randrange(0 if on else 1, 3))]
            q += f" {r.choice(['join', 'left join', 'right join', 'left join'])} {r.choice(['t1', 't2', 't3'])} {name} on {' and '.join(on)}"
        return f"select count(*), {', '.join(f'count({t}.a), sum({t}.a), sum({t}.d)' for t in ts)} from {q}" + where(ts, 2)
    if k == 7:
        inner = f"select 1 from t2 y where {r.choice(['y.a = x.b', 'y.b = x.b and y.c = x.c', 'y.d = x.d'])} and {condition('y')}"
        return f"select x.a, x.b, x.d from t1 x where {r.choice(['', 'not '])}exists ({inner}) and {condition('x')}"
    if k > 9:
        c = r.choice("abcd")
        inner = r.choice([
            f"select {c} from t2 y{where(['y'], 2)}",
            f"select y.{c} from t1 y{where(['y'], 1)}",
            f"select y.{c} from t2 y left join t3 z on y.a = z.b and {condition('z')}{where(['y'], 1)}",
            f"select z.{c} from t2 y left join t3 z on y.a = z.b{where(['z'], 1)}",
            f"select distinct {c} from t2 y{where(['y'], 1)}",
            f"select {c} from t2 y{where(['y'], 1)} group by {c}",
            f"select coalesce({c}, 3) from t2 y{where(['y'], 1)}",
        ])
        x = r.choice(["x.a", "x.c", "x.d", "coalesce(x.c, 0)"])
        return f"select count(*), sum(x.d) from {r.choice(['t1 x', 't3 x', 't2 x left join t1 v on v.d = x.d'])} where {x} {r.choice(['not ', 'not ', ''])}in ({inner}) and {condition('x')}"
    if k == 8:
        f = r.choice(["row_number()", "rank()", "dense_rank()", "ntile(3)", "count(*)", "count(c)", "sum(d)"])
        # (without ties what each function gives is certain)
        over = r.choice(["", "partition by b "]) + r.choice(["order by a, d, k", "order by a desc, d, k"])
        frame = r.choice(["", " rows between current row and unbounded following", " rows between unbounded preceding and current row exclude current row"])
        second = r.choice(["", ", count(*) over (partition by b) as v"])
        more = r.choice(["", " and b = 3", " and b < 4", f" and w {r.choice(['<', '>='])} 2"]) + (r.choice(["", " and v > 3"]) if second else "")
        cond = r.choice([f"w {r.choice(['<', '<=', '=', '>', '>='])} {r.randrange(0, 9)}", f"{r.randrange(0, 9)} {r.choice(['<', '<=', '=', '>', '>='])} w"])
        return f"select * from (select a, b, k, {f} over ({over}{frame}) as w{second} from t3{where(['t3'], 1)}) s where {cond}{more}"
    keys = r.sample(["a", "b", "c", "d"], r.randrange(2, 5))
    t = r.choice(["t1", "t2", "t3"])
    if r.random() < 0.5:
        return f"select {', '.join(keys)}, count(*), sum(d) from {t}{where([t], 1)} group by {', '.join(keys)}"
    keys = [f"y.{k}" for k in keys] + r.choice([[], ["x.a"], ["x.a", "x.b"]])
    return f"select {', '.join(keys)}, count(*), count(y.a) from t1 x {r.choice(['join', 'left join'])} {t} y on x.b = y.{r.choice('ab')} group by {', '.join(keys)}"


for q in [
    "drop table if exists t1, t2, t3",
    "create table t1 (a int not null, b int not null, c int, d int)",
    "create table t2 (a int not null, b int not null, c int, d int not null, primary key (a, b))",
    "create table t3 (k int primary key, a int, b int not null, c int, d int not null, unique (d), unique (b, d))",
]:
    run(q)
run("create or replace function plan_even(int) returns bool language plpgsql as 'begin return $1 % 2 = 0; end'")
values = lambda *top: "(" + ", ".join("null" if x < 0 else str(r.randrange(x)) for x in top) + ")"
some = lambda x: x if r.random() < 0.9 else -1
run("insert into t1 values " + ", ".join(values(12, 6, some(10), some(40)) for _ in range(400)))
run("insert into t2 select i / 6, i % 6, nullif(i % 7, 3), i % 11 from generate_series(0, 70) i")
run("insert into t3 values " + ", ".join(f"({i}, {number(8)}, {r.randrange(7)}, {number(8)}, {i * 3 % 201})" for i in range(200)))
indexes = ["t1 (a, b, c)", "t1 (b, c desc, a)", "t1 (c, d)", "t1 (d) where c is not null", "t2 (c, a)", "t3 (a, b, c)", "t3 (c nulls first, a)"]
for i, x in enumerate(r.sample(indexes, r.randrange(3, 7))):
    run(f"create index plan_i{i} on {x}")
run("analyze")
bad = errors = slow = 0
for i in range(n):
    if i % 25 == 0:
        run("reset all")
        run("set statement_timeout = '4s'")
        for s in r.sample(["seqscan", "indexscan", "bitmapscan", "hashjoin", "mergejoin", "nestloop", "hashagg", "sort", "indexonlyscan", "memoize"], r.randrange(0, 5)):
            run(f"set enable_{s} = off")
    if i % 10 == 0:
        change = r.choice([f"delete from t1 where {condition('t1')} and d < 3", f"update t1 set c = {number()}, a = a + 1 where b = {r.randrange(6)} and d = {r.randrange(40)}", "insert into t1 values " + ", ".join(values(12, 6, some(10), some(40)) for _ in range(20)), f"update t3 set c = {number()}, a = {number()} where {condition('t3')} and k % 9 = 1"])
        a, b = run(change)
        if a != b:
            bad += 1
            print("DIFFERENT", change, a, b)
    q = query()
    a, b = run(q)
    if ("error", "57014") in (a, b):
        slow += 1
        continue
    errors += isinstance(a, tuple)
    if a != b:
        bad += 1
        print("DIFFERENT", q, "\n   rows", *(x if isinstance(x, tuple) else len(x) for x in (a, b)))
print(f"seed {seed}: {n} queries, {errors} errors in both, {slow} too slow, {bad} differences")
sys.exit(bad > 0)
