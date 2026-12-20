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
