#!/usr/bin/env python3
"""Indexes on expressions and partial indexes under concurrency: every
scenario runs on a reference PostgreSQL 19 and on rustyelephant, and must
block the same steps, give the same results and leave the same rows. Then
random changes from many sessions, after which a query through each index has
to find what a scan of the table finds.

  python3 tests/driver/index_check.py 5433 5440
"""
import random, sys, threading, time
import psycopg
from settled import settled

T = """create table x(id int primary key, k text, n int, live boolean);
insert into x values (1, 'One', 1, true), (2, 'Two', 2, false), (3, 'Three', 1, false);
create unique index x_low on x (lower(k));
create unique index x_live on x (n) where live;
create index x_sum on x ((id + n))"""
S = [
    ("the same expression, first commits", ["a insert into x values (5, 'FIVE', 5, false)", "c insert into x values (6, 'five', 6, false)", "a commit"]),
    ("the same expression, first rolls back", ["a insert into x values (5, 'FIVE', 5, false)", "c insert into x values (6, 'five', 6, false)", "a rollback"]),
    ("another expression", ["a insert into x values (5, 'FIVE', 5, false)", "c insert into x values (6, 'six', 6, false)", "a commit"]),
    ("not in the partial index", ["a insert into x values (5, 'a', 9, true)", "c insert into x values (6, 'b', 9, false)", "a commit"]),
    ("both in the partial index", ["a insert into x values (5, 'a', 9, true)", "c insert into x values (6, 'b', 9, true)", "a commit"]),
    ("the row leaves the index", ["a update x set live = false where id = 1", "c insert into x values (6, 'b', 1, true)", "a commit"]),
    ("the row stays in the index", ["a update x set live = false where id = 1", "c insert into x values (6, 'b', 1, true)", "a rollback"]),
    ("the row comes into the index", ["a update x set live = false where id = 1", "a update x set live = true where id = 3", "c insert into x values (6, 'b', 1, true)", "a commit"]),
    ("the condition is checked again", ["a update x set n = 7 where id = 2", "c update x set live = true where id + n = 9 returning id", "a commit"]),
    ("it no longer holds", ["a update x set n = 7 where id = 1", "c update x set k = 'found' where id + n = 2 returning id", "a commit"]),
    ("upsert by the expression", ["a insert into x values (5, 'FIVE', 5, false)", "c insert into x values (6, 'five', 6, false) on conflict (lower(k)) do update set n = 50 returning id, n", "a commit"]),
    ("upsert by the partial index", ["a insert into x values (5, 'a', 9, true)", "c insert into x values (6, 'b', 9, true) on conflict (n) where live do update set k = 'c' returning id, k", "a commit"]),
    ("a writer waits for CREATE INDEX", ["a create index x_more on x ((n * 2)) where live", "c insert into x values (6, 'b', 9, true)", "a commit"]),
    ("CREATE INDEX waits for a writer", ["a insert into x values (6, 'b', 9, true)", "c create index x_more on x ((n * 2)) where live", "a commit"]),
    ("CREATE UNIQUE INDEX finds them", ["a insert into x values (6, 'b', 2, true)", "c create unique index x_more on x ((n * 2)) where id in (2, 6)", "a commit"]),
]


def connect(port):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)


def reset(port):
    with connect(port) as k:
        k.execute("drop table if exists x")
        for s in T.split(";"):
            k.execute(s)


class Sess:
    def __init__(self, port, block):
        self.k = connect(port)
        if block:
            self.k.execute("begin")
        self.t = self.out = None

    def run(self, sql):
        self.join()

        def go():
            try:
                c = self.k.execute(sql)
                self.out = (c.statusmessage, c.fetchall() if c.description else None)
            except psycopg.Error as e:
                self.out = (e.sqlstate, e.diag.message_detail)
        self.t = threading.Thread(target=go, daemon=True)
        self.t.start()
        return not settled(self.k, self.t, 0.3)

    def join(self):
        if self.t:
            self.t.join(10)
            if self.t.is_alive():
                raise RuntimeError("stuck")


def scenario(port, steps):
    reset(port)
    ss = {n: Sess(port, n != "c") for n in "ac"}
    log = []
    for s in steps:
        n, sql = s.split(" ", 1)
        waits = ss[n].run(sql)
        log.append((s, "waits" if waits else ss[n].out))
    for n, s in ss.items():
        s.join()
        log.append((n, s.out))
        s.k.close()
    with connect(port) as k:
        log.append(k.execute("select * from x order by id").fetchall())
    return log


def consistent(port):
    """what each index finds, and what the table has"""
    with connect(port) as k:
        rows = k.execute("select id, lower(k), id + n, n, live from x").fetchall()
        for i, low, both, n, live in rows:
            assert k.execute("select id from x where lower(k) = %s", (low,)).fetchall() == [(i,)], low
            assert (i,) in k.execute("select id from x where id + n = %s", (both,)).fetchall(), both
            got = k.execute("select id from x where live and n = %s", (n,)).fetchall()
            assert got == [r[:1] for r in rows if r[4] and r[3] == n], n
        assert k.execute("select count(*) from x where live").fetchone()[0] == sum(1 for r in rows if r[4])
        assert k.execute("select count(*) from x where lower(k) > ''").fetchone()[0] == len(rows)
        return len(rows)


def storm(port, seconds):
    reset(port)
    stop, done, bad = time.time() + seconds, [0], []

    def work(seed):
        r = random.Random(seed)
        with connect(port) as k:
            while time.time() < stop:
                i, n = r.randrange(1, 40), r.randrange(8)
                live, word = r.random() < 0.4, r.choice("abcdefghij") + str(r.randrange(6))
                if r.random() < 0.5:
                    word = word.upper()
                sql, args = r.choice([
                    ("insert into x values (%s, %s, %s, %s)", (i, word, n, live)),
                    ("insert into x values (%s, %s, %s, %s) on conflict (lower(k)) do update set n = excluded.n", (i, word, n, live)),
                    ("insert into x values (%s, %s, %s, %s) on conflict (n) where live do nothing", (i, word, n, live)),
                    ("update x set n = %s, live = %s where id = %s", (n, live, i)),
                    ("update x set k = %s where id + n = %s", (word, i)),
                    ("update x set live = not live where lower(k) = %s", (word.lower(),)),
                    ("delete from x where lower(k) = %s", (word.lower(),)),
                    ("delete from x where live and n = %s", (n,)),
                ])
                try:
                    k.execute(sql, args)
                    done[0] += 1
                except psycopg.errors.UniqueViolation:
                    pass
                except psycopg.errors.DeadlockDetected:
                    pass
                except psycopg.Error as e:
                    bad.append((sql, e.sqlstate, str(e)))
    ts = [threading.Thread(target=work, args=(s,)) for s in range(8)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    assert not bad, bad[:3]
    return done[0], consistent(port)


def main():
    ref, own = int(sys.argv[1]), int(sys.argv[2])
    failed = 0
    for name, steps in S:
        want, got = scenario(ref, steps), scenario(own, steps)
        if want != got:
            failed += 1
            print(f"FAIL {name}")
            for w, g in zip(want, got):
                if w != g:
                    print("   reference    ", w)
                    print("   rustyelephant", g)
        else:
            print(f"ok   {name}")
    changes, rows = storm(own, 4)
    print(f"ok   {changes} changes at once, {rows} rows left, the indexes agree with the table")
    for port in (ref, own):
        with connect(port) as k:
            k.execute("drop table x")
    sys.exit(1 if failed else 0)


main()
