#!/usr/bin/env python3
"""Memory limits: statements that need too much fail with 53200, or go on on
disk up to temp_file_limit (53400), and the server stays up, usable and near its limit. Starts its own server.

  python3 tests/driver/memory_check.py target/release/rustyelephant-server
"""
import os, subprocess, sys, tempfile, threading, time
import psycopg

BIN, PORT = sys.argv[1], int(os.environ.get("PORT", 5447))
SERVER, STATEMENT = 800, 300
bad, peak = 0, 0
proc = subprocess.Popen([BIN, "-p", str(PORT), "-D", tempfile.mkdtemp(), "--max-memory", str(SERVER), "--statement-memory", str(STATEMENT)],
                        stderr=subprocess.DEVNULL)


def rss():
    try:
        return int(open(f"/proc/{proc.pid}/statm").read().split()[1]) * os.sysconf("SC_PAGE_SIZE") >> 20
    except (OSError, IndexError):
        return 0


def watch():
    global peak
    while proc.poll() is None:
        peak = max(peak, rss())
        time.sleep(0.005)


threading.Thread(target=watch, daemon=True).start()


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- got {got}", flush=True)


def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True)


def run(k, q):
    try:
        c = k.execute(q)
        return c.fetchone()[0] if c.description else c.statusmessage
    except psycopg.Error as e:
        return e.sqlstate or type(e).__name__


for _ in range(100):
    try:
        k = connect()
        break
    except psycopg.OperationalError:
        time.sleep(0.05)
run(k, "create table big(id int primary key, v text)")
run(k, "insert into big select g, repeat('x', 100) from generate_series(1, 100000) g")
run(k, "create table sink(a int, b text)")
BIG = [
    ("series", "select count(s) from (select generate_series(1, 1000000000) s) t"),
    ("numeric series", "select count(s) from (select generate_series(1::numeric, 1000000000) s) t"),
    ("timestamp series", "select count(s) from (select generate_series(timestamp '2000-01-01', timestamp '2900-01-01', interval '1 second') s) t"),
    ("infinite recursion", "with recursive t(n) as (select 1 union all select n + 1 from t) select n from t order by n desc"),
    ("doubling recursion", "with recursive t(n, s) as (select 1, 'x' union all select n + 1, s || s from t) select count(*) from t"),
    ("cross join", "select a.id from big a, big b order by b.v || a.id"),
    ("json_agg", "select length(json_agg(a.v)::text) from big a, generate_series(1, 100)"),
    ("sort", "select count(v) from (select a.v from big a, generate_series(1, 100) g order by a.v || a.id || g offset 0) s"),
    ("group by", "select count(*) from (select g, count(*) from generate_series(1, 100000000) g group by g) s"),
    ("string_agg", "select length(string_agg(repeat('x', 1000), '')) from generate_series(1, 1000000)"),
    ("array_agg", "select cardinality(array_agg(a.v)) from big a, generate_series(1, 100)"),
    ("insert", "insert into sink select a.id, b.v from big a, big b"),
    ("large values", "select count(distinct s) from (select repeat('x', 1000000) || g as s from generate_series(1, 100000) g) t"),
]
# malloc keeps more than what is counted
LIMIT = SERVER * 1.4
ON_DISK = ("infinite recursion", "cross join", "sort", "group by", "large values", "insert")
# (of each process, and workers are some of their own)
run(k, "set temp_file_limit = '100MB'")
for name, q in BIG:
    peak = 0
    r = run(k, q)
    check(f"{name}", r == ("53400" if name in ON_DISK else "53200") and peak < LIMIT, (r, f"peak {peak} MB"))
run(k, "reset temp_file_limit")
# what does not fit into work_mem goes to disk
time.sleep(0.3)
for name, q, want in (("a window on disk", "select sum(r)::bigint from (select row_number() over (order by a.id) r, lag(a.id) over (order by a.id) from big a, generate_series(1, 30)) s", 4500001500000),
                      ("EXCEPT on disk", "select count(*) from (select a.id + g * 100000 from big a, generate_series(1, 30) g except select a.id from big a) s", 3000000),
                      ("a recursion on disk", "with recursive t(n, id, v) as (select 1, id, v from big, generate_series(1, 10) union all select n + 1, id, v from t where n < 3) select count(*) from t", 3000000),
                      ("a sort on disk", "select count(*) from (select a.v from big a, generate_series(1, 30) order by a.v || a.id offset 1) s", 2999999),
                      ("a hash aggregate on disk", "select count(*) from (select g, count(*) from generate_series(1, 5000000) g group by g) s", 5000000),
                      ("a DISTINCT on disk", "select count(*) from (select distinct g::text from generate_series(1, 3000000) g) s", 3000000),
                      ("a hash join on disk", "select count(*) from (select a.id * 100 + g k, a.v from big a, generate_series(1, 30) g) x join (select a.id * 100 + g k, a.v from big a, generate_series(1, 30) g) y using (k)", 3000000)):
    peak = 0
    base = rss()
    r = run(k, q)
    check(name, r == want and peak < base + 150, (r, f"{base} MB, peak {peak} MB"))
# results that are larger than the memory of the server
for name, q in (("rows for the client", "select a.id, a.v from big a, generate_series(1, 100)"), ("sorted rows for the client", "select a.id, a.v from big a, generate_series(1, 30) order by a.v, a.id")):
    peak, n = 0, 0
    base = rss()
    with connect() as c:
        for _ in c.cursor().stream(q):
            n += 1
    check(name, n == (10000000 if "sorted" not in name else 3000000) and peak < base + 150, (n, f"{base} MB, peak {peak} MB"))
peak, n, base = 0, 0, rss()
with k.cursor().copy("copy (select a.id, a.v from big a, generate_series(1, 100)) to stdout") as c:
    for b in c:
        n += len(b)
check("COPY TO", n > 1000000000 and peak < base + 100, (n, f"{base} MB, peak {peak} MB"))
# rows that nobody keeps take no memory
for name, q, want in (("a series, counted", "select count(*) from generate_series(1, 20000000)", 20000000),
                      ("a cross join, counted", "select count(*) from big a, generate_series(1, 100)", 10000000),
                      ("a long recursion, counted", "with recursive t(n) as (select 1 union all select n + 1 from t where n < 3000000) select count(*) from t", 3000000),
                      ("endless recursion under LIMIT", "with recursive t(n) as (select 1 union all select n + 1 from t) select n from t offset 1000000 limit 1", 1000001)):
    time.sleep(0.3)
    peak = 0
    base = rss()
    r = run(k, q)
    check(name, r == want and peak < base + 60, (r, f"{base} MB, peak {peak} MB"))
check("the session goes on", run(k, "select count(*) from big") == 100000)
check("nothing was inserted", run(k, "select count(*) from sink") == 0)
check("a statement below the limit works", run(k, "select count(*) from generate_series(1, 1500000)") == 1500000)
time.sleep(0.3)
check("the memory is returned", rss() < STATEMENT, f"{rss()} MB")
for name, q, code in (("one huge value", "select length(repeat(repeat('x', 100000000), 1000000))", "54000"),
                      ("a huge replacement", "select length(replace(repeat('a', 100000), 'a', repeat('b', 100000)))", ("54000", "53200"))):
    r = run(k, q)
    check(name, r in code if isinstance(code, tuple) else r == code, r)

run(k, "begin")
run(k, "insert into sink values (1, 'x')")
r = run(k, BIG[0][1])
check("in a transaction block", (r, run(k, "select 1"), run(k, "rollback")) == ("53200", "25P02", "ROLLBACK"), r)
check("extended protocol", run(k, "select count(s) from (select generate_series(1, 1000000000) s) t") == "53200")

# COPY FROM STDIN: the server buffers the data
peak = 0
try:
    with k.cursor().copy("copy sink from stdin") as c:
        line = b"1\t" + b"y" * 1000 + b"\n"
        for _ in range(600):
            c.write(line * 1000)
    r = "finished"
except psycopg.Error as e:
    r = e.sqlstate
check("copy from stdin", r == "53200" and peak < LIMIT, (r, f"peak {peak} MB"))
check("copy leaves nothing", run(k, "select count(*) from sink") == 0)
with k.cursor().copy("copy sink from stdin") as c:
    c.write(b"1\tok\n")
check("the next copy works", run(k, "select b from sink") == "ok")

# many sessions together pass the server's limit before their own: they give
# way one at a time, so that some always finish
SORT = "select count(*) from (select g, g::text || 'x' from generate_series(1, 800000) g order by 2 offset {}) s"
LOAD = "insert into sink select g, repeat('y', 100) || g from generate_series(1, 100000) g offset {}"


def together(queries):
    global peak
    peak = 0
    out = []

    def session(q):
        with connect() as s:
            s.execute("begin")
            out.append(run(s, q))
            s.execute("rollback")
    ts = [threading.Thread(target=session, args=(q,)) for q in queries]
    [t.start() for t in ts]
    small = []
    while any(t.is_alive() for t in ts):
        small.append(run(k, "select count(*) from sink"))
        time.sleep(0.02)
    [t.join() for t in ts]
    return out, set(small)


done = lambda r: isinstance(r, int) or str(r).startswith("INSERT")
# (what is counted stays within a few percent of the limit; inserts leave more
# free memory in malloc's hands than sorts do)
for name, limit, queries in (("sorts", LIMIT, [SORT.format(i) for i in range(8)]), ("sixteen sorts", SERVER * 1.5, [SORT.format(i) for i in range(16)]),
                             ("sorts and inserts", SERVER * 1.75, [(SORT if i % 2 else LOAD).format(i) for i in range(8)])):
    rounds, highest = [], 0
    for _ in range(5):
        rounds.append(together(queries))
        highest = max(highest, peak)
    outs = [r for r, _ in rounds]
    check(f"concurrent {name}", highest < limit and all(r == "53200" or done(r) for o in outs for r in o), (outs, f"peak {highest} MB"))
    check(f"concurrent {name}: some finish every time", all(sum(map(done, o)) >= 2 for o in outs), outs)
    check(f"concurrent {name}: small ones go on meanwhile", all(s == {1} for _, s in rounds), [s for _, s in rounds])
    print("      finished:", *[sum(map(done, o)) for o in outs], f"- peak {highest} MB")
check("server is up", proc.poll() is None and run(connect(), "select 1") == 1)
proc.terminate()
sys.exit(bool(bad))
