"""Random window functions with frames of all kinds, on PostgreSQL and on
rustyelephant, with partitions in memory and on disk (work_mem at 64 kB).

    python3 frame_check.py PORT_POSTGRES PORT_RUSTYELEPHANT [SEED [N]]
"""
import random
import sys

import psycopg

ref_port, our_port = sys.argv[1:3]
seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
count = int(sys.argv[4]) if len(sys.argv) > 4 else 300
rnd = random.Random(seed)

SETUP = """
drop table if exists fr1, fr2;
create table fr1 (id int, p int, o int, v int, n numeric, t text, d date);
create table fr2 (id int, p int, o int, v int, n numeric, t text, d date);
insert into fr1 select i, i % 4, nullif(i * 7 % 13, 5), nullif(i * 11 % 17, 3), i / 3.0, 't' || i % 5, date '2000-01-01' + i * 5 % 23 from generate_series(1, 60) i;
insert into fr2 select i, i % 3, nullif(i * 7919 % 2003, 5), nullif(i * 104729 % 997, 3), i / 3.0, 't' || i % 50 || repeat('x', i % 30), date '2000-01-01' + i * 5 % 2300 from generate_series(1, 6000) i;
analyze fr1; analyze fr2;
"""
ours = psycopg.connect(host="localhost", port=our_port, user="postgres", dbname="postgres", autocommit=True)
ref = psycopg.connect(host="localhost", port=ref_port, user="postgres", dbname="postgres", autocommit=True)
for c in (ours, ref):
    for s in SETUP.split(";"):
        if s.strip():
            c.execute(s)


def bound(mode, start, big):
    k = rnd.choice([0, 1, 2, 5] + ([40] if big else []))
    if mode == "range":
        k = f"'{k} days'::interval" if order_by[0] == "d" else k
    options = [f"{k} preceding", "current row", f"{k} following"]
    options.append("unbounded preceding" if start else "unbounded following")
    return rnd.choice(options)


def window(big):
    global order_by
    order_by = rnd.choice(["o", "d", "id", "n", "o desc", "o nulls first", "d desc", "t, id", "id desc"])
    w = rnd.choice(["", "", "partition by p "]) + f"order by {order_by}"
    if rnd.random() < 0.15:
        return w
    mode = rnd.choice(["rows", "range", "groups"])
    if mode == "range" and "," in order_by:
        mode = "rows"
    frame = f"{mode} between {bound(mode, True, big)} and {bound(mode, False, big)}"
    exclude = rnd.choice(["", "", "", " exclude current row", " exclude group", " exclude ties", " exclude no others"])
    if big and (exclude or "following and unbounded" in frame or "row and unbounded" in frame or "preceding and unbounded following" in frame and not frame.startswith(f"{mode} between unbounded")):
        # (these start over for each row, on both)
        return f"{w} {mode} between {rnd.randrange(3)}{' preceding' if mode != 'range' or order_by[0] != 'd' else ' preceding'} and current row" if mode != "range" else w
    return f"{w} {frame}{exclude}"


def function():
    nulls = rnd.choice(["", "", " ignore nulls", " respect nulls"])
    return rnd.choice([
        "row_number()", "rank()", "dense_rank()", "percent_rank()", "cume_dist()", f"ntile({rnd.randrange(1, 9)})", "ntile(nullif(v, 4) + 1)",
        f"lag(v, {rnd.randrange(-2, 4)}){nulls}", f"lead(t, {rnd.randrange(4)}, 'none'){nulls}", "lag(v, o)",
        f"first_value(v){nulls}", f"last_value(v){nulls}", f"nth_value(t, {rnd.randrange(1, 5)}){nulls}", "nth_value(v, p + 1)",
        "sum(v)", "sum(v)", "count(*)", "count(v) filter (where v % 2 = 0)", "max(t)", "min(o)", "avg(n)", "array_agg(id)", "string_agg(t, '')", "sum(n) filter (where o > 3)",
    ])


def decided(f, w):
    """The window with an order that leaves no choice, if that matters"""
    by = w.split("order by ")[1]
    column = by.split(" rows")[0].split(" range")[0].split(" groups")[0]
    if column.split()[0] in ("id", "n") or ", id" in column:
        return w
    if not (" rows " in w or " exclude " in w or f.startswith(("row_n", "ntile", "lag", "lead", "first", "last", "nth", "array", "string"))):
        return w
    if " range " in w and (" days'" in w or any(c.isdigit() for c in w.split(" range ")[1])):
        return w.replace(f"order by {column}", "order by n").replace(" days'::interval", "'").replace("'", "")
    return w.replace(f"order by {column}", f"order by {column}, id")


bad = 0
for n in range(count):
    big = rnd.random() < 0.3
    t = "fr2" if big else "fr1"
    windows = [window(big) for _ in range(rnd.choice([1, 1, 2, 3]))]
    funcs = []
    for w in windows:
        for _ in range(rnd.choice([1, 2])):
            f = function()
            while big and f.startswith(("array_agg", "string_agg")):
                f = function()
            funcs.append(f"{f} over ({decided(f, w)})")
    q = f"select id, {', '.join(funcs)} from (select * from {t} order by id) s order by id"
    got = []
    for c in (ref, ours):
        c.execute(f"set work_mem = '{'64kB' if big else '4MB'}'")
        try:
            got.append(c.execute(q).fetchall())
        except psycopg.Error as e:
            got.append(str(e))
    if got[0] != got[1]:
        bad += 1
        print("DIFFERS:", q)
        if isinstance(got[0], list) and isinstance(got[1], list):
            print("  ", [x for x in zip(*got) if x[0] != x[1]][:2])
        else:
            print("  ", str(got[0])[:300], "|", str(got[1])[:300])
for c in (ours, ref):
    c.execute("drop table fr1, fr2")
print(f"{count} random windows, {bad} differ (seed {seed})")
sys.exit(bad > 0)
