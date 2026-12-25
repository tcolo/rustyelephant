#!/usr/bin/env python3
"""Random changes of tables with EXCLUDE, WITHOUT OVERLAPS and PERIOD
constraints, on PostgreSQL and on rustyelephant: the same statements have to
fail with the same SQLSTATE, and the tables have to end up the same.

usage: temporal_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]"""
import os
import random
import subprocess
import sys

real, ours, seed = sys.argv[1:4]
count = int(sys.argv[4]) if len(sys.argv) > 4 else 1500
rnd = random.Random(int(seed))
multi = rnd.random() < 0.5
parts = rnd.random() < 0.5
defer = rnd.choice(["", " deferrable", " deferrable initially deferred"])
fdefer = rnd.choice(["", " deferrable", " deferrable initially deferred"])
ty = "int4multirange" if multi else "int4range"


nulls = True


def span():
    if nulls and rnd.random() < 0.03:
        return "null"
    def one():
        a = rnd.randint(0, 40)
        kind = rnd.random()
        if kind < 0.03:
            return "empty"
        if kind < 0.06:
            return f"[{a},)"
        if kind < 0.09:
            return f"(,{a})"
        return f"[{a},{a + rnd.randint(1, 8)})"
    if multi:
        v = [x for x in (one() for _ in range(rnd.randint(1, 2))) if x != "empty"]
        return "'{" + ",".join(v) + "}'"
    return f"'{one()}'"


def key():
    return "null" if nulls and rnd.random() < 0.03 else f"'[{(k := rnd.randint(1, 4))},{k + 1})'"


sql = ["\\set VERBOSITY sqlstate", "set client_min_messages = warning;", "drop table if exists tc, tx, tp cascade;"]
by = " partition by list (id)" if parts else ""
sql.append(f"create table tp(id int4range, v {ty}, n int, primary key (id, v without overlaps)){by};")
sql.append(f"create table tx(n int, id int4range, v {ty}, w int, constraint tx_e exclude using gist (id with =, v with &&) where (w > 2){defer}, constraint tx_n exclude (n with =){defer}, constraint tx_u unique (id, v without overlaps){'' if rnd.random() < 0.5 else defer});")
if parts:
    sql += ["create table tp1 partition of tp for values in ('[1,2)','[3,4)');", "create table tp2 partition of tp default;"]
sql.append(f"create table tc(n int, id int4range, v {ty}, foreign key (id, period v) references tp{fdefer});")
open_ = False
for i in range(count):
    k = rnd.random()
    if k < 0.06:
        sql.append("commit;" if open_ else "begin;")
        open_ = not open_
        continue
    if open_ and k < 0.09:
        sql.append("rollback;")
        open_ = False
        continue
    if open_ and k < 0.12:
        sql.append(f"set constraints all {rnd.choice(['immediate', 'deferred'])};")
        continue
    t = rnd.choice(["tp", "tp", "tc", "tx"])
    if parts and t == "tp":
        # PostgreSQL 19.0 keeps one plan of the check for all partitions, but
        # it reads the partition that it was made for
        sql.append("discard plans;")
    where = f"id = {key()}" + rnd.choice(["", f" and v @> {rnd.randint(0, 45)}", f" and v && {span()}", f" and n % 3 = {rnd.randint(0, 2)}"])
    if rnd.random() < 0.55:
        rows = []
        size = rnd.choice([1, 1, 2, 3])
        # (which of the rows has the first error may differ)
        nulls = size == 1
        for j in range(size):
            n = i * 10 + j if t != "tx" or rnd.random() < 0.8 else rnd.randint(0, i * 10)
            rows.append(f"({key()},{span()},{n}" + (f",{rnd.randint(0, 9)})" if t == "tx" else ")"))
        nulls = True
        more = rnd.choice(["", "", "", " on conflict do nothing"] + ([" on conflict on constraint tx_e do nothing"] if t == "tx" else []))
        sql.append(f"insert into {t}(id,v,n{',w' if t == 'tx' else ''}) values {','.join(rows)}{more};")
    elif rnd.random() < 0.6:
        what = rnd.choice([f"v = {span()}", f"id = {key()}", f"v = v * {span()}", f"v = {span()}, id = {key()}"] + (["w = w + 1"] if t == "tx" else []))
        sql.append(f"update {t} set {what} where {where};")
    else:
        sql.append(f"delete from {t} where {where};")
if open_:
    sql.append("commit;")
for t in ["tp", "tc", "tx"]:
    sql.append(f"select '{t}', * from {t} order by n, id, v;")
name = f"/tmp/temporal_{seed}.sql"
with open(name, "w") as f:
    f.write("\n".join(sql) + "\n")
out = []
for port in (real, ours):
    both = subprocess.run(["bash", "-c", f"{os.environ.get('PSQL', 'psql')} -X -a -h 127.0.0.1 -p {port} -U postgres postgres -f {name} 2>&1"], capture_output=True, text=True).stdout
    out.append(both.split("\n"))
bad = [(i, a, b) for i, (a, b) in enumerate(zip(*out)) if a != b]
failed = sum("ERROR" in x for x in out[0])
print(f"seed {seed}: {count} statements, {failed} fail in PostgreSQL, {len(bad) + abs(len(out[0]) - len(out[1]))} lines differ (multi={multi} parts={parts}{defer}/{fdefer})")
for i, a, b in bad[:3]:
    print(f"  line {i}\n   before: {out[0][i - 1]}\n   PostgreSQL:    {a}\n   rustyelephant: {b}")
sys.exit(bool(bad))
