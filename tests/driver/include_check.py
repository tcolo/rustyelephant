#!/usr/bin/env python3
"""Random changes of a table whose indexes have INCLUDE columns, NULLS NOT
DISTINCT and options: queries that only read an index give the same rows as on
PostgreSQL, and the same statements fail.

usage: include_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]"""
import os
import random
import subprocess
import sys

real, ours, seed = sys.argv[1:4]
count = int(sys.argv[4]) if len(sys.argv) > 4 else 1200
rnd = random.Random(int(seed))
parts = rnd.random() < 0.4
sql = ["\\set VERBOSITY sqlstate", "set client_min_messages = warning;", "drop table if exists ic;", "set enable_seqscan = off;", "set enable_bitmapscan = off;"]
sql.append("create table ic(a int, b int, c numeric, d text, r int4range)" + (" partition by range (a);" if parts else ";"))
if parts:
    sql += ["create table ic1(d text, r int4range, c numeric, x int, b int, a int);", "alter table ic1 drop column x;", "alter table ic attach partition ic1 for values from (minvalue) to (10);", "create table ic2 partition of ic default;"]
sql.append(f"create unique index ic_u on ic (a, b) include (c, d) {rnd.choice(['', 'nulls not distinct'])} with (fillfactor=60);")
sql.append(f"create index ic_i on ic (b) include (d, a){rnd.choice(['', ' where b > 3'])};")
sql.append("create index ic_g on ic using gist (r) include (c, a);")
# (1 and 1.00 are equal: their order is that of the texts)
reads = [
    "select a, b, c, d from ic where a = {n} order by a, b, c::text, d",
    "select a, b, c from ic where a between {n} and {m} and c > 2 order by a, b, c::text",
    "select b, d, a from ic where b > 3 and b = {n} order by 1, 2, 3",
    "select r, c, a from ic where r @> {n} order by r, c::text, a",
    "select a, count(*), sum(c), min(d) from ic where a > {n} group by a order by a",
]
val = lambda top: "null" if rnd.random() < 0.08 else str(rnd.randint(0, top))
num = lambda: "null" if rnd.random() < 0.05 else rnd.choice(["1", "1.0", "1.00", "2", "2.50", "3", "7.0"])
txt = lambda: rnd.choice(["null", "'x'", "'yy'", "''", "'zebra'"])
rng = lambda: "null" if rnd.random() < 0.05 else "'[%d,%d)'" % ((k := rnd.randint(0, 20)), k + rnd.randint(1, 6))
open_ = False
for i in range(count):
    k = rnd.random()
    if k < 0.08:
        sql.append(rnd.choice(["commit;", "commit;", "rollback;"]) if open_ else "begin;")
        open_ = not open_
    elif k < 0.35:
        n = rnd.randint(0, 20)
        sql.append(rnd.choice(reads).format(n=n, m=n + rnd.randint(0, 6)) + ";")
    elif k < 0.65:
        rows = ",".join(f"({rnd.randint(0, 20) if rnd.random() < 0.9 else 'null'},{val(12)},{num()},{txt()},{rng()})" for _ in range(rnd.randint(1, 2)))
        sql.append(f"insert into ic values {rows}{rnd.choice(['', '', ' on conflict do nothing', ' on conflict (a, b) do update set c = excluded.c, d = excluded.d'])};")
    elif k < 0.9:
        what = rnd.choice([f"c = {num()}", f"d = {txt()}", f"c = c + 0.0, d = d || 'q'", f"r = {rng()}", f"b = {val(12)}", f"a = {rnd.randint(0, 20)}"])
        sql.append(f"update ic set {what} where a = {rnd.randint(0, 20)}{rnd.choice(['', f' and b = {rnd.randint(0, 12)}'])};")
    else:
        sql.append(f"delete from ic where {rnd.choice(['a', 'b'])} = {rnd.randint(0, 20)};")
if open_:
    sql.append("commit;")
sql.append("select * from ic order by a, b, c::text, d, r;")
name = f"/tmp/include_{seed}.sql"
with open(name, "w") as f:
    f.write("\n".join(sql) + "\n")
out = []
for port in (real, ours):
    out.append(subprocess.run(["bash", "-c", f"{os.environ.get('PSQL', 'psql')} -X -a -h 127.0.0.1 -p {port} -U postgres postgres -f {name} 2>&1"], capture_output=True, text=True).stdout.split("\n"))
bad = [(i, a, b) for i, (a, b) in enumerate(zip(*out)) if a != b]
differ = len(bad) + abs(len(out[0]) - len(out[1]))
print(f"seed {seed}: {count} statements, {sum('ERROR' in x for x in out[0])} fail in PostgreSQL, {differ} lines differ (partitions: {parts})")
for i, a, b in bad[:3]:
    print(f"  line {i}\n   before: {out[0][i - 1]}\n   PostgreSQL:    {a}\n   rustyelephant: {b}")
sys.exit(bool(differ))
