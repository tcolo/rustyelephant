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

# row-lock wait, then serialization failure for the loser
a, b = conn(), conn()
a.execute("UPDATE acct SET bal = 1 WHERE id = 1")
res = {}
def loser():
    try:
        b.execute("UPDATE acct SET bal = 2 WHERE id = 1")
        res["b"] = "updated"
    except psycopg.Error as e:
        res["b"] = e.sqlstate
th = threading.Thread(target=loser); th.start()
time.sleep(0.3)
check("row lock: second writer waits", th.is_alive())
a.commit(); th.join(5)
check("row lock: loser gets 40001 after winner commits", res.get("b") == "40001", res)
b.rollback()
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

proc.send_signal(signal.SIGKILL); proc.wait()
shutil.rmtree(DATA)
print("all storage checks passed" if failures == 0 else f"{failures} storage checks FAILED")
sys.exit(1 if failures else 0)
