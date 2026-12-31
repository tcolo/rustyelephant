"""LATERAL items, which the join planner puts in any order that gives them the
rows that they read: random queries with subqueries, functions, VALUES and
correlated IN below inner and outer joins have to give the same rows as in
PostgreSQL.

usage: python3 lateral_check.py REF_PORT PORT [SEED [QUERIES]] [-v]
"""

import random
import sys

import psycopg

args = [a for a in sys.argv[1:] if a != "-v"]
seed = int(args[2]) if len(args) > 2 else 1
n = int(args[3]) if len(args) > 3 else 1000
show = "-v" in sys.argv
r = random.Random(seed)
servers = [psycopg.connect(host="127.0.0.1", port=int(p), user="postgres", dbname="postgres", autocommit=True) for p in args[:2]]


def run(q):
    out = []
    for c in servers:
        try:
            cur = c.execute(q)
            out.append(cur.fetchall() if cur.description else cur.rowcount)
        except psycopg.Error as e:
            out.append(("error", e.sqlstate, str(e).split("\n")[0]))
    return out


def must(q):
    a, b = run(q)
    if isinstance(a, tuple) or isinstance(b, tuple):
        sys.exit(f"{q}\n  {a}\n  {b}")


TABLES = ["lac1", "lac2", "lac3", "lacp"]


def fresh():
    must("drop table if exists lac1, lac2, lac3, lacp cascade")
    must("create table lac1 (a int primary key, b int, c int[])")
    must("create table lac2 (a int, b int, c int[]); create index on lac2 (a)")
    must("create table lac3 (a int, b int not null, c int[])")
    must("create table lacp (a int, b int, c int[]) partition by range (a); create index on lacp (a)")
    must("create table lacp1 partition of lacp for values from (minvalue) to (4); create table lacp2 partition of lacp default")
    for t in TABLES:
        m = r.choice([0, 1, 4, 7, 12, 60])
        a = "i" if t == "lac1" else f"nullif(i % {r.choice([3, 5, 9])}, {r.randrange(5)})"
        b = f"(i * 7) % {r.choice([4, 6, 11])}" if t == "lac3" else f"nullif((i * 7) % {r.choice([4, 6, 11])}, 3)"
        must(f"insert into {t} select {a}, {b}, case i % 4 when 0 then null when 1 then '{{}}' else array[i % 5, i % 3] end from generate_series(1, {m}) i")
        if r.random() < 0.8:
            must(f"analyze {t}")


class Query:
    """makes the items of FROM: each has the columns a and b"""

    def __init__(self):
        self.n = 0
        self.tables = set()

    def alias(self):
        self.n += 1
        return f"x{self.n}"

    def expr(self, seen):
        k = r.randrange(9)
        if not seen or k == 0:
            return str(r.randrange(8))
        x = f"{r.choice(seen)}.{r.choice('ab')}"
        if k < 6:
            return x
        if k == 6:
            return f"{x} + {r.randrange(3)}"
        if k == 7:
            return f"coalesce({x}, {r.randrange(5)})"
        return f"{x} - {r.choice(seen)}.{r.choice('ab')}"

    def cond(self, seen, deep=0):
        k = r.randrange(14)
        if k < 7:
            return f"{self.expr(seen)} = {self.expr(seen)}"
        if k < 9:
            return f"{self.expr(seen)} {r.choice(['<', '>', '<=', '<>'])} {self.expr(seen)}"
        if k == 9:
            return f"{self.expr(seen)} is {r.choice(['', 'not '])}null"
        if k == 10:
            return f"({self.cond(seen, 1)} or {self.cond(seen, 1)})"
        if deep:
            return "true"
        t, x = r.choice(TABLES), self.alias()
        if k == 11:
            return f"{self.expr(seen)} in (select {self.expr([x] + seen)} from {t} {x} where {self.cond([x] + seen, 1)}{r.choice(['', ' offset 0'])})"
        if k == 12:
            return f"{r.choice(['', 'not '])}exists (select 1 from {t} {x} where {self.cond([x] + seen, 1)})"
        return f"{self.expr(seen)} = (select max({x}.{r.choice('ab')}) from {t} {x} where {self.cond([x] + seen, 1)})"

    def item(self, seen, depth):
        """(text, aliases)"""
        k = r.randrange(13)
        x = self.alias()
        if k < 4 or depth > 2:
            self.tables.add(x)
            return f"{r.choice(TABLES)} {x}", [x]
        if k == 4:
            t, m = self.tree(seen, depth + 1)
            return (f"({t})" if len(m) > 1 else t), m
        if k == 5:
            return f"lateral (select {self.expr(seen)}, {self.expr(seen)}{r.choice(['', ' offset 0'])}) {x}(a, b)", [x]
        if k == 6:
            return f"lateral (values ({self.expr(seen)}, 1), (2, {self.expr(seen)})) {x}(a, b)", [x]
        if k == 7:
            return f"lateral generate_series({r.randrange(3)}, {self.expr(seen)}) with ordinality {x}(a, b)", [x]
        if k == 8:
            tables = [s for s in seen if s in self.tables]
            return f"lateral unnest({r.choice(tables)}.c) with ordinality {x}(a, b)" if tables else f"lac1 {x}", [x]
        t, m = self.tree(seen, depth + 1)
        both = m + seen
        where = f" where {self.cond(both)}" if r.random() < 0.7 else ""
        j = r.randrange(6)
        if j == 0:
            return f"lateral (select {self.expr(both)}, count(*) from {t}{where} group by 1) {x}(a, b)", [x]
        if j == 1:
            return f"lateral (select min({r.choice(m)}.a), max({r.choice(m)}.b + {self.expr(both)}) from {t}{where}) {x}(a, b)", [x]
        if j == 2:
            return f"lateral (select distinct {self.expr(both)}, {self.expr(both)} from {t}{where}) {x}(a, b)", [x]
        tail = r.choice(["", "", "", " offset 0"])
        return f"lateral (select {self.expr(both)}, {self.expr(both)} from {t}{where}{tail}) {x}(a, b)", [x]

    def tree(self, seen, depth):
        text, mine = self.item(seen, depth)
        for _ in range(r.choice([0, 1, 1, 2, 2, 3]) if depth < 2 else r.choice([0, 1])):
            k = r.randrange(10)
            if k < 2:
                t, m = self.item(seen, 3)
                # (the right side of these cannot read the left one)
                j = r.choice(["right join", "full join"])
                if j == "full join":
                    on = f"{r.choice(mine)}.a = {r.choice(m)}.b"
                else:
                    on = self.cond(mine + m, 1)
                text += f" {j} {t} on {on}"
            else:
                t, m = self.item(mine + seen, depth)
                j = r.choice(["join", "left join", "left join", "cross join"])
                text += f" {j} {t}" + ("" if j == "cross join" else f" on {r.choice(['true', self.cond(mine + m), self.cond(mine + m)])}")
            mine = mine + m
        return text, mine

    def make(self):
        items, seen = [], []
        for _ in range(r.choice([1, 2, 2, 3])):
            t, m = self.tree(seen, 0)
            items.append(t)
            seen = seen + m
        where = " and ".join(self.cond(seen) for _ in range(r.choice([0, 1, 1, 2])))
        cols = ", ".join(f"{x}.a, {x}.b" for x in seen)
        k = r.randrange(6)
        head = cols if k else f"count(*), sum({r.choice(seen)}.a), max({r.choice(seen)}.b)"
        return f"select {head} from {', '.join(items)}" + (f" where {where}" if where else "")


bad = i = errors = same = plans = rows = big = 0
for c in servers:
    c.execute("set statement_timeout = '8s'")
while i < n and bad < 5:
    if i % 50 == 0:
        fresh()
    q = Query().make()
    if r.random() < 0.15:
        must(f"set enable_{r.choice(['hashjoin', 'mergejoin', 'nestloop', 'memoize', 'material', 'seqscan'])} = {r.choice(['on', 'off'])}")
    a, b = run(q + " limit 60000")
    i += 1
    if isinstance(a, tuple) and isinstance(b, tuple) and a[1] == b[1]:
        errors += 1
        if show:
            print("error:", a[2], "--", q)
        continue
    # (too many rows for one of them)
    if "57014" in (a[1:2] or [None])[0:1] or (isinstance(b, tuple) and b[1] == "57014"):
        big += 1
        if show:
            print("slow:", q)
        continue
    if isinstance(a, list) and len(a) == 60000:
        continue
    if isinstance(a, list) and isinstance(b, list):
        rows += len(a)
        key = lambda t: [(v is None, str(v)) for v in t]
        a, b = sorted(a, key=key), sorted(b, key=key)
    if a != b:
        bad += 1
        print(f"--- {i}: {q}\n    PostgreSQL {str(a)[:300]}\n    here       {str(b)[:300]}")
        continue
    x, y = run(f"explain (costs off) {q}")
    if isinstance(x, list) and isinstance(y, list):
        plans += 1
        same += x == y
        if show and x != y:
            print(f"=== {i}: {q}\n" + "\n".join("P " + l[0] for l in x) + "\n" + "\n".join("R " + l[0] for l in y))
    elif x != y:
        bad += 1
        print(f"--- {i}: explain {q}\n    PostgreSQL {str(x)[:200]}\n    here       {str(y)[:300]}")
must("drop table if exists lac1, lac2, lac3, lacp cascade")
print(f"seed {seed}: {i} queries ({rows} rows, {errors} errors on both, {big} took too long), {bad} differences; {same} of {plans} plans are the same")
sys.exit(bad > 0)
