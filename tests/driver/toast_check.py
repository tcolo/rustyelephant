#!/usr/bin/env python3
"""Large values (TOAST) against PostgreSQL: random changes of tables whose
values are from a few bytes to some hundred kilobytes, compressible or not, in
several types, with savepoints, rollbacks, cursors, upserts, sorts, joins and
changes of the storage of columns.

With `race` instead: sessions that change large values at the same time as
others read them. Each row says what its value has to be, so a reader finds
any value that is mixed up, lost or of the wrong version.

usage: toast_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]
       toast_check.py race PORT_RUSTYELEPHANT SEED [SECONDS]"""
import os
import random
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")


def differ():
    real, ours, seed = sys.argv[1:4]
    count = int(sys.argv[4]) if len(sys.argv) > 4 else 300
    rnd = random.Random(int(seed))
    pick = rnd.choice

    def size():
        return pick([5, 100, 1500, 1990, 2050, 3000, 4100, 9000, 20000, 70000, 250000])

    def text():
        k = rnd.random()
        n = size()
        if k < 0.05:
            return "null"
        if k < 0.4:
            return f"noise({rnd.randint(1, 50)}, {n})"
        if k < 0.7:
            return f"repeat('{pick(['x', 'abc ', 'Lorem ipsum ', 'é€'])}', {max(n // 4, 1)})"
        if k < 0.9:
            return f"noise({rnd.randint(1, 50)}, {n // 2}) || repeat('-', {n // 2})"
        return pick(["''", "'short'"])

    def json():
        return pick([f"to_jsonb({text()}::text)", f"jsonb_build_object('a', {text()}::text, 'b', {rnd.randint(1, 9)})", f"(select jsonb_agg(g) from generate_series(1, {rnd.randint(1, 5000)}) g)", "'{}'"])

    def array():
        return pick([f"(select array_agg(g) from generate_series(1, {rnd.randint(1, 20000)}) g)", f"array[[{text()}, 'x'], ['y', {text()}]]::text[]::text[]"])

    def value(c):
        if c == "a":
            return text()
        if c == "j":
            return json()
        if c == "b":
            return f"convert_to({text()}, 'UTF8')"
        if c == "r":
            return pick([f"(select array_agg(g) from generate_series(1, {rnd.randint(1, 20000)}) g)", "'{}'", "null"])
        return str(rnd.randint(0, 20))

    cols = ["a", "j", "b", "r", "n"]
    keys = {"tt": "id int primary key", "tk": "id text primary key", "tn": "id int"}
    sql = ["set client_min_messages = warning;", "drop table if exists tt, tk, tn, tlog;",
           "create or replace function noise(seed int, n int) returns text language sql immutable as $$ select substr(string_agg(md5(seed || '_' || i), '' order by i), 1, n) from generate_series(1, n / 32 + 1) i $$;"]
    for t, k in keys.items():
        sql.append(f"create table {t} ({k}, a text, j jsonb, b bytea, r int[], n int);")
    sql += ["create index on tt (md5(a));", "create index on tt (n) include (id);", "create index on tn (n);",
            "create table tlog (t text, op text, old text, new text);",
            "create or replace function tlog() returns trigger language plpgsql as $$ begin insert into tlog values (tg_table_name, tg_op, case when tg_op <> 'INSERT' then md5(old::text) end, case when tg_op <> 'DELETE' then new.a end); return null; end $$;",
            "create trigger l after insert or update or delete on tt for each row execute function tlog();"]
    ident = lambda t: f"repeat('key{rnd.randint(1, 25)}', 200)" if t == "tk" else str(rnd.randint(1, 25))
    show = lambda t: f"select md5(id::text) i, length(a), md5(a), md5(j::text), md5(b), cardinality(r), md5(r::text), n from {t} order by {'id' if t != 'tn' else 'id, md5(a), md5(j::text), n, md5(b), md5(r::text)'};"
    depth = 0
    for _ in range(count):
        t = pick(list(keys))
        k = rnd.random()
        some = rnd.sample(cols, rnd.randint(1, 3))
        if depth and rnd.random() < 0.15:  # (an error may have ended it)
            sql.append(pick(["commit;", "rollback to s;"]))
            depth = 0 if sql[-1] == "commit;" else 1
        where = f"where id = {ident(t)}" if rnd.random() < 0.8 else f"where n = {rnd.randint(0, 20)}"
        if k < 0.3:
            c = pick(["", "", "on conflict do nothing", f"on conflict (id) do update set a = excluded.a || {t}.a, n = {t}.n + 1"]) if t != "tn" else ""
            sql.append(f"insert into {t} (id, {', '.join(some)}) values ({ident(t)}, {', '.join(value(c) for c in some)}) {c} returning md5(a), n;")
        elif k < 0.5:
            sql.append(f"update {t} set {', '.join(f'{c} = {value(c)}' for c in some)} {where};")
        elif k < 0.6:
            sql.append(pick([f"update {t} set n = n + 1 {where};", f"update {t} set a = a || 'x' {where} returning length(a);", f"update {t} set a = left(a, 500), j = j || '{{\"q\": 1}}' {where};", f"update {t} set b = b, a = substr(a, 1) {where};"]))
        elif k < 0.65:
            sql.append(f"delete from {t} {where} returning md5(a);")
        elif k < 0.7 and t != "tn":
            sql.append(f"update {t} set id = {ident(t)} {where};")
        elif k < 0.8:
            if depth == 0:
                sql.append(pick(["begin;", "begin isolation level repeatable read;"]))
                depth = 1
            else:
                what = pick(["savepoint s;", "savepoint s;", "rollback to s;", "commit;", "commit;", "rollback;", f"declare c{len(sql)} cursor for select md5(a) from {t} order by md5(a); fetch 3 from c{len(sql)};"])
                sql.append(what)
                if what in ("commit;", "rollback;"):
                    depth = 0
        elif k < 0.83 and not depth:  # (PostgreSQL refuses it while a cursor is open)
            sql.append(f"alter table {t} alter {pick(['a', 'b'])} set storage {pick(['main', 'external', 'extended'])};")
        elif k < 0.84:
            sql.append(pick([f"truncate {t};", f"alter table {t} add column z{len(sql)} int default 1;", f"vacuum {t};", "checkpoint;", f"alter table {t} set (toast_tuple_target = {pick([128, 1000, 4000])});"]))
        else:
            sql.append(pick([
                f"select count(*), sum(length(a)), sum(length(b)) from {t};",
                f"select md5(a), count(*) from {t} group by a order by 1;",
                f"select md5(a) from {t} order by a collate \"C\", md5(a);",
                f"select count(*) from {t} x join tt y on x.a = y.a;",
                f"select md5(string_agg(a, ',' order by md5(a))) from {t};",
                f"select distinct length(a) from {t} order by 1;",
                f"select n, md5(a) from {t} {where} order by 1, 2;",
                f"select id, n from tt where md5(a) = md5({text()}) order by 1;",
                f"select md5(max(a collate \"C\")), min(length(j::text)) from {t};",
                f"select md5(x::text) from {t} x order by 1;",
                f"select count(*) from {t} where a like '%xx%' or j ? 'a' or r @> array[1000];",
                show(t),
            ]))
    sql += ["commit;"] + [show(t) for t in keys] + ["select t, op, old, md5(new) from tlog order by 1, 2, 3, 4;", "drop table tt, tk, tn, tlog; drop function noise, tlog;"]
    path = f"/tmp/toast_check_{seed}"
    open(path + ".sql", "w").write("\n".join(sql) + "\n")
    for port, name in ((real, "real"), (ours, "ours")):
        subprocess.run(["bash", "-c", f"{psql} -X -a -v VERBOSITY=terse -h 127.0.0.1 -p {port} -U postgres postgres < {path}.sql > {path}.{name} 2>&1"])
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
    seconds = float(sys.argv[4]) if len(sys.argv) > 4 else 15
    connect = lambda: psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)
    with connect() as c:
        c.execute("drop table if exists race")
        c.execute("create table race (id int primary key, ver int, n int, a text, h text)")
        c.execute("create index on race (h)")
    end = time.time() + seconds
    done = {"writes": 0, "reads": 0, "conflicts": 0}
    wrong = []
    value = lambda i, v, n: random.Random(i * 1000003 + v).randbytes(n // 2 + 1).hex()[:n]

    def writer(k):
        rnd = random.Random(f"{seed}w{k}")
        with connect() as c:
            c.execute(f"set default_transaction_isolation = '{rnd.choice(['read committed', 'repeatable read'])}'")
            while time.time() < end:
                try:
                    with c.transaction(force_rollback=rnd.random() < 0.2):
                        for _ in range(rnd.randint(1, 4)):
                            i, v, n = rnd.randint(1, 15), rnd.randint(1, 10**9), rnd.choice([10, 2500, 9000, 60000])
                            a = value(i, v, n)
                            q = rnd.random()
                            if q < 0.5:
                                c.execute("insert into race values (%s, %s, %s, %s, md5(%s)) on conflict (id) do update set ver = excluded.ver, n = excluded.n, a = excluded.a, h = excluded.h", (i, v, n, a, a))
                            elif q < 0.7:
                                c.execute("update race set ver = %s, n = %s, a = %s, h = md5(%s) where id = %s", (v, n, a, a, i))
                            elif q < 0.85:
                                c.execute("update race set a = a, h = h where id = %s", (i,))
                            else:
                                c.execute("delete from race where id = %s", (i,))
                    done["writes"] += 1
                except (psycopg.errors.SerializationFailure, psycopg.errors.DeadlockDetected):
                    done["conflicts"] += 1

    def reader(k):
        rnd = random.Random(f"{seed}r{k}")
        with connect() as c:
            while time.time() < end:
                c.execute("begin isolation level repeatable read")
                first = None
                for _ in range(rnd.randint(1, 4)):
                    rows = c.execute(rnd.choice(["select id, ver, n, a, h from race order by id", "select id, ver, n, a, h from race where id > 0 order by id"])).fetchall()
                    for i, v, n, a, h in rows:
                        if a != value(i, v, n):
                            wrong.append((i, v, n, len(a)))
                    if first is not None and rows != first:
                        wrong.append("a snapshot changed")
                    first = rows
                    done["reads"] += 1
                    time.sleep(rnd.random() * 0.02)
                c.execute("commit")

    def checkpoints():
        with connect() as c:
            while time.time() < end:
                time.sleep(0.5)
                c.execute("checkpoint")

    errors = []

    def guarded(f, *a):
        try:
            f(*a)
        except Exception as e:  # noqa: BLE001
            errors.append(repr(e))

    threads = [threading.Thread(target=guarded, args=(writer, k)) for k in range(5)] + [threading.Thread(target=guarded, args=(reader, k)) for k in range(3)] + [threading.Thread(target=guarded, args=(checkpoints,))]
    [t.start() for t in threads]
    [t.join() for t in threads]
    with connect() as c:
        c.execute("drop table race")
    print(f"seed {seed}: {done}, {len(wrong)} wrong values, errors: {errors[:3]}", wrong[:3])
    return 1 if wrong or errors else 0


sys.exit(race() if sys.argv[1] == "race" else differ())
