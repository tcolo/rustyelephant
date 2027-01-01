#!/usr/bin/env python3
"""ALTER TABLE ... VALIDATE CONSTRAINT lets others write the table meanwhile.
They also try rows that are wrong: none of those may be in the table once the
constraint counts as validated.

usage: validate_race.py PORT SEED [ROUNDS]"""
import collections
import random
import sys
import threading
import time

import psycopg

port, seed = sys.argv[1:3]
rounds = int(sys.argv[3]) if len(sys.argv) > 3 else 40
CONSTRAINTS = {
    "fk": ("foreign key (a_id) references va (i)", "a_id not in (select i from va)"),
    "ck": ("check (n > 0)", "n <= 0"),
}
MAY_FAIL = ("23503", "23514", "40001", "40P01")
seen, wrong, unexpected = collections.Counter(), [], []


def connect():
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)


def writer(rnd, stop):
    with connect() as c:
        while not stop.is_set():
            try:
                with c.transaction():
                    for _ in range(rnd.randint(1, 3)):
                        v = rnd.randint(0, 9) if rnd.random() < .97 else 99
                        q = rnd.random()
                        if q < .5:
                            c.execute("insert into vb (a_id, n) values (%s, %s)", (v, rnd.randint(1, 100) if rnd.random() < .97 else -1))
                        elif q < .8:
                            c.execute("update vb set a_id = %s where id = %s", (v, rnd.randint(1, 2000)))
                        else:
                            c.execute("delete from va where i = %s", (rnd.randint(0, 9),))
                        time.sleep(rnd.random() * .002)
                seen["commit"] += 1
            except psycopg.Error as e:
                seen[e.sqlstate] += 1
                if e.sqlstate not in MAY_FAIL:
                    unexpected.append(str(e))


k = connect()
for n in range(rounds):
    k.execute("""drop table if exists vb, va;
        create table va (i int primary key);
        create table vb (id serial primary key, a_id int, n int);
        insert into va select generate_series(0, 9);
        insert into vb (a_id, n) select g % 10, g from generate_series(1, 2000) g""")
    stop = threading.Event()
    threads = [threading.Thread(target=writer, args=(random.Random(f"{seed}/{n}/{i}"), stop)) for i in range(4)]
    for t in threads:
        t.start()
    time.sleep(.03)
    try:
        for name, (what, bad) in CONSTRAINTS.items():
            for q in (f"alter table vb add constraint {name} {what} not valid", f"alter table vb validate constraint {name}"):
                for _ in range(50):
                    try:
                        k.execute(q)
                        break
                    except psycopg.Error as e:
                        if e.sqlstate not in MAY_FAIL:
                            raise
                        seen["alter " + e.sqlstate] += 1
                    # (the rows that were wrong before the constraint came)
                    try:
                        k.execute(f"delete from vb where {bad}")
                    except psycopg.Error as e:
                        if e.sqlstate not in MAY_FAIL:
                            raise
    finally:
        stop.set()
        for t in threads:
            t.join()
    for name, (_, bad) in CONSTRAINTS.items():
        if k.execute("select convalidated from pg_constraint where conrelid = 'vb'::regclass and conname = %s", (name,)).fetchone() == (True,):
            seen["validated"] += 1
            left = k.execute(f"select count(*) from vb where {bad}").fetchone()[0]
            if left:
                wrong.append(f"round {n}: {left} rows that {name} does not allow")
k.execute("drop table vb, va")
print(dict(seen), *wrong, *unexpected[:5], sep="\n")
sys.exit(bool(wrong or unexpected) or seen["validated"] < rounds)
