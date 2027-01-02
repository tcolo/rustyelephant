#!/usr/bin/env python3
"""Sessions that the server ends: transaction_timeout,
idle_in_transaction_session_timeout, idle_session_timeout, and databases that
do not exist. Each case runs on PostgreSQL, too, and has to end in the same
way, and neither too early nor much too late.

  python3 tests/driver/session_end_check.py 5433 5440
"""
import sys, threading, time
import psycopg

R, O = int(sys.argv[1]), int(sys.argv[2])
bad = 0
T = "set transaction_timeout = '400ms'"
X = "set idle_in_transaction_session_timeout = '400ms'"
S = "set idle_session_timeout = '400ms'"
LONG = "select count(*) from generate_series(1, 1000000000000)"
# statements, or how many seconds to wait; the last one is what counts
CASES = {
    "transaction_timeout, idle in a block": [T, "begin", "select 1", 1, "select 2"],
    "transaction_timeout, a statement in a block": [T, "begin", "select pg_sleep(5)"],
    "transaction_timeout, a statement that computes": [T, LONG],
    "transaction_timeout, many short statements": [T, "begin"] + [0.1, "select 1"] * 8,
    "transaction_timeout, one short transaction after the other": [T] + ["begin", 0.25, "commit"] * 4 + ["select 'fine'"],
    "transaction_timeout, outside a transaction": [T, "select 1", 0.8, "select 'fine'"],
    "transaction_timeout, set in the block": ["begin", T, 0.8, "select 1"],
    "transaction_timeout, one that runs already stays": [T, "begin", "set transaction_timeout = '1h'", 0.8, "select 1"],
    "transaction_timeout, switched off in the block": [T, "begin", "set transaction_timeout = 0", 0.8, "select 'fine'"],
    "transaction_timeout, set for the block only": ["begin", "set local transaction_timeout = '400ms'", "commit", "begin", 0.8, "select 'fine'"],
    "transaction_timeout, a block that has failed": [T, "begin", "select 1/0", 0.8, "select 1", "rollback", "select 'fine'"],
    "transaction_timeout, COMMIT AND CHAIN": [T, "begin", 0.25, "commit and chain", 0.25, "select 1", 0.5, "select 2"],
    "transaction_timeout, COMMIT in DO": [T, "do $$begin for i in 1..4 loop perform pg_sleep(0.2); commit; end loop; end$$", "select 'fine'"],
    "transaction_timeout, DO without COMMIT": [T, "do $$begin for i in 1..8 loop perform pg_sleep(0.2); end loop; end$$"],
    "transaction_timeout, not caught by a function": [T, "do $$begin perform pg_sleep(5); exception when others then null; end$$", "select 1"],
    "statement_timeout comes first": ["set statement_timeout = '200ms'", T, "select pg_sleep(5)", "select 'fine'"],
    "transaction_timeout comes first": ["set statement_timeout = '2s'", T, "select pg_sleep(5)"],
    "idle in a transaction": [X, "begin", 1, "select 1"],
    "idle in a transaction that has failed": [X, "begin", "select 1/0", 1, "select 1"],
    "idle in a transaction: a statement is not idle": [X, "begin", "select pg_sleep(0.8)", "select 'fine'"],
    "idle in a transaction: each statement begins anew": [X, "begin"] + [0.25, "select 1"] * 4 + ["select 'fine'"],
    "idle in a transaction: not outside one": [X, "select 1", 0.8, "select 'fine'"],
    "idle session": [S, 1, "select 1"],
    "idle session: not in a transaction": [S, "begin", 0.8, "select 'fine'"],
    "idle session: switched off": [S, "reset idle_session_timeout", 0.8, "select 'fine'"],
    "the role's locks go with it": ["create temp table x(a int)", X, "begin", "select pg_advisory_xact_lock(4711)", 1, "select 1"],
}


def connect(port, db="postgres", **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname=db, autocommit=True, **kw)


def run(port, steps, prepare):
    """what each step gave, and when the connection was closed"""
    out, start = [], time.time()
    with connect(port) as c:
        for s in steps:
            if not isinstance(s, str):
                time.sleep(s)
                continue
            try:
                r = c.execute(s, prepare=prepare)
                out.append(r.fetchall() if r.description else r.statusmessage)
            except psycopg.Error as e:
                out.append((e.sqlstate, str(e).split("\n")[0]))
            if c.closed:
                out.append("closed")
                break
    return out, time.time() - start


def main():
    global bad
    todo = [(name, prepare, port) for name in CASES for prepare in (False, True) for port in (R, O)]
    got = {}

    def work():
        while todo:
            k = todo.pop()
            try:
                got[k] = run(k[2], CASES[k[0]], k[1])
            except Exception as e:
                got[k] = (repr(e), 0)

    threads = [threading.Thread(target=work) for _ in range(6)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    for name in CASES:
        for prepare in (False, True):
            (want, a), (have, b) = got[name, prepare, R], got[name, prepare, O]
            ok = want == have and abs(a - b) < 0.5
            bad += not ok
            print("ok   " if ok else "FAIL ", name, "(prepared)" if prepare else "", "" if ok else f"\n  PostgreSQL {a:.2f} s {want}\n  here       {b:.2f} s {have}", flush=True)
    # one that waits for the client is told at once, and not when it asks
    for port in (R, O):
        c, d = connect(port), connect(port)
        c.execute(X)
        c.execute("begin")
        c.execute("select pg_advisory_xact_lock(4712)")
        t = time.time()
        d.execute("select pg_advisory_lock(4712)")
        t = time.time() - t
        ok = 0.3 < t < 1.5
        bad += not ok
        print("ok   " if ok else "FAIL ", f"its locks are free after the timeout ({port})", f"{t:.2f} s")
        d.close()
    for db in ("nodb", "Postgres", "x\"y", "nodb user=nobody"):
        said = []
        for port in (R, O):
            try:
                # (an unknown role comes first)
                name, _, user = db.partition(" user=")
                psycopg.connect(host="127.0.0.1", port=port, user=user or "postgres", dbname=name).close()
                said.append("connected")
            except psycopg.OperationalError as e:
                said.append([l.split("FATAL:")[1].strip() for l in str(e).split("\n") if "FATAL:" in l][:1])
        ok = said[0] == said[1]
        bad += not ok
        print("ok   " if ok else "FAIL ", f"the database {db}", said[1])
    sys.exit(bad > 0)


main()
