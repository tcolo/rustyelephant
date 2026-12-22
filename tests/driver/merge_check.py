#!/usr/bin/env python3
"""MERGE through the extended protocol, compared with a reference PostgreSQL
19, and under concurrency: sessions count events per key, some of them the
first of their key. No event may be lost.

  python3 tests/driver/merge_check.py 5433 5440
"""
import random, sys, threading
import psycopg


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


SETUP = ("drop table if exists stock; create table stock(id int primary key, n int, note text);"
         "insert into stock select g, g * 10, 'n' || g from generate_series(1, 20) g")
UPSERT = ("merge into stock t using (values (%s::int, %s::int)) v(id, n) on t.id = v.id when matched then update set n = t.n + v.n "
          "when not matched then insert values (v.id, v.n, 'new')")
Q = [
    (UPSERT, (1, 5)),
    (UPSERT + " returning merge_action(), t.*", (1, 5)),
    (UPSERT + " returning merge_action() as what, v.n, t.note", (50, 5)),
    ("merge into stock t using (select unnest(%s::int[]) as id) v on t.id = v.id when matched then delete when not matched then do nothing", ([1, 2, 3, 99],)),
    ("with m as (merge into stock t using (select unnest(%s::int[]) as id) v on t.id = v.id when matched then update set note = %s returning t.id, note) select * from m order by id", ([4, 5], "é")),
    ("merge into stock t using (values (%s::int)) v(id) on t.id = v.id when not matched by source and t.id > 10 then delete", (12,)),
    ("update stock set n = n + %s where id < 7 returning id, old.n as was, new.n, new.n - old.n", (3,)),
    (UPSERT + " returning old.n, new.n, old.id is null", (70, 5)),
    ("merge into stock t using (values (4), (4)) v(id) on t.id = v.id when matched then update set n = %s", (1,)),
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
        out.append(k.execute("select * from stock order by id").fetchall())
    return out


def stress(port, block):
    with connect(port) as k:
        k.execute(SETUP + "; truncate stock")
    done, errs, lock = [0], [], threading.Lock()

    def work(seed):
        rnd = random.Random(seed)
        with connect(port) as k:
            for _ in range(150):
                ids = sorted(rnd.sample(range(60), 3))
                while True:
                    try:
                        if block:
                            k.execute("begin")
                        k.execute("merge into stock t using (select unnest(%s::int[]) as id) v on t.id = v.id when matched then update set n = t.n + 1 when not matched then insert values (v.id, 1)", (ids,))
                        if block:
                            k.execute("commit")
                        with lock:
                            done[0] += 3
                        break
                    except psycopg.Error as e:
                        if block:
                            k.execute("rollback")
                        # as in PostgreSQL, another session may insert the key first
                        if e.sqlstate not in ("23505", "40P01"):
                            errs.append(e.sqlstate)
                            break

    ts = [threading.Thread(target=work, args=(i,)) for i in range(6)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as k:
        total, = k.execute("select sum(n) from stock").fetchone()
    return total == done[0] == 2700 and not errs, (done[0], total, errs[:3])


bad = 0
ref, new = (protocol(int(p)) for p in sys.argv[1:3])
for i, (a, b) in enumerate(zip(ref, new)):
    bad += a != b
    print("ok   " if a == b else "DIFF ", i, "" if a == b else f"\n   ref: {a}\n   new: {b}")
for block in (False, True):
    ok, what = stress(int(sys.argv[2]), block)
    bad += not ok
    print("ok   " if ok else "FAIL ", f"six sessions count, {'in blocks' if block else 'single statements'}: {what}")
for p in sys.argv[1:3]:
    with connect(int(p)) as k:
        k.execute("drop table if exists stock")
sys.exit(bad > 0)
