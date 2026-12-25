"""Run the same driver-level workload (extended protocol, text and binary
formats, parameters, transactions, errors) against two servers and compare.

usage: python3 psycopg_check.py REF_PORT OXIDE_PORT
"""
import sys
from decimal import Decimal
import psycopg


def workload(port):
    out = []
    log = out.append
    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as c:
        cur = c.cursor()
        cur.execute("DROP TABLE IF EXISTS items")
        cur.execute("CREATE TABLE items (id serial PRIMARY KEY, name text NOT NULL, price numeric(10,2), qty int, active bool, w float8)")
        # parameters of many types; psycopg uses the extended protocol
        cur.executemany(
            "INSERT INTO items (name, price, qty, active, w) VALUES (%s, %s, %s, %s, %s)",
            [("apple", Decimal("1.25"), 10, True, 0.5), ("pear", Decimal("2.5"), None, False, 1e-3), ("fig", None, 3, None, None)],
        )
        cur.execute("SELECT id, name, price, qty, active, w FROM items ORDER BY id")
        log(("text", cur.fetchall(), [d.name for d in cur.description], [d.type_code for d in cur.description]))
        # binary result format
        bcur = c.cursor(binary=True)
        bcur.execute("SELECT id, name, price, qty, active, w, price * 2 AS dbl FROM items ORDER BY id")
        log(("binary", bcur.fetchall()))
        # untyped/inferred parameters in expressions
        cur.execute("SELECT name FROM items WHERE price > %s AND qty < %s ORDER BY name", (Decimal("1.0"), 100))
        log(("filter", cur.fetchall()))
        cur.execute("SELECT %s::int + 1, %s || 'x', %s::text IS NULL", (41, "a", None))
        log(("exprs", cur.fetchone()))
        # binary parameters
        bcur.execute("SELECT %b + 1, %b, %b * 2", (41, "txt", Decimal("-1234.5678")))
        log(("binparams", bcur.fetchone()))
        # prepared statement reuse
        for i in range(3):
            cur.execute("SELECT count(*) FROM items WHERE qty > %s", (i * 4,), prepare=True)
            log(("prepared", i, cur.fetchone()))
        # RETURNING via extended protocol
        cur.execute("UPDATE items SET qty = coalesce(qty, 0) + %s WHERE name = %s RETURNING id, qty", (5, "pear"))
        log(("returning", cur.fetchall(), cur.statusmessage))
        cur.execute("DELETE FROM items WHERE id = %s", (3,))
        log(("rowcount", cur.rowcount, cur.statusmessage))
        # writing through a view: parameters take the view's column types
        cur.execute("DROP VIEW IF EXISTS stock")
        cur.execute("CREATE VIEW stock AS SELECT qty AS left_over, name, id, price * 2 AS dbl FROM items WHERE qty >= 0 WITH CHECK OPTION")
        for c2 in (cur, bcur):
            c2.execute("INSERT INTO stock (name, left_over) VALUES (%s, %s) RETURNING *", ("plum", 8))
            log(("view insert", c2.fetchall(), [d.name for d in c2.description], [d.type_code for d in c2.description], c2.statusmessage))
            c2.execute("UPDATE stock SET left_over = left_over + %s WHERE name = %s AND left_over = %s RETURNING id, left_over, dbl", (1, "plum", 8))
            log(("view update", c2.fetchall(), [d.type_code for d in c2.description], c2.statusmessage))
        try:
            cur.execute("UPDATE stock SET left_over = %s", (-1,))
        except psycopg.Error as e:
            log(("view check", e.sqlstate, e.diag.message_primary, e.diag.message_detail))
        cur.execute("DELETE FROM stock WHERE left_over = %s", (9,))
        log(("view delete", cur.rowcount))
        cur.execute("DROP VIEW stock")
        # upserts: parameters in SET and WHERE take their types from the columns
        up = "INSERT INTO items AS i (id, name, qty) VALUES (%s, %s, %s) ON CONFLICT (id) DO UPDATE SET qty = excluded.qty + %s, price = %s WHERE i.name <> %s RETURNING id, name, qty, price"
        for c2 in (cur, bcur):
            for args in ((1, "x", 5, 2, Decimal("9.5"), "none"), (1, "x", 5, 2, None, "apple"), (77, "new", 1, 1, None, "")):
                c2.execute(up, args)
                log(("upsert", c2.fetchall(), [d.type_code for d in c2.description], c2.statusmessage))
        for c2 in (cur, bcur):
            c2.execute("UPDATE items i SET qty = v.q + %s FROM (VALUES (%s::int, %s::int)) AS v (id, q) WHERE i.id = v.id AND i.name <> %s RETURNING i.qty, v.*", (1, 1, 5, "zz"))
            log(("update from", c2.fetchall(), [d.type_code for d in c2.description], c2.statusmessage))
        cur.execute("WITH d AS (SELECT %s::int AS id) DELETE FROM items USING d WHERE items.id = d.id RETURNING name", (77,))
        log(("delete using", cur.fetchall(), cur.statusmessage))
        cur.executemany("INSERT INTO items (id, name) VALUES (%s, %s) ON CONFLICT DO NOTHING", [(1, "a"), (78, "b"), (78, "c")])
        log(("upsert many", cur.rowcount))
        cur.execute("DELETE FROM items WHERE id > 70 OR name = 'apple'")
        # errors map to the right exception classes / SQLSTATEs
        for sql, params in [
            ("INSERT INTO items (id, name) VALUES (%s, %s)", (1, "dup")),
            ("INSERT INTO items (name) VALUES (%s)", (None,)),
            ("SELECT 1/0", None),
            ("SELECT nope FROM items", None),
            ("SELEC 1", None),
        ]:
            try:
                cur.execute(sql, params)
                log(("noerror", sql))
            except psycopg.Error as e:
                log(("error", e.sqlstate, type(e).__name__, e.diag.message_primary))
        cur.execute("SELECT 1")
        log(("recovered", cur.fetchone()))

    # transactions through the driver (non-autocommit: implicit BEGIN)
    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres") as c:
        cur = c.cursor()
        cur.execute("INSERT INTO items (name, qty) VALUES ('tx1', 1)")
        log(("status-in-tx", c.info.transaction_status.name))
        c.rollback()
        cur.execute("SELECT count(*) FROM items WHERE name = 'tx1'")
        log(("after-rollback", cur.fetchone()))
        try:
            cur.execute("SELECT 1/0")
        except psycopg.Error as e:
            log(("tx-error", e.sqlstate))
        log(("status-failed", c.info.transaction_status.name))
        try:
            cur.execute("SELECT 1")
        except psycopg.Error as e:
            log(("aborted", e.sqlstate))
        c.rollback()
        cur.execute("INSERT INTO items (name, qty) VALUES ('tx2', 2)")
        c.commit()
        cur.execute("SELECT name FROM items WHERE name LIKE 'tx%' ORDER BY 1")
        log(("after-commit", cur.fetchall()))
        cur.execute("DROP TABLE items")
        c.commit()
        # date/time: text and binary, parameters and results
        import datetime as dt
        cur.execute("SET TimeZone = 'Europe/Madrid'")
        cur.execute("CREATE TABLE ev (id int PRIMARY KEY, at timestamptz, d date, t time, ts timestamp, dur interval)")
        rows = [
            (1, dt.datetime(2024, 7, 1, 12, 0, tzinfo=dt.timezone.utc), dt.date(2024, 2, 29), dt.time(13, 4, 5, 123456),
             dt.datetime(2024, 3, 31, 2, 30), dt.timedelta(days=1, hours=2, microseconds=5)),
            (2, dt.datetime(1999, 12, 31, 23, 59, 59, tzinfo=dt.timezone(dt.timedelta(hours=-5))), dt.date(1, 1, 1),
             dt.time(0, 0), dt.datetime(2100, 1, 1), dt.timedelta(seconds=-90)),
        ]
        for binary in (False, True):
            bc = c.cursor(binary=binary)
            bc.execute("DELETE FROM ev")
            bc.executemany("INSERT INTO ev VALUES (%s, %s, %s, %s, %s, %s)", rows)
            bc.execute("SELECT id, at, d, t, ts, dur FROM ev ORDER BY id")
            log(("dt-rows", binary, bc.fetchall()))
            bc.execute("SELECT %s::timestamptz + %s::interval, %s::date - 1, extract(epoch FROM %s::timestamptz)",
                       (rows[0][1], dt.timedelta(hours=5), dt.date(2024, 3, 1), rows[0][1]))
            log(("dt-expr", binary, bc.fetchall()))
            bc.execute("SELECT id FROM ev WHERE at > %s ORDER BY id", (dt.datetime(2000, 1, 1, tzinfo=dt.timezone.utc),))
            log(("dt-filter", binary, bc.fetchall()))
        # arrays with several dimensions, both ways
        for binary in (False, True):
            bc = c.cursor(binary=binary)
            f = "%b" if binary else "%s"
            for v, ty in (([[1, 2], [3, 4]], "int4[]"), ([[[1], [None]]], "int8[]"), ([["a", None], ["b,", '"']], "text[]"), ([[1.5, 2.5]], "float8[]"), ([], "int4[]"), ([None, 1], "int4[]")):
                bc.execute(f"SELECT {f}::{ty}, array_dims({f}::{ty}), {f}::{ty}::text", (v, v, v))
                log(("array", binary, ty, bc.fetchall()))
            bc.execute("SELECT '[0:1][5:6]={{1,2},{3,4}}'::int[], ('{{1,2},{3,4}}'::int[])[2:2]")
            log(("array-out", binary, bc.fetchall()))
        cur.execute("SELECT date 'infinity', timestamp '2024-01-01 10:00:00.5', interval '1 year 2 mons'")
        try:
            log(("dt-special", cur.fetchall()))
        except Exception as e:
            log(("dt-special-err", type(e).__name__))
        cur.execute("DROP TABLE ev")
        cur.execute("SET TimeZone = 'UTC'")
        c.commit()
    return out


ref, oxide = (workload(int(p)) for p in sys.argv[1:3])
bad = 0
for a, b in zip(ref, oxide):
    if a != b:
        bad += 1
        print("MISMATCH\n  postgres:", a, "\n  rustyelephant: ", b)
if len(ref) != len(oxide):
    bad += 1
    print("length mismatch", len(ref), len(oxide))
print(f"{len(ref) - bad}/{len(ref)} checks identical")
sys.exit(1 if bad else 0)
