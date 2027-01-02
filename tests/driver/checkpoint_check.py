#!/usr/bin/env python3
"""Checkpoints while others work: how long they make a session wait, and
kill -9 at any moment of one. Starts its own servers.

  checkpoint_check.py target/release/rustyelephant-server [SEED]
"""
import os, random, subprocess, sys, tempfile, threading, time
import psycopg

BIN, PORT = os.path.abspath(sys.argv[1]), 5449
rnd = random.Random(int(sys.argv[2]) if len(sys.argv) > 2 else 1)
bad = 0


def check(what, ok, more=""):
    global bad
    bad += not ok
    print(f"{'ok    ' if ok else 'FAILED'}  {what} {more}", flush=True)


def connect():
    return psycopg.connect(f"host=127.0.0.1 port={PORT} user=postgres dbname=postgres", autocommit=True)


def start(data):
    p = subprocess.Popen([BIN, "-D", data, "-p", str(PORT), "--checkpoint-timeout", "3600"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    for _ in range(1200):
        try:
            connect().close()
            return p
        except psycopg.OperationalError:
            if p.poll() is not None:
                break
            time.sleep(0.05)
    sys.exit("the server does not start")


def worst_wait(c):
    """of a session that updates rows, in ms, while there is a checkpoint; and
    how long that takes"""
    # (all pages, but not so much that it begins one by itself)
    c.execute("update big set n = n + 1 where id % 25 = 0")
    stop, waits = threading.Event(), []

    def run():
        with connect() as k:
            i = 0
            while not stop.is_set():
                i, t = i + 1, time.time()
                k.execute("update small set n = n + 1 where id = %s", (i % 100,))
                waits.append(time.time() - t)

    t = threading.Thread(target=run)
    t.start()
    time.sleep(0.2)
    a = time.time()
    c.execute("checkpoint")
    b = time.time()
    time.sleep(0.1)
    stop.set()
    t.join()
    return max(waits) * 1000, (b - a) * 1000


def main():
    tmp = tempfile.TemporaryDirectory(prefix="checkpoint-check-")
    data = os.path.join(tmp.name, "data")
    p = start(data)
    try:
        c = connect()
        c.execute("create table big(id int primary key, v text, n int)")
        c.execute("create table small(id int primary key, n int)")
        c.execute("insert into small select g, 0 from generate_series(0, 99) g")
        c.execute("insert into big select g, repeat('x', 200), 0 from generate_series(1, 400000) g")
        c.execute("checkpoint")
        # (the machine may be busy with something else for once)
        waits = [worst_wait(c) for _ in range(3)]
        wait, whole = min(waits)
        check("a checkpoint of 400000 rows makes nobody wait for long", whole > 100 and wait < max(60, whole / 3), f"{wait:.0f} ms of {whole:.0f}")

        # sessions that move amounts between accounts, and count what was
        # committed; checkpoints without end; and the end of the server
        c.execute("create table account(id int primary key, v int, pad text)")
        c.execute("create index on account(v)")
        c.execute("create table done(who int primary key, n int)")
        c.execute("insert into account select g, 1000, repeat('p', 300) from generate_series(0, 4999) g")
        c.execute("insert into done select g, 0 from generate_series(0, 5) g")
        acked, wrong = [0] * 6, []
        for round in range(12):
            stop = threading.Event()

            def work(who, seed):
                r = random.Random(seed)
                try:
                    k = connect()
                    while not stop.is_set():
                        a, b = r.sample(range(5000 // 6), 2)
                        k.execute("begin")
                        k.execute("update account set v = v - 7 where id = %s", (a * 6 + who,))
                        k.execute("update account set v = v + 7 where id = %s", (b * 6 + who,))
                        k.execute("update done set n = n + 1 where who = %s", (who,))
                        k.execute("commit")
                        acked[who] += 1
                except psycopg.OperationalError:
                    pass

            def checkpoints():
                try:
                    k = connect()
                    while not stop.is_set():
                        k.execute("checkpoint")
                except psycopg.OperationalError:
                    pass

            threads = [threading.Thread(target=work, args=(w, rnd.random())) for w in range(6)] + [threading.Thread(target=checkpoints)]
            [t.start() for t in threads]
            time.sleep(0.3 + rnd.random() * 0.7)
            p.kill()
            p.wait()
            stop.set()
            [t.join() for t in threads]
            p = start(data)
            c = connect()
            n = [x[0] for x in c.execute("select n from done order by who").fetchall()]
            total, rows = c.execute("select sum(v), count(*) from account").fetchone()
            by_index = c.execute("select count(*) from account where v between -1000000 and 1000000").fetchone()[0]
            # (one commit of each may have got there without the answer)
            if (total, rows, by_index) != (5000000, 5000, 5000) or any(not a <= b <= a + 1 for a, b in zip(acked, n)):
                wrong.append((round, total, rows, by_index, acked[:], n))
            acked[:] = n
        check("kill -9 during checkpoints, 12 times", not wrong, f"{sum(acked)} commits {wrong[:1] or ''}")
    finally:
        p.kill()
        p.wait()
    sys.exit(bad > 0)


main()
