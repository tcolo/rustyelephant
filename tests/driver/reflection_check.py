"""Catalog introspection through drivers, compared between PostgreSQL and
rustyelephant: psycopg's TypeInfo, reg* and array parameters, binary
arrays, hand-written catalog queries, and SQLAlchemy's inspector plus an
ORM round trip (skipped with --no-sqlalchemy or when it isn't installed).

usage: python3 reflection_check.py REF_PORT OXIDE_PORT [--no-sqlalchemy]
"""
import sys

import psycopg
from psycopg.types import TypeInfo

WITH_SA = "--no-sqlalchemy" not in sys.argv
if WITH_SA:
    try:
        import sqlalchemy as sa
    except ImportError:
        print("sqlalchemy not installed: skipping its checks")
        WITH_SA = False

DDL = [
    "DROP TABLE IF EXISTS refl_items",
    "DROP TABLE IF EXISTS refl_users",
    "CREATE TABLE refl_users (id serial PRIMARY KEY, email varchar(120) NOT NULL UNIQUE, name text, "
    "score numeric(8,2) DEFAULT 0, joined timestamptz DEFAULT now(), active boolean DEFAULT true)",
    "CREATE TABLE refl_items (user_id int NOT NULL, seq int NOT NULL, label text, qty bigint DEFAULT 1, "
    "PRIMARY KEY (user_id, seq))",
    "CREATE INDEX refl_items_label ON refl_items (label)",
    "CREATE UNIQUE INDEX refl_items_ul ON refl_items (user_id, label)",
]


def workload(port):
    out = []
    log = out.append
    dsn = f"host=127.0.0.1 port={port} user=postgres dbname=postgres"
    with psycopg.connect(dsn, autocommit=True) as c:
        for d in DDL:
            c.execute(d)
        for name in ["int4", "text", "numeric", "timestamptz", "varchar", "bool", "_int4", "oid"]:
            ti = TypeInfo.fetch(c, name)
            log(("typeinfo", name, ti.name, ti.oid, ti.array_oid, ti.regtype, ti.delimiter))
        log(("typeinfo-missing", TypeInfo.fetch(c, "nosuchtype")))
        cur = c.cursor()
        cur.execute("SELECT %s::regclass::text, %s = ANY(%s)", ("refl_users", 2, [1, 2, 3]))
        log(("params", cur.fetchall()))
        cur.execute("SELECT array_agg_check FROM (SELECT ARRAY[1,2] AS array_agg_check) s")
        log(("array-result", cur.fetchall()))
        bc = c.cursor(binary=True)
        bc.execute("SELECT ARRAY[1,2,NULL], ARRAY['a','b'], 'refl_users'::regclass::oid > 0, %s::int[]", ([4, 5],))
        log(("binary-arrays", bc.fetchall()))

        # the catalog queries a client might write by hand
        cur.execute(
            "SELECT a.attname, format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_get_expr(d.adbin, d.adrelid) "
            "FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum "
            "WHERE a.attrelid = %s::regclass AND a.attnum > 0 ORDER BY a.attnum", ("refl_users",))
        log(("columns-by-hand", cur.fetchall()))
        cur.execute(
            "SELECT ic.relname, i.indisunique, i.indisprimary, "
            "array(SELECT a.attname FROM pg_attribute a WHERE a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) ORDER BY a.attnum) "
            "FROM pg_index i JOIN pg_class ic ON ic.oid = i.indexrelid WHERE i.indrelid = %s::regclass ORDER BY 1", ("refl_items",))
        log(("indexes-by-hand", cur.fetchall()))
        cur.execute("SELECT table_name, column_name, data_type, is_nullable FROM information_schema.columns "
                    "WHERE table_name = ANY(%s) ORDER BY table_name, ordinal_position", (["refl_users", "refl_items"],))
        log(("information_schema", cur.fetchall()))
        cur.execute("SELECT %s::regtype::oid, %s::regclass = 'refl_users'::regclass", ("varchar", "public.refl_users"))
        log(("reg-params", cur.fetchall()))
        if not WITH_SA:
            c.execute("DROP TABLE refl_items")
            c.execute("DROP TABLE refl_users")
            return out

    eng = sa.create_engine(f"postgresql+psycopg://postgres@127.0.0.1:{port}/postgres")
    insp = sa.inspect(eng)
    log(("tables", sorted(t for t in insp.get_table_names() if t.startswith("refl_"))))
    log(("has_table", insp.has_table("refl_users"), insp.has_table("nope")))
    for t in ["refl_users", "refl_items"]:
        cols = [(c["name"], str(c["type"]), c["nullable"], c.get("default"), c.get("autoincrement")) for c in insp.get_columns(t)]
        log(("columns", t, cols))
        log(("pk", t, insp.get_pk_constraint(t)))
        log(("indexes", t, sorted((i["name"], i["column_names"], i["unique"]) for i in insp.get_indexes(t))))
        log(("unique", t, sorted((u["name"], u["column_names"]) for u in insp.get_unique_constraints(t))))
        log(("fks", t, insp.get_foreign_keys(t)))
    md = sa.MetaData()
    users = sa.Table("refl_users", md, autoload_with=eng)
    with eng.begin() as conn:
        conn.execute(users.insert(), [{"email": "a@x", "name": "A"}, {"email": "b@x", "name": "B"}])
        rows = conn.execute(sa.select(users.c.id, users.c.email, users.c.score, users.c.active).order_by(users.c.id)).all()
        log(("orm-roundtrip", [tuple(r) for r in rows]))
    eng.dispose()
    with psycopg.connect(dsn, autocommit=True) as c:
        c.execute("DROP TABLE refl_items")
        c.execute("DROP TABLE refl_users")
    return out


ref, oxide = (workload(int(p)) for p in [a for a in sys.argv[1:] if not a.startswith("--")][:2])
bad = 0
for a, b in zip(ref, oxide):
    if a != b:
        bad += 1
        print("MISMATCH\n  postgres:     ", a, "\n  rustyelephant:", b)
if len(ref) != len(oxide):
    bad += 1
    print("length mismatch", len(ref), len(oxide))
print(f"{len(ref) - bad}/{len(ref)} checks identical")
sys.exit(1 if bad else 0)
