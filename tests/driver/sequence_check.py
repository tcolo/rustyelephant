#!/usr/bin/env python3
"""Sequences through psycopg: currval/lastval are per session, nextval from
concurrent sessions hands out each value once, setval and identity columns
with parameters, compared between two servers:
  python3 sequence_check.py REF_PORT TEST_PORT"""
import sys, threading, psycopg


def connect(port):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)


def run(port):
    out = []

    def step(f):
        try:
            out.append(f())
        except Exception as e:
            out.append(("error", type(e).__name__, str(e).split("\n")[0]))

    with connect(port) as a, connect(port) as b:
        a.execute("drop table if exists dsq")
        a.execute("drop sequence if exists dseq")
        a.execute("create sequence dseq")
        step(lambda: a.execute("select nextval('dseq')").fetchone())
        # the other session has no currval yet, and its nextval moves on
        step(lambda: b.execute("select currval('dseq')").fetchone())
        step(lambda: b.execute("select nextval('dseq'), currval('dseq'), lastval()").fetchone())
        step(lambda: a.execute("select currval('dseq'), lastval()").fetchone())
        # a failed transaction keeps the values it took
        def rolled_back():
            with a.transaction():
                a.execute("select nextval('dseq')")
                raise psycopg.Rollback()
        step(rolled_back)
        step(lambda: b.execute("select nextval('dseq')").fetchone())
        step(lambda: a.execute("select setval('dseq', %s, %s)", (100, False)).fetchone())
        step(lambda: b.execute("select nextval('dseq')").fetchone())
        # parameters bound as regclass
        step(lambda: a.execute("select nextval(%s::regclass)", ("dseq",)).fetchone())
        step(lambda: a.execute("select nextval(%s)", ("nosuch",)).fetchone())

        # identity column with parameters
        a.execute("create table dsq (id int generated always as identity (start 10 increment 10), v text)")
        step(lambda: a.execute("insert into dsq (v) values (%s), (%s) returning id", ("x", "y")).fetchall())
        step(lambda: a.execute("insert into dsq (id, v) values (%s, %s)", (1, "z")).fetchall())
        step(lambda: a.execute("insert into dsq (id, v) overriding system value values (%s, %s) returning id", (1, "z")).fetchall())

    # concurrent nextval: every value once
    values = []
    lock = threading.Lock()

    def worker():
        with connect(port) as c:
            got = [c.execute("select nextval('dseq')").fetchone()[0] for _ in range(100)]
        with lock:
            values.extend(got)

    with connect(port) as c:
        c.execute("select setval('dseq', 1000)")
    ts = [threading.Thread(target=worker) for _ in range(4)]
    for t in ts:
        t.start()
    for t in ts:
        t.join()
    out.append(("concurrent", len(values), len(set(values)), min(values), max(values)))
    with connect(port) as c:
        c.execute("drop table dsq")
        c.execute("drop sequence dseq")
    return out


ref, test = run(int(sys.argv[1])), run(int(sys.argv[2]))
same = 0
for i, (r, t) in enumerate(zip(ref, test)):
    if r == t:
        same += 1
    else:
        print(f"step {i}: reference {r!r}\n        rustyelephant {t!r}")
print(f"{same}/{len(ref)} checks identical")
sys.exit(0 if same == len(ref) == len(test) else 1)
