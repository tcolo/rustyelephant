#!/usr/bin/env python3
"""Deeply nested and very long statements: they work up to at least the sizes
PostgreSQL handles, fail beyond with 54001, and never take the server down.

  python3 tests/driver/deep_query_check.py 5440
"""
import sys
import psycopg

PORT = int(sys.argv[1])
rep = lambda x, n, sep: sep.join([x] * n)
nums = lambda n, f="({})": ",".join(f.format(i) for i in range(n))
ERR = "54001"
SMALL, LARGE, HUGE = 1000, 10000, 60000
# name, query of size n, size that must work, its result
SHAPES = [
    ("a + a", lambda n: "select " + rep("1", n, "+"), LARGE, LARGE),
    ("a || a", lambda n: "select length(" + rep("'a'", n, "||") + ")", LARGE, LARGE),
    ("parentheses", lambda n: "select " + "(" * n + "1" + ")" * n, LARGE, 1),
    ("not", lambda n: "select " + "not " * n + "true", LARGE, True),
    ("casts", lambda n: "select 1" + "::int" * n, LARGE, 1),
    ("function calls", lambda n: "select " + "abs(" * n + "1" + ")" * n, LARGE, 1),
    ("subselects", lambda n: "select " + "(select " * n + "1" + ")" * n, SMALL, 1),
    ("subqueries in from", lambda n: "select * from " + "(select * from " * n + "(select 1) x" + ") x" * n, SMALL, 1),
    ("case", lambda n: "select " + "case when true then " * n + "1" + " end" * n, SMALL, 1),
    ("rows", lambda n: "select " + "row(" * n + "1" + ")" * n + " is null", SMALL, False),
    ("union all", lambda n: "select count(*) from (" + rep("select 1", n, " union all ") + ") v", SMALL, SMALL),
    ("joins", lambda n: "select 1 from (select 1) t " + " ".join(f"cross join (select 1) t{i}" for i in range(n)), SMALL, 1),
    ("from list", lambda n: "select 1 from " + ",".join(f"(select 1) t{i}" for i in range(n)), SMALL, 1),
    ("or", lambda n: "select count(*) from generate_series(1,3) x where " + " or ".join(f"x={i}" for i in range(n)), LARGE, 3),
    ("and", lambda n: "select count(*) from generate_series(1,3) x where " + " and ".join(f"x<>{i + 5}" for i in range(n)), LARGE, 3),
]
# lists don't nest: any length works
FLAT = [
    ("values", lambda n: f"select count(*) from (values {nums(n)}) v", HUGE),
    ("in list", lambda n: f"select count(*) from generate_series(1,3) x where x in ({nums(n, '{}')})", 3),
    ("row in list", lambda n: f"select count(*) from generate_series(1,3) x where (x, x) in ({nums(n, '({0},{0})')})", 3),
    ("array", lambda n: f"select cardinality(array[{nums(n, '{}')}])", HUGE),
]
bad = 0


def check(name, ok, got):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- got {got}")


def run(q, params=None):
    try:
        with psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True) as k:
            c = k.execute(q, params, prepare=params is not None)
            return c.fetchone()[0] if c.description else c.statusmessage
    except psycopg.Error as e:
        return e.sqlstate or type(e).__name__


for name, f, size, want in SHAPES:
    got = run(f(size))
    check(f"{name}: {size}", got == want, got)
    got = run(f(HUGE))
    check(f"{name}: {HUGE} is refused", got == ERR, got)
for name, f, want in FLAT:
    got = run(f(HUGE))
    check(f"{name}: {HUGE}", got == want, got)
# the extended protocol parses and describes on its own paths
check("extended protocol", run("select %s::int + " + rep("1", SMALL, "+"), (1,)) == SMALL + 1, "")
check("extended protocol, refused", run("select %s::int + " + rep("1", HUGE, "+"), (1,)) == ERR, "")
# expressions kept in the catalog are printed, stored and parsed again
D = 200
run("drop table if exists deep_t")
r = run(f"create table deep_t(a int default {rep('1', D, '+')}, check (a > {rep('0', D, '+')}))")
check("default and check", r == "CREATE TABLE", r)
r = run("insert into deep_t default values returning a")
check("stored default", r == D, r)
r = run("select pg_get_constraintdef(oid) from pg_constraint where conrelid='deep_t'::regclass")
check("catalog", str(r).startswith("CHECK"), r)
run("drop table deep_t")
run("drop table if exists deep_t2")
r = run(f"create table deep_t2(a int default {rep('1', LARGE, '+')})")
check(f"default of {LARGE} terms", r == "CREATE TABLE", r)
r = run("insert into deep_t2 default values returning a")
check(f"stored default of {LARGE} terms", r == LARGE, r)
run("drop table deep_t2")
r = run(f"create table deep_t2(a int default {rep('1', HUGE, '+')})")
check(f"default of {HUGE} terms is refused", r in ("54000", ERR), r)
check("server is up", run("select 1") == 1, "")
sys.exit(bool(bad))
