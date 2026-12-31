#!/usr/bin/env python3
"""Prepared statements of the client's protocol whose plans are kept: what
they give after everything a plan depends on has changed, on both servers.

  python3 tests/driver/plancache_check.py REF_PORT OXIDE_PORT
"""
import sys, threading, time
import psycopg

REF, OUR = int(sys.argv[1]), int(sys.argv[2])
bad = 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect(port, **kw):
    c = psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)
    c.prepare_threshold = 0
    return c


def caught(f):
    try:
        return f()
    except psycopg.Error as e:
        return (e.sqlstate, e.diag.message_primary)


# the statements, with their parameters
KEPT = [
    ("SELECT v FROM t WHERE id = %s", (3,)),
    ("SELECT count(*), sum(v) FROM t WHERE g = %s", (1,)),
    ("SELECT t.id, u.w FROM t JOIN u ON u.id = t.g WHERE t.id < %s ORDER BY t.id", (5,)),
    ("SELECT x FROM vw WHERE x > %s ORDER BY x LIMIT 3", (2,)),
    ("SELECT f(%s::int)", (4,)),
    ("SELECT current_user, count(*) FROM t WHERE id > %s", (0,)),
    ("SELECT id FROM t WHERE v = %s ORDER BY id LIMIT 2", (7,)),
    ("SELECT to_char(timestamptz '2026-01-01 12:00+00' + %s * interval '1 day', 'YYYY-MM-DD HH24:MI')", (1,)),
    ("SELECT * FROM u WHERE id = %s", (1,)),
    ("SELECT count(*) FROM ONLY par WHERE a > %s", (0,)),
    ("SELECT count(*) FROM par WHERE a > %s", (0,)),
    ("INSERT INTO t (id, g, v) VALUES (%s, 1, 1) ON CONFLICT (id) DO UPDATE SET v = t.v + 1 RETURNING v", (50,)),
    ("UPDATE t SET v = v + 1 WHERE id = %s RETURNING v", (4,)),
    ("UPDATE t SET v = v + 1 WHERE g = %s", (2,)),
    ("DELETE FROM t WHERE id = %s RETURNING v", (51,)),
    ("MERGE INTO t USING (VALUES (%s::int)) s(k) ON t.id = s.k WHEN MATCHED THEN UPDATE SET v = 0 WHEN NOT MATCHED THEN DO NOTHING", (6,)),
    ("WITH q AS (SELECT * FROM t WHERE g = %s) SELECT count(*) FROM q", (1,)),
    ("WITH q AS (UPDATE t SET v = v + 1 WHERE id = %s RETURNING v) SELECT * FROM q", (8,)),
]

# what happens in between
CHANGES = [
    "SELECT 1",
    "CREATE INDEX t_v ON t (v)",
    "ANALYZE t",
    "DROP INDEX t_g",
    "SET enable_indexscan = off; SET enable_bitmapscan = off",
    "RESET enable_indexscan; RESET enable_bitmapscan",
    "INSERT INTO t SELECT g, g % 5, g % 11 FROM generate_series(1000, 9000) g",
    "ALTER TABLE t ADD COLUMN extra int DEFAULT 5",
    "ALTER TABLE t ALTER COLUMN v TYPE bigint",
    "ALTER TABLE t RENAME COLUMN extra TO other",
    "CREATE OR REPLACE VIEW vw AS SELECT v * 2 AS x FROM t",
    "CREATE OR REPLACE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT a * 100'",
    "CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.v := NEW.v + 1000; RETURN NEW; END $$; CREATE TRIGGER tr BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION tr()",
    "DROP TRIGGER tr ON t",
    "CREATE RULE ru AS ON DELETE TO t DO INSTEAD NOTHING",
    "DROP RULE ru ON t",
    "ALTER TABLE t ADD CHECK (v < 100000)",
    "CREATE SCHEMA other; CREATE TABLE other.t (id int PRIMARY KEY, g int, v int); INSERT INTO other.t VALUES (3, 1, 333), (4, 2, 444); SET search_path = other, public",
    "RESET search_path",
    "CREATE TEMP TABLE t (id int PRIMARY KEY, g int, v int); INSERT INTO t VALUES (3, 1, 33), (4, 1, 44)",
    "DROP TABLE pg_temp.t",
    "ALTER TABLE u ADD COLUMN z int",
    "ALTER TABLE u RENAME COLUMN w TO ww; ALTER TABLE u RENAME COLUMN ww TO w",
    "ALTER TABLE u DROP COLUMN z",
    "SET timezone = 'Asia/Tokyo'",
    "CREATE TABLE child () INHERITS (par); INSERT INTO child VALUES (1), (2)",
    "GRANT SELECT ON u, vw, par TO pc_role; SET ROLE pc_role",
    "RESET ROLE; GRANT ALL ON t TO pc_role; SET ROLE pc_role",
    "RESET ROLE; ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE POLICY p ON t USING (id < 6); SET ROLE pc_role",
    "RESET ROLE",
    "ALTER TABLE t DISABLE ROW LEVEL SECURITY; DROP POLICY p ON t",
    "REVOKE ALL ON t FROM pc_role; SET ROLE pc_role",
    "RESET ROLE; TRUNCATE t; INSERT INTO t SELECT g, g % 3, g FROM generate_series(1, 9) g",
    "ALTER TABLE t DROP CONSTRAINT t_pkey",
    "ALTER TABLE t ADD PRIMARY KEY (id)",
    "DROP TABLE t CASCADE",
    "CREATE TABLE t (id int PRIMARY KEY, g int, v int); INSERT INTO t SELECT g, g % 3, 7 FROM generate_series(1, 60) g",
]

SETUP = """
DROP SCHEMA IF EXISTS other CASCADE; DROP VIEW IF EXISTS vw; DROP TABLE IF EXISTS t, u, par CASCADE; DROP FUNCTION IF EXISTS f; DROP FUNCTION IF EXISTS tr;
DO $$ BEGIN DROP ROLE pc_role; EXCEPTION WHEN undefined_object THEN NULL; END $$; CREATE ROLE pc_role;
CREATE TABLE t (id int PRIMARY KEY, g int, v int); CREATE INDEX t_g ON t (g); INSERT INTO t SELECT g, g % 3, g FROM generate_series(1, 60) g;
CREATE TABLE u (id int PRIMARY KEY, w text); INSERT INTO u SELECT g, 'w' || g FROM generate_series(0, 5) g;
CREATE VIEW vw AS SELECT v AS x FROM t; CREATE TABLE par (a int); INSERT INTO par VALUES (1);
CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'SELECT a + 1'"""


def run(port, mode):
    """The statements after each change: 'own' by this session, 'other' by
    another one, 'block' by this one in a block that is rolled back after"""
    out = []
    with connect(port) as c, connect(port) as d:
        c.execute(SETUP, prepare=False)
        for ch in CHANGES:
            # (settings, roles and temporary tables are the session's own)
            own = mode != "other" or any(w in ch for w in ("SET", "TEMP", "pg_temp"))
            if mode == "block":
                c.execute("BEGIN", prepare=False)
            out.append((ch, caught(lambda: (c if own else d).execute(ch, prepare=False).statusmessage)))
            if c.info.transaction_status == psycopg.pq.TransactionStatus.INERROR:
                c.execute("ROLLBACK", prepare=False)
                continue
            for again in range(2):
                for sql, args in KEPT:
                    def one():
                        k = c.execute(sql, args)
                        return (k.statusmessage, k.fetchall() if k.description else None)
                    if mode == "block":
                        c.execute("SAVEPOINT s", prepare=False)
                    out.append((ch, sql, caught(one)))
                    if mode == "block":
                        c.execute("ROLLBACK TO s", prepare=False)
            if mode == "block":
                c.execute("ROLLBACK", prepare=False)
                out.append(("after", ch, [caught(lambda: c.execute(*k).fetchall()) for k in KEPT[:3]]))
                c.execute(ch, prepare=False)
        c.execute("RESET ROLE", prepare=False)
        c.execute("DROP SCHEMA other CASCADE; DROP TABLE t, u, par CASCADE; DROP FUNCTION f; DROP FUNCTION tr CASCADE; DROP ROLE pc_role", prepare=False)
    return out


for mode in ("own", "other", "block"):
    x, y = run(REF, mode), run(OUR, mode)
    diff = [(p, q) for p, q in zip(x, y) if p != q]
    check(f"after changes ({mode}): {len(x)} results", not diff and len(x) == len(y), f"{len(diff)} differ: " + "\n        ".join(f"{p}\n     -> {q[-1]}" for p, q in diff[:12]))


# EXECUTE, whose statement is kept in the same way
def execute(port):
    out = []
    with connect(port) as c:
        c.execute(SETUP, prepare=False)
        c.execute("PREPARE a (int) AS SELECT v FROM t WHERE id = $1; PREPARE b (int, int) AS UPDATE t SET v = $2 WHERE id = $1 RETURNING v; PREPARE s AS SELECT * FROM u ORDER BY id LIMIT 2", prepare=False)
        for ch in ["SELECT 1", "ALTER TABLE t ALTER v TYPE text", "ALTER TABLE t ALTER v TYPE int USING v::int", "ALTER TABLE u ADD z int", "DROP TABLE t CASCADE", "CREATE TABLE t (id int, v int)"]:
            out.append(caught(lambda: c.execute(ch, prepare=False).statusmessage))
            for e in ("EXECUTE a(3)", "EXECUTE b(3, 77)", "EXECUTE a(3)", "EXECUTE s"):
                out.append((ch, e, caught(lambda: c.execute(e, prepare=False).fetchall())))
        c.execute("DROP TABLE t, u, par CASCADE; DROP FUNCTION f; DROP ROLE pc_role", prepare=False)
    return out


x, y = execute(REF), execute(OUR)
check("EXECUTE after changes", x == y, [(p, q) for p, q in zip(x, y) if p != q][:4])


# definitions change while others run their statements all the time
def busy(port):
    stop, wrong, n = threading.Event(), [], [0]
    with connect(port) as c:
        c.execute("DROP TABLE IF EXISTS pc; CREATE TABLE pc (id int PRIMARY KEY, a int, b int); INSERT INTO pc SELECT g, g, -g FROM generate_series(1, 200) g", prepare=False)

        def work(k):
            with connect(port) as x:
                while not stop.is_set():
                    i = (n[0] * 7 + k) % 200 + 1
                    r = caught(lambda: x.execute("SELECT id, a + b FROM pc WHERE a = %s", (i,)).fetchall())
                    if r != [(i, 0)]:
                        wrong.append(r)
                    r = caught(lambda: x.execute("UPDATE pc SET a = a WHERE id = %s", (i,)).rowcount)
                    if r != 1:
                        wrong.append(r)
                    n[0] += 1

        ts = [threading.Thread(target=work, args=(k,)) for k in range(4)]
        [t.start() for t in ts]
        end = time.time() + 5
        while time.time() < end:
            c.execute("CREATE INDEX pc_a ON pc (a)", prepare=False)
            c.execute("ALTER TABLE pc ADD COLUMN z int DEFAULT 1", prepare=False)
            c.execute("ANALYZE pc", prepare=False)
            c.execute("DROP INDEX pc_a", prepare=False)
            c.execute("ALTER TABLE pc DROP COLUMN z", prepare=False)
        stop.set()
        [t.join() for t in ts]
        c.execute("DROP TABLE pc", prepare=False)
    return n[0], wrong


n, wrong = busy(OUR)
check(f"busy sessions while definitions change ({n} rounds)", not wrong and n > 100, wrong[:3])
print("all ok" if not bad else f"{bad} failed")
sys.exit(bad > 0)
