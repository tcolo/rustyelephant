#!/usr/bin/env python3
"""Enums, domains and composite types through a driver, between sessions and
over restarts; pg_cancel_backend() and pg_terminate_backend().

  python3 tests/driver/types_check.py 5433 5440 [target/release/rustyelephant-server]

The scenarios run on a reference PostgreSQL and on rustyelephant, which must
agree. With the server binary, one is killed (kill -9) with types in it and
started again.
"""
import enum, os, shutil, signal, subprocess, sys, tempfile, threading, time
import psycopg
from psycopg.types.composite import CompositeInfo, register_composite
from psycopg.types.enum import EnumInfo, register_enum

bad = 0


def connect(port, **kw):
    kw.setdefault("autocommit", True)
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", **kw)


def run(k, sql, *args, **kw):
    try:
        cur = k.execute(sql, *args, **kw)
        return cur.fetchall() if cur.description else cur.statusmessage
    except psycopg.Error as e:
        return (e.diag.sqlstate, e.diag.message_primary, e.diag.message_detail)


class Mood(enum.Enum):
    sad = "sad"
    ok = "ok"
    happy = "happy"


CLEAN = "set client_min_messages = warning; drop schema if exists types_check cascade; reset client_min_messages"


def fresh(k):
    k.execute(CLEAN)
    k.execute("create schema types_check")
    k.execute("set search_path = types_check")


def drivers(k, say):
    k.execute("create type mood as enum ('sad', 'ok', 'happy')")
    k.execute("create type addr as (street text, no int, m mood)")
    k.execute("create domain pos as int check (value > 0)")
    k.execute("create table t (id int primary key, m mood, a addr, l addr[], ms mood[], p pos)")
    say(k, "insert into t values (%s, %s, %s, %s, %s, %s)", (0, "sad", None, None, None, 1))
    say(k, "insert into t values (%s, %s, %s, %s, %s, %s)", (9, "nope", None, None, None, 1))
    say(k, "insert into t values (%s, %s, %s, %s, %s, %s)", (9, "sad", None, None, None, -1))
    register_enum(EnumInfo.fetch(k, "mood"), k, Mood)
    register_composite(CompositeInfo.fetch(k, "addr"), k)
    Addr = CompositeInfo.fetch(k, "addr").python_type or __import__("collections").namedtuple("Addr", "street no m")
    register_composite(CompositeInfo.fetch(k, "addr"), k, Addr)
    a = Addr('Main "St", 1', 5, Mood.ok)
    for binary in (False, True):
        kw = {"binary": binary}
        n = 10 + binary
        say(k, "insert into t values (%s, %s, %s, %s, %s, %s)", (n, Mood.ok, a, [a, Addr(None, None, None)], [Mood.sad, Mood.happy], 5), **kw)
        say(k, "select id, m, a, l, ms, p from t where id = %s", (n,), **kw)
        say(k, "select id from t where m = %s order by 1", (Mood.ok,), **kw)
        say(k, "select id from t where m = any(%s) order by 1", ([Mood.sad, Mood.ok],), **kw)
        say(k, "select id from t where a = %s order by 1", (a,), **kw)
        say(k, "select %s::types_check.addr", (a,), **kw)
    cur = k.execute("select m, a, l, p, a is null, (a).no from t where id = 10")
    say(k, "columns", what=[(d.name, d.type_code >= 16384) for d in cur.description])
    # a prepared statement sees a type that changed
    for i in range(7):
        k.execute("select m from t where id = 10", prepare=True)
    k.execute("alter type mood rename value 'ok' to 'fine'")
    say(k, "select m::text from t where id = 10", prepare=True)
    k.execute("alter type mood add value 'mid' before 'happy'")
    say(k, "select count(*) from t where m < 'mid'")


def sessions(port, a, say):
    b, c = connect(port), connect(port, autocommit=False)
    for k in (b, c):
        k.execute("set search_path = types_check")
        k.commit()
    a.execute("create type num as enum ('one', 'three')")
    a.execute("create table n (v num unique, x int)")
    a.execute("insert into n values ('one', 1), ('three', 3)")
    # a new label cannot be used before it is committed; nobody else sees it
    say(c, "alter type num add value 'two' before 'three'")
    say(c, "insert into n values ('two', 2)")
    c.rollback()
    say(c, "select enumlabel from pg_enum where enumtypid = 'num'::regtype order by enumsortorder")
    say(c, "alter type num add value 'two' before 'three'")
    say(b, "select enum_range(null::num)::text")
    c.commit()
    say(b, "insert into n values ('two', 2)")
    say(b, "select v::text, x from n where v > 'one' order by v")
    say(b, "insert into n values ('two', 22)")
    # rolled back: a type, a domain's constraint, an attribute
    c.execute("create type gone as (a int)")
    say(b, "select null::gone")
    c.rollback()
    say(c, "select null::gone")
    c.rollback()
    a.execute("create domain small as int check (value < 10)")
    a.execute("create type pair as (a small, b int)")
    a.execute("create table s (d small, p pair)")
    a.execute("insert into s values (5, (6, 7))")
    c.execute("alter domain small drop constraint small_check")
    c.execute("insert into s values (50, (60, 7))")
    c.rollback()
    say(b, "insert into s values (50, null)")
    say(b, "insert into s values (5, (60, 1))")
    c.execute("alter type pair add attribute c text")
    say(c, "select p::text from s")
    c.rollback()
    say(b, "select p::text from s")
    # DDL on a type in use waits for the other transaction
    c.execute("alter type pair add attribute c text")
    got = []
    t = threading.Thread(target=lambda: got.append(run(b, "alter type pair add attribute d text")))
    t.start()
    t.join(0.4)
    say(a, "waits", what=t.is_alive())
    c.commit()
    t.join()
    say(a, "then", what=got)
    say(b, "select p::text from s")
    # cancelled DROP: the dependency is found
    say(b, "drop type pair")
    say(b, "drop type pair cascade")
    say(b, "select * from s")


def signals(port, a, say):
    b = connect(port, autocommit=False)
    b.execute("create temp table tt (a int)")
    b.execute("select pg_advisory_xact_lock(770)")
    pid = b.info.backend_pid
    say(a, "waits for the end", what=run(a, "select pg_terminate_backend(%s, 5000)", (pid,)))
    say(a, "select pg_try_advisory_lock(770), pg_advisory_unlock(770)")
    say(a, "its connection", what=run(b, "select 1")[:2])
    for sql in ("do $$ begin perform pg_sleep(20); exception when others then raise notice 'caught'; end $$", "select pg_sleep(20)"):
        for f in ("pg_terminate_backend", "pg_cancel_backend"):
            b = connect(port)
            got = []
            t = threading.Thread(target=lambda: got.append(run(b, sql)))
            t.start()
            time.sleep(0.4)
            began = time.time()
            r = run(a, f"select {f}(%s)", (b.info.backend_pid,))
            t.join()
            say(a, f, what=(r, got, time.time() - began < 5))
            if f == "pg_cancel_backend":
                say(b, "select 5")
    # one that waits for a lock
    k, b = connect(port), connect(port)
    k.execute("select pg_advisory_lock(771)")
    got = []
    t = threading.Thread(target=lambda: got.append(run(b, "select pg_advisory_lock(771)")))
    t.start()
    time.sleep(0.4)
    r = run(a, "select pg_terminate_backend(%s)", (b.info.backend_pid,))
    t.join()
    say(a, "waiting for a lock", what=(r, got))
    k = connect(port)
    say(a, "its own end", what=(run(k, "select pg_terminate_backend(pg_backend_pid())")[:2], run(k, "insert into nothing values (1)")[0], k.closed))
    say(a, "select pg_terminate_backend(999999999)")
    say(a, "select pg_terminate_backend(1, -1)")
    say(a, "select pg_cancel_backend(pg_backend_pid())")


def scenarios(port):
    out = []

    def say(k, s, *args, what=None, **kw):
        out.append((s, repr(run(k, s, *args, **kw) if what is None else what)))

    with connect(port) as a:
        fresh(a)
        drivers(a, say)
    with connect(port) as a:
        fresh(a)
        sessions(port, a, say)
        a.execute(CLEAN)
        signals(port, a, say)
    return out


def crash(binary):
    """types, and an index in the order of an enum, over kill -9"""
    data, port = tempfile.mkdtemp(), 5447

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
    a.execute("create type e as enum ('a', 'z')")
    a.execute("create domain d as int check (value > 0)")
    a.execute("create type c as (x d, y e)")
    a.execute("create table t (k e, v c)")
    a.execute("create index on t (k)")
    a.execute("insert into t select case when g % 2 = 0 then 'a' else 'z' end::e, (g, 'z')::c from generate_series(1, 100) g")
    a.execute("checkpoint")
    for i in range(30):
        a.execute(f"alter type e add value 'm{i}' before 'z'")
        a.execute(f"insert into t values ('m{i}', (1, 'm{i}'))")
    a.execute("alter type c add attribute w int")
    a.execute("alter type e rename value 'z' to 'last'")
    b = connect(port, autocommit=False)
    b.execute("create type lost as (a int)")
    b.execute("alter type e add value 'lost'")
    p.send_signal(signal.SIGKILL)
    p.wait()
    p = start()
    want = ["a"] * 50 + [f"m{i}" for i in range(30)] + ["last"] * 50
    with connect(port) as k:
        r = (
            [x[0] for x in run(k, "select k::text from t order by t.k")] == want,
            [x[0] for x in run(k, "select k::text from t where k >= 'm3' and k < 'm9' order by t.k")] == want[53:59],
            run(k, "select max((v).x), min((v).y)::text, count((v).w) from t"),
            run(k, "insert into t values ('a', (0, 'a', 1))")[1],
            run(k, "select 'lost'::e")[1],
            run(k, "select null::lost")[1],
            run(k, "create type lost as enum ('x')"),
        )
    p.terminate()
    p.wait()
    shutil.rmtree(data, ignore_errors=True)
    return r == (
        True,
        True,
        [(100, "m0", 0)],
        'value for domain d violates check constraint "d_check"',
        'invalid input value for enum e: "lost"',
        'type "lost" does not exist',
        "CREATE TYPE",
    ), r


ref, new = (scenarios(int(p)) for p in sys.argv[1:3])
for x, y in zip(ref, new):
    if x != y:
        bad += 1
        print("DIFF ", x[0], "\n   ref:", x[1], "\n   new:", y[1])
bad += len(ref) != len(new)
print("ok   " if not bad else "FAIL ", f"{len(ref) - bad} of {len(ref)} steps agree")
if len(sys.argv) > 3:
    ok, what = crash(os.path.abspath(sys.argv[3]))
    bad += not ok
    print("ok   " if ok else "FAIL ", "kill -9", "" if ok else what)
sys.exit(bool(bad))
