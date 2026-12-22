#!/usr/bin/env python3
"""Concurrent single statements outside transaction blocks, as drivers send
them (simple and extended protocol): none may fail or get lost, as at
PostgreSQL's read committed level.

  python3 tests/driver/concurrent_dml_check.py 5440
"""
import collections, sys, threading
import psycopg

PORT = int(sys.argv[1])
bad = 0


def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True)


def run(works):
    """Each work is (statement of i, times); returns the SQLSTATEs."""
    res, gate = collections.Counter(), threading.Barrier(len(works))

    def go(sql, times, extended):
        with connect() as k:
            gate.wait()
            for i in range(times):
                try:
                    if extended:
                        k.execute(sql(i), prepare=i % 2 == 0)
                    else:
                        with psycopg.ClientCursor(k) as c:
                            c.execute(sql(i))
                    res["ok"] += 1
                except psycopg.Error as e:
                    res[e.sqlstate] += 1
    ts = [threading.Thread(target=go, args=w) for w in works]
    [t.start() for t in ts]
    [t.join(120) for t in ts]
    return dict(res)


def check(name, ok, got):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- got {got}", flush=True)


k = connect()
for name, ext in (("simple", False), ("extended", True)):
    k.execute("drop table if exists cd")
    k.execute("create table cd(id int primary key, n int)")
    k.execute("insert into cd values (1, 0), (2, 0)")
    r = run([(lambda i: "update cd set n = n + 1 where id = 1", 100, ext)] * 6)
    n = k.execute("select n from cd where id = 1").fetchone()[0]
    check(f"{name}: updates of one row", r == {"ok": 600} and n == 600, (r, n))
    r = run([(lambda i: "update cd set n = n + 1", 50, ext)] * 4)
    check(f"{name}: updates of all rows", r == {"ok": 200} and k.execute("select sum(n) from cd").fetchone()[0] == 1000, r)
    r = run([(lambda i, w=w: f"insert into cd values ({100 + w * 1000 + i}, 0)", 60, ext) for w in range(4)]
            + [(lambda i: f"alter table cd add column if not exists c{i} int default {i}", 6, ext), (lambda i: f"create index if not exists cd_i{i} on cd (n, id)", 4, ext)])
    n = k.execute("select count(*) from cd").fetchone()[0]
    c = k.execute("select count(c5) from cd").fetchone()[0]
    check(f"{name}: inserts during ALTER TABLE and CREATE INDEX", r == {"ok": 250} and (n, c) == (242, 242), (r, n, c))
k.execute("drop table cd")
sys.exit(bool(bad))
