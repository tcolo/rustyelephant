#!/usr/bin/env python3
"""The space of deleted rows without VACUUM: how large the files are and how
many undo records there are after deletes, rollbacks, old snapshots, a queue,
VACUUM FULL and kill -9. Starts its own servers.

  space_check.py target/release/rustyelephant-server
"""
import glob, os, signal, subprocess, sys, tempfile, threading, time
import psycopg

BIN, PORT = os.path.abspath(sys.argv[1]), 5447
bad = 0


def check(what, ok, more=""):
    global bad
    bad += not ok
    print(f"{'ok    ' if ok else 'FAILED'}  {what} {more}", flush=True)


class Server:
    def __init__(self, data):
        self.data = data
        self.start()

    def start(self):
        self.p = subprocess.Popen([BIN, "-D", self.data, "-p", str(PORT)], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                self.connect().close()
                return
            except psycopg.OperationalError:
                time.sleep(0.05)
        sys.exit("the server does not start")

    def connect(self, autocommit=True):
        return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=autocommit)

    def crash(self):
        self.p.kill()
        self.p.wait()
        self.start()

    def size(self, c):
        """of all files in kB, once what is free has been given back"""
        for _ in range(4):
            c.execute("checkpoint")
        return sum(os.path.getsize(f) for f in glob.glob(os.path.join(self.data, "trees", "*.data"))) // 1024


def main():
    tmp = tempfile.TemporaryDirectory(prefix="space-check-")
    s = Server(os.path.join(tmp.name, "data"))
    c = s.connect()
    one = lambda q: c.execute(q).fetchone()[0]
    try:
        empty = s.size(c)
        c.execute("create table t(id int primary key, v text, n int, d int[])")
        c.execute("create index on t(n)")
        c.execute("create index on t using gin(d)")
        rows = lambda a, b: f"insert into t select g, repeat('x', 100), g % 1000, array[g % 50, g % 7] from generate_series({a}, {b}) g"
        c.execute(rows(1, 100000))
        full = s.size(c)
        c.execute("delete from t where id % 100 <> 0")
        left = s.size(c)
        check("files after deleting 99%", left < full / 10, f"{full} kB, then {left} kB")
        check("the rows that are left", one("select count(*) from t") == 1000 and one("select count(*) from t where n = 500") == 100 and one("select count(*) from t where d @> array[0, 2]") == one("select count(*) from t where (id % 50 = 0 or id % 7 = 0) and (id % 50 = 2 or id % 7 = 2)"))

        # an old snapshot keeps them, and only as long as it is there
        with s.connect(False) as o:
            o.execute("set transaction isolation level repeatable read")
            o.execute("select 1 from t limit 1")
            c.execute("delete from t where id % 200 = 0")
            check("an old snapshot sees them", o.execute("select count(*), sum(id) from t").fetchone() == (1000, 50050000))
        check("and others do not", one("select count(*) from t") == 500)

        c.execute("begin")
        c.execute(rows(200001, 300000))
        c.execute("rollback")
        now = s.size(c)
        check("files after a rollback of 100000 rows", now < full / 10, f"{now} kB")

        # a queue: what comes in at one end goes at the other
        for r in range(15):
            c.execute(rows(400000 + r * 10000, 409999 + r * 10000))
            c.execute(f"delete from t where id between {390000 + r * 10000} and {399999 + r * 10000}")
        now = s.size(c)
        check("files after 150000 rows in a queue of 10000", now < full / 4, f"{now} kB")

        # every second row: no page is sparse enough to be merged by itself
        c.execute("truncate t")
        c.execute(rows(1, 100000))
        c.execute("delete from t where id % 2 = 0")
        before = s.size(c)
        c.execute("vacuum full t")
        after = s.size(c)
        check("VACUUM FULL", after < before * 0.75, f"{before} kB, then {after} kB")
        check("the rows after it", one("select count(*) from t") == 50000 and one("select count(*) from t where n = 501") == 100)

        # VACUUM FULL beside sessions that write, then kill -9
        stop, errors = threading.Event(), []

        def write(k):
            try:
                with s.connect() as w:
                    i = 0
                    while not stop.is_set():
                        a = 1000000 * k + i * 50
                        w.execute(rows(a, a + 49))
                        w.execute(f"delete from t where id between {a} and {a + 48}")
                        i += 1
                    done[k] = i
            except Exception as e:
                errors.append(e)

        done = {}
        threads = [threading.Thread(target=write, args=(k,)) for k in (1, 2, 3)]
        [t.start() for t in threads]
        for _ in range(5):
            c.execute("vacuum full t")
        stop.set()
        [t.join() for t in threads]
        want = 50000 + sum(done.values())
        check("VACUUM FULL beside three sessions that write", not errors and one("select count(*) from t") == want, f"{sum(done.values())} rounds {errors[:1]}")
        c.execute("delete from t where id <= 50000")
        left = one("select count(*) from t"), one("select sum(id) from t"), one("select count(*) from t where n >= 0")
        s.crash()
        c = s.connect()
        one = lambda q: c.execute(q).fetchone()[0]
        check("the same after kill -9", left == (one("select count(*) from t"), one("select sum(id) from t"), one("select count(*) from t where n >= 0")))
        c.execute("delete from t")
        now = s.size(c)
        # (a file of less than 64 blocks is left as it is)
        check("files of an empty table", now < empty + 4 * 512, f"{now} kB, {empty} kB before there was one")
    finally:
        s.p.kill()
        s.p.wait()
    sys.exit(bad > 0)


main()
