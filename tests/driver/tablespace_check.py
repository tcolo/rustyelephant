"""Tablespaces on disk: the files are where the catalog says, after moves in
the middle of other work, kill -9 and a start, and nothing is left behind.

    python3 tablespace_check.py SERVER [SEED] [STEPS]
"""

import os
import random
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

import psycopg

SERVER = sys.argv[1]
SEED = int(sys.argv[2]) if len(sys.argv) > 2 else 1
STEPS = int(sys.argv[3]) if len(sys.argv) > 3 else 150
rng = random.Random(SEED)
bad = 0


def fail(what):
    global bad
    bad += 1
    print("FAIL", what)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    def __init__(self, data):
        self.data, self.port = data, free_port()
        self.start()

    def start(self):
        self.p = subprocess.Popen([SERVER, "-p", str(self.port), "-D", self.data], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(200):
            try:
                self.connect().close()
                return
            except psycopg.Error:
                time.sleep(0.05)
        raise SystemExit("the server does not start")

    def connect(self):
        return psycopg.connect(host="127.0.0.1", port=self.port, user="postgres", dbname="postgres", autocommit=True)

    def kill(self):
        self.p.send_signal(signal.SIGKILL)
        self.p.wait()


def files(data):
    """The tablespace (0: none) of each tree, and the files in tablespaces"""
    where, there = {}, set()
    for f in os.listdir(os.path.join(data, "trees")):
        p = os.path.join(data, "trees", f)
        if f.endswith(".data"):
            n = int(f[:-5])
            where[n] = int(os.readlink(p).split("/")[2]) if os.path.islink(p) else 0
            if not os.path.exists(p):
                fail(f"the link {f} leads nowhere")
        elif f.endswith(".move"):
            fail(f"{f} is left")
    spaces = os.path.join(data, "pg_tblspc")
    for s in os.listdir(spaces) if os.path.isdir(spaces) else []:
        for f in os.listdir(os.path.join(spaces, s, "PG_19_rustyelephant")):
            there.add((int(s), int(f[:-5])))
    return where, there


def compare(c, data, when):
    c.execute("checkpoint")
    c.execute("checkpoint")
    where, there = files(data)
    rows = c.execute("select oid::int8, relname, reltablespace::int8 from pg_class where oid >= 16384 and relkind in ('r', 'i', 'm') and oid < 1000000000").fetchall()
    for oid, name, space in rows:
        # (the primary key is the table itself)
        if oid in where and where[oid] != space:
            fail(f"{when}: {name} is in {where[oid]}, not {space}")
    toast = 1 << 31
    live = {r[0] for r in rows}
    for s, n in there:
        if where.get(n) != s:
            fail(f"{when}: {n} is left in {s}")
        elif not (n in live or n % toast in live or any(n & o == o for o in live)):
            fail(f"{when}: {n} in {s} belongs to nothing")


def main():
    top = tempfile.mkdtemp(prefix="re-spaces-")
    data = os.path.join(top, "data")
    for d in "ab":
        os.mkdir(os.path.join(top, d))
    s = Server(data)
    try:
        c = s.connect()
        for d in "ab":
            c.execute(f"create tablespace {d} location '{top}/{d}'")
        big = "'x' || i || repeat(md5(i::text), 200)"
        rows = {}
        for n in range(4):
            c.execute(f"create table t{n} (id int primary key, v text, n int) tablespace a")
            c.execute(f"insert into t{n} select i, {big}, 0 from generate_series(1, 200) i")
            c.execute(f"create index i{n} on t{n} (n, id) tablespace b")
            rows[n] = 0
        # somebody writes all the time
        stop, done, errors = threading.Event(), [0] * 4, []

        def write():
            while not stop.is_set():
                try:
                    w = s.connect()
                    while not stop.is_set():
                        n = random.randrange(4)
                        w.execute(f"update t{n} set n = n + 1, v = v || 'y' where id = {random.randrange(1, 200)}")
                        done[n] += 1
                except psycopg.OperationalError:
                    time.sleep(0.05)
                except psycopg.Error as e:
                    errors.append(str(e))

        threads = [threading.Thread(target=write) for _ in range(3)]
        for t in threads:
            t.start()
        moved = 0
        spaces = ["a", "b", "pg_default"]
        for step in range(STEPS):
            n, to = rng.randrange(4), rng.choice(spaces)
            what = rng.choice(
                [f"alter table t{n} set tablespace {to}"] * 4
                + [f"alter index i{n} set tablespace {to}"] * 3
                + [f"reindex (tablespace {to}) table t{n}", "checkpoint", "checkpoint", f"alter table all in tablespace {rng.choice('ab')} set tablespace {to}", f"alter index all in tablespace {rng.choice('ab')} set tablespace {to}"]
                + [f"begin; alter table t{n} set tablespace {to}; rollback", f"begin; create table x{step} (a int unique, v text) tablespace {to}; insert into x{step} select i, {big} from generate_series(1, 20) i; rollback"]
                + [f"create table x (a int unique, v text) tablespace {to}; insert into x select i, {big} from generate_series(1, 20) i; drop table x"]
                + ["kill"]
            )
            if what == "kill":
                s.kill()
                s.start()
                c = s.connect()
                where, _ = files(data)
                for oid, name, space in c.execute("select oid::int8, relname, reltablespace::int8 from pg_class where oid >= 16384 and relkind in ('r', 'i') and oid < 1000000000"):
                    if oid in where and where[oid] != space:
                        fail(f"after kill -9, step {step}: {name} is in {where[oid]}, not {space}")
                continue
            c.execute(what)
            moved += 1
        stop.set()
        for t in threads:
            t.join()
        if errors:
            fail(errors[:3])
        compare(c, data, "at the end")
        for n in range(4):
            got = c.execute(f"select count(*), sum(n), sum(length(v) - 6400 - 1 - length(id::text)) from t{n}").fetchone()
            c.execute("set enable_seqscan = off")
            there = c.execute(f"select count(*), sum(n) from t{n} where n >= 0").fetchone()
            c.execute("reset enable_seqscan")
            # (a commit before a kill may not have been answered)
            if got[0] != 200 or got[1] != got[2] or there != got[:2] or got[1] < done[n]:
                fail(f"t{n}: {got}, by its index {there}, written {done[n]}")
        for d in "ab":
            try:
                c.execute(f"drop tablespace {d}")
            except psycopg.errors.ObjectNotInPrerequisiteState:
                pass
        c.execute("drop table t0, t1, t2, t3")
        for d in "ab":
            c.execute(f"drop tablespace if exists {d}")
            if os.listdir(os.path.join(top, d)):
                fail(f"something is left in {d}")
        if os.listdir(os.path.join(data, "pg_tblspc")):
            fail("something is left in pg_tblspc")
        print(f"tablespaces: {moved} commands, {sum(done)} updates, " + (f"{bad} problems" if bad else "ok"))
    finally:
        s.kill()
        shutil.rmtree(top, ignore_errors=True)
    return bad != 0


if __name__ == "__main__":
    sys.exit(main())
