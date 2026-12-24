#!/usr/bin/env python3
"""Cancelling statements: cancel requests, and clients that go away.

  python3 tests/driver/cancel_check.py 5440
"""
import os, signal, subprocess, sys, threading, time
import psycopg

PORT = int(sys.argv[1])
bad = 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True)


def cancelled(k, q, after=0.4, params=None):
    """Run q, cancel it, and return its SQLSTATE and how long it took to end."""
    t0 = []
    timer = threading.Timer(after, lambda: (t0.append(time.time()), k.cancel()))
    timer.start()
    try:
        k.execute(q, params, prepare=params is not None)
        return "finished", 0
    except psycopg.Error as e:
        return e.sqlstate, time.time() - t0[0] if t0 else 0
    finally:
        timer.cancel()
        timer.join()


LONG = [
    ("generate_series", "select count(*) from generate_series(1, 1000000000000)"),
    ("numeric series", "select count(*) from generate_series(1::numeric, 1000000000000)"),
    ("infinite recursion", "with recursive t(n) as (select 1 union all select n + 1 from t) select count(*) from t"),
    ("cross join", "select count(*) from big a, big b, big c"),
    ("join with a condition", "select count(*) from big a join big b on a.id + b.id < 0 join big c on true"),
    ("correlated subquery", "select sum((select count(*) from big b where b.v + a.v < 0)) from big a, generate_series(1, 1000)"),
    ("window frames", "select sum(s) from (select sum(id) over (order by id rows between 9000 preceding and 9000 following exclude current row) s from big, generate_series(1, 5)) x"),
    ("sort on disk", "select count(*) from (select a.id from big a, big b order by a.v + b.id, a.id offset 0) s"),
    ("hash aggregate on disk", "select count(*) from (select a.id * 10000 + b.id, count(*) from big a, big b group by 1) s"),
    ("insert", "insert into sink select a.id from big a, big b where a.id + b.id > 0"),
]
setup = connect()
for q in ("drop table if exists big", "drop table if exists sink", "drop table if exists acct",
          "create table big(id int primary key, v int)", "insert into big select g, 0 from generate_series(1, 10000) g",
          "create table sink(a int)", "create table acct(id int primary key, bal int)", "insert into acct values (1, 100), (2, 100)"):
    setup.execute(q)

k = connect()
for name, q in LONG:
    state, took = cancelled(k, q)
    check(f"cancel: {name}", state == "57014" and took < 1, (state, round(took, 1)))
check("cancel: extended protocol", cancelled(k, LONG[3][1] + " where a.id > %s", params=(0,))[0] == "57014")
check("the session goes on", k.execute("select 1").fetchone() == (1,))
check("a cancelled insert leaves nothing", k.execute("select count(*) from sink").fetchone() == (0,))
state, _ = cancelled(k, "update big set v = v + (select count(*) from generate_series(1, 20000) g where g < id)")
check("a cancelled update leaves nothing", state == "57014" and k.execute("select sum(v) from big").fetchone() == (0,), state)
k.cancel()
time.sleep(0.2)
check("a cancel while idle is ignored", k.execute("select count(*) from big").fetchone() == (10000,))
k.execute("begin")
k.execute("update acct set bal = 0 where id = 1")
state, _ = cancelled(k, LONG[3][1])
try:
    k.execute("select 1")
    after = "ok"
except psycopg.Error as e:
    after = e.sqlstate
k.execute("rollback")
check("in a transaction block", (state, after) == ("57014", "25P02") and k.execute("select bal from acct where id=1").fetchone() == (100,), (state, after))

# waiting for a row lock
h = connect()
h.execute("begin")
h.execute("update acct set bal = 1 where id = 1")
state, took = cancelled(k, "update acct set bal = 2 where id = 1")
check("cancel: lock wait", state == "57014" and took < 1, (state, took))
h.execute("rollback")


def gone(name, sql, sig=signal.SIGKILL):
    """A client holding a row lock disappears in the middle of a statement:
    the lock must be released soon."""
    p = subprocess.Popen(["psql", "-X", "-h", "127.0.0.1", "-p", str(PORT), "-U", "postgres", "-d", "postgres"],
                         stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, text=True)
    p.stdin.write(f"begin;\nupdate acct set bal = -1 where id = 2;\n{sql};\n")
    p.stdin.flush()
    time.sleep(0.6)
    os.kill(p.pid, sig)
    p.wait()
    t = time.time()
    done = threading.Event()

    def other():
        with connect() as c:
            c.execute("update acct set bal = bal + 1 where id = 2")
        done.set()
    threading.Thread(target=other, daemon=True).start()
    ok = done.wait(5)
    check(f"client killed: {name}", ok and time.time() - t < 2, "its transaction is still open")


for name, q in LONG[:4]:
    gone(name, q)
h.execute("begin")
h.execute("update acct set bal = 1 where id = 1")
gone("waiting for a lock", "update acct set bal = 3 where id = 1")
h.execute("rollback")
check("only finished updates count", k.execute("select id, bal from acct order by id").fetchall() == [(1, 100), (2, 105)], k.execute("select * from acct").fetchall())
for t in ("big", "sink", "acct"):
    k.execute(f"drop table {t}")
sys.exit(bool(bad))
