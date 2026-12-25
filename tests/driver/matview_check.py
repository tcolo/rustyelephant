"""Materialized views while others read and write: who waits for whom, what a
reader sees during a refresh, and what is left after a restart or a crash.

usage: python3 matview_check.py REFERENCE_PORT PORT SERVER_BINARY
"""
import os, signal, subprocess, sys, tempfile, threading, time
import psycopg

REF, OURS, BIN = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
bad = 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


SETUP = """
drop table if exists mvc_t cascade;
create table mvc_t (id int primary key, k int, n int);
insert into mvc_t select g, g % 10, 1 from generate_series(1, 1000) g;
create materialized view mvc as select k, sum(n) as total, count(*) as rows from mvc_t group by k;
create unique index mvc_k on mvc (k);
"""


def waits(port, held, tried):
    """Does the statement wait for a transaction that ran the other?"""
    a, b = connect(port), connect(port)
    try:
        a.execute("begin")
        a.execute(held)
        b.execute("set lock_timeout = '200ms'")
        try:
            b.execute("begin")
            b.execute(tried)
            return "no"
        except psycopg.Error as e:
            return e.sqlstate
    finally:
        a.close(), b.close()


def scenario(port):
    out = {}
    c = connect(port)
    c.execute("set client_min_messages = error")
    c.execute(SETUP)
    plain, concurrently = "refresh materialized view mvc", "refresh materialized view concurrently mvc"
    c.execute("update mvc_t set n = 2 where id <= 10")
    read, write = "select * from mvc where k = 1", "update mvc_t set n = 3 where id = 11"
    for a, b in [(plain, read), (concurrently, read), (read, plain), (read, concurrently), (concurrently, concurrently), (concurrently, plain), (plain, write), (write, plain), (concurrently, "create index on mvc (total)"), (concurrently, "analyze mvc"), (concurrently, "drop materialized view mvc"), (concurrently, "select * from mvc_t limit 1"), (concurrently, "alter table mvc_t add column x int")]:
        out[f"{a} / {b}"] = waits(port, a, b)
    # what a transaction with an old snapshot sees
    old = connect(port)
    old.execute("begin isolation level repeatable read")
    first = old.execute("select sum(total) from mvc").fetchone()
    c.execute(concurrently)
    out["an old snapshot after a concurrent refresh"] = (first, old.execute("select sum(total) from mvc").fetchone(), c.execute("select sum(total) from mvc").fetchone())
    old.close()
    # a new query while a refresh is not committed
    r = connect(port)
    c.execute("update mvc_t set n = 5 where id <= 20")
    r.execute("begin")
    r.execute(concurrently)
    out["others before it commits"] = (c.execute("select sum(total) from mvc").fetchone(), r.execute("select sum(total) from mvc").fetchone())
    r.execute("commit")
    out["and after"] = c.execute("select sum(total) from mvc").fetchone()
    # cancelled
    r.execute("begin")
    r.execute("set local statement_timeout = '100ms'")
    c.execute("create materialized view mvc_slow as select pg_sleep(k)::text from mvc_t where k = 1 with no data")
    try:
        r.execute("refresh materialized view mvc_slow")
        out["cancel"] = "no"
    except psycopg.Error as e:
        out["cancel"] = e.sqlstate
    r.execute("rollback")
    out["still empty"] = c.execute("select relispopulated from pg_class where relname = 'mvc_slow'").fetchone()
    # prepared statements follow a refresh, and a new definition
    q = "select total from mvc where k = %s"
    out["prepared"] = [c.execute(q, (3,), prepare=True).fetchone()]
    c.execute("update mvc_t set n = 7 where k = 3")
    c.execute(plain)
    out["prepared"].append(c.execute(q, (3,), prepare=True).fetchone())
    c.execute("refresh materialized view mvc with no data")
    try:
        c.execute(q, (3,), prepare=True)
        out["prepared"].append("read")
    except psycopg.Error as e:
        out["prepared"].append(e.sqlstate)
    c.execute("drop table mvc_t cascade")
    return out


ref, ours = scenario(REF), scenario(OURS)
for k in ref:
    check(k, ref[k] == ours[k], f"PostgreSQL {ref[k]}, here {ours[k]}")

# ---- readers all the time: each sees one whole refresh, never half of one
c = connect(OURS)
c.execute(SETUP)
stop, seen, errors = threading.Event(), [0], []


def reader(i):
    d = connect(OURS)
    if i % 2:
        d.execute("set enable_seqscan = off")
    while not stop.is_set():
        try:
            r = d.execute("select count(*), min(total), max(total), sum(rows) from mvc" + (" where k >= 0" if i % 2 else "")).fetchone()
            if r[0] != 10 or r[1] != r[2] or r[3] != 1000:
                errors.append(r)
            seen[0] += 1
        except psycopg.Error as e:
            errors.append(str(e))


threads = [threading.Thread(target=reader, args=(i,)) for i in range(4)]
[t.start() for t in threads]
w = connect(OURS)
for i in range(60):
    w.execute("update mvc_t set n = %s", (i,))
    w.execute("refresh materialized view " + ("concurrently " if i % 3 else "") + "mvc")
stop.set()
[t.join() for t in threads]
check(f"{seen[0]} reads during 60 refreshes see whole ones", not errors and seen[0] > 20, errors[:3])
check("the last one is there", w.execute("select distinct total from mvc").fetchall() == [(5900,)])
c.execute("drop table mvc_t cascade")

# ---- what is left after a restart, and after a crash in a refresh
data, port = tempfile.mkdtemp(), 5478


def start():
    p = subprocess.Popen([BIN, "-p", str(port), "-D", data], stderr=open("/tmp/matview.log", "a"))
    for _ in range(100):
        try:
            connect(port).close()
            return p
        except psycopg.OperationalError:
            time.sleep(0.05)
    sys.exit("the server does not start")


p = start()
state = "select relname, relispopulated, pg_get_viewdef(oid) from pg_class where relkind = 'm' order by 1"
rows = "select * from mvc order by k"
c = connect(port)
c.execute(SETUP)
c.execute("create materialized view mvc_empty as select * from mvc with no data; create materialized view mvc_gone as select 1; drop materialized view mvc_gone")
c.execute("update mvc_t set n = 4")
c.execute("refresh materialized view concurrently mvc")
before = (c.execute(state).fetchall(), c.execute(rows).fetchall())
c.close()
p.send_signal(signal.SIGINT)
p.wait()
p = start()
c = connect(port)
check("after a restart", (c.execute(state).fetchall(), c.execute(rows).fetchall()) == before)
c.execute("begin")
c.execute("update mvc_t set n = 9")
c.execute("refresh materialized view mvc")
c.execute("refresh materialized view mvc_empty")
os.kill(p.pid, signal.SIGKILL)
p.wait()
p = start()
c = connect(port)
check("after a crash before the commit", (c.execute(state).fetchall(), c.execute(rows).fetchall()) == before)
c.execute("update mvc_t set n = 9")
c.execute("refresh materialized view mvc")
c.execute("refresh materialized view mvc_empty")
after = (c.execute(state).fetchall(), c.execute(rows).fetchall())
os.kill(p.pid, signal.SIGKILL)
p.wait()
p = start()
c = connect(port)
check("after a crash after the commit", (c.execute(state).fetchall(), c.execute(rows).fetchall()) == after and after != before and all(r[1] for r in after[0]))
c.execute("set enable_seqscan = off")
check("the index has the new rows", c.execute("select total from mvc where k = 4").fetchone() == (900,))
c.execute("refresh materialized view concurrently mvc")
p.kill()
print("failures:", bad)
sys.exit(bad > 0)
