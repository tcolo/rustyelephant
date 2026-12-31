#!/usr/bin/env python3
"""Connections: many at once, clients that vanish, do not read, or come and
go, and what the server has left of them. It must run on this computer.

  python3 tests/driver/connection_check.py OXIDE_PORT
"""
import os, socket, sys, threading, time
import psutil, psycopg

PORT = int(sys.argv[1])
bad = 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect(**kw):
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True, **kw)


def until(f, seconds=10):
    end = time.time() + seconds
    while time.time() < end:
        if f():
            return True
        time.sleep(0.05)
    return False


def server():
    for c in psutil.process_iter(["name"]):
        if "rustyelephant-server" in (c.info["name"] or "") and str(PORT) in c.cmdline():
            return c


p = server()
handles = lambda: p.num_handles() if os.name == "nt" else p.num_fds()
m = connect()
active = lambda what: m.execute("SELECT count(*) FROM pg_stat_activity WHERE query LIKE %s AND pid <> pg_backend_pid() AND state = 'active'", (f"%{what}%",)).fetchone()[0]
time.sleep(0.5)
before = (p.num_threads(), handles()) if p else None

cs = [connect() for _ in range(200)]
check("200 connections answer", all(c.execute("SELECT %s::int + 1", (i,)).fetchone() == (i + 1,) for i, c in enumerate(cs)))
[c.close() for c in cs]
for _ in range(300):
    with connect() as c:
        c.execute("SELECT 1")
if p:
    check("nothing is left of 500 clients", until(lambda: p.num_threads() <= before[0] + 3 and handles() <= before[1] + 20), (before, p.num_threads(), handles()))

# a client that is gone does not keep its statement
x = connect()
x.pgconn.send_query(b"SELECT pg_sleep(60), 'vanishes'")
x.pgconn.flush()
check("it runs", until(lambda: active("vanishes") == 1))
s = socket.socket(fileno=os.dup(x.fileno())) if os.name != "nt" else None
if s:
    s.shutdown(socket.SHUT_RDWR)
    s.close()
    check("the statement of a client that is gone ends", until(lambda: active("vanishes") == 0))
else:
    m.execute("SELECT pg_terminate_backend(%s)", (x.info.backend_pid,))

# clients that do not read what they asked for
MUCH = b"SELECT repeat('x', 1000) AS unread FROM generate_series(1, 1000000)"


def silent():
    y = connect()
    y.pgconn.send_query(MUCH)
    y.pgconn.flush()
    until(lambda: active("unread") == 1)
    time.sleep(0.5)
    return y


rss = p.memory_info().rss if p else 0
y = silent()
if p:
    check("its rows do not pile up", p.memory_info().rss - rss < 50 << 20, p.memory_info().rss - rss)
check("others go on", m.execute("SELECT 1").fetchone() == (1,))
y.cancel()
got = []
while r := y.pgconn.get_result():
    got.append(r.error_message)
check("it can be cancelled", b"canceling statement due to user request" in got[-1], got)
check("and goes on", y.execute("SELECT 2").fetchone() == (2,))
z = silent()
check("it can be terminated", m.execute("SELECT pg_terminate_backend(%s, 5000)", (z.info.backend_pid,)).fetchone() == (True,))
check("and is gone", until(lambda: active("unread") == 0))

# statements in one go, the answers in the order of the statements, and
# before the next one is over
raw = socket.create_connection(("127.0.0.1", PORT))
raw.settimeout(10)
msg = lambda t, b: t + (len(b) + 4).to_bytes(4, "big") + b
start = b"\0\3\0\0user\0postgres\0database\0postgres\0\0"
raw.sendall((len(start) + 4).to_bytes(4, "big") + start)


def ready():
    b = b""
    while not b.endswith(b"Z\0\0\0\5I"):
        b += raw.recv(65536)
    return b


ready()
t = time.time()
raw.sendall(msg(b"Q", b"SELECT 'first'\0") + msg(b"Q", b"SELECT pg_sleep(1), 'second'\0"))
b = ready()
check("the first answer does not wait for the second", b"first" in b and b"second" not in b and time.time() - t < 0.8, (b, time.time() - t))
check("the second one", b"second" in ready())
raw.close()

# many who write at the same time: each commit is there at once for others
m.execute("DROP TABLE IF EXISTS cc; CREATE TABLE cc (id int PRIMARY KEY, n int); INSERT INTO cc SELECT g, 0 FROM generate_series(1, 8) g; DROP TABLE IF EXISTS cl; CREATE TABLE cl (id int, n int)")
wrong = []


def work(i):
    with connect() as a, connect() as b:
        for n in range(1, 101):
            a.execute("UPDATE cc SET n = %s WHERE id = %s", (n, i))
            with a.transaction():
                a.execute("INSERT INTO cl VALUES (%s, %s)", (i, n))
                a.execute("UPDATE cc SET n = n WHERE id = %s", (i,))
            if b.execute("SELECT n, (SELECT count(*) FROM cl WHERE cl.id = cc.id) FROM cc WHERE id = %s", (i,)).fetchone() != (n, n):
                wrong.append((i, n))


ts = [threading.Thread(target=work, args=(i,)) for i in range(1, 9)]
[t.start() for t in ts]
[t.join() for t in ts]
check("commits at the same time are seen when they are done", not wrong and m.execute("SELECT count(*) FROM cl").fetchone() == (800,), wrong[:3])
m.execute("DROP TABLE cc, cl")
print("all ok" if not bad else f"{bad} failed")
sys.exit(bad > 0)
