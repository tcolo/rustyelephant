#!/usr/bin/env python3
"""Transactions that are larger than the memory they may use: INSERT, UPDATE
and DELETE of all rows, beside an old snapshot, with savepoints, ROLLBACK, and
kill -9 before and after COMMIT. Starts its own servers.

  large_transaction_check.py target/release/rustyelephant-server
"""
import os, subprocess, sys, tempfile, time
import psycopg

BIN, PORT, N = os.path.abspath(sys.argv[1]), 5448, 600000
bad = 0


def check(what, ok, more=""):
    global bad
    bad += not ok
    print(f"{'ok    ' if ok else 'FAILED'}  {what} {more}", flush=True)


class Server:
    def __init__(self, data):
        self.data, self.most = data, 0
        self.start()

    def start(self):
        # (a statement may have less than the rows of the table take)
        self.p = subprocess.Popen([BIN, "-D", self.data, "-p", str(PORT), "--max-pages", "4096", "--max-memory", "600", "--statement-memory", "120", "--checkpoint-timeout", "3"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(1200):
            try:
                self.connect().close()
                return
            except psycopg.OperationalError:
                time.sleep(0.05)
        sys.exit("the server does not start")

    def connect(self, autocommit=True):
        return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=autocommit)

    def crash(self):
        self.peak()
        self.p.kill()
        self.p.wait()
        self.start()
        return self.connect()

    def peak(self):
        """of all servers so far, in MB, where /proc tells"""
        try:
            with open(f"/proc/{self.p.pid}/status") as f:
                self.most = max(self.most, next(int(l.split()[1]) // 1024 for l in f if l.startswith("VmHWM")))
        except OSError:
            pass
        return self.most


SUMS = "select count(*), sum(n), sum(length(v)), min(v), max(v) from t"


def main():
    tmp = tempfile.TemporaryDirectory(prefix="large-transaction-")
    s = Server(os.path.join(tmp.name, "data"))
    c = s.connect()
    sums = lambda c: tuple(c.execute(SUMS).fetchone())
    try:
        c.execute("create table t(id int primary key, v text, n bigint)")
        c.execute("create index on t(n)")
        c.execute(f"insert into t select g, repeat('a', 200), g from generate_series(1, {N}) g")
        a = (N, N * (N + 1) // 2, N * 200, "a" * 200, "a" * 200)
        check("INSERT", sums(c) == a)

        old = s.connect(False)
        old.execute("set transaction isolation level repeatable read")
        check("an old snapshot", sums(old) == a)
        c.execute("begin")
        c.execute("update t set v = repeat('b', 210), n = n + 1")
        b = (N, a[1] + N, N * 210, "b" * 210, "b" * 210)
        check("UPDATE, seen by itself", sums(c) == b)
        check("and not by the old snapshot", sums(old) == a)
        c.execute("savepoint s")
        c.execute("delete from t where id % 10 <> 0")
        check("DELETE", c.execute("select count(*) from t").fetchone()[0] == N // 10)
        c.execute("rollback to s")
        check("ROLLBACK TO", sums(c) == b)
        c.execute("rollback")
        check("ROLLBACK", sums(c) == a and sums(old) == a)

        c.execute("begin")
        c.execute("update t set v = repeat('c', 220)")
        # (with a checkpoint meanwhile)
        time.sleep(4)
        old.close()
        c = s.crash()
        check("kill -9 before COMMIT", sums(c) == a)

        c.execute("update t set v = repeat('b', 210), n = n + 1")
        c = s.crash()
        check("kill -9 after COMMIT", sums(c) == b)
        check("its index", c.execute("select count(*), sum(id) from t where n between 1000 and 1999").fetchone() == (1000, sum(range(999, 1999))))

        # the same rows twice, and keys that move
        c.execute("begin")
        c.execute("update t set n = -n")
        c.execute("update t set n = -n - 1")
        c.execute("commit")
        check("two updates in a transaction", sums(c)[:3] == (N, a[1], N * 210))
        r = c.execute("delete from t where id > 1000")
        check("DELETE of nearly all", r.rowcount == N - 1000 and sums(c)[:2] == (1000, 500500))
        c = s.crash()
        check("after kill -9", sums(c)[:2] == (1000, 500500))
        check("memory", s.peak() < 600, f"{s.peak()} MB")
    finally:
        s.p.kill()
        s.p.wait()
    sys.exit(bad > 0)


main()
