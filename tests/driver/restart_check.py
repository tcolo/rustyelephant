"""The statistics counters over a restart, and an orderly shutdown.

usage: python3 restart_check.py SERVER_BINARY
"""
import os, shutil, signal, subprocess, sys, tempfile, threading, time
import psycopg

BIN, PORT, bad = sys.argv[1], 5481, 0
DIR = tempfile.mkdtemp()
FILE = f"{DIR}/pg_stat/pgstat.stat"
LOG = "/tmp/restart_check.log"


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True, connect_timeout=10)


def start(*options, data=DIR):
    p = subprocess.Popen([BIN, "-p", str(PORT), "-D", data, *[x for o in options for x in ("-c", o)]], stderr=open(LOG, "w"))
    for _ in range(200):
        try:
            connect().close()
            return p
        except psycopg.OperationalError:
            time.sleep(0.05)
    sys.exit("the server does not start")


def stop(p, how=signal.SIGTERM):
    p.send_signal(how)
    t = time.time()
    p.wait(timeout=30)
    return time.time() - t


def rows(q):
    with connect() as c:
        return c.execute(q).fetchall()


TABLE = "select seq_scan, idx_scan, n_tup_ins, n_tup_upd, n_tup_del, n_live_tup, n_mod_since_analyze, n_ins_since_vacuum, last_seq_scan, last_vacuum, last_analyze, vacuum_count, analyze_count, total_analyze_time from pg_stat_user_tables where relname = 't'"
OTHERS = """select (select row(calls, total_time, self_time)::text from pg_stat_user_functions where funcname = 'f'),
  (select idx_scan from pg_stat_user_indexes where indexrelname = 't_pkey'),
  (select row(deadlocks, temp_files, stats_reset)::text from pg_stat_database where datname = 'postgres'),
  (select stats_reset from pg_stat_wal), (select stats_reset from pg_stat_checkpointer), (select stats_reset from pg_stat_bgwriter)"""
DB = "select xact_commit, xact_rollback, tup_inserted, sessions, session_time, active_time from pg_stat_database where datname = 'postgres'"
WAL = "select wal_records, wal_bytes, (select num_requested from pg_stat_checkpointer) from pg_stat_wal"

server = start("autovacuum=off")
try:
    with connect() as c:
        c.execute("create table t (a int primary key, b text); create table gone (a int); insert into gone values (1)")
        c.execute("create function f(int) returns int language plpgsql as 'begin return $1; end'; select f(1), f(2)")
        c.execute("select pg_stat_reset_shared('wal')")
        c.execute("insert into t select g, 'x' from generate_series(1, 1000) g")
        c.execute("vacuum analyze t")
        c.execute("update t set b = 'y' where a <= 40; delete from t where a > 990; select count(*) from t; select * from t where a = 5")
        gone = c.execute("select 'gone'::regclass::oid::int").fetchone()[0]
        c.execute("drop table gone")

    for name, how in (("SIGTERM", signal.SIGTERM), ("SIGINT", signal.SIGINT)):
        before = rows(TABLE), rows(OTHERS)
        db, wal = rows(DB)[0], rows(WAL)[0]
        took = stop(server, how)
        check(f"{name}: it ends at once and without an error", server.returncode == 0 and took < 5, (server.returncode, took))
        check("there is a file", os.path.exists(FILE))
        server = start("autovacuum=off")
        check("the file is used once", not os.path.exists(FILE))
        after = rows(TABLE), rows(OTHERS)
        check("tables, functions, indexes and times of resets", before == after, (before, after))
        db2, wal2 = rows(DB)[0], rows(WAL)[0]
        check("the database's counts go on", all(b >= a for a, b in zip(db, db2)) and db2[0] - db[0] < 50, (db, db2))
        check("those of the WAL and of checkpoints, too", all(b >= a for a, b in zip(wal, wal2)) and wal2[2] - wal[2] <= 3, (wal, wal2))
    check("nothing is kept of what is gone", not rows(f"select pg_stat_have_stats('relation', (select oid from pg_database where datname = 'postgres'), {gone})")[0][0])

    # ---- sessions that are open at the end
    idle, block, busy = connect(), connect(), connect()
    block.execute("begin; insert into t values (5000, 'lost'); create temp table tt (a int)")
    err = {}

    def run():
        try:
            busy.execute("select pg_sleep(60)")
        except psycopg.Error as e:
            err["busy"] = e

    th = threading.Thread(target=run)
    th.start()
    time.sleep(0.5)
    ins = rows(TABLE)[0][2]
    took = stop(server)
    th.join(10)
    check("open sessions do not keep it from ending", took < 5 and server.returncode == 0, (took, server.returncode))
    check("a running statement is told why", "administrator command" in str(err.get("busy")), err)
    for name, c in (("an idle session", idle), ("one in a transaction", block)):
        try:
            c.execute("select 1")
            check(name, False, "still there")
        except psycopg.OperationalError as e:
            # (Windows forgets what has arrived when it learns that the other side is gone)
            check(f"{name} is told, too", "administrator command" in str(e) or os.name == "nt" and "10053" in str(e), e)
    log = open(LOG).read()
    check("the log says so", all(m in log for m in ("received fast shutdown request", "database system is shut down")) and "do not end" not in log, log)
    server = start("autovacuum=off")
    check("the open transaction is undone, what it did is counted", rows("select count(*) from t where a = 5000")[0][0] == 0 and rows(TABLE)[0][2] == ins + 1, rows(TABLE))
    check("and its session as killed", rows("select sessions_killed from pg_stat_database where datname = 'postgres'")[0][0] == 3, rows("select sessions_killed from pg_stat_database where datname = 'postgres'"))

    # ---- automatic ANALYZE remembers what changed before
    with connect() as c:
        c.execute("create table u (a int); insert into u select generate_series(1, 40)")
    stop(server)
    server = start("autovacuum_naptime=1")
    with connect() as c:
        c.execute("insert into u select generate_series(1, 20)")
        for _ in range(60):
            n = c.execute("select autoanalyze_count from pg_stat_user_tables where relname = 'u'").fetchone()[0]
            if n:
                break
            time.sleep(0.1)
    check("40 changed rows before and 20 after are enough for automatic ANALYZE", n == 1, n)
    stop(server)

    # ---- a crash, and files that are no good
    keep = tempfile.mkdtemp() + "/file"
    shutil.copy(FILE, keep)
    server = start("autovacuum=off")
    server.kill()
    server.wait()
    server = start("autovacuum=off")
    got = rows(TABLE)
    check("after a crash they start at zero", not got or got[0][2] == 0, got)
    check("the rows are there", rows("select count(*) from t")[0][0] == 990)
    with connect() as c:
        c.execute("insert into t values (6000, 'new')")
        r = c.execute("select stats_reset > now() - interval '1 min' from pg_stat_wal").fetchone()[0]
    check("and say since when", r)
    server.kill()
    server.wait()
    shutil.copy(keep, FILE)
    server = start("autovacuum=off")
    got = rows(TABLE)
    check("the file of an older state is not used", (not got or got[0][2] == 0) and "the data has changed" in open(LOG).read(), (got, open(LOG).read()))
    stop(server)
    whole = open(FILE, "rb").read()
    for name, data in (("cut off", whole[: len(whole) // 2]), ("damaged", whole[:50] + b"\xff\x01" + whole[52:]), ("empty", b"")):
        open(FILE, "wb").write(data)
        server = start("autovacuum=off")
        log = open(LOG).read()
        check(f"a file that is {name} is not used", "corrupted statistics file" in log and not os.path.exists(FILE) and rows("select count(*) from t")[0][0] == 991, log)
        stop(server)

    # ---- a start that fails does not use the file up
    server = start("autovacuum=off")
    with connect() as c:
        c.execute("insert into t values (7000, 'x')")
    before = rows(TABLE)[0][2]
    stop(server)
    other = start(data=tempfile.mkdtemp())
    p = subprocess.run([BIN, "-p", str(PORT), "-D", DIR], capture_output=True, text=True, timeout=20)
    check("a start on a port that is taken fails and keeps the file", p.returncode == 1 and "could not bind" in p.stderr and os.path.exists(FILE), p.stderr)
    stop(other)
    server = start("autovacuum=off")
    check("the next one has the counts", rows(TABLE)[0][2] == before > 0, rows(TABLE))

    # ---- while clients come and go
    end, errors = threading.Event(), []

    def client():
        while not end.is_set():
            try:
                with connect() as c:
                    for _ in range(20):
                        c.execute("update t set b = b || 'z' where a = 1")
            except psycopg.OperationalError as e:
                errors.append(str(e))
                time.sleep(0.01)

    ts = [threading.Thread(target=client) for _ in range(6)]
    [t.start() for t in ts]
    time.sleep(1)
    took = stop(server)
    end.set()
    [t.join(20) for t in ts]
    known = ("administrator command", "shutting down", "refused", "closed", "reset by peer", "Broken pipe")
    odd = [e for e in errors if not any(k in e for k in known)]
    check("under load it ends as fast", took < 5 and server.returncode == 0 and not odd, (took, server.returncode, odd[:3]))
    server = start("autovacuum=off")
    n = rows("select n_tup_upd, (select length(b) - 1 from t where a = 1) from pg_stat_user_tables where relname = 't'")[0]
    check("every update is counted", n[0] == n[1] > 100, n)
finally:
    server.kill()
print("all restart checks passed" if not bad else f"{bad} failed")
sys.exit(bool(bad))
