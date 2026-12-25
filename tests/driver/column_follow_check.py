"""Views, functions and policies while the columns of what they read are
renamed, added and dropped: random queries, with joins, WITH and set
operations, over tables with the same column names, against PostgreSQL. What each gives, and its definition, must be the
same after every change; and a view made from the definition must give the
same as the view.

usage: python3 column_follow_check.py REFERENCE_PORT PORT SEED [ROUNDS]
"""
import random, re, sys
import psycopg

REF, OURS, SEED = map(int, sys.argv[1:4])
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 60
rnd = random.Random(SEED)
conns = [psycopg.connect(host="127.0.0.1", port=p, user="postgres", dbname="postgres", autocommit=True, prepare_threshold=None) for p in (REF, OURS)]
NAMES = ["a", "b", "c", "d", "e", "x y", "order", "t1", "count"]
q = lambda n: '"%s"' % n if n in ("x y", "order") else n


def run(sql):
    out = []
    for c in conns:
        try:
            r = c.execute(sql)
            out.append(("ok", sorted(map(repr, r.fetchall()))) if r.description else ("ok", None))
        except psycopg.Error as e:
            out.append(("error", e.sqlstate))
    return out


class Query:
    """A random SELECT over tables {name: [columns]}"""

    def __init__(self, tables):
        self.tables, self.n = tables, 0

    def item(self, outer):
        t = rnd.choice(list(self.tables))
        cols = list(self.tables[t])
        # a table that a WITH query has the name of
        if t.startswith("follow."):
            self.n += 1
            return f"{t} s{self.n}", [(f"s{self.n}", c) for c in cols]
        self.n += 1
        alias = rnd.choice([t, f"s{self.n}"])
        kind = rnd.random()
        if kind < 0.15:
            k = rnd.randint(1, len(cols))
            new = rnd.sample(["m", "n", "o", "a", "b", "c", "d"], k)
            return f"{t} {alias}({', '.join(new)})", [(alias, c) for c in new + cols[k:]]
        if kind < 0.3 and outer < 2:
            sql, names = self.select(outer + 1, plain=True)
            return f"({sql}) s{self.n}", [(f"s{self.n}", c) for c in names]
        if kind < 0.45 and outer < 2:
            # an alias for a join, with names for some or none of its columns
            sql, inner, merged = self.source(outer + 1)
            if " join " in sql and not sql.startswith("("):
                self.n += 1
                j, names = f"j{self.n}", merged + [c for _, c in inner if c not in merged]
                if len(set(names)) < len(names) or rnd.random() < 0.3:
                    k = len(names) if len(set(names)) < len(names) else rnd.randint(1, len(names))
                    given = [f"g{i}" for i in range(k)]
                    return f"({sql}) {j}({', '.join(given)})", [(j, c) for c in given + names[k:]]
                return f"({sql}) {j}", [(j, c) for c in names]
        return (t if alias == t else f"{t} {alias}"), [(alias, c) for c in cols]

    def source(self, depth):
        sql, cols = self.item(depth)
        merged = []
        for _ in range(rnd.choice([0, 0, 1, 1, 2])):
            s2, c2 = self.item(depth)
            if {a for a, _ in cols} & {a for a, _ in c2}:
                continue
            visible = [c for _, c in cols if c not in merged] + merged
            common = [c for c in dict.fromkeys(c for _, c in c2) if visible.count(c) == 1 and [x for _, x in c2].count(c) == 1]
            join = rnd.choice(["join", "left join", "full join"])
            how = rnd.random()
            if common and how < 0.4:
                use = rnd.sample(common, 1)
                sql = f"{sql} {join} {s2} using ({', '.join(map(q, use))})"
                merged += [u for u in use if u not in merged]
            elif common and how < 0.6 and not merged:
                sql = f"{sql} natural {join} {s2}"
                names = [c for _, c in cols]
                merged += [c for c in dict.fromkeys(names) if c in [x for _, x in c2]]
            else:
                l, r = rnd.choice(cols), rnd.choice(c2)
                sql = f"{sql} {join.replace('full', 'left')} {s2} on {l[0]}.{q(l[1])} = {r[0]}.{q(r[1])}"
            cols = cols + c2
        return sql, cols, merged

    def ref(self, cols, merged, up=()):
        pool = cols + (list(up) if rnd.random() < 0.3 else [])
        a, c = rnd.choice(pool)
        same = [x for _, x in cols].count(c)
        return q(c) if (same == 1 or c in merged) and rnd.random() < 0.7 else f"{a}.{q(c)}"

    def select(self, depth=0, plain=False, up=()):
        k = rnd.random()
        if k < 0.2 and depth < 2:
            return self.with_query(depth, plain, up)
        if k < 0.3 and depth < 2:
            # a set operation
            (a, names), (b, more) = self.simple(depth, True, up), self.simple(depth, True, up)
            n = min(len(names), len(more))
            pick = lambda sql, cols, i: f"select {', '.join(q(c) for c in cols[:n])} from ({sql}) o{self.n}{i}"
            return f"{pick(a, names, 0)} {rnd.choice(['union', 'union all', 'except', 'intersect'])} {pick(b, more, 1)}", names[:n]
        return self.simple(depth, plain, up)

    def with_query(self, depth, plain, up):
        """WITH queries, which can have the name of a table"""
        outer, parts = dict(self.tables), []
        recursive = rnd.random() < 0.2
        for _ in range(rnd.randint(1, 2)):
            self.n += 1
            name = rnd.choice([f"w{self.n}"] * 3 + ([] if recursive else [t for t in outer if "." not in t and t[0] != "w" and "follow." + t not in self.tables]))
            if recursive:
                t = rnd.choice([t for t in outer if t in self.tables and t[0] != "w"] or [None])
                if t is None:
                    continue
                c, d = rnd.choice(outer[t]), rnd.choice(outer[t])
                sql, names = f"select {t}.{q(c)} as k from {t} union select {t}.{q(d)} from {t} join {name} on {name}.k = {t}.{q(c)}", ["k"]
                if "." in t:
                    continue
            else:
                sql, names = self.select(depth + 1, plain=True)
            given = [f"h{i}" for i in range(rnd.randint(1, len(names)))] if rnd.random() < 0.3 else []
            if recursive:
                given = []
            how = rnd.choice(["", "", "materialized ", "not materialized "])
            parts.append(f"{name}{'(' + ', '.join(given) + ')' if given else ''} as {how}({sql})")
            if name in self.tables:
                self.tables = {("follow." + t if t == name else t): c for t, c in self.tables.items()}
            self.tables = {**self.tables, name: given + names[len(given):]}
        body, names = self.simple(depth, plain, up)
        self.tables = outer
        return (f"with {'recursive ' if recursive else ''}{', '.join(parts)} {body}" if parts else body), names

    def simple(self, depth=0, plain=False, up=()):
        src, cols, merged = self.source(depth)
        r = lambda: self.ref(cols, merged, up)
        names, items = [], []
        grouped = not plain and rnd.random() < 0.2
        keys = [r() for _ in range(rnd.randint(1, 2))]
        for i in range(rnd.randint(1, 3)):
            e = rnd.choice(keys) if grouped else r()
            bare = e.split(".")[-1].strip('"')
            k = rnd.random()
            if k < 0.55 and bare not in names:
                items.append(e)
                names.append(bare)
            else:
                e = rnd.choice([e, f"{e} + 1", f"coalesce({e}, 0)", f"{e}::bigint"])
                n = rnd.choice([n for n in NAMES + ["p", "r", "s"] if n not in names])
                items.append(f"{e} as {q(n)}")
                names.append(n)
        if grouped:
            n = f"n{self.n}"
            items.append(f"count(*) as {n}")
            names.append(n)
        sql = f"select {', '.join(items)} from {src}"
        w = []
        if rnd.random() < 0.4:
            w.append(f"{r()} {rnd.choice(['>', '<', '<>'])} {rnd.randint(0, 3)}")
        if depth < 2 and rnd.random() < 0.3:
            sub = Query(self.tables)
            sub.n = self.n + 10 * (depth + 1)
            s, _ = sub.select(depth + 1, plain=True, up=cols if not merged else ())
            w.append(rnd.choice(["exists", "not exists"]) + f" ({s})")
        if w:
            sql += " where " + " and ".join(w)
        if grouped:
            sql += " group by " + ", ".join(keys)
        elif not plain and rnd.random() < 0.4:
            sql += " order by " + rnd.choice([q(rnd.choice(names)), "1", r() + " + 0"])
        return sql, names


bad = seen = queries = changes = 0


def compare(what, sql, history):
    global bad
    a, b = run(sql)
    if a != b:
        bad += 1
        if bad <= 5:
            print("DIFF", what, "\n  " + "\n  ".join(history[-14:]), "\n  PostgreSQL", str(a)[:600], "\n  here      ", str(b)[:600], flush=True)
    return a


for round_ in range(ROUNDS):
    history = []

    def do(sql):
        history.append(sql)
        return compare("command", sql, history)

    run("drop schema if exists follow cascade")
    run("create schema follow")
    run("set search_path = follow")
    tables = {}
    for t in ("t1", "t2", "t3"):
        cols = rnd.sample(NAMES[:6], rnd.randint(2, 4))
        tables[t] = cols
        do(f"create table {t} ({', '.join(q(c) + ' int' for c in cols)})")
        do(f"insert into {t} values " + ", ".join("(" + ", ".join(str(rnd.randint(0, 3)) for _ in cols) + ")" for _ in range(4)))
    made = []
    for i in range(6):
        sql, names = Query(tables).select()
        kind = rnd.choice(["view", "view", "view", "materialized view", "function"])
        if kind == "function":
            stmt = f"create function f{i}() returns setof record language sql begin atomic {sql}; end"
        else:
            stmt = f"create {kind} v{i} as {sql}"
        history.append(stmt)
        a, b = run(stmt)
        queries += 1
        if a[0] != b[0]:
            bad += 1
            print("DIFF create", stmt, a, b)
        if a[0] == b[0] == "ok":
            made.append((kind, i))
            if kind == "view":
                tables[f"v{i}"] = names
        else:
            history.pop()
    for step in range(6):
        t = rnd.choice(list(tables))
        view = t.startswith("v")
        cols = tables[t]
        k = rnd.random()
        fresh = [n for n in NAMES if n not in cols]
        if k < 0.6 or view:
            old, new = rnd.choice(cols), rnd.choice(fresh or ["zz"])
            stmt, after = f"alter {'view' if view else 'table'} {t} rename column {q(old)} to {q(new)}", [new if c == old else c for c in cols]
        elif k < 0.85:
            new = rnd.choice(fresh or ["zz"])
            stmt, after = f"alter table {t} add column {q(new)} int default 7", cols + [new]
        else:
            old = rnd.choice(cols)
            stmt, after = f"alter table {t} drop column {q(old)}", [c for c in cols if c != old]
        if not after or len(set(after)) != len(after):
            continue
        r = do(stmt)
        changes += 1
        if r[0] != "ok":
            history.pop()
            continue
        tables[t] = after
        for kind, i in made:
            if kind == "function":
                sql = f"select pg_get_functiondef('f{i}'::regproc)"
            else:
                if kind == "materialized view":
                    compare("refresh", f"refresh materialized view v{i}", history)
                compare(f"rows of v{i}", f"select * from v{i}", history)
                sql = f"select pg_get_viewdef('v{i}'::regclass)"
            a, b = run(sql)
            seen += 1
            # (which tables get a list of column aliases, and what is in it,
            # can differ: set_relation_column_names() numbers names that
            # repeat, where we keep those that the query had)
            x, y = (re.sub(r"\b(\w+) \1\b(?!\()", r"\1", str(z)) for z in (a, b))
            if x != y and not re.search(r"_\d|(FROM|JOIN) \(*[\w.]+ (\w+|\"[^\"]+\")\(|\) j\d+\(", x + y):
                bad += 1
                if bad <= 5:
                    print("DIFF definition", "\n  " + "\n  ".join(history[-14:]), "\n", a[1][0].replace("\\n", "\n") if a[1] else a, "\n", b[1][0].replace("\\n", "\n") if b[1] else b, flush=True)
            if kind != "function" and b[0] == "ok":
                text = conns[1].execute(sql).fetchone()[0].rstrip(";")
                try:
                    x = sorted(map(repr, conns[1].execute(text).fetchall()))
                    y = sorted(map(repr, conns[1].execute(f"select * from v{i}").fetchall()))
                    ok = x == y
                except psycopg.Error as e:
                    ok, x, y = False, str(e), text
                if not ok:
                    bad += 1
                    if bad <= 5:
                        print("DIFF the definition gives something else", "\n  " + "\n  ".join(history[-14:]), "\n", text, "\n", x, "\n", y, flush=True)
run("drop schema if exists follow cascade")
print(f"seed {SEED}: {queries} queries, {changes} changes, {seen} looks, {bad} differences")
sys.exit(bad > 0)
