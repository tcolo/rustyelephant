"""Random queries with parallel workers: scans of tables and partitions,
joins of every kind, groups, sorts, limits, set operations, subqueries and
functions. Both servers have to give the same rows, or the same error, and
ours the same ones without workers, too. Some run in a transaction that has
changed the tables itself, or through a cursor that is not read to its end.

usage: python3 parallel_check.py REF_PORT OXIDE_PORT [SEED [QUERIES]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 500
R = random.Random(seed)

setup = """set client_min_messages=error;
drop table if exists p0, p1, p2, p3, pp, hp cascade;
create table p0(id int primary key, a int, b int, c text, d numeric) with (parallel_workers = 3);
create table p1(id int, a int, b int, c text, d numeric) with (parallel_workers = 2);
create table p2(id bigint, a int, b int, c text, d numeric) with (parallel_workers = 4);
create table p3(id int, a int, b int, c text, d numeric);
create table pp(id int, a int, b int, c text, d numeric) partition by range (id);
create table pp1 partition of pp for values from (minvalue) to (1000) with (parallel_workers = 2);
create table pp2 partition of pp for values from (1000) to (1100);
create table pp3 partition of pp for values from (1100) to (5000) with (parallel_workers = 3);
create table pp4 partition of pp default;
create table hp(id int, a int, b int, c text, d numeric) partition by hash (a);
create table hp0 partition of hp for values with (modulus 3, remainder 0) with (parallel_workers = 2);
create table hp1 partition of hp for values with (modulus 3, remainder 1) with (parallel_workers = 2);
create table hp2 partition of hp for values with (modulus 3, remainder 2) with (parallel_workers = 1);
insert into p0 select i, nullif(i % 97, 5), i % 13, 'x' || i % 31, (i % 500) / 4.0 from generate_series(1, 6000) i;
insert into p1 select i, nullif(i % 211, 7), nullif(i % 17, 3), case when i % 9 <> 0 then 'x' || i % 53 end, i % 70 from generate_series(1, 4000) i;
insert into p2 select i * 2, i % 50, i, repeat('w', i % 90) || i % 7, null from generate_series(1, 3000) i;
insert into p3 select i, i, i % 5, 'x' || i, i from generate_series(1, 300) i;
insert into pp select i, i % 97, i % 11, 'x' || i % 40, i / 8.0 from generate_series(1, 5600) i;
insert into hp select i, nullif(i % 101, 1), i % 7, 'x' || i % 40, i from generate_series(1, 4500) i;
create index on p0(a); create index on p0(b, id); create index on p1(a, b); create index on p1(id);
create index on p2(b); create index on pp(id); create index on pp(a, id); create index on hp(a);
delete from p0 where id % 41 = 0; update p1 set b = b + 1 where id % 29 = 0; delete from p2 where id between 1000 and 1500;
create or replace function f_safe(int) returns int language plpgsql parallel safe immutable as 'begin return $1 * 2 + 1; end';
create or replace function f_sql(int, int) returns int language sql parallel safe stable as 'select coalesce($1, 0) + count(*)::int from p3 where b = $2 % 5';
create or replace function f_unsafe(int) returns int language plpgsql as 'begin return $1 - 1; end';
create or replace function f_restricted(int) returns int language plpgsql parallel restricted as 'begin return $1 + 7; end';
create or replace function f_fails(int) returns int language plpgsql parallel safe as 'begin if $1 = 2999 then raise exception ''no %'', $1 using errcode = ''22023''; end if; return $1; end';
analyze p0; analyze p1; analyze p2; analyze p3; analyze pp; analyze hp;
"""
TABLES = ["p0", "p0", "p1", "p1", "p2", "p3", "pp", "hp"]
SETTINGS = [
    "enable_hashjoin=off", "enable_mergejoin=off", "enable_nestloop=off", "enable_seqscan=off", "enable_indexscan=off",
    "enable_bitmapscan=off", "enable_hashagg=off", "enable_sort=off", "enable_parallel_hash=off", "enable_parallel_append=off",
    "enable_gathermerge=off", "enable_material=off", "enable_memoize=off", "enable_incremental_sort=off", "enable_indexonlyscan=off",
    "enable_partitionwise_join=on", "enable_partitionwise_aggregate=on", "parallel_leader_participation=off",
    "work_mem='64kB'", "work_mem='64kB';set hash_mem_multiplier=1", "max_parallel_workers=1", "max_parallel_workers=0", "max_parallel_workers_per_gather=1",
    "parallel_tuple_cost=0.1", "debug_parallel_query=on", "enable_eager_aggregate=off",
]


def value():
    return R.choice([0, 1, 3, 7, 12, 50, 96, 210, 999, 1050, 2999, 5000, 12000])


def column(t):
    return f"{t}.{R.choice(['id', 'a', 'b', 'a', 'b'])}"


def condition(ts):
    t, u = R.choice(ts), R.choice(ts)
    r = R.random()
    if r < 0.3:
        return f"{column(t)} {R.choice(['<', '>', '=', '<=', '<>'])} {value()}"
    if r < 0.45:
        v = value()
        return f"{column(t)} between {v} and {v + R.choice([0, 5, 300, 3000])}"
    if r < 0.5:
        return f"{t}.c like '{R.choice(['x1%', '%3', 'w%', 'x%'])}'"
    if r < 0.55:
        return f"{column(t)} in (1, {value()}, {value()}, null)"
    if r < 0.6:
        return f"{column(t)} is {R.choice(['', 'not '])}null"
    if r < 0.66:
        return f"({column(t)} = {value()} or {column(t)} < {value()})"
    if r < 0.72:
        return f"{R.choice(['f_safe', 'f_safe', 'f_unsafe', 'f_restricted'])}({t}.a) > {value()}"
    if r < 0.74:
        return f"f_sql({t}.a, {t}.b) % 3 = 1"
    if r < 0.80:
        return f"{column(t)} {R.choice(['<', '=', '>'])} (select {R.choice(['max', 'min', 'count'])}(z.{R.choice(['a', 'b'])}) from {R.choice(TABLES)} z where z.b < {value()})"
    if r < 0.84:
        return f"{R.choice(['', 'not '])}exists (select 1 from {R.choice(TABLES)} z where z.{R.choice(['a', 'b', 'id'])} = {column(t)} and z.b > {R.randint(0, 9)})"
    if r < 0.88:
        return f"{column(t)} {R.choice(['', 'not '])}in (select z.{R.choice(['a', 'b'])} from {R.choice(TABLES)} z where z.a < {value()} and z.b is not null)"
    if r < 0.9:
        return f"{t}.b = (select count(*) from p3 z where z.a = {t}.a)"
    return f"{column(t)} {R.choice(['<', '<>'])} {column(u)}"


def where(ts):
    k = R.choice([0, 1, 1, 2, 3])
    return " where " + " and ".join(condition(ts) for _ in range(k)) if k else ""


def source(k, nested=True):
    """an item of FROM and its name"""
    al = f"t{k}"
    r = R.random()
    if nested and r < 0.08:
        t = R.choice(TABLES)
        return f"(select id, a, b, c, d from {t} q{where(['q'])}) {al}", al
    if nested and r < 0.13:
        return f"(select a as id, a, count(*)::int as b, min(c) as c, sum(d) as d from {R.choice(TABLES)} group by a) {al}", al
    if nested and r < 0.17:
        return f"(select id, a, b, c, d from {R.choice(TABLES)} union all select id, b, a, c, d from {R.choice(TABLES)}) {al}", al
    if nested and r < 0.19:
        return f"(select id, a, b, c, d from {R.choice(TABLES)} order by id, a, b limit {R.choice([5, 700])}) {al}", al
    return f"{R.choice(TABLES)} {al}", al


def joined():
    """FROM with one to three relations that stays small enough"""
    k = R.choice([1, 1, 2, 2, 2, 3])
    sql, first = source(0)
    ts = [first]
    for i in range(1, k):
        s, al = source(i)
        u = R.choice(ts)
        kind = R.choice(["join", "join", "left join", "right join", "full join"])
        # (one key that is nearly unique)
        key = R.choice([f"{al}.id = {u}.id", f"{al}.id = {u}.id", f"{al}.id = {u}.b", f"{u}.id = {al}.a and {u}.b = {al}.b"])
        if kind != "full join" and R.random() < 0.3:
            key += " and " + condition(ts + [al])
        sql = f"{sql} {kind} {s} on {key}"
        ts.append(al)
    return sql, ts


def output(ts):
    out = []
    for _ in range(R.randint(1, 4)):
        t = R.choice(ts)
        out.append(R.choice([f"{t}.id", f"{t}.a", f"{t}.b", f"{t}.c", f"{t}.d", f"{t}.a + {t}.b", f"f_safe({t}.a)", f"length({t}.c)", f"upper({t}.c)", f"{t}.d * 2", f"f_restricted({t}.b)", f"f_unsafe({t}.b)", f"case when {t}.a > 9 then {t}.b end"]))
    return out


def aggregate(ts):
    t = R.choice(ts)
    c = R.choice([f"{t}.id", f"{t}.a", f"{t}.b", f"{t}.d"])
    return R.choice([
        "count(*)", "count(*)", f"count({c})", f"sum({c})", f"sum({c})", f"min({c})", f"max({c})", f"max({t}.c)", f"min({t}.c)", f"round(avg({c}), 6)", f"round(stddev({c}), 5)",
        f"bool_or({t}.a > 9)", f"count(distinct {t}.b)", f"sum({c}) filter (where {t}.b > 3)", f"bit_xor({t}.b)", f"string_agg({t}.c, ',' order by {t}.c)", f"array_agg({t}.b order by {t}.b, {t}.id)", f"length(string_agg({t}.c, '-'))", f"cardinality(array_agg({t}.a))",
    ])


def query():
    """a query, and whether the order of its rows is given"""
    sql, ts = joined()
    r = R.random()
    w = where(ts)
    if r < 0.25:
        return f"select {', '.join(output(ts))} from {sql}{w}", False
    if r < 0.4:
        out = output(ts)
        by = ", ".join(f"{i + 1}{R.choice(['', ' desc', ' nulls first'])}" for i in range(len(out)))
        end = R.choice(["", f" limit {R.choice([1, 10, 1000])}", f" limit {R.choice([3, 200])} offset {R.choice([2, 150])}"])
        return f"select {', '.join(out)} from {sql}{w} order by {by}{end}", True
    if r < 0.55:
        return f"select {', '.join(aggregate(ts) for _ in range(R.randint(1, 4)))} from {sql}{w}", False
    if r < 0.8:
        keys = list(dict.fromkeys(R.choice([f"{t}.a", f"{t}.b", f"{t}.c", f"{t}.b % 3", f"length({t}.c)", f"f_safe({t}.b)"]) for t in R.choices(ts, k=R.choice([1, 1, 2]))))
        having = R.choice(["", "", " having count(*) > 2", f" having max({ts[0]}.a) < 90"])
        q = f"select {', '.join(keys + [aggregate(ts) for _ in range(R.randint(0, 3))])} from {sql}{w} group by {', '.join(keys)}{having}"
        if R.random() < 0.4:
            n = len(keys)
            return q + " order by " + ", ".join(str(i + 1) for i in range(n)) + R.choice(["", " limit 7"]), True
        return q, False
    if r < 0.87:
        return f"select distinct {', '.join(output(ts)[:2])} from {sql}{w}", False
    if r < 0.94:
        a, b = (f"select {t}.a, {t}.b from {R.choice(TABLES)} {t}{where([t])}" for t in ("y", "z"))
        op = R.choice(["union", "union all", "union", "intersect", "except", "except all"])
        return f"{a} {op} {b}", False
    return f"select {ts[0]}.b, {ts[0]}.id, count(*) over (partition by {ts[0]}.b), sum({ts[-1]}.a) over (partition by {ts[0]}.b) from {sql}{w}", False


CHANGES = [
    "delete from p0 where id % 3 = 1", "insert into p1 select i, i % 9, i % 4, 'new', 1 from generate_series(9000, 9500) i",
    "update pp set id = id + 900 where id between 200 and 400", "truncate p3", "update p2 set c = 'changed' where b < 700", "insert into hp select i, i % 7, 1, null, i from generate_series(1, 300) i",
]


def key(r):
    return tuple((v is None, str(v)) for v in r)


def run(c, q, ordered, how, k):
    """the rows, or the error"""
    try:
        cur = c.cursor()
        if how == "cursor":
            cur.execute(f"declare x no scroll cursor for {q}")
            rows = cur.execute(f"fetch {k} from x").fetchall()
            cur.execute("close x")
            return rows if ordered else len(rows)
        if how == "prepared":
            cur.execute(f"prepare s as {q}")
            for _ in range(2):
                cur.execute("execute s")
            rows = cur.execute("execute s").fetchall()
            cur.execute("deallocate s")
        else:
            rows = cur.execute(q).fetchall()
        return rows if ordered else sorted(rows, key=key)
    except psycopg.Error as e:
        return f"{e.sqlstate} {e.diag.message_primary}"


def connect(port):
    c = psycopg.connect(f"host=localhost port={port} user=postgres dbname=postgres", autocommit=True, prepare_threshold=None)
    c.execute("set client_min_messages=error")
    return c


ref, ours = connect(sys.argv[1]), connect(sys.argv[2])
for c in (ref, ours):
    for s in setup.split(";\n"):
        if s.strip():
            c.execute(s)
base = "set parallel_setup_cost=0;set parallel_tuple_cost=0;set min_parallel_table_scan_size=0;set min_parallel_index_scan_size=0;set max_parallel_workers_per_gather=4;set statement_timeout='60s'"
bad = gathers = 0
errors: dict[str, int] = {}
for i in range(n):
    q, ordered = query()
    if R.random() < 0.03:
        q = f"select count(*), sum(f_fails({R.choice(['p0', 'pp', 'p1'])}.id)) from p0 join pp using (id) join p1 using (id)"
    if R.random() < 0.02:
        q = f"select id, 100 / (id - 2999) from {R.choice(['p0', 'pp', 'p1', 'hp'])}"
    use = [base] + ["set " + s for s in R.sample(SETTINGS, R.choice([0, 1, 1, 2, 3]))]
    # (the rows of a cursor are all found at DECLARE here)
    how = R.choice(["plain"] * 6 + ["cursor", "prepared"]) if "100 / (" not in q else "plain"
    k = R.choice([1, 10, 500])
    change = R.choice(CHANGES) if R.random() < 0.12 else None
    back = R.random() < 0.4
    got = []
    for c, alone in ((ref, False), (ours, False), (ours, True)):
        c.execute("reset all;set client_min_messages=error;" + ";".join(use) + (";set max_parallel_workers_per_gather=0" if alone else ""))
        c.execute("deallocate all")
        c.execute("begin")
        if change:
            c.execute("savepoint s")
            c.execute(change)
            if back:
                c.execute("rollback to s")
        if c is ours and not alone:
            try:
                gathers += any("Gather" in r[0] for r in c.execute("explain " + q).fetchall())
            except psycopg.Error:
                c.execute("rollback")
                c.execute("begin")
        got.append(run(c, q, ordered, how, k))
        c.execute("rollback")
    if isinstance(got[0], str):
        errors[got[0][:60]] = errors.get(got[0][:60], 0) + 1
    # (two values can be out of range: which one is found first?)
    if got[0] != got[1] or got[1] != got[2]:
        bad += 1
        print(f"DIFF {i} ({how}{' after ' + change + (' (rolled back)' if back else '') if change else ''}): {';'.join(use[1:])}\n  {q}")
        for name, g in zip(("PostgreSQL", "ours", "ours, alone"), got):
            print(f"    {name}: {g if not isinstance(g, list) else f'{len(g)} rows'} {str([r for r in g if r not in got[0]][:3] if isinstance(g, list) and isinstance(got[0], list) else '')[:300]}")
        if bad > 20:
            break
for c in (ref, ours):
    c.execute("drop table p0, p1, p2, p3, pp, hp cascade; drop function f_safe, f_sql, f_unsafe, f_restricted, f_fails")
for e, k in sorted(errors.items(), key=lambda e: -e[1]):
    print(f"  {k} times {e}")
print(f"{n} queries, {gathers} with workers, {sum(errors.values())} errors, {bad} differences")
sys.exit(bad > 0 or gathers < n // 4)
