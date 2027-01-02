#!/usr/bin/env python3
"""Large objects against PostgreSQL: three sessions whose transactions are
interleaved at random open, read, write, seek, truncate, copy and unlink large
objects, with savepoints, both isolation levels and errors. (Each session
changes objects of its own only, since a change of the same page would wait.)

Then, in the server alone: sessions that write at the same time as others read,
where every object always holds one byte repeated; and what there is after a
restart and after a crash.

usage: large_object_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SERVER_BINARY [SEED] [STEPS]"""
import os
import random
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time

import psycopg

real, ours, binary = sys.argv[1:4]
seed = int(sys.argv[4]) if len(sys.argv) > 4 else 1
steps = int(sys.argv[5]) if len(sys.argv) > 5 else 2500
bad = 0


def connect(port):
    c = psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, prepare_threshold=None, connect_timeout=10)
    c.execute("set client_min_messages = error")
    return c


def run(c, q):
    try:
        cur = c.execute(q)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        return e.sqlstate, e.diag.message_primary, e.diag.message_detail, e.diag.message_hint


def differ():
    global bad
    rnd = random.Random(seed)
    pick = rnd.choice
    sessions = [[connect(p) for p in (real, ours)] for _ in range(3)]
    both = lambda s, q: [run(c, q) for c in sessions[s]]
    clean = "select count(lo_unlink(oid)) from pg_largeobject_metadata"
    for c in sessions[0]:
        run(c, clean)
    inside, points = [False] * 3, [0] * 3
    history = []

    def place():
        return pick([0, 1, 100, 2000, 2047, 2048, 2049, 4096, 5000, 10000, 70000, rnd.randint(0, 20000)])

    def data():
        n = pick([0, 1, 5, 100, 2047, 2048, 2049, 3000, 9000, 40000])
        return pick([f"convert_to(repeat('{pick('abcxyz')}', {n}), 'UTF8')", f"convert_to(left(repeat(md5('{rnd.randint(1, 99)}'), {n // 32 + 1}), {n}), 'UTF8')"])

    def step(s):
        mine = rnd.randint(1, 5) * 3 + s + 1000
        any_ = pick([mine, rnd.randint(1003, 1018)])
        fd = rnd.randint(0, 3)
        k = rnd.random()
        if not inside[s] and k < 0.5:
            inside[s], points[s] = True, 0
            return pick(["begin", "begin", "begin isolation level repeatable read", "begin read only"])
        if inside[s] and k < 0.07:
            inside[s] = False
            return pick(["commit", "commit", "commit", "rollback"])
        if inside[s] and k < 0.13:
            points[s] += 1
            return f"savepoint s{points[s]}"
        if points[s] and k < 0.19:
            to = rnd.randint(1, points[s])
            word = pick(["rollback to", "rollback to", "release"])
            points[s] = to if word != "release" else to - 1
            return f"{word} s{to}"
        return pick([
            lambda: f"select lo_create({mine})",
            lambda: f"select lo_from_bytea({mine}, {data()})",
            lambda: f"select lo_open({any_}, {pick([262144, 262144, 131072 if any_ == mine else 262144])})",
            lambda: f"select lo_open({mine}, {pick([131072, 393216, 393216, 0])})",
            lambda: f"select lo_open({mine}, 393216)",
            lambda: f"select lo_close({fd})",
            lambda: f"select length(d), md5(d) from (select loread({fd}, {pick([0, 1, 10, 2048, 5000, 100000, -1])}) d offset 0) x",
            lambda: f"select length(d), md5(d) from (select loread({fd}, 3000) d offset 0) x",
            lambda: f"select lowrite({fd}, {data()})",
            lambda: f"select lowrite({fd}, {data()})",
            lambda: f"select lo_lseek64({fd}, {pick([place(), -place()])}, {pick([0, 0, 1, 2, 2, 3])})",
            lambda: f"select lo_lseek({fd}, {place()}, 0)",
            lambda: f"select lo_tell({fd}), lo_tell64({fd})",
            lambda: f"select lo_truncate({fd}, {place()})",
            lambda: f"select lo_truncate64({fd}, {place()})",
            lambda: f"select lo_put({mine}, {place()}, {data()})",
            lambda: f"select lo_put({mine}, {place()}, {data()})",
            lambda: f"select length(d), md5(d) from (select lo_get({any_}) d offset 0) x",
            lambda: f"select length(d), md5(d) from (select lo_get({any_}, {place()}, {pick([0, 10, 2048, 9000, -1])}) d offset 0) x",
            lambda: f"select lo_unlink({mine})",
            lambda: f"comment on large object {mine} is {pick(['null', repr('c%d' % fd)])}",
            lambda: f"do $$ begin perform lo_put({mine}, {place()}, {data()}); raise exception 'undone'; exception when raise_exception then null; end $$",
            lambda: "select loid, pageno, length(data), md5(data) from pg_largeobject order by 1, 2",
            lambda: "select oid, lomowner, lomacl, obj_description(oid, 'pg_largeobject') from pg_largeobject_metadata order by 1",
        ])()

    for n in range(steps):
        s = rnd.randrange(3)
        q = step(s)
        history.append((s, q))
        a, b = both(s, q)
        if a != b:
            bad += 1
            print(f"DIFF seed {seed} step {n} session {s}: {q}\n  postgres      {str(a)[:600]}\n  rustyelephant {str(b)[:600]}")
            for h in history[-25:]:
                print("     ", h[0], h[1][:150])
            break
    for s in range(3):
        both(s, "rollback")
    for c in sessions[0]:
        run(c, clean)
    print(f"{len(history)} steps compared with seed {seed}")


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def alone():
    data, port = tempfile.mkdtemp(), 5487

    def start():
        p = subprocess.Popen([binary, "-p", str(port), "-D", data], stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                connect(port).close()
                return p
            except psycopg.OperationalError:
                time.sleep(0.05)
        sys.exit("the server does not start")

    server = start()
    SIZES = [1, 2048, 5000, 30000]
    wrong, counts = [], [0, 0]

    def state(c):
        return c.execute("select oid, length(d), md5(d) from (select oid, lo_get(oid) d from pg_largeobject_metadata offset 0) x order by 1").fetchall()

    try:
        with connect(port) as c:
            for i in range(1, 9):
                c.execute(f"select lo_from_bytea({i}, convert_to(repeat('a', 5000), 'UTF8'))")
        until = time.time() + 15
        done = [{} for _ in range(4)]  # (what each writer has committed)

        def write(w, server_dies=False):
            rnd = random.Random(seed * 100 + w)
            try:
                with connect(port) as c:
                    while time.time() < until or server_dies:
                        i, n, b = w * 2 + rnd.randint(1, 2), rnd.choice(SIZES), rnd.choice("abcdef")
                        c.execute("begin")
                        if rnd.random() < 0.2:
                            c.execute(f"select lo_unlink({i}), lo_from_bytea({i}, convert_to(repeat('{b}', {n}), 'UTF8'))")
                        else:
                            c.execute(f"select lo_truncate(lo_open({i}, 393216), {n})")
                            c.execute(f"select lo_put({i}, 0, convert_to(repeat('{b}', {n}), 'UTF8'))")
                        if rnd.random() < 0.2:
                            c.execute("rollback")
                            continue
                        done[w]["next"] = (i, n, b)
                        c.execute("commit")
                        done[w][i] = (n, b)
                        counts[0] += 1
            except psycopg.Error as e:
                if not server_dies:
                    wrong.append(f"writer: {e}")

        def read(r):
            rnd = random.Random(seed * 1000 + r)
            try:
                with connect(port) as c:
                    while time.time() < until:
                        i = rnd.randint(1, 8)
                        c.execute("begin isolation level repeatable read")
                        fd = c.execute(f"select lo_open({i}, 262144)").fetchone()[0]
                        parts = []
                        while (d := c.execute(f"select loread({fd}, 7000)").fetchone()[0]):
                            parts.append(d)
                        whole = b"".join(parts)
                        again = c.execute(f"select lo_get({i})").fetchone()[0]
                        c.execute("commit")
                        if len(set(whole)) != 1 or len(whole) not in SIZES or whole != again:
                            wrong.append((i, len(whole), set(whole), len(again)))
                        counts[1] += 1
            except psycopg.Error as e:
                wrong.append(f"reader: {e}")

        threads = [threading.Thread(target=write, args=(w,)) for w in range(4)] + [threading.Thread(target=read, args=(r,)) for r in range(3)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        check(f"no reader sees a mixture ({counts[0]} changes, {counts[1]} reads)", not wrong, wrong[:3])
        with connect(port) as c:
            c.execute("comment on large object 1 is 'one'; grant select on large object 1 to public; vacuum")
            before = state(c)
            rest = "select oid, lomowner, lomacl::text, obj_description(oid, 'pg_largeobject') from pg_largeobject_metadata order by 1"
            others = c.execute(rest).fetchall()
        server.send_signal(signal.SIGTERM)
        server.wait(timeout=30)
        server = start()
        with connect(port) as c:
            check("a restart keeps them", state(c) == before, "")
            check("with their owners, rights and comments", c.execute(rest).fetchall() == others, others)
        threads = [threading.Thread(target=write, args=(w, True)) for w in range(4)]
        [t.start() for t in threads]
        time.sleep(4)
        server.kill()
        server.wait()
        [t.join() for t in threads]
        server = start()
        with connect(port) as c:
            lost = []
            for w in done:
                last = w.pop("next", None)
                for i, (n, b) in w.items():
                    d = c.execute(f"select lo_get({i})").fetchone()[0]
                    # (the commit that the crash met may be there or not)
                    allowed = [b.encode() * n] + ([last[2].encode() * last[1]] if last and last[0] == i else [])
                    if d not in allowed:
                        lost.append((i, n, b, len(d), set(d)))
            check("a crash loses nothing that was committed", not lost, lost)
            check("and they can be changed again", c.execute("select count(lo_unlink(oid)) from pg_largeobject_metadata").fetchone()[0] == 8 and state(c) == [])
            check("nothing is left of them", c.execute("select count(*) from pg_largeobject").fetchone()[0] == 0)
    finally:
        server.kill()
        server.wait()
        shutil.rmtree(data, ignore_errors=True)


differ()
alone()
sys.exit(1 if bad else 0)
