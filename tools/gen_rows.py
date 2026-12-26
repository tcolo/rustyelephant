#!/usr/bin/env python3
"""Write the rows of the catalogs that rustyelephant shows as PostgreSQL
ships them (operators, aggregates, casts, functions, access methods and
their operator classes and families).

They are read from a freshly made PostgreSQL 19.0 database, in COPY's text
format, without what depends on the installation (owner, privileges) and
with only a mark for the trees of expressions.

usage: python3 -I tools/gen_rows.py HOST PORT crates/rustyelephant-core/src/pgcat/rows
"""
import subprocess
import sys

HOST, PORT, OUT = sys.argv[1:4]
TABLES = {
    "pg_operator": "true", "pg_aggregate": "true", "pg_amop": "true", "pg_amproc": "true", "pg_opclass": "true",
    "pg_opfamily": "true", "pg_description": "classoid not in ('pg_namespace'::regclass, 'pg_class'::regclass, 'pg_language'::regclass)", "pg_cast": "true", "pg_am": "true",
    # (those that convert() can do)
    "pg_conversion": "conforencoding in (6, 8) and contoencoding in (6, 8)", "pg_type": "typtype = 'p' and typname <> 'unknown' or typname = '_cstring'", "pg_proc": "pronamespace = 'pg_catalog'::regnamespace",
}


def psql(sql):
    return subprocess.run(["psql", "-X", "-h", HOST, "-p", PORT, "-U", "postgres", "-Atc", sql, "postgres"], check=True, capture_output=True, text=True).stdout


for table, where in TABLES.items():
    cols = psql(f"select attname, atttypid::regtype from pg_attribute where attrelid = '{table}'::regclass and attnum > 0 order by attnum")
    out = []
    for line in cols.splitlines():
        name, ty = line.split("|")
        if ty.startswith("reg"):
            name = f"{name}::oid"
        elif ty == "aclitem[]":
            name = "null"
        elif ty == "pg_node_tree":
            name = f"case when {name} is not null then '(...)' end"
        out.append(name)
    key = {"pg_aggregate": "aggfnoid::oid", "pg_description": "objoid"}.get(table, "oid")
    rows = psql(f"copy (select {', '.join(out)} from {table} where {where} and {key} < 16384 order by {key}) to stdout")
    open(f"{OUT}/{table}.tsv", "w").write(rows)
