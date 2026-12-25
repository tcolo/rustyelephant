"""What the system views say about the sessions of a real driver, compared
with PostgreSQL: pg_cursors (psycopg's named cursors look into it),
pg_prepared_statements for statements prepared by the protocol, and
pg_stat_activity seen from another connection.

usage: python3 views_check.py [reference port] [port]
"""
import sys, threading, time
import psycopg

ports = [int(p) for p in sys.argv[1:3]] or [5433, 5440]


def connect(port, **kw):
    return psycopg.connect(host="localhost", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


def error(f):
    try:
        return f()
    except psycopg.Error as e:
        return e.sqlstate, str(e).split("\n")[0]


def wait_for(f):
    end = time.time() + 5
    while time.time() < end and not (r := f()):
        time.sleep(0.02)
    return r


def run(port):
    out = []
    say = lambda what, r: out.append((what, r))
    with connect(port, application_name="views check") as c, connect(port) as d:
        # ---- cursors
        cols = "name, statement, is_holdable, is_binary, is_scrollable"
        say("no cursors", c.execute(f"select {cols} from pg_cursors").fetchall())
        say("the query's own portal", c.execute(f"select {cols} from pg_cursors where name <> %s", ("x",)).fetchall())
        c.execute("create temp table big as select g as a, 'row ' || g as b from generate_series(1, 5000) g")
        with c.transaction():
            with c.cursor(name="plain") as x:
                x.itersize = 700
                x.execute("select a, b from big where a > %s", (10,))
                say("columns", [(k.name, k.type_code) for k in x.description])
                say("two rows", x.fetchmany(2))
                say("open", c.execute(f"select {cols} from pg_cursors where name = 'plain'").fetchall())
                say("the others", sum(r[0] for r in x))
            with c.cursor(name="Back wards", scrollable=True) as x:
                x.execute("select a from big order by a")
                x.scroll(4990)
                say("near the end", x.fetchmany(3))
                x.scroll(-4990)
                say("near the start", x.fetchone())
                say("scrollable", c.execute(f"select {cols} from pg_cursors where name = 'Back wards'").fetchall())
            with c.cursor(name="forward", scrollable=False) as x:
                x.execute("select a from big")
                x.fetchmany(5)
                with c.transaction(force_rollback=True):
                    say("not back", error(lambda: x.scroll(-2)))
            with c.cursor(name="bin", binary=True) as x:
                x.execute("select a, a::float8 / 4, b from big order by a desc")
                say("binary rows", x.fetchmany(2))
            say("closed", c.execute("select count(*) from pg_cursors where name <> ''").fetchone())
        with c.cursor(name="kept", withhold=True) as x:
            x.execute("select a from big where a < 4")
            say("held", c.execute(f"select {cols} from pg_cursors where name = 'kept'").fetchall())
            say("rows of it", x.fetchall())
        # ---- prepared statements
        cols = "statement, parameter_types, result_types, from_sql, generic_plans, custom_plans"
        for i in range(3):
            c.execute("select %s::int + 1, now() > %s::timestamptz", (i, "2020-01-01"), prepare=True)
        c.execute("update big set b = %s where a = %s", ("x", 1), prepare=True)
        c.execute("select 42", prepare=True)
        say("prepared", c.execute(f"select {cols} from pg_prepared_statements order by prepare_time").fetchall())
        name = c.execute("select name from pg_prepared_statements where statement like '%+ 1, now()%' and not from_sql").fetchone()[0]
        say("EXECUTE", c.execute(f"execute \"{name}\"(41, '2021-01-01')").fetchall())
        c.execute("prepare mine as select 1")
        say("from both", c.execute("select from_sql, count(*) from pg_prepared_statements group by 1 order by 1").fetchall())
        c.execute("deallocate all")
        say("none", c.execute("select count(*) from pg_prepared_statements").fetchone())
        # ---- activity
        pid = d.info.backend_pid
        cols = "usename, datname, application_name, host(client_addr::inet) is not null" if port == ports[0] else "usename, datname, application_name, client_addr is not null"
        see = lambda what, p=pid: c.execute(f"select {what} from pg_stat_activity where pid = %s", (p,)).fetchone()
        say("self", c.execute(f"select {cols}, state, backend_type, query like '%%pg_backend_pid()%%', xact_start = now(), query_start <= clock_timestamp() from pg_stat_activity where pid = pg_backend_pid()").fetchone())
        d.execute("select 'last'")
        say("idle", wait_for(lambda: (r := see("state, wait_event_type, wait_event, query, xact_start is null"))[0] == "idle" and r))
        d.execute("begin")
        say("in a block", wait_for(lambda: (r := see("state, query, xact_start is not null, backend_xid is null"))[0] == "idle in transaction" and r))
        d.execute("create temp table z(a int)")
        say("has changed something", wait_for(lambda: (r := see("state, backend_xid is not null"))[0] == "idle in transaction" and r))
        error(lambda: d.execute("select 1/0"))
        say("failed", wait_for(lambda: (r := see("state, query"))[0] != "active" and r))
        d.execute("rollback")
        t = threading.Thread(target=lambda: error(lambda: d.execute("select pg_sleep(20)")))
        t.start()
        say("sleeps", wait_for(lambda: (r := see("state, query, wait_event_type, wait_event"))[2] == "Timeout" and r))
        say("cancelled", see("pg_cancel_backend(pid)"))
        t.join()
        c.execute("drop table if exists views_l; create table views_l(a int primary key); insert into views_l values (1)")
        with c.transaction():
            c.execute("update views_l set a = 2")
            t = threading.Thread(target=lambda: error(lambda: d.execute("update views_l set a = 3")))
            t.start()
            say("waits for a row", wait_for(lambda: (r := see("state, wait_event_type, wait_event"))[1] == "Lock" and r))
        t.join()
        with c.transaction():
            c.execute("lock table views_l")
            t = threading.Thread(target=lambda: error(lambda: d.execute("select * from views_l")))
            t.start()
            say("waits for a table", wait_for(lambda: (r := see("state, wait_event_type, wait_event"))[1] == "Lock" and r))
        t.join()
        with c.transaction():
            c.execute("select pg_advisory_xact_lock(5)")
            t = threading.Thread(target=lambda: error(lambda: d.execute("select pg_advisory_lock(5)")))
            t.start()
            say("waits for an advisory lock", wait_for(lambda: (r := see("state, wait_event_type, wait_event"))[1] == "Lock" and r))
        t.join()
        c.execute("drop table views_l")
        d.close()
        say("gone", wait_for(lambda: not c.execute("select 1 from pg_stat_activity where pid = %s", (pid,)).fetchall()))
    return out


a, b = run(ports[0]), run(ports[1])
bad = 0
for (what, x), (_, y) in zip(a, b):
    ok = repr(x) == repr(y)
    bad += not ok
    print("ok" if ok else "DIFFERS", what)
    if not ok:
        print("   PostgreSQL:", x, "\n   here:      ", y)
sys.exit(bad > 0 or len(a) != len(b))
