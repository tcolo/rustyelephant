"""Results that go to the client while the query runs: errors, cancelling and
slow clients in the middle, locks, portals and COPY. Starts its own server.

    python3 stream_check.py target/release/rustyelephant-server
"""
import os
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

import psycopg

BIN, PORT = sys.argv[1], int(os.environ.get("PORT", 5448))
bad = 0
proc = subprocess.Popen([BIN, "-p", str(PORT), "-D", tempfile.mkdtemp(), "--max-memory", "800", "--statement-memory", "200"], stderr=subprocess.DEVNULL)


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- got {got}", flush=True)


def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True)


for _ in range(100):
    try:
        k = connect()
        break
    except psycopg.OperationalError:
        time.sleep(0.05)
k.execute("create table t(id int primary key, v text)")
k.execute("insert into t select g, repeat('x', 200) from generate_series(1, 50000) g")


def rows_until_error(c, q):
    n, state = 0, None
    try:
        for _ in c.cursor().stream(q):
            n += 1
    except psycopg.Error as e:
        state = e.sqlstate
    return n, state


# the first rows come while the query runs
t0 = time.time()
with connect() as c:
    it = c.cursor().stream("select g from generate_series(1, 100000000000) g")
    first = next(it)
    took = time.time() - t0
    c.cancel()
    state = None
    try:
        for _ in it:
            pass
    except psycopg.Error as e:
        state = e.sqlstate
    check("an endless result starts at once, and can be cancelled", first == (1,) and took < 2 and state == "57014", (first, took, state))
    check("the session goes on", c.execute("select 1").fetchone() == (1,))

# an error after many rows
n, state = rows_until_error(k, "select 1 / (200000 - g) from generate_series(1, 300000) g")
check("an error in the middle", 0 < n < 200000 and state == "22012", (n, state))
check("the next statement works", k.execute("select count(*) from t").fetchone() == (50000,))
with connect() as c:
    c.autocommit = False
    c.execute("insert into t values (0, 'mine')")
    rows_until_error(c, "select 1 / (200000 - g) from generate_series(1, 300000) g")
    try:
        c.execute("select 1")
        state = None
    except psycopg.Error as e:
        state = e.sqlstate
    c.rollback()
    check("a block fails with it", state == "25P02", state)
check("and its changes are gone", k.execute("select count(*) from t where id = 0").fetchone() == (0,))

# simple protocol: several statements, an error in the last one
q = "select g from generate_series(1, 3) g; insert into t values (-1, 'a'); select 1 / (100000 - g) from generate_series(1, 200000) g"
try:
    k.execute(q)
    state = None
except psycopg.Error as e:
    state = e.sqlstate
check("statements of one string are undone together", state == "22012" and k.execute("select count(*) from t where id = -1").fetchone() == (0,), state)

# a lock on the table: the result waits for it and comes once
locker = connect()
locker.execute("begin")
locker.execute("lock table t in access exclusive mode")
out = []
th = threading.Thread(target=lambda: out.append(connect().execute("select id from t").fetchall()))
th.start()
time.sleep(0.5)
check("a result waits for the lock on its table", not out)
locker.execute("delete from t where id <= 10")
locker.execute("commit")
th.join(10)
check("and then comes once", out and len(out[0]) == 49990 and len(set(out[0])) == 49990, [len(x) for x in out])
k.execute("insert into t select g, repeat('x', 200) from generate_series(1, 10) g")


class Raw:
    """A client that says itself when it reads"""

    def __init__(self):
        self.s = socket.create_connection(("127.0.0.1", PORT))
        p = b"user\0postgres\0database\0postgres\0\0"
        self.s.sendall(struct.pack("!ii", len(p) + 8, 196608) + p)
        self.buf = b""
        self.pid = None
        self.until(b"Z")

    def send(self, *messages):
        self.s.sendall(b"".join(t + struct.pack("!i", len(p) + 4) + p for t, p in messages))

    def message(self):
        while len(self.buf) < 5 or len(self.buf) < 1 + struct.unpack("!i", self.buf[1:5])[0]:
            b = self.s.recv(1 << 16)
            if not b:
                raise EOFError
            self.buf += b
        n = 1 + struct.unpack("!i", self.buf[1:5])[0]
        m, self.buf = self.buf[:n], self.buf[n:]
        if m[:1] == b"K":
            self.pid = struct.unpack("!i", m[5:9])[0]
        return m[:1], m[5:]

    def until(self, kind):
        seen = {}
        while True:
            t, p = self.message()
            seen.setdefault(t, []).append(p)
            if t == kind:
                return seen


# portals: some rows at a time, then the rest
r = Raw()
bind = (b"B", b"p\0\0" + struct.pack("!hhh", 0, 0, 0))
r.send((b"P", b"\0select id, v from t order by id\0\0\0"), bind)
got = []
for most in (3, 10000, 0):
    r.send((b"E", b"p\0" + struct.pack("!i", most)), (b"H", b""))
    m = r.until(b"s" if most else b"C")
    got.append(len(m[b"D"]))
r.send((b"S", b""))
r.until(b"Z")
check("a portal gives some rows at a time", got == [3, 10000, 39997], got)
r.send((b"Q", b"copy (select g from generate_series(1, 100000) g) to stdout\0"))
m = r.until(b"Z")
check("COPY TO STDOUT", (len(m.get(b"d", [])), len(m.get(b"c", [])), m[b"C"]) == (100000, 1, [b"COPY 100000\0"]), {k: len(v) for k, v in m.items()})
r.send((b"Q", b"select 1 where false; show work_mem; select g from generate_series(1, 5) g\0"))
m = r.until(b"Z")
check("tags", m[b"C"] == [b"SELECT 0\0", b"SHOW\0", b"SELECT 5\0"] and len(m[b"T"]) == 3, m[b"C"])

# a client that does not read holds up nobody, and can be ended
slow = Raw()
slow.send((b"Q", b"select v from t, generate_series(1, 1000)\0"))
time.sleep(1.5)
try:
    rss = int(open(f"/proc/{proc.pid}/statm").read().split()[1]) * 4096 >> 20
except FileNotFoundError:  # not Linux
    import psutil
    rss = psutil.Process(proc.pid).memory_info().rss >> 20
t0 = time.time()
k.execute("update t set v = v where id = 1")
k.execute("select count(*) from t")
check("others go on while a client does not read", time.time() - t0 < 1, time.time() - t0)
check("its rows do not pile up", rss < 400, f"{rss} MB")
other = Raw()
other.send((b"Q", b"select v from t, generate_series(1, 1000)\0"))
time.sleep(0.5)
k.execute("select pg_cancel_backend(%s)", (other.pid,))
m = other.until(b"Z")
check("one that does not read can be cancelled", any(b"57014" in e for e in m.get(b"E", [])), list(m))
other.s.close()
k.execute("select pg_terminate_backend(%s)", (slow.pid,))
t0 = time.time()
gone = False
while time.time() - t0 < 5 and not gone:
    k.execute("set lock_timeout = '200ms'")
    try:
        k.execute("alter table t add column c int")
        gone = True
    except psycopg.Error:
        pass
check("ending it frees its locks", gone)
k.execute("reset lock_timeout")

# what is committed stays so, whatever happens to its rows
other = Raw()
other.send((b"Q", b"update t set v = v || 'y' where id <= 50000 returning *\0"))
time.sleep(2)
k.execute("select pg_cancel_backend(%s)", (other.pid,))
time.sleep(0.3)
m = other.until(b"Z")
done = k.execute("select count(*) from t where v like '%y'").fetchone()[0]
check("RETURNING says what happened", (b"E" not in m, len(m.get(b"D", [])), done) == (True, 50000, 50000) or b"E" in m and done == 0, (list(m), done))
other.s.close()

# clients that go away in the middle
for i in range(20):
    c = Raw()
    c.send((b"Q", b"select v from t, generate_series(1, 1000)\0"))
    c.message()
    c.s.close()
t0 = time.time()
k.execute("alter table t drop column c")
check("clients that go away leave no locks", time.time() - t0 < 3, time.time() - t0)
if not os.path.isdir("/proc"):
    import psutil
    tmp = [f.path for f in psutil.Process(proc.pid).open_files()]
else:
    tmp = [os.readlink(f"/proc/{proc.pid}/fd/{f}") for f in os.listdir(f"/proc/{proc.pid}/fd") if os.path.lexists(f"/proc/{proc.pid}/fd/{f}")]
check("no temporary files stay open", not any("pgsql_tmp" in f for f in tmp), tmp)
check("the server is up", proc.poll() is None)
proc.terminate()
sys.exit(bad > 0)
