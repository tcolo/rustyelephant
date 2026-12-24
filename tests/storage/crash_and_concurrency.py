"""End-to-end storage checks against a running rustyelephant server binary:
crash recovery (kill -9), restart after checkpoints, concurrent writers,
row-lock waits, serialization failures and deadlock detection.

usage: python3 crash_and_concurrency.py PATH/TO/rustyelephant-server
"""
import os, shutil, signal, subprocess, sys, tempfile, threading, time
import psycopg

BIN = sys.argv[1]
PORT = 5450
DATA = tempfile.mkdtemp(prefix="re-e2e-")
proc = None
failures = 0


def _cleanup():
    if proc and proc.poll() is None:
        proc.kill()
    shutil.rmtree(DATA, ignore_errors=True)


import atexit
atexit.register(_cleanup)


def check(name, cond, detail=""):
    global failures
    print(("ok    " if cond else "FAIL  ") + name + (f"  ({detail})" if detail and not cond else ""))
    if not cond:
        failures += 1


def start(extra=()):
    global proc
    proc = subprocess.Popen([BIN, "-p", str(PORT), "-D", DATA, *extra], stderr=subprocess.PIPE, text=True)
    for _ in range(100):
        try:
            psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", autocommit=True).close()
            return
        except psycopg.OperationalError:
            time.sleep(0.05)
    raise RuntimeError("server did not start")


def crash():
    proc.send_signal(signal.SIGKILL)
    proc.wait()


def conn(**kw):
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", **kw)


def q(sql, params=None):
    with conn(autocommit=True) as c:
        cur = c.execute(sql, params)
        return cur.fetchall() if cur.description else cur.statusmessage


start()
q("CREATE TABLE acct (id int PRIMARY KEY, owner text UNIQUE, bal numeric(12,2) NOT NULL)")
q("CREATE TABLE log (n serial PRIMARY KEY, msg text)")
q("CREATE TABLE heap_like (a int, b text)")  # no primary key: hidden ctid
with conn() as c:
    for i in range(1, 201):
        c.execute("INSERT INTO acct VALUES (%s, %s, %s)", (i, f"user{i}", 100))
    c.commit()
q("INSERT INTO heap_like SELECT id, owner FROM acct")
# uncommitted work at crash time must vanish
pending = conn()
pending.execute("UPDATE acct SET bal = 0")
pending.execute("INSERT INTO log (msg) VALUES ('never committed')")
for i in range(5):
    q("INSERT INTO log (msg) VALUES (%s)", (f"entry {i}",))
crash()
pending = None

start()
check("crash: committed rows survive", q("SELECT count(*), sum(bal) FROM acct") == [(200, 20000)])
check("crash: uncommitted update rolled back", q("SELECT count(*) FROM acct WHERE bal = 0") == [(0,)])
check("crash: table without primary key", q("SELECT count(*) FROM heap_like") == [(200,)])
check("crash: serial keeps going", q("INSERT INTO log (msg) VALUES ('after') RETURNING n")[0][0] > 5)
check("crash: unique constraint still enforced", True)
try:
    q("INSERT INTO acct VALUES (999, 'user7', 1)")
    check("crash: unique constraint still enforced", False)
except psycopg.errors.UniqueViolation:
    pass

# checkpoint, more work, crash: image + WAL replay
q("CHECKPOINT")
q("UPDATE acct SET bal = bal + 1 WHERE id <= 50")
q("DELETE FROM acct WHERE id > 190")
q("DROP TABLE heap_like")
crash()
start()
check("checkpoint+wal: state after replay", q("SELECT count(*), sum(bal) FROM acct") == [(190, 19050)])
try:
    q("SELECT * FROM heap_like")
    check("checkpoint+wal: dropped table stays dropped", False)
except psycopg.errors.UndefinedTable:
    check("checkpoint+wal: dropped table stays dropped", True)

# concurrent transfers keep the total balance (no lost updates)
def transfers(seed, n):
    import random
    r = random.Random(seed)
    with conn(autocommit=True) as c:
        done = 0
        while done < n:
            a, b = r.sample(range(1, 191), 2)
            try:
                with c.transaction():
                    c.execute("UPDATE acct SET bal = bal - 1 WHERE id = %s", (a,))
                    c.execute("UPDATE acct SET bal = bal + 1 WHERE id = %s", (b,))
                done += 1
            except (psycopg.errors.SerializationFailure, psycopg.errors.DeadlockDetected):
                pass  # retry, as applications must at repeatable read

ts = [threading.Thread(target=transfers, args=(s, 40)) for s in range(6)]
t0 = time.time()
[t.start() for t in ts]
[t.join() for t in ts]
check("concurrency: 240 transfers keep the total", q("SELECT sum(bal) FROM acct") == [(19050,)], q("SELECT sum(bal) FROM acct"))
print(f"      ({time.time() - t0:.1f}s for 6 concurrent clients)")

# row-lock wait: then the loser goes on with the new row, or fails if it has
# to keep its snapshot
for level, want in ((psycopg.IsolationLevel.READ_COMMITTED, "11.00"), (psycopg.IsolationLevel.REPEATABLE_READ, "40001")):
    q("UPDATE acct SET bal = 0 WHERE id = 1")
    a, b = conn(), conn()
    b.set_isolation_level(level)
    a.execute("UPDATE acct SET bal = 1 WHERE id = 1")
    res = {}
    def loser():
        try:
            res["b"] = str(b.execute("UPDATE acct SET bal = bal + 10 WHERE id = 1 RETURNING bal").fetchone()[0])
        except psycopg.Error as e:
            res["b"] = e.sqlstate
    th = threading.Thread(target=loser); th.start()
    time.sleep(0.3)
    check("row lock: second writer waits", th.is_alive())
    a.commit(); th.join(5)
    check(f"row lock: after the winner commits, {level.name}: {want}", res.get("b") == want, res)
    b.rollback()
b.set_isolation_level(None)
# but different rows commit concurrently
a.execute("UPDATE acct SET bal = 10 WHERE id = 2")
b.execute("UPDATE acct SET bal = 20 WHERE id = 3")
a.commit(); b.commit()
check("row lock: writers of different rows both commit", q("SELECT bal FROM acct WHERE id IN (2,3) ORDER BY id") == [(10,), (20,)])

# deadlock detection
a.execute("UPDATE acct SET bal = bal WHERE id = 10")
b.execute("UPDATE acct SET bal = bal WHERE id = 11")
out = {}
def a_side():
    try:
        a.execute("UPDATE acct SET bal = bal WHERE id = 11"); out["a"] = "ok"
    except psycopg.Error as e:
        out["a"] = e.sqlstate
th = threading.Thread(target=a_side); th.start(); time.sleep(0.3)
try:
    b.execute("UPDATE acct SET bal = bal WHERE id = 10"); out["b"] = "ok"
except psycopg.Error as e:
    out["b"] = e.sqlstate
b.rollback(); th.join(5); a.commit()
check("deadlock: one side gets 40P01, the other proceeds", sorted(out.values()) == ["40P01", "ok"], out)

# isolation: a snapshot does not see later commits
r = conn()
r.set_isolation_level(psycopg.IsolationLevel.REPEATABLE_READ)
r.execute("SELECT 1")
q("INSERT INTO acct VALUES (500, 'late', 5)")
check("snapshot: repeatable read", r.execute("SELECT count(*) FROM acct WHERE id = 500").fetchone() == (0,))
r.commit()
check("snapshot: new transaction sees it", q("SELECT count(*) FROM acct WHERE id = 500") == [(1,)])

# larger data set: lazy loading after restart, bounded memory
q("CREATE TABLE big (id int PRIMARY KEY, pad text)")
t0 = time.time()
with conn() as c:
    with c.cursor() as cur:
        cur.executemany("INSERT INTO big VALUES (%s, %s)", [(i, "x" * 100) for i in range(30000)])
    c.commit()
print(f"      (30000-row insert in one transaction: {time.time() - t0:.1f}s)")
proc.send_signal(signal.SIGINT); proc.wait()   # clean shutdown writes a checkpoint
start(["--max-pages", "50"])
t0 = time.time()
check("restart: point lookup after restart", q("SELECT pad FROM big WHERE id = 12345") == [("x" * 100,)])
check("restart: full scan", q("SELECT count(*) FROM big") == [(30000,)])
print(f"      (cold scan: {time.time() - t0:.2f}s)")
q("CHECKPOINT")
files = sorted(os.listdir(os.path.join(DATA, "trees")))
check("files: one map per tree for the current checkpoint", all(f.endswith(".data") or f.endswith(".map") for f in files), files)
wals = os.listdir(os.path.join(DATA, "wal"))
check("files: old WAL removed after checkpoint", len(wals) == 1, wals)

# ---------------------------------------------------------------- secondary indexes
q("CREATE TABLE people (id int PRIMARY KEY, email text UNIQUE, city text)")
q("INSERT INTO people SELECT id, 'e' || id, 'city' || (id % 10) FROM big WHERE id < 5000")

# CREATE INDEX while writers run: no writer's rows may be missing from the index
stop = threading.Event()
def writer(seed):
    import random
    r = random.Random(seed)
    with conn(autocommit=True) as c:
        while not stop.is_set():
            i = r.randrange(5000, 1_000_000)
            try:
                c.execute("INSERT INTO people VALUES (%s, %s, %s)", (i, f"e{i}", f"city{i % 10}"))
            except psycopg.errors.UniqueViolation:
                pass
ws = [threading.Thread(target=writer, args=(s,), daemon=True) for s in range(3)]
[w.start() for w in ws]
try:
    time.sleep(0.3)
    t0 = time.time()
    q("CREATE INDEX people_city ON people (city)")
    print(f"      (index built in {time.time() - t0:.2f}s with 3 concurrent writers)")
    time.sleep(0.5)
finally:
    stop.set(); [w.join() for w in ws]
with conn(autocommit=True) as c:
    c.execute("SET enable_seqscan = off")
    by_index = c.execute("SELECT city, count(*) FROM people WHERE city IN ('city1', 'city2', 'city3') GROUP BY city ORDER BY city").fetchall()
    c.execute("RESET enable_seqscan")
    c.execute("SET enable_indexscan = off")
    c.execute("SET enable_bitmapscan = off")
    by_scan = c.execute("SELECT city, count(*) FROM people WHERE city IN ('city1', 'city2', 'city3') GROUP BY city ORDER BY city").fetchall()
check("create index under concurrent inserts: index complete", by_index == by_scan, (by_index, by_scan))
with conn(autocommit=True) as c:
    p = [r[0] for r in c.execute("EXPLAIN SELECT * FROM people WHERE city = 'city4'").fetchall()]
check("planner uses the new index", any("people_city" in x for x in p), p)

# two transactions race for the same UNIQUE value
a, b = conn(), conn()
a.execute("INSERT INTO people VALUES (2000001, 'race@x', 'x')")
res = {}
def second():
    try:
        b.execute("INSERT INTO people VALUES (2000002, 'race@x', 'y')")
        res["b"] = "inserted"
    except psycopg.Error as e:
        res["b"] = e.sqlstate
th = threading.Thread(target=second); th.start(); time.sleep(0.3)
check("unique race: second inserter waits", th.is_alive())
a.commit(); th.join(5); b.rollback()
check("unique race: loser gets 23505 after the winner commits", res.get("b") == "23505", res)
a.execute("INSERT INTO people VALUES (2000003, 'race2@x', 'x')")
th = threading.Thread(target=lambda: (b.execute("INSERT INTO people VALUES (2000004, 'race2@x', 'y')"), res.__setitem__("c", "inserted")))
th.start(); time.sleep(0.3)
a.rollback(); th.join(5); b.commit()
check("unique race: second inserter wins when the first rolls back", res.get("c") == "inserted", res)

# indexes survive a crash (their trees are WAL-logged like tables)
q("UPDATE people SET city = 'moved' WHERE id < 100")
q("DELETE FROM people WHERE id BETWEEN 100 AND 199")
crash()
start()
check("crash: secondary index entries replayed",
      q("SELECT count(*) FROM people WHERE city = 'moved'") == [(100,)] and q("SELECT count(*) FROM people WHERE email = 'e150'") == [(0,)])
try:
    q("INSERT INTO people VALUES (3000000, 'e7', 'z')")
    check("crash: unique index still enforced", False)
except psycopg.errors.UniqueViolation:
    check("crash: unique index still enforced", True)

# ---------------------------------------------------------------- ALTER TABLE
q("CREATE TABLE alt (id serial PRIMARY KEY, a int, b text)")
with conn() as c:
    for i in range(5000):
        c.execute("INSERT INTO alt (a, b) VALUES (%s, %s)", (i, f"b{i}"))
    c.commit()
q("CREATE INDEX alt_b ON alt (b)")
q("ALTER TABLE alt ADD COLUMN c numeric(6,1) DEFAULT 2.5, ALTER COLUMN a TYPE bigint, DROP COLUMN b, ADD COLUMN d text DEFAULT 'x'")
q("CREATE INDEX alt_d ON alt (d)")
# an ALTER rolled back to a savepoint inside a committed transaction
with conn() as c:
    c.execute("SAVEPOINT s")
    c.execute("ALTER TABLE alt ADD COLUMN junk int")
    c.execute("ROLLBACK TO s")
    c.execute("UPDATE alt SET d = 'y' WHERE id <= 10")
    c.commit()
# and one that never commits (it holds the table's lock until the crash)
pend = conn()
pend.execute("ALTER TABLE alt DROP COLUMN c")
pend.execute("ALTER TABLE alt RENAME TO alt_gone")
crash()
pend = None
start()
cols = q("SELECT column_name, data_type FROM information_schema.columns WHERE table_name = 'alt' ORDER BY ordinal_position")
check("alter: committed definition survives a crash",
      cols == [("id", "integer"), ("a", "bigint"), ("c", "numeric"), ("d", "text")], cols)
check("alter: rewritten rows survive a crash",
      q("SELECT count(*), sum(a), sum(c), count(*) FILTER (WHERE d = 'y') FROM alt") == [(5000, 12497500, 12500, 10)],
      q("SELECT count(*), sum(a), sum(c) FROM alt"))
check("alter: uncommitted ALTER and savepoint rollback vanish",
      q("SELECT count(*) FROM pg_class WHERE relname IN ('alt_gone')") == [(0,)] and
      q("SELECT count(*) FROM information_schema.columns WHERE table_name = 'alt' AND column_name = 'junk'") == [(0,)])
check("alter: index on dropped column is gone, new index used",
      q("SELECT count(*) FROM pg_indexes WHERE indexname = 'alt_b'") == [(0,)]
      and "alt_d" in str(q("EXPLAIN SELECT * FROM alt WHERE d = 'y'"))
      and q("SELECT count(*) FROM alt WHERE d = 'y'") == [(10,)])
n = q("INSERT INTO alt (a) VALUES (1) RETURNING id")[0][0]
check("alter: serial continues after the rewrite", n == 5001, n)

# a serial column that moves left keeps its sequence
q("CREATE TABLE mv (x int, n serial PRIMARY KEY, y text)")
q("INSERT INTO mv (x, y) VALUES (1, 'a'), (2, 'b'), (3, 'c')")
q("ALTER TABLE mv DROP COLUMN x")
crash()
start()
q("INSERT INTO mv (y) VALUES ('d')")
check("alter: moved serial column keeps counting", q("SELECT n, y FROM mv ORDER BY n") == [(1, "a"), (2, "b"), (3, "c"), (4, "d")], q("SELECT n, y FROM mv ORDER BY n"))

# writers running against the table while ALTER TABLE rewrites it
q("CREATE TABLE busy (id int PRIMARY KEY, v int)")
q("INSERT INTO busy SELECT g, g FROM generate_series(1, 2000) g")
stop = threading.Event()
inserted = []
errors = []


def busy_writer(base):
    i = 0
    while not stop.is_set():
        try:
            with conn(autocommit=True) as c:
                k = base + i
                c.execute("INSERT INTO busy (id, v) VALUES (%s, %s)", (k, k))
                inserted.append(k)
        except psycopg.Error as e:
            errors.append(e.sqlstate)
        i += 1


ths = [threading.Thread(target=busy_writer, args=(100000 * (n + 1),), daemon=True) for n in range(3)]
for t in ths:
    t.start()
time.sleep(0.2)
try:
    q("ALTER TABLE busy ADD COLUMN w int DEFAULT 7, ALTER COLUMN v TYPE bigint")
    q("ALTER TABLE busy ADD CONSTRAINT busy_v_key UNIQUE (v)")
    altered = True
finally:
    time.sleep(0.2)
    stop.set()
    for t in ths:
        t.join(10)
total = q("SELECT count(*) FROM busy")[0][0]
check("alter under concurrent inserts: no row lost", altered and total == 2000 + len(inserted), (total, len(inserted), set(errors)))
check("alter under concurrent inserts: every row has the new column",
      q("SELECT count(*) FROM busy WHERE w IS DISTINCT FROM 7") == [(0,)] and q("SELECT pg_typeof(v)::text FROM busy LIMIT 1") == [("bigint",)])
check("alter under concurrent inserts: unique index complete",
      q("SELECT count(*) FROM busy WHERE v = 100005") == q("SELECT count(*) FROM busy WHERE v + 0 = 100005"))

proc.send_signal(signal.SIGKILL); proc.wait()
shutil.rmtree(DATA)
print("all storage checks passed" if failures == 0 else f"{failures} storage checks FAILED")
sys.exit(1 if failures else 0)
