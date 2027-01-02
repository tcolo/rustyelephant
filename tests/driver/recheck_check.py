#!/usr/bin/env python3
"""UPDATE and DELETE at READ COMMITTED that meet rows changed by others
(EvalPlanQual). First, steps of two sessions whose results have to be those
of PostgreSQL. Then many sessions whose changes depend on what is in the row:
no change may be lost, none may be made to a row that no longer qualifies,
and the indexes have to say the same as the table.

usage: recheck_check.py REF OURS SEED [SECONDS]"""
import collections
import random
import sys
import threading
import time

import psycopg
from settled import settled, stuck

REF, NEW, seed = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
seconds = float(sys.argv[4]) if len(sys.argv) > 4 else 6


def connect(port):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)


SETUP = """drop table if exists q, other; drop function if exists q_trigger;
create table q (id int primary key, k int, n int, note text, twice int generated always as (n * 2) stored);
create index q_k on q (k); create index q_part on q (n) where k > 1; create unique index q_note on q (note);
insert into q values (1, 1, 10, 'a'), (2, 2, 20, 'b'), (3, 3, 30, 'c');
create table other (n int); insert into other values (20), (21), (30);
create function q_trigger() returns trigger language plpgsql as $$ begin
  if tg_op = 'DELETE' then if old.n > 1000 then return null; end if; return old; end if;
  new.note := new.note || '/' || old.n; return new; end $$;"""
TRIGGER = "create trigger t before update or delete on q for each row execute function q_trigger();"
FIRST = [
    "update q set n = n + 1 where id = 2",
    "update q set n = n + 100 where id = 2",
    "update q set k = 9 where id = 2",
    "update q set k = k + 1",
    "update q set note = note || 'x', n = n + 1 where id in (1, 2)",
    "update q set n = 21 where k >= 2",
    "delete from q where id = 2",
    "delete from q where id = 2; insert into q values (2, 2, 20, 'new')",
]
SECOND = [
    "update q set n = n + 5 where id = 2 returning old.n, new.*",
    "update q set n = n * 2 where k = 2 returning *",
    "update q set n = n + 7 where n < 50 returning id, n, twice",
    "update q set k = k + 10 where n between 15 and 25 returning *",
    "update q set note = note || '!' where k > 1 returning *",
    "update q set n = (select max(n) from other) + n where id = 2 returning *",
    "update q set n = 0 where n in (select n from other) returning *",
    "delete from q where id = 2 returning *",
    "delete from q where n = 20 returning *",
    "delete from q where k < 5 returning id, n, twice",
    "with u as (update q set n = n + 3 where k = 2 returning *) select id, n, twice from u",
]


def scenario(port, trigger, first, second, end):
    out = []
    with connect(port) as k, connect(port) as a, connect(port) as b:
        k.execute(SETUP)
        if trigger:
            k.execute(TRIGGER)
        a.execute("begin")
        b.execute("begin")
        a.execute(first)
        got = []

        def go():
            try:
                c = b.execute(second)
                got.append((c.statusmessage, sorted(map(str, c.fetchall())) if c.description else None))
            except psycopg.Error as e:
                got.append((e.sqlstate, str(e)))
        t = threading.Thread(target=go, daemon=True)
        t.start()
        out.append("ends" if settled(b, t, 0.02) else "waits")
        a.execute(end)
        t.join(10)
        if t.is_alive():
            raise stuck(b)
        out += got
        b.execute("commit" if got[0][0][:2] not in ("23", "40", "27") else "rollback")
        out.append(k.execute("select * from q order by id").fetchall())
        k.execute("set enable_seqscan = off")
        for w in ("k >= 0", "k > 1 and n >= 0", "note >= ''"):
            out.append(sorted(k.execute(f"select id from q where {w}").fetchall()))
    return out


def stress(port, trigger):
    """Each change says in `log` what it has done to a row"""
    with connect(port) as k:
        k.execute("drop table if exists w, log; drop function if exists w_trigger;"
                  "create table w (id int primary key, state int not null, n int not null, k int not null);"
                  "create index w_state on w (state); create index w_k on w (k, n);"
                  "create table log (id int, was int, now int, n int);"
                  "insert into w select g, 0, 0, g % 5 from generate_series(1, 40) g;"
                  "create function w_trigger() returns trigger language plpgsql as $$ begin if tg_op = 'DELETE' then return old; end if; new.k := (old.k + 1) % 5; return new; end $$;")
        if trigger:
            k.execute("create trigger t before update or delete on w for each row execute function w_trigger()")
    stop, seen, wrong = time.time() + seconds, collections.Counter(), []

    def work(i):
        r = random.Random(f"{seed}/{trigger}/{i}")
        with connect(port) as c:
            c.execute("set deadlock_timeout = '20ms'")
            while time.time() < stop:
                try:
                    with c.transaction():
                        for _ in range(r.randint(1, 3)):
                            s, lo = r.randint(0, 3), r.randint(1, 40)
                            where = r.choice([f"id = {lo}", f"state = {s}", f"k = {s}", f"id between {lo} and {lo + 3}", f"state = {s} and n % 2 = 0", "k = (select min(k) from w)"])
                            # only from the state that it asks for to the next one
                            rows = c.execute(f"update w set state = (state + 1) % 4, n = n + 1, k = (k + 1) % 5 where state = {s} and {where} returning id, old.state, new.state, new.n, old.n, old.k, new.k").fetchall()
                            for id, was, now, n, before, k0, k1 in rows:
                                if was != s or now != (s + 1) % 4 or n != before + 1 or k1 != (k0 + 1) % 5:
                                    wrong.append(("a row that did not qualify", id, was, now))
                                c.execute("insert into log values (%s, %s, %s, %s)", (id, was, now, n))
                            if r.random() < .15:
                                for id, n in c.execute(f"delete from w where id = {lo} and state = {s} returning id, n").fetchall():
                                    c.execute("insert into w values (%s, 0, %s, %s)", (id, n, id % 5))
                                    c.execute("insert into log values (%s, %s, 0, null)", (id, s))
                            if r.random() < .3:
                                time.sleep(r.random() * .002)
                        if r.random() < .1:
                            raise psycopg.Rollback()
                    seen["done"] += 1
                except psycopg.Error as e:
                    seen[e.sqlstate] += 1
                    if e.sqlstate not in ("40P01", "23505"):
                        wrong.append(str(e))
    ts = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(8)]
    [t.start() for t in ts]
    [t.join(seconds + 30) for t in ts]
    with connect(port) as k:
        if any(t.is_alive() for t in ts):
            return False, "sessions are stuck"
        # every step from one state to the next is in the log once
        lost = k.execute("select w.id, w.n, count(l.n) from w left join log l using (id) group by w.id, w.n having w.n <> count(l.n) or count(l.n) <> count(distinct l.n)").fetchall()
        rows = k.execute("select count(*), sum(state), sum(n) from w").fetchone()
        k.execute("set enable_seqscan = off")
        by_state = [0, 0, 0]
        for s in range(4):
            x = k.execute(f"select count(*), coalesce(sum(state), 0), coalesce(sum(n), 0) from w where state = {s}").fetchone()
            by_state = [p + q for p, q in zip(by_state, x)]
        by_k = k.execute("select count(*) from w where k >= 0").fetchone()[0]
        k.execute("drop table w, log")
    ok = not wrong and not lost and list(rows) == by_state and by_k == rows[0] == 40 and seen["done"] > 50 and rows[2] > 50
    return ok, f"{dict(seen)}, {rows[2]} changes, lost {lost[:3]}, wrong {wrong[:3]}, indexes {by_state == list(rows) and by_k == rows[0]}"


# PostgreSQL does otherwise: a new row with the key of a deleted one is another
# row there, and IN is checked again with the row of the subquery that it had
# joined, not with all of them
KNOWN = lambda first, second, end: end == "commit" and ("insert into q" in first or " in (select" in second)
bad = n = known = 0
for trigger in (False, True):
    for first in FIRST:
        for second in SECOND:
            for end in ("commit", "rollback"):
                n += 1
                a, b = (scenario(p, trigger, first, second, end) for p in (REF, NEW))
                if a != b and KNOWN(first, second, end):
                    known += 1
                elif a != b:
                    bad += 1
                    print("DIFF ", "with a trigger:" if trigger else "", first, "|", second, "|", end, *(f"\n   {x}\n   {y}" for x, y in zip(a, b) if x != y))
print(f"{n - bad - known} of {n} scenarios identical, {known} known differences")
for trigger in (False, True):
    for p in (REF, NEW):
        ok, what = stress(p, trigger)
        bad += not ok
        print("ok   " if ok else "FAIL ", p, "with a trigger" if trigger else "", what)
sys.exit(bad > 0)
