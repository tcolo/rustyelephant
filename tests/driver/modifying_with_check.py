#!/usr/bin/env python3
"""INSERT, UPDATE and DELETE in WITH: through the extended protocol, compared
with a reference PostgreSQL 19, and as a queue that several sessions move
rows out of at the same time; no row may be lost or moved twice.

  python3 tests/driver/modifying_with_check.py 5433 5440
"""
import sys, threading
import psycopg


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


SETUP = ("drop table if exists todo, done; create table todo(id int primary key, who text, n int);"
         "create table done(id int primary key, who text, n int);"
         "insert into todo select g, 'w' || g % 3, g from generate_series(1, 300) g")
Q = [
    ("with d as (delete from todo where id = %s returning *) insert into done select * from d returning id, who", (1,)),
    ("with d as (delete from todo where who = %s returning id, n) select count(*), sum(n), max(id) from d", ("w1",)),
    ("with i as (insert into done values (%s, %s, %s) returning id, who) select who, id from i", (1000, "x", 5)),
    ("with u as (update todo set n = n + %s where id < 10 returning id, n) select * from u order by id", (100,)),
    ("with u as (update todo set n = 0 where id = %s) select n from todo where id = %s", (2, 2)),
    ("with u as (update todo set n = %s where id = 3 returning n) delete from done", (1,)),
    ("with d as (delete from done) select 1 where %s", (False,)),
]


def protocol(port):
    out = []
    with connect(port) as k:
        k.execute(SETUP)
        for binary in (False, True):
            for q, args in Q:
                cur = k.cursor(binary=binary)
                try:
                    cur.execute(q, args)
                    out.append(([(d.name, d.type_code) for d in cur.description or []], cur.fetchall() if cur.description else None, cur.rowcount, cur.statusmessage))
                except psycopg.Error as e:
                    out.append((e.sqlstate, str(e).split("\n")[0]))
        out.append(k.execute("select count(*), sum(n) from todo").fetchall())
        out.append(k.execute("select * from done order by id").fetchall())
    return out


def queue(port, block):
    with connect(port) as k:
        k.execute(SETUP)
    moved, errs, lock = [], [], threading.Lock()

    def work(who):
        with connect(port) as k:
            for start in range(1, 301, 10):
                while True:
                    try:
                        if block:
                            k.execute("begin")
                        r = k.execute("with d as (delete from todo where id between %s and %s returning *), i as (insert into done select id, %s, n from d returning id) select id from i",
                                      (start, start + 9, who)).fetchall()
                        if block:
                            k.execute("commit")
                        with lock:
                            moved.extend(x[0] for x in r)
                        break
                    except psycopg.Error as e:
                        k.execute("rollback")
                        if e.sqlstate != "40P01":
                            errs.append(e.sqlstate)
                            break

    ts = [threading.Thread(target=work, args=(f"s{i}",)) for i in range(6)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as k:
        left, = k.execute("select count(*) from todo").fetchone()
        done = k.execute("select count(*), sum(n) from done").fetchone()
    return sorted(moved) == list(range(1, 301)) and left == 0 and done == (300, 45150) and not errs, (len(moved), left, done, errs[:3])


bad = 0
ref, new = (protocol(int(p)) for p in sys.argv[1:3])
for i, (a, b) in enumerate(zip(ref, new)):
    bad += a != b
    print("ok   " if a == b else "DIFF ", i, "" if a == b else f"\n   ref: {a}\n   new: {b}")
for block in (False, True):
    ok, what = queue(int(sys.argv[2]), block)
    bad += not ok
    print("ok   " if ok else "FAIL ", f"six sessions empty a queue, {'in blocks' if block else 'single statements'}: {what}")
for p in sys.argv[1:3]:
    with connect(int(p)) as k:
        k.execute("drop table if exists todo, done")
sys.exit(bad > 0)
