#!/usr/bin/env python3
"""Temporary tables between sessions: who sees them, and when they go.

  python3 tests/driver/temp_check.py 5433 5440 [target/release/rustyelephant-server]

The scenarios run on a reference PostgreSQL and on rustyelephant, which must
agree. With the server binary, one is killed (kill -9) with temporary tables
in it and started again.
"""
import os, re, shutil, signal, subprocess, sys, tempfile, threading, time
import psycopg

bad = 0


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


def run(k, sql, *args):
    try:
        cur = k.execute(sql, *args)
        r = cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        r = (e.diag.sqlstate, e.diag.message_primary, e.diag.message_detail)
    # the number of a session's schema is its own
    return re.sub(r"pg_temp_\d+", "pg_temp_N", repr(r))


LEFT = "select c.relname from pg_class c join pg_namespace n on n.oid = c.relnamespace where n.nspname like 'pg_temp_%' and c.relname like 'tc_%' order by 1"


def gone(k):
    """a session ends after its client has gone"""
    for _ in range(100):
        r = run(k, LEFT)
        if r == "[]":
            return r
        time.sleep(0.05)
    return r


def scenarios(port):
    out = []
    a, b = connect(port), connect(port)
    say = lambda k, s, *x: out.append((s, run(k, s, *x)))
    say(a, "create table tc_shared (a int)")
    say(a, "insert into tc_shared values (0)")
    for k, n in ((a, 1), (b, 2)):
        say(k, "create temp table tc_shared (a int)")
        say(k, f"insert into tc_shared values ({n})")
        say(k, "create temp table tc_own (a int primary key, b serial)")
        say(k, "insert into tc_own values (1), (2)")
        say(k, "create temp view tc_v as select * from tc_own")
    for k in (a, b):
        say(k, "select * from tc_shared")
        say(k, "select * from public.tc_shared")
        say(k, "select * from tc_own order by 1")
        say(k, "select count(*) from pg_class where relname = 'tc_own'")
        say(k, "select count(*) from information_schema.tables where table_name = 'tc_own'")
        say(k, "select count(*) from pg_tables where schemaname like 'pg_temp%' and tablename = 'tc_own'")
        say(k, "select pg_is_other_temp_schema(relnamespace) as o from pg_class where relname = 'tc_own' order by 1")
    # another session's
    other = b.execute("select pg_my_temp_schema()::regnamespace::text").fetchone()[0]
    for s in ("select * from {}.tc_own", "insert into {}.tc_own values (5)", "delete from {}.tc_own", "create table {}.tc_new (a int)", "create temp table {}.tc_new (a int)"):
        out.append((s, run(a, s.format(other))))
    # no waiting for each other, and nothing of it is seen
    a.execute("begin")
    say(a, "create temp table tc_block (a int) on commit drop")
    say(a, "drop table tc_own cascade")
    say(b, "create temp table tc_block (a int)")
    say(b, "truncate tc_own")
    say(b, "select count(*) from tc_own")
    a.execute("commit")
    say(a, "select * from tc_block")
    say(b, "select * from tc_block")
    # prepared statements find what there is
    q = "select a from tc_shared where a > %s order by a"
    a.execute("create temp table tc_x (a int)")
    # (once a new temporary table hides the one it read, PostgreSQL's plan
    # goes on with the old one, and rustyelephant's takes the new one)
    for s in (None, "drop table tc_shared"):
        if s:
            say(a, s)
        for _ in range(2):
            out.append((q, repr(a.execute(q, (-1,), prepare=True).fetchall())))
    say(a, "create temp table tc_shared (a int)")
    with a.cursor().copy("copy tc_shared from stdin") as cp:
        cp.write("8\n9\n")
    say(a, "select * from tc_shared")
    # the end of a session, in a block too, and one that a failed statement ends
    b.execute("begin")
    b.execute("create temp table tc_late (a int)")
    b.close()
    a.execute("begin")
    run(a, "select 1/0")
    a.close()
    c = connect(port)
    out.append(("left", gone(c)))
    say(c, "select * from tc_shared")
    say(c, "select * from tc_own")
    # a view of its own on somebody's table does not keep that table
    d = connect(port)
    d.execute("set client_min_messages = error")
    say(d, "create view tc_view as select * from tc_shared")
    say(d, "create temp table tc_dep (a int)")
    say(d, "create view tc_v2 as select * from tc_dep")
    say(d, "create function tc_f() returns bigint language sql begin atomic select count(*) from tc_dep; end")
    say(d, "select tc_f()")
    d.close()
    out.append(("left", gone(c)))
    say(c, "select tc_f()")
    say(c, "select * from tc_view")
    say(c, "drop view tc_view")
    say(c, "drop table tc_shared")
    c.close()
    return out


def many(port):
    """sessions come and go, each with tables of the same names"""
    errs = []

    def work(i):
        try:
            for n in range(12):
                with connect(port) as k:
                    k.execute("create temp table tc_m (a int primary key, b text)")
                    k.execute("create temp table tc_d (a int primary key) on commit delete rows")
                    with k.transaction():
                        k.execute("insert into tc_m select g, 'x' from generate_series(1, %s) g", (i + n + 1,))
                        k.execute("insert into tc_d select a from tc_m")
                        d, = k.execute("select count(*) from tc_d").fetchone()
                    m, = k.execute("select count(*) from tc_m").fetchone()
                    z, = k.execute("select count(*) from tc_d").fetchone()
                    if (m, d, z) != (i + n + 1, i + n + 1, 0):
                        errs.append((m, d, z))
        except psycopg.Error as e:
            errs.append((e.sqlstate, str(e)[:200]))

    ts = [threading.Thread(target=work, args=(i,)) for i in range(8)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as k:
        left = gone(k)
    return not errs and left == "[]", (errs[:3], left)


def crash(binary):
    data = tempfile.mkdtemp(prefix="re-temp-")
    port = 5447

    def start():
        p = subprocess.Popen([binary, "-p", str(port), "-D", data], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        for _ in range(100):
            try:
                connect(port).close()
                return p
            except psycopg.Error:
                time.sleep(0.05)
        raise SystemExit("the server does not start")

    p = start()
    a = connect(port)
    a.execute("create temp table tc_a (a serial primary key, b text unique)")
    a.execute("insert into tc_a (b) values ('x'), ('y')")
    a.execute("create table tc_stays (a int)")
    a.execute("insert into tc_stays values (1)")
    a.execute("checkpoint")
    a.execute("create temp table tc_b as select * from tc_a")
    p.send_signal(signal.SIGKILL)
    p.wait()
    p = start()
    with connect(port) as k:
        r = (run(k, LEFT), run(k, "select count(*) from pg_namespace where nspname like 'pg_temp%'"), run(k, "select * from tc_stays"), run(k, "create temp table tc_a (a int)"))
    p.terminate()
    p.wait()
    shutil.rmtree(data, ignore_errors=True)
    return r == ("[]", "[(0,)]", "[(1,)]", "'CREATE TABLE'"), r


ref, new = (scenarios(int(p)) for p in sys.argv[1:3])
for x, y in zip(ref, new):
    if x != y:
        bad += 1
        print("DIFF ", x[0], "\n   ref:", x[1], "\n   new:", y[1])
print("ok   " if not bad else "FAIL ", f"{len(ref) - bad} of {len(ref)} steps agree")
ok, what = many(int(sys.argv[2]))
bad += not ok
print("ok   " if ok else "FAIL ", "sessions come and go", "" if ok else what)
if len(sys.argv) > 3:
    ok, what = crash(os.path.abspath(sys.argv[3]))
    bad += not ok
    print("ok   " if ok else "FAIL ", "kill -9", "" if ok else what)
sys.exit(bool(bad))
