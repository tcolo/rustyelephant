"""Schemas over the wire: the search path of each session and of prepared
statements, and commands that meet in one schema.

    python3 schema_check.py [REFERENCE_PORT] [PORT]

Every scenario runs on both servers, which must agree.
"""
import sys
import threading
import time

import psycopg

PORTS = [int(p) for p in sys.argv[1:]] or [5433, 5440]


def connect(port):
    return psycopg.connect(f"host=127.0.0.1 port={port} user=postgres dbname=postgres", autocommit=True)


def run(cur, sql, args=None, **kw):
    try:
        cur.execute(sql, args, **kw)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        d = e.diag
        return (d.sqlstate, d.message_primary, d.message_detail, d.schema_name, d.table_name, d.constraint_name, d.statement_position)


def meet(port, setup, first, second, end):
    """`second` runs while the transaction with `first` is open"""
    a, b = connect(port), connect(port)
    ca, cb = a.cursor(), b.cursor()
    out = [run(ca, s) for s in setup]
    ca.execute("begin")
    out.append(run(ca, first))
    got = []
    t = threading.Thread(target=lambda: got.append(run(cb, second)))
    t.start()
    t.join(0.4)
    out.append(("waits", t.is_alive()))
    out.append(run(ca, end))
    t.join(10)
    out += [plain(r) for r in got]
    out.append(run(ca, "select n.nspname, c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace where n.nspname like 'sc%' order by 1, 2"))
    out.append(run(ca, "drop schema if exists sc1, sc2 cascade"))
    a.close()
    b.close()
    return out


# PostgreSQL finds these when it writes to its own catalogs
SAME = {
    ("42704", "referenced schema was concurrently dropped"): ("3F000", 'schema "sc1" does not exist'),
    ("23505", 'duplicate key value violates unique constraint "pg_namespace_nspname_index"'): ("42P06", 'schema "sc2" already exists'),
    ("23505", 'duplicate key value violates unique constraint "pg_type_typname_nsp_index"'): ("42P07", 'relation "t" already exists'),
}


def plain(r):
    return SAME[r[:2]] + (None,) * 5 if isinstance(r, tuple) and r[:2] in SAME else r


def scenarios(port):
    out = {}
    for end in ("commit", "rollback"):
        for name, first, second in [
            ("create, drop", "create table sc1.t (a int)", "drop schema sc1"),
            ("create, drop cascade", "create table sc1.t (a int)", "drop schema sc1 cascade"),
            ("drop, create", "drop schema sc1", "create table sc1.t (a int)"),
            ("drop, create view", "drop schema sc1", "create view sc1.v as select 1 as a"),
            ("drop, create function", "drop schema sc1", "create function sc1.f() returns int language sql as 'select 1'"),
            ("drop, drop", "drop schema sc1", "drop schema sc1"),
            ("schema twice", "create schema sc2", "create schema sc2"),
            ("two tables", "create table sc1.t (a int)", "create table sc1.u (a int)"),
            ("same table", "create table sc1.t (a int)", "create table sc1.t (b int)"),
            ("same name elsewhere", "create table sc1.sc_t (a int)", "create table sc_t (a int)"),
        ]:
            out[name, end] = meet(port, ["create schema sc1"], first, second, end)
            with connect(port) as c:
                c.execute("drop table if exists sc_t")
    # each session has its own path; a prepared statement follows it
    with connect(port) as c, connect(port) as d:
        k, m = c.cursor(), d.cursor()
        for s in ["create schema sc1", "create schema sc2", "create table sc1.t (a int primary key check (a < 100))", "create table sc2.t (a int)",
                  "insert into sc1.t values (1)", "insert into sc2.t values (2), (3)", "set search_path = sc1"]:
            run(k, s)
        seen = [run(m, "select * from t"), run(k, "select * from t")]
        q = "select a from t where a > %s order by a"
        for path in ("sc1", "sc2", "sc2, sc1", "sc1, public", "public"):
            run(k, f"set search_path = {path}")
            seen.append(run(k, q, (0,), prepare=True))
            seen.append(run(k, q, (0,), prepare=True))
        run(k, "set search_path = sc1")
        # the fields of errors
        seen += [run(k, "insert into t values (1)"), run(k, "insert into t values (100)"), run(k, "insert into sc1.t values (null)"), run(k, "select * from sc3.t"), run(k, "create table sc3.t (a int)")]
        # a path set in a block goes with it
        run(k, "begin")
        run(k, "set search_path = sc2")
        seen.append(run(k, "select * from t"))
        run(k, "rollback")
        seen += [run(k, "show search_path"), run(k, "select * from t"), run(k, "select current_schema()")]
        # COPY
        with k.copy("copy t from stdin") as cp:
            cp.write("7\n8\n")
        with k.copy("copy sc1.t to stdout") as cp:
            seen.append(b"".join(bytes(x) for x in cp))
        seen.append(run(k, "drop schema sc1, sc2 cascade"))
        out["paths"] = seen
    return out


results = [scenarios(p) for p in PORTS]
bad = 0
for k in results[0]:
    for r, p in zip(results[1:], PORTS[1:]):
        if r[k] != results[0][k]:
            bad += 1
            print("DIFFERENT", k)
            for x, y in zip(results[0][k], r[k]):
                if x != y:
                    print("   reference:", x)
                    print(f"   port {p}:", y)
print(f"{len(results[0]) - bad} of {len(results[0])} scenarios agree")
sys.exit(bad > 0)
