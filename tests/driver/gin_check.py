#!/usr/bin/env python3
"""GIN indexes against PostgreSQL: random arrays and jsonb values are
inserted, changed, deleted and rolled back under changing indexes (several
columns, expressions, partial ones, jsonb_path_ops), and searched with every
operator that such an index has, with the index and without it.

With `race` instead: sessions that change values while others compare, in one
snapshot, what the index finds with what is there.

usage: gin_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]
       gin_check.py race PORT_RUSTYELEPHANT SEED [SECONDS]"""
import json
import os
import random
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")
WORDS = ["a", "b", "c", "key", "", "x y", "é", "1", "null", "true", "w" * 130, "w" * 131]


class Values:
    def __init__(self, rnd):
        self.rnd = rnd

    def ints(self, null=0.05):
        r = self.rnd
        k = r.random()
        if k < null:
            return "null"
        if k < 0.12:
            return "'{}'::int[]"
        n = r.choice([1, 1, 2, 3, 5, 12])
        items = ["null" if r.random() < 0.04 else str(min(int(r.expovariate(0.15)), 60)) for _ in range(n)]
        if n == 12 and r.random() < 0.4:
            return f"'{{{','.join('{' + ','.join(items[i:i + 4]) + '}' for i in (0, 4, 8))}}}'::int[]"
        return f"'{{{','.join(items)}}}'::int[]"

    def texts(self, null=0.05):
        r = self.rnd
        if r.random() < null:
            return "null"
        items = ["null" if r.random() < 0.04 else "'" + r.choice(WORDS) + "'" for _ in range(r.choice([0, 1, 1, 2, 3]))]
        return f"array[{','.join(items)}]::text[]"

    def scalar(self):
        r = self.rnd
        return r.choice([None, True, False, r.randint(0, 6), r.randint(0, 6), 1.5, "1.0#", "1.50#", "100#", "1e2#", r.choice(WORDS), r.choice(WORDS)])

    def tree(self, depth=0):
        r = self.rnd
        k = r.random()
        if depth > 2 or k < 0.35 and depth:
            return self.scalar()
        if k < 0.6:
            return [self.tree(depth + 1) for _ in range(r.choice([0, 1, 1, 2, 3]))]
        return {r.choice(WORDS[:7]): self.tree(depth + 1) for _ in range(r.choice([0, 1, 1, 2, 3]))}

    def json(self, null=0.05):
        r = self.rnd
        if r.random() < null:
            return "null"
        # ("...#" stands for a number that Python would write otherwise)
        s = json.dumps(self.scalar() if r.random() < 0.08 else self.tree(), ensure_ascii=False)
        for n in ("1.0", "1.50", "100", "1e2"):
            s = s.replace(f'"{n}#"', n)
        return f"'{s}'::jsonb"

    def literal(self):
        r = self.rnd
        return r.choice(["null", "true", "false", str(r.randint(0, 6)), "1.0", "1.5", "100", *(f'"{w}"' for w in WORDS[:8]), f'"{WORDS[10]}"'])

    def path(self, base="$"):
        r = self.rnd
        s = base
        for _ in range(r.choice([0, 1, 1, 2, 3])):
            s += r.choice([f'."{r.choice(WORDS[:5])}"', '."a"', '."b"', ".*", "[*]", "[0]", ".**", ".size()", ".type()", "[last]"])
        return s

    def condition(self, base="$", depth=0):
        r = self.rnd
        k = r.random()
        if depth < 2 and k < 0.25:
            return f"({self.condition(base, depth + 1)}) {r.choice(['&&', '||'])} ({self.condition(base, depth + 1)})"
        if depth < 2 and k < 0.32:
            return f"!({self.condition(base, depth + 1)})"
        if k < 0.42:
            return f"exists({self.query(base, depth + 1)})"
        a, b = self.path(base), self.literal()
        if r.random() < 0.2:
            a, b = b, a
        return f"{a} {r.choice(['==', '==', '==', '==', '!=', '>', '<='])} {b}"

    def query(self, base="$", depth=0):
        r = self.rnd
        s = self.path(base)
        if depth < 3 and r.random() < 0.6:
            s += f" ? ({self.condition('@', depth + 1)})"
            if r.random() < 0.3:
                s += r.choice(['."a"', "[*]", ".*"])
        return s

    def where(self):
        r = self.rnd
        k = r.randrange(11)
        if k < 3:
            c = r.choice(["a", "a", "array[n, cardinality(a)]"])
            one = f"{c} {r.choice(['@>', '@>', '<@', '&&', '='])} {self.ints(0.01)}"
            return one if r.random() < 0.8 else f"{self.ints(0.01)} {r.choice(['@>', '<@', '&&', '='])} {c}"
        if k == 3:
            return f"t {r.choice(['@>', '<@', '&&', '='])} {self.texts(0.01)}"
        if k < 6:
            return f"j @> {self.json(0.01)}" if r.random() < 0.8 else f"{self.json(0.01)} <@ j"
        if k == 6:
            return r.choice([f"j ? '{r.choice(WORDS)}'", f"j ?| {self.texts(0.01)}", f"j ?& {self.texts(0.01)}"])
        if k < 9:
            mode = r.choice(["", "", "strict "])
            return f"j @? '{mode}{self.query()}'"
        mode = r.choice(["", "", "strict "])
        return f"j @@ '{mode}{self.condition()}'"


INDEXES = ["(a)", "(t)", "(j)", "(j jsonb_path_ops)", "(a, t)", "(a, j)", "(t, j jsonb_path_ops, a)", "((array[n, cardinality(a)]))", "(a) where n > 5", "(j) where t is not null", "(j, a) with (fastupdate = off)"]


def differ():
    real, ours, seed = sys.argv[1:4]
    count = int(sys.argv[4]) if len(sys.argv) > 4 else 1200
    rnd = random.Random(int(seed))
    v, pick = Values(rnd), rnd.choice
    sql = ["\\set ON_ERROR_ROLLBACK on", "set client_min_messages = warning;", "drop table if exists gin_t, gin_k, gin_n cascade;",
           "create table gin_t (id int primary key, n int, a int[], t text[], j jsonb);", "create table gin_k (id text, x int, n int, a int[], t text[], j jsonb, primary key (x, id));",
           "create table gin_n (id int, n int, a int[], t text[], j jsonb);"]
    tables = ["gin_t", "gin_k", "gin_n"]
    row = lambda: f"{rnd.randint(0, 10)}, {v.ints()}, {v.texts()}, {v.json()}"
    made = {t: [] for t in tables}
    number = 0

    def index(t):
        nonlocal number
        number += 1
        made[t].append(f"gin_i{number}")
        return f"create index gin_i{number} on {t} using gin {pick(INDEXES)};"

    def insert(t, i):
        return f"insert into {t} ({'id, x' if t == 'gin_k' else 'id'}, n, a, t, j) values ({f'{chr(39)}k{i}{chr(39)}, {i % 3}' if t == 'gin_k' else i}, {row()})"

    for t in tables:
        sql += [index(t), index(t)] + [insert(t, i) + ";" for i in range(250)] + [index(t), index(t), f"analyze {t};"]
    deep = 0
    for i in range(count):
        t = pick(tables)
        k = rnd.random()
        key = lambda: f"id = 'k{rnd.randint(0, 270)}'" if t == "gin_k" else f"id = {rnd.randint(0, 270)}"
        where = lambda: key() if rnd.random() < 0.7 else v.where()
        if k < 0.6:
            w = " and ".join(v.where() for _ in range(pick([1, 1, 1, 2, 3])))
            if rnd.random() < 0.15:
                w += pick([" and n > 5", " and n > 7", " and t is not null", " and a is null"])
            sql.append(pick(["set enable_seqscan = off;", "set enable_seqscan = off;", "reset enable_seqscan;"]))
            sql.append(f"select count(*), md5(string_agg(id::text, ',' order by id::text)) from {t} where {w};")
        elif k < 0.64:
            op = pick(["x.a @> y.a", "x.a && y.a", "x.j @> y.j", "x.a <@ y.a", "x.t @> y.t and x.a && y.a", "x.a = y.a"])
            sql += [f"set enable_seqscan = {pick(['on', 'off'])};", f"select y.n, count(x.id), sum(x.n) from {pick(tables)} y {pick(['join', 'left join'])} {t} x on {op} where y.n < 3 group by 1 order by 1;"]
        elif k < 0.72:
            some = rnd.sample([f"a = {v.ints()}", f"t = {v.texts()}", f"j = {v.json()}", f"n = {rnd.randint(0, 10)}", "a = array[n, 7]", "a = a[2:]", "j = j || '{\"a\": 1}'", "j = j - 'a'"], 1)
            sql.append(f"update {t} set {some[0]} where {where()};")
        elif k < 0.77:
            sql.append(f"delete from {t} where {where()};")
        elif k < 0.84:
            c = pick(["", "", " on conflict do nothing"]) if t == "gin_n" else pick(["", " on conflict do nothing", f" on conflict ({'x, id' if t == 'gin_k' else 'id'}) do update set a = excluded.a || {t}.a, j = excluded.j"])
            sql.append(insert(t, rnd.randint(0, 270)) + c + ";")
        elif k < 0.86 and t != "gin_n":
            sql.append(f"update {t} set id = {f'{chr(39)}k{rnd.randint(0, 270)}{chr(39)}' if t == 'gin_k' else rnd.randint(0, 270)} where {key()};")
        elif k < 0.88:
            sql.append(index(t) if len(made[t]) < 6 else f"drop index if exists {made[t].pop(rnd.randrange(len(made[t])))};")
        elif k < 0.95:
            if not deep:
                sql += ["begin;", "savepoint s;"]
                deep = 1
            else:
                sql.append(pick(["rollback;", "commit;", "rollback to s;", "savepoint s;"]))
                deep = 0 if sql[-1] in ("rollback;", "commit;") else 1
        elif not deep:
            sql.append(pick([f"vacuum {t};", f"reindex table {t};", f"analyze {t};", f"truncate {t};" if rnd.random() < 0.1 else f"vacuum full {t};", f"insert into {t} select {'id, x + 5' if t == 'gin_k' else 'id + 1000'}, n, a, t, j from {t} where n = 3 on conflict do nothing;"]))
    sql += ["commit;"] + [f"select * from {t} order by id::text, {t}::text;" for t in tables]
    path = f"/tmp/gin_check_{seed}"
    open(path + ".sql", "w").write("\n".join(sql) + "\n")
    for port, name in ((real, "real"), (ours, "ours")):
        subprocess.run(["bash", "-c", f"{psql} -X -a -h 127.0.0.1 -p {port} -U postgres postgres < {path}.sql > {path}.{name} 2>&1"])
    a, b = (open(f"{path}.{n}").read() for n in ("real", "ours"))
    if a == b:
        print(f"seed {seed}: the same, {len(sql)} statements, {a.count('ERROR:')} errors")
        return 0
    print(f"seed {seed}: DIFFERENT, see diff {path}.real {path}.ours")
    return 1


def race():
    import threading
    import time

    import psycopg

    port, seed = sys.argv[2:4]
    seconds = float(sys.argv[4]) if len(sys.argv) > 4 else 20
    connect = lambda: psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)
    with connect() as c:
        c.execute("drop table if exists gin_r")
        c.execute("create table gin_r (id int primary key, a int[], j jsonb)")
        c.execute("insert into gin_r select g, array[g % 7, g % 50], jsonb_build_object('k', g % 9) from generate_series(1, 2000) g")
        c.execute("create index gin_r_a on gin_r using gin (a)")
        c.execute("create index gin_r_j on gin_r using gin (j jsonb_path_ops, a)")
    stop = time.time() + seconds
    done, failed, wrong = [0, 0], [0], []

    def write(n):
        r = random.Random(f"{seed}w{n}")
        with connect() as c:
            while time.time() < stop:
                try:
                    with c.transaction():
                        for _ in range(r.randint(1, 4)):
                            i = r.randint(1, 2200)
                            k = r.random()
                            if k < 0.7:
                                c.execute("update gin_r set a = array[%s, %s, %s]::int[], j = jsonb_build_object('k', %s::int) where id = %s", (r.randint(0, 6), r.randint(0, 49), i, r.randint(0, 8), i))
                            elif k < 0.85:
                                c.execute("delete from gin_r where id = %s", (i,))
                            else:
                                c.execute("insert into gin_r values (%s, array[%s::int], '{\"k\": 3}') on conflict (id) do update set a = excluded.a", (i, r.randint(0, 6)))
                        if r.random() < 0.2:
                            raise psycopg.Rollback()
                    done[0] += 1
                except (psycopg.errors.SerializationFailure, psycopg.errors.DeadlockDetected):
                    failed[0] += 1

    def read(n):
        r = random.Random(f"{seed}r{n}")
        with connect() as c:
            while time.time() < stop:
                w = r.choice([f"a @> '{{{r.randint(0, 6)},{r.randint(7, 49)}}}'", f"a && '{{{r.randint(0, 49)}}}'", f"j @> '{{\"k\": {r.randint(0, 8)}}}'", f"j @> '{{\"k\": {r.randint(0, 8)}}}' and a @> '{{{r.randint(0, 6)}}}'"])
                with c.transaction():
                    c.execute("set transaction isolation level repeatable read")
                    c.execute("set local enable_seqscan = off")
                    a = c.execute(f"select id, a, j from gin_r where {w} order by id").fetchall()
                    c.execute("set local enable_seqscan = on")
                    c.execute("set local enable_bitmapscan = off")
                    b = c.execute(f"select id, a, j from gin_r where {w} order by id").fetchall()
                if a != b:
                    wrong.append((w, len(a), len(b)))
                done[1] += 1

    threads = [threading.Thread(target=f, args=(n,)) for f in (write, read) for n in range(4)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    print(f"race {seed}: {done[0]} transactions ({failed[0]} failed), {done[1]} comparisons, {len(wrong)} wrong {wrong[:3]}")
    return bool(wrong) or not done[0] or not done[1]


sys.exit(race() if sys.argv[1] == "race" else differ())
