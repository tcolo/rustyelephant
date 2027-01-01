"""Random joins of small tables with NULLs, under different enable_...
settings: both servers have to give the same rows (all of them as a sum of
hashes, or the first ones in an order).

usage: python3 join_check.py REF_PORT OXIDE_PORT [SEED [QUERIES]]
"""

import random
import sys

import psycopg

seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
n = int(sys.argv[4]) if len(sys.argv) > 4 else 400
R = random.Random(seed)
setup = """set client_min_messages=error; drop table if exists f0,f1,f2,f3,f4;
create table f0(a int primary key,b int,c text); create table f1(a int,b int,c text); create table f2(a int,b int,c text, primary key(a,b)); create table f3(a bigint,b int unique,c text); create table f4(a int,b bigint,c text);
insert into f0 select i, nullif(i%7,3), 'x'||(i%5) from generate_series(1,40) i;
insert into f1 select nullif(i%11,4), nullif(i%5,2), case when i%6<>0 then 'x'||(i%7) end from generate_series(1,60) i;
insert into f2 select i%13, i, 'x'||(i%3) from generate_series(1,50) i;
insert into f3 select nullif(i%9,1), case when i%8<>0 then i end, 'x'||(i%4) from generate_series(1,45) i;
insert into f4 select nullif(i%6,0), nullif(i%10,5), null from generate_series(1,20) i;
create index on f1(a); create index on f1(b,a); create index on f3(a); create index on f4(b);
create index on f1(c, a) where b > 1; create index on f0(b, c);
update f1 set b = b + 1 where a = 3; delete from f2 where b = 9; update f0 set c = 'y' || a where b = 2; insert into f3 values (3, 99, 'late');
vacuum analyze f0;vacuum analyze f1;vacuum analyze f2;vacuum analyze f3;analyze f4;
"""


def subquery(t, u, c, d):
    """EXISTS and IN, which become semi-joins and anti-joins"""
    f, g = f"f{R.randint(0,4)}", f"f{R.randint(0,4)}"
    no = R.choice(["", "", "not "])
    e = R.choice("ab")
    r = R.random()
    if r < 0.3:
        return f"{no}exists (select 1 from {f} z where z.{e} = {t}.{c}" + R.choice(["", f" and z.b > {R.randint(0,9)}", f" and z.b <> {u}.{d}", f" and {u}.{d} < 9"]) + ")"
    if r < 0.4:
        return f"{no}exists (select 1 from {f} z join {g} y on z.a = y.{e} where y.b = {t}.{c})"
    if r < 0.5:
        return f"{no}exists (select 1 from {f} z where z.a {R.choice(['<', '>='])} {t}.{c} and z.b = {R.randint(0,9)})"
    if r < 0.6:
        return f"{no}exists (select 1 from {f} z where z.{e} = {t}.{c} and {R.choice(['', 'not '])}exists (select 1 from {g} y where y.a = z.b))"
    if r < 0.8:
        return f"{t}.{c} {no}in (select {e} from {f} z" + R.choice(["", " where b < 20", f" where z.c = {u}.c", " group by 1", " order by 1 limit 5"]) + ")"
    if r < 0.86:
        return f"({t}.a, {t}.b) {no}in (select a, b from {f})"
    if r < 0.92:
        return f"{t}.{c} in (values (1), ({R.randint(2,9)}), (null))"
    return f"{t}.{c} {no}in (select z.a from {f} z left join {g} y on z.a = y.b where y.a is null)"


def cond(ts, depth=0):
    r = R.random()
    t = R.choice(ts)
    u = R.choice(ts)
    c = R.choice("ab")
    d = R.choice("ab")
    if R.random() < 0.05:
        return R.choice(["false", "true", "1 > 2", "null", f"({t}.{c} > 2) is true", f"{t}.{c} + 1 is not null", f"({t}.{c} = {u}.{d}) is not true"])
    if r < 0.5:
        if len(ts) > 1:
            while u == t:
                u = R.choice(ts)
        return f"{t}.{c} = {u}.{d}" if t != u else f"{t}.a = {t}.b"
    if r < 0.58:
        return f"{t}.c = {u}.c"
    if r < 0.61:
        return f"{t}.{c} between {u}.a and {u}.b" + R.choice(["", " + 2"])
    if r < 0.68:
        return f"{t}.{c} {R.choice(['<','>','<=','<>'])} {u}.{d}"
    if r < 0.76:
        return f"{t}.{c} {R.choice(['=','<','>','='])} {R.randint(0,12)}"
    if r < 0.80:
        return f"{t}.{c} is {R.choice(['','not '])}null"
    if r < 0.84:
        return f"coalesce({t}.{c},{R.randint(0,5)}) = {R.randint(0,5)}"
    if r < 0.87:
        return f"{t}.{c} in (1,3,{R.randint(0,9)})"
    if r < 0.90:
        return f"exists (select 1 from f1 z where z.a = {t}.{c} and z.b > {R.randint(0,4)})"
    if r < 0.93:
        return f"{t}.{c} = (select max(z.a) from f4 z where z.b < {u}.{d})"
    if r < 0.96:
        return subquery(t, u, c, d)
    if depth < 1:
        return "(" + cond(ts, 1) + " or " + cond(ts, 1) + ")"
    return "true"


class G:
    def __init__(s):
        s.k = 0

    def item(s, n):
        if n == 1:
            al = f"t{s.k}"
            s.k += 1
            r = R.random()
            f = f"f{R.randint(0,4)}"
            if r < 0.12:
                return f"(select a, b+0 as b, c from {f} where a>{R.randint(0,5)}) {al}", [al]
            if r < 0.18:
                return f"(select a, max(b) as b, min(c) c from {f} group by a) {al}", [al]
            if r < 0.22:
                return f"(select x.a, y.b, y.c from {f} x left join f2 y on x.a=y.a) {al}", [al]
            if r < 0.25:
                return f"(select a, b, c from {f} order by a, b, c limit 7) {al}", [al]
            if r < 0.28:
                return f"(select i as a, i+1 as b, 'x'||i as c from generate_series(1,{R.randint(0,8)}) i) {al}", [al]
            if r < 0.31:
                # functions side by side
                return f"rows from(generate_series(1,{R.randint(0,5)}), unnest(array[3,null,{R.randint(0,9)}]), unnest(array['x1','x2'])) {al}(a, b, c)", [al]
            if r < 0.33:
                return f"(select x.a, x.b, y.c from {f} x join {f} y on x.a=y.a where {R.choice(['false', 'x.b > 5', 'true'])}) {al}", [al]
            return f"{f} {al}", [al]
        k = R.randint(1, n - 1)
        l, a = s.item(k)
        r, b = s.item(n - k)
        j = R.choice(["join", "join", "left join", "left join", "right join", "full join"])
        ts = a + b
        if j == "full join":
            on = f"{R.choice(a)}.{R.choice('ab')} = {R.choice(b)}.{R.choice('ab')}" + ("" if R.random() < 0.6 else f" and {R.choice(a)}.b = {R.choice(b)}.a")
        else:
            # (a join by the same key, maybe of a table with itself)
            k = R.choice(["a", "b", "ab"])
            x, y = R.choice(a), R.choice(b)
            key = [f"{x}.{e} = {y}.{e}" for e in k] if R.random() < 0.3 else []
            on = (
                " and ".join(
                    key
                    + ([f"{R.choice(a)}.{R.choice('ab')} = {R.choice(b)}.{R.choice('ab')}"] if R.random() < 0.8 else [])
                    + [cond(ts) for _ in range(R.choice([0, 0, 1, 2]))]
                )
                or "true"
            )
        # (the ON of a join can come after those on its right side)
        if len(b) > 1 and R.random() < 0.3:
            r = r[1:-1]
        return f"({l} {j} {r} on {on})", ts


S = [
    "",
    "set enable_hashjoin=off;",
    "set enable_mergejoin=off;",
    "set enable_hashjoin=off;set enable_nestloop=off;",
    "set enable_nestloop=off;set enable_mergejoin=off;",
    "set enable_seqscan=off;",
    "set enable_hashjoin=off;set enable_mergejoin=off;",
    "set enable_hashjoin=off;set enable_seqscan=off;set enable_nestloop=off;",
    "set enable_sort=off;set enable_hashjoin=off;",
    "set enable_memoize=off;set enable_hashjoin=off;",
    "set enable_incremental_sort=off;",
    "set enable_self_join_elimination=off;",
    "set work_mem='64kB';set enable_hashjoin=off;set enable_mergejoin=off;",
    "set work_mem='64kB';",
    "set work_mem='64kB';set enable_mergejoin=off;set enable_nestloop=off;",
]
qs = []
for i in range(n):
    g = G()
    f, ts = g.item(R.choice([2, 2, 3, 3, 4, 5]))
    w = " and ".join(cond(ts) for _ in range(R.choice([0, 0, 1, 1, 2])))
    # (what is read of a few relations only may leave the others out)
    seen = ts if R.random() < 0.6 else R.sample(ts, R.randint(1, len(ts)))
    cols = [f"{t}.{c}" for t in seen for c in "abc"]
    R.shuffle(cols)
    cols = cols[: R.randint(2, 7)]
    q = f"select count(*), sum(hashtext(s::text)::bigint) from (select {', '.join(cols)} from {f}" + (f" where {w}" if w else "") + ") s"
    r = R.random()
    if r < 0.35:
        dr = R.choice(["", " desc"])
        q = (
            f"select {', '.join(cols)} from {f}"
            + (f" where {w}" if w else "")
            + " order by "
            + ", ".join(f"{k}{dr}" for k in range(1, len(cols) + 1))
            + f" limit {R.randint(1,30)}"
        )
    if r > 0.93:
        f, t = f"f{R.randint(0,4)}", R.choice(["", " where a > 3", " where b < 7 and a > 1", " where a is null"])
        q = f"select max(b), min(a), min(b), max(a) from {f}{t}"
    if 0.86 < r < 0.93:
        # one table and its subqueries
        q = f"select count(*), sum(a), min(c) from f{R.randint(0,4)} t where " + " and ".join(subquery("t", "t", R.choice("ab"), R.choice("ab")) for _ in range(R.randint(1, 3)))
    qs.append((R.choice(S), q))


def connect(port):
    c = psycopg.connect(host="localhost", port=port, user="postgres", dbname="postgres", autocommit=True)
    for q in setup.split(";"):
        if q.strip():
            c.execute(q)
    return c


def rows(c, settings, q):
    c.execute("reset all")
    for s in settings.split(";"):
        if s:
            c.execute(s)
    try:
        return c.execute(q).fetchall()
    except psycopg.Error as e:
        return e.sqlstate


ref, ours = connect(sys.argv[1]), connect(sys.argv[2])
bad = 0
for s, q in qs:
    a, b = rows(ref, s, q), rows(ours, s, q)
    if a != b:
        bad += 1
        print("DIFFERS", s, q, "\n  reference:", str(a)[:200], "\n  ours:", str(b)[:200])
for c in (ref, ours):
    c.execute("reset all")
    c.execute("drop table f0, f1, f2, f3, f4")
print(f"{n} random joins, {bad} differ (seed {seed})")
sys.exit(bool(bad))
