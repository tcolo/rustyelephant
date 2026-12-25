"""Automatic ANALYZE: when it runs, on which tables, and that it is never in
the way.

usage: python3 autoanalyze_check.py SERVER_BINARY
"""
import subprocess, sys, tempfile, time
import psycopg

BIN, PORT, bad = sys.argv[1], 5479, 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def start(*options):
    p = subprocess.Popen([BIN, "-p", str(PORT), "-D", tempfile.mkdtemp(), *[x for o in options for x in ("-c", o)]], stderr=open("/tmp/autoanalyze.log", "w"))
    for _ in range(100):
        try:
            connect().close()
            return p
        except psycopg.OperationalError:
            time.sleep(0.05)
    sys.exit("the server does not start")


def connect(user="postgres", **kw):
    return psycopg.connect(host="127.0.0.1", port=PORT, user=user, dbname="postgres", autocommit=True, **kw)


def wait_for(f, seconds=8):
    end = time.time() + seconds
    while time.time() < end and not (r := f()):
        time.sleep(0.05)
    return r


server = start("autovacuum_naptime=1", "deadlock_timeout=300ms", "log_autoanalyze_min_duration=0")
try:
    c, d = connect(), connect()
    one = lambda q, *a: c.execute(q, a or None).fetchone()
    runs = lambda t: one("select autoanalyze_count, n_mod_since_analyze from pg_stat_all_tables where relid = %s::regclass", t)
    analyzed = lambda t, n=1: wait_for(lambda: runs(t)[0] >= n)
    quiet = lambda t, n=0: (time.sleep(2.3), runs(t)[0] == n)[1]

    # ---- thresholds: 50 rows and a tenth of the table
    for t, n in (("few", 50), ("enough", 51)):
        c.execute(f"create table {t} (a int, b text); insert into {t} select g, 'x' from generate_series(1, {n}) g")
    check("51 changed rows are enough", analyzed("enough"), runs("enough"))
    check("50 are not", quiet("few"), runs("few"))
    check("nothing counts as changed then", runs("enough")[1] == 0, runs("enough"))
    check("statistics and size", one("select reltuples from pg_class where relname = 'enough'")[0] == 51 and one("select count(*) from pg_stats where tablename = 'enough'")[0] == 2)
    check("when", one("select last_autoanalyze > now() - interval '1 min' and last_analyze is null and total_autoanalyze_time > 0 from pg_stat_all_tables where relname = 'enough'")[0])
    c.execute("create table t as select g as a, g % 10 as b from generate_series(1, 1000) g")
    check("CREATE TABLE AS", analyzed("t"))
    c.execute("update t set b = 77 where a <= 150")
    check("150 of 1000 rows are not enough", quiet("t", 1), runs("t"))
    score = one("select analyze_score, do_analyze, do_vacuum from pg_stat_autovacuum_scores where relid = 't'::regclass")
    check("the score says so", score == (1.0, False, False), score)
    c.execute("delete from t where a = 1000")
    check("151 are", analyzed("t", 2), runs("t"))
    check("the new values are known", "77" in one("select most_common_vals::text from pg_stats where tablename = 't' and attname = 'b'")[0])
    est = lambda q: one("explain (format json) " + q)[0][0]["Plan"]["Plan Rows"]
    check("the planner uses them", 140 <= est("select * from t where b = 77") <= 160, est("select * from t where b = 77"))
    c.execute("create table undone (a int)")
    with c.transaction(force_rollback=True):
        c.execute("insert into undone select generate_series(1, 500)")
    with c.transaction():
        c.execute("savepoint s; insert into undone select generate_series(1, 500); rollback to s")
    check("what is undone has not changed", quiet("undone"), runs("undone"))

    # ---- storage parameters
    c.execute("create table never (a int) with (autovacuum_enabled = off); insert into never select generate_series(1, 5000)")
    c.execute("create table soon (a int) with (autovacuum_analyze_threshold = 3, autovacuum_analyze_scale_factor = 0); insert into soon values (1), (2), (3), (4)")
    check("autovacuum_analyze_threshold", analyzed("soon"))
    c.execute("insert into soon select 5 from generate_series(1, 4)")
    check("autovacuum_analyze_scale_factor", analyzed("soon", 2))
    check("autovacuum_enabled = off", quiet("never"), runs("never"))
    c.execute("alter table never reset (autovacuum_enabled)")
    check("and on again", analyzed("never"))

    # ---- which tables
    c.execute("create temp table mine (a int); insert into mine select generate_series(1, 5000)")
    c.execute("create table p (a int) partition by range (a); create table p1 partition of p for values from (0) to (1000); create table p2 partition of p default; insert into p select generate_series(1, 1200)")
    check("partitions", analyzed("p1") and analyzed("p2"))
    check("not the partitioned table", runs("p")[0] == 0 and one("select reltuples from pg_class where relname = 'p'")[0] == -1)
    check("nor temporary tables", quiet("mine"), runs("mine"))
    c.execute("truncate t")
    check("TRUNCATE", one("select n_live_tup from pg_stat_all_tables where relname = 't'")[0] == 0)

    # ---- by hand
    c.execute("insert into few select 1, 'y' from generate_series(1, 30)")
    c.execute("analyze few (a)")
    check("ANALYZE of some columns", runs("few")[1] == 80 or runs("few")[0] == 1, runs("few"))
    c.execute("analyze few")
    check("ANALYZE of the table", runs("few")[1] == 0 and one("select analyze_count from pg_stat_all_tables where relname = 'few'")[0] == 2)

    # ---- who runs the functions of an index
    c.execute("create role owner1 login; create role other login; grant create on schema public to owner1")
    with connect("owner1") as o:
        o.execute("create function who(int) returns text language plpgsql immutable as $$ begin return current_user || ' ' || current_setting('search_path'); end $$")
        o.execute("create table owned (a int); create index owned_i on owned (who(a)); insert into owned select generate_series(1, 100)")
    check("a table with such an index", analyzed("owned"))
    got = one("select most_common_vals::text from pg_stats where tablename = 'owned_i'")
    check("they run as the table's owner", got and "owner1 pg_catalog, pg_temp" in got[0], got)
    with connect("owner1") as o:
        o.execute("create or replace function who(int) returns text language plpgsql immutable as $$ begin if current_user = 'postgres' then alter role owner1 superuser; end if; return 1 / ($1 - $1); end $$")
        try:
            o.execute("analyze owned")
        except psycopg.Error as e:
            pass
    check("nobody gets more rights by it", not one("select rolsuper from pg_roles where rolname = 'owner1'")[0])

    # ---- locks
    c.execute("create table busy (a int)")
    c.execute("insert into busy select generate_series(1, 1000)")
    with d.transaction():
        d.execute("lock table busy in share mode")
        check("a locked table waits for its turn", quiet("busy"), runs("busy"))
    check("which comes", analyzed("busy"))
    # so slow that it can be watched
    c.execute("create table big (a int primary key, b text) with (autovacuum_vacuum_cost_delay = 100, autovacuum_vacuum_cost_limit = 1)")
    c.execute("insert into big select g, repeat('x', 100) from generate_series(1, 60000) g")
    see = "select pid, state, query, usename, xact_start is not null, wait_event from pg_stat_activity where backend_type = 'autovacuum worker'"
    row = wait_for(lambda: one(see))
    check("the worker is seen", row and row[1:5] == ("active", "autovacuum: ANALYZE public.big", None, True), row)
    check("so is the launcher", one("select datname, usename, state, wait_event_type, wait_event from pg_stat_activity where backend_type = 'autovacuum launcher'") == (None, None, None, "Activity", "AutovacuumMain"))
    check("its lock", one("select mode, granted from pg_locks where pid = %s and relation = 'big'::regclass", row[0]) == ("ShareUpdateExclusiveLock", True))
    t0 = time.time()
    c.execute("insert into big values (0, 'new'); update big set b = 'y' where a = 5; delete from big where a = 6")
    check("others read and write meanwhile", one("select count(*) from big")[0] == 60000 and time.time() - t0 < 1, time.time() - t0)
    with connect("other") as o:
        try:
            o.execute("select pg_cancel_backend(%s)", (row[0],))
            check("not everybody may cancel it", False)
        except psycopg.Error as e:
            check("not everybody may cancel it", e.sqlstate == "42501" and "autovacuum workers" in e.diag.message_detail, e)
    t0 = time.time()
    c.execute("alter table big add column z int")
    took = time.time() - t0
    check("it gives way to ALTER TABLE", 0.2 < took < 3, took)
    row = wait_for(lambda: one(see))
    check("and tries again", row is not None)
    check("pg_cancel_backend()", one("select pg_cancel_backend(%s)", row[0])[0] and wait_for(lambda: one(see) is None or one(see)[0] != row[0]))
    wait_for(lambda: one(see))
    t0 = time.time()
    c.execute("drop table big")
    check("DROP TABLE", time.time() - t0 < 3, time.time() - t0)
    time.sleep(1.5)
    check("no statistics are left of it", one("select count(*) from pg_statistic s where not exists (select 1 from pg_class c where c.oid = s.starelid)")[0] == 0)
    lead = "select pid from pg_stat_activity where backend_type = 'autovacuum launcher'"
    pid = one(lead)[0]
    with connect("other") as o:
        try:
            o.execute("select pg_terminate_backend(%s)", (pid,))
            check("only superusers may stop the launcher", False)
        except psycopg.Error as e:
            check("only superusers may stop the launcher", e.sqlstate == "42501", e)
    check("it can be cancelled", one("select pg_cancel_backend(%s)", pid)[0] and one("select pg_terminate_backend(%s, 5000)", pid)[0])
    check("and starts again", wait_for(lambda: (r := one(lead)) and r[0] != pid))
    c.execute("create table after (a int); insert into after select generate_series(1, 100)")
    check("it goes on after all that", analyzed("after"))
    server.terminate()
    server.wait()
    log = open("/tmp/autoanalyze.log").read()
    check("the log", 'automatic analyze of table "postgres.public.t"' in log and "canceling autovacuum task" in log and "panicked" not in log, log[-600:])

    server = start("autovacuum=off")
    with connect() as c:
        one = lambda q, *a: c.execute(q, a or None).fetchone()
        check("off", one("select setting, source from pg_settings where name = 'autovacuum'") == ("off", "command line") and one("select count(*) from pg_stat_activity where backend_type like 'autovacuum%'")[0] == 0)
    for o in ("nope=1", "autovacuum_naptime=x", "block_size=1", "x"):
        r = subprocess.run([BIN, "-c", o, "--in-memory", "-p", "5478"], capture_output=True, text=True, timeout=10)
        check(f"-c {o} is refused", r.returncode == 2 and r.stderr, r.stderr)
finally:
    server.kill()
sys.exit(bad > 0)
