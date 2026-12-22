#!/usr/bin/env python3
"""SQL functions and procedures through the extended protocol, compared with
a reference PostgreSQL 19; then, on the second server only, functions that
write under concurrency (no change may be lost).

  python3 tests/driver/function_check.py 5433 5440
"""
import random, sys, threading
import psycopg


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


DROP = "drop table if exists acct cascade; drop function if exists credit, transfer, rich, pair, anyof; drop procedure if exists open_acct, two"
SETUP = DROP + """;
create table acct(id int primary key, bal bigint not null, note text);
insert into acct select g, 1000, 'n' || g from generate_series(1, 20) g;
create function credit(acct_id int, amount bigint default 1) returns bigint language sql as 'update acct set bal = bal + amount where id = acct_id returning bal';
create function transfer(src int, dst int, amount bigint) returns void language sql as
  'update acct set bal = bal - amount where id = least(src, dst) and src < dst; select credit(dst, amount); update acct set bal = bal - amount where id = src and src > dst';
create function rich(floor bigint) returns setof acct language sql stable as 'select * from acct where bal > floor order by id';
create function pair(i int, out a int, out b text) language sql as $$ select i, 'x' || i $$;
create function anyof(anyelement, anyelement) returns anyarray language sql as 'select array[$1, $2]';
create procedure open_acct(id int, note text default 'new') language sql as 'insert into acct values (id, 0, note)';
create procedure two(inout a int, out b text) language sql as $$ select a + 1, 'é' $$
"""
Q = [
    ("select credit(%s)", (1,)),
    ("select credit(%s, %s), credit(acct_id => %s, amount => 5)", (1, 7, 2)),
    ("select * from rich(%s)", (1000,)),
    ("select r.id, r.bal from rich(%s) r where r.id = %s", (0, 3)),
    ("select * from pair(%s)", (4,)),
    ("select pair(%s)", (4,)),
    ("select anyof(%s::int, 2), anyof(%s::text, 'b')", (1, "é")),
    ("select anyof(%s, %s)", (1, 2)),
    ("select count(transfer(%s, %s, %s))", (1, 2, 10)),
    ("call open_acct(%s)", (30,)),
    ("call open_acct(%s, note => %s)", (31, "é")),
    ("call open_acct(%s)", (30,)),
    ("call two(%s, null)", (1,)),
    ("select credit(null), credit(99)", ()),
    ("select credit(%s::text)", ("1",)),
    ("select count(credit(id)) from acct where id < %s", (6,)),
]


def tag(s):
    # pgwire counts the rows of every statement that returns some
    return "CALL" if s.startswith("CALL") else s


def protocol(port):
    out = []
    with connect(port) as k:
        k.execute(SETUP)
        for binary in (False, True):
            for q, args in Q:
                cur = k.cursor(binary=binary)
                try:
                    # the third time as a named prepared statement
                    for _ in range(2):
                        cur.execute(q, args, prepare=True)
                    out.append(([(d.name, d.type_code) for d in cur.description or []] if "rich(%s)" not in q[:15] else None, cur.fetchall() if cur.description else None, cur.rowcount, tag(cur.statusmessage)))
                except psycopg.Error as e:
                    out.append((e.sqlstate, e.diag.message_primary, e.diag.message_detail))
                except Exception as e:
                    # psycopg cannot read this type in binary
                    out.append(repr(e))
        out.append(k.execute("select * from acct order by id").fetchall())
    return out


def stress(port, block):
    with connect(port) as k:
        k.execute(SETUP)
        before, = k.execute("select sum(bal) from acct").fetchone()
    done, errs, lock = [0], [], threading.Lock()

    def work(seed):
        rnd = random.Random(seed)
        with connect(port) as k:
            for n in range(150):
                a, b = rnd.sample(range(1, 11), 2)
                while True:
                    try:
                        if block:
                            k.execute("begin")
                        k.execute("select transfer(%s, %s, 3)", (a, b))
                        k.execute("select credit(%s)", (rnd.randint(11, 20),))
                        if block:
                            k.execute("commit")
                        with lock:
                            done[0] += 1
                        break
                    except psycopg.Error as e:
                        if block:
                            k.execute("rollback")
                        # a deadlock is reported, and the transaction run again
                        if e.sqlstate != "40P01":
                            errs.append((e.sqlstate, str(e)[:80]))
                            break

    ts = [threading.Thread(target=work, args=(i,)) for i in range(6)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as k:
        low, = k.execute("select sum(bal) from acct where id < 11").fetchone()
        total, = k.execute("select sum(bal) from acct").fetchone()
    return low == 10000 and total == before + done[0] and done[0] == 900 and not errs, (done[0], int(low), int(total), errs[:3])


bad = 0
ref, new = (protocol(int(p)) for p in sys.argv[1:3])
for i, (a, b) in enumerate(zip(ref, new)):
    bad += a != b
    print("ok   " if a == b else "DIFF ", i, "" if a == b else f"\n   ref: {a}\n   new: {b}")
for block in (False, True):
    ok, what = stress(int(sys.argv[2]), block)
    bad += not ok
    print("ok   " if ok else "FAIL ", f"six sessions transfer, {'in blocks' if block else 'single statements'}: {what}")
for p in sys.argv[1:3]:
    with connect(int(p)) as k:
        k.execute(DROP)
sys.exit(bad > 0)
