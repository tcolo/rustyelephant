#!/usr/bin/env python3
"""Geometric types against PostgreSQL: every function, operator and cast that
has one, with random values; and random changes of a table with GiST and SP-GiST
indexes, whose searches and distances have to give the same rows.

usage: geo_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]"""
import os
import random
import subprocess
import sys

real, ours, seed = sys.argv[1:4]
count = int(sys.argv[4]) if len(sys.argv) > 4 else 3000
rnd = random.Random(int(seed))
psql = os.environ.get("PSQL", "psql")
TYPES = ["point", "lseg", "path", "box", "polygon", "line", "circle"]


# PostgreSQL's index can fail with "index returned tuples in wrong order" for
# distances from circles (rounding): it has to sort there
def run(port, *args):
    return subprocess.run(["bash", "-c", f'{psql} -X -v plus={"+0" if port == real else ""} -h 127.0.0.1 -p {port} -U postgres postgres "$@" 2>&1', "_", *args], capture_output=True, text=True).stdout


# ---------------------------------------------------------------- values
exact = rnd.random() < 0.5


def num():
    k = rnd.random()
    if k < 0.75:
        return str(rnd.randint(-6, 6))
    if k < 0.93:
        return repr(round(rnd.uniform(-8, 8), rnd.randint(1, 3 if exact else 12)))
    if k < 0.97:
        return rnd.choice(["1e-7", "0.0000011", "-0", "1e300", "1e-300", "1000000", "123456.789"])
    return rnd.choice(["Infinity", "-Infinity", "NaN"])


pt = lambda: f"({num()},{num()})"
size = lambda: str(abs(float(num()))) if rnd.random() < 0.95 else "0"


def text(ty):
    if ty == "point":
        return rnd.choice([pt(), pt()[1:-1], f" ( {num()} , {num()} ) "])
    if ty == "lseg":
        return rnd.choice([f"[{pt()},{pt()}]", f"{pt()},{pt()}", f"({pt()},{pt()})"])
    if ty == "box":
        return rnd.choice([f"{pt()},{pt()}", f"({pt()},{pt()})", f"{num()},{num()},{num()},{num()}"])
    if ty == "line":
        return rnd.choice([f"{{{num()},{num()},{num()}}}", f"[{pt()},{pt()}]"])
    if ty == "circle":
        r = size()
        return rnd.choice([f"<{pt()},{r}>", f"({pt()},{r})", f"{pt()},{r}"])
    p = ",".join(pt() for _ in range(rnd.randint(1, 6)))
    if ty == "path":
        return rnd.choice([f"[{p}]", f"({p})"])
    return f"({p})"


def broken(t):
    i = rnd.randrange(len(t) + 1)
    return rnd.choice([t[:i] + rnd.choice("()[]<>,{} x1") + t[i:], t[:i] + t[i + 1:], t + rnd.choice([")", " x", ","])]).replace("'", "")


def value(ty):
    if rnd.random() < 0.02:
        return f"null::{ty}"
    if ty in TYPES:
        return f"{ty} '{text(ty)}'"
    if ty in ("integer", "int4"):
        return str(rnd.randint(0, 9))
    if ty == "double precision":
        return f"'{num()}'::float8"
    return None


# ------------------------------------------------------- what there is
names = "{" + ",".join(TYPES) + "}"
q = f"""select 'o', oprname, case when oprleft = 0 then '' else oprleft::regtype::text end, oprright::regtype from pg_operator
 where (oprleft::regtype::text = any ('{names}') or oprright::regtype::text = any ('{names}')) and oid < 16384
union all select 'f', proname, array_to_string(array(select t::regtype::text from unnest(proargtypes) t), ','), prorettype::regtype from pg_proc
 where (prorettype::regtype::text = any ('{names}') or exists (select from unnest(proargtypes) t where t::regtype::text = any ('{names}'))) and oid < 16384
   and prokind = 'f' and proname !~ '_(in|out|recv|send)$' and proname !~ '^(gist|spg)' and not proretset
union all select 'c', '', castsource::regtype::text, casttarget::regtype from pg_cast where castsource::regtype::text = any ('{names}') order by 1, 2, 3, 4"""
known = [l.split("\t") for l in run(real, "-AtF", "\t", "-c", q).strip().split("\n")]

sql = ["\\set VERBOSITY terse", "set client_min_messages = warning;"]
for _ in range(count // 2):
    kind, name, left, right = rnd.choice(known)
    if kind == "o":
        a, b = (value(left) if left else ""), value(right)
        e = f"{a} {name} {b}" if a is not None and b else None
    elif kind == "f":
        args = [value(t) for t in left.split(",")] if left else []
        e = None if None in args else f'"{name}"({", ".join(args)})'
    else:
        e = f"({value(left)})::{right}"
    if e:
        sql.append(f"select {e};")
for _ in range(count // 20):
    ty = rnd.choice(TYPES)
    sql.append(f"select '{broken(text(ty))}'::{ty};")
    sql.append(f"select '{{{';'.join(chr(34) + text('box') + chr(34) for _ in range(2))}}}'::box[], array[{value('point')}, {value('point')}], (array[{value(ty)}])[1];")

# ------------------------------------------------------------ the indexes
keyed = ["point", "box", "polygon", "circle"]
sql += ["drop table if exists gc;", "create table gc(id int primary key, point point, box box, polygon polygon, circle circle);"]
used = {}
for ty in keyed:
    m = rnd.choice(["gist", "spgist", "spgist kd"] if ty == "point" else ["gist"] if ty == "circle" else ["gist", "spgist"])
    used[ty] = m
    sql.append(f"create index gc_{ty} on gc using {m.split()[0]} ({ty}{' kd_point_ops' if 'kd' in m else ''});")
usable = [k for k in known if k[0] == "o" and k[2] in keyed and (k[1] in ("<<", "&<", "&>", ">>", "<<|", "&<|", "|&>", "|>>", "&&", "@>", "<@", "~="))]


def plain(ty):
    n = lambda: round(rnd.uniform(-50, 50), 2)
    if ty == "point":
        return f"({n()},{n()})"
    x, y, w, h = n(), n(), rnd.uniform(0, 12), rnd.uniform(0, 12)
    if ty == "box":
        return f"({x},{y}),({x + w},{y + h})"
    if ty == "circle":
        return f"<({x},{y}),{w}>"
    return "(" + ",".join(f"({x + rnd.uniform(-w, w)},{y + rnd.uniform(-h, h)})" for _ in range(rnd.randint(2, 6))) + ")"


wide = lambda ty: f"({rnd.randint(-60, 0)},{rnd.randint(-60, 0)}),({rnd.randint(0, 60)},{rnd.randint(0, 60)})" if ty == "box" else f"<({rnd.randint(-30, 30)},{rnd.randint(-30, 30)}),{rnd.randint(5, 50)}>" if ty == "circle" else plain(ty)
some = lambda ty: "null" if rnd.random() < 0.04 else f"'{plain(ty)}'"
row = lambda i: f"({i}," + ",".join(some(t) for t in keyed) + ")"
next_id = 0


def insert(n):
    global next_id
    rows = ",".join(row(next_id + i) for i in range(n))
    next_id += n
    return f"insert into gc values {rows};"


sql += [insert(500) for _ in range(rnd.randint(1, 6))]
in_transaction = False
for _ in range(count // 4):
    k = rnd.random()
    if k < 0.04:
        sql.append(rnd.choice(["commit;", "rollback;"]) if in_transaction else "begin;")
        in_transaction = not in_transaction
    elif k < 0.12:
        sql.append(insert(rnd.randint(1, 30)))
    elif k < 0.2:
        ty = rnd.choice(keyed)
        sql.append(f"update gc set {ty} = {some(ty)} where id % 97 = {rnd.randint(0, 96)};")
    elif k < 0.24:
        sql.append(f"delete from gc where id % 211 = {rnd.randint(0, 210)};")
    else:
        sql.append(f"set enable_seqscan = {rnd.choice(['off', 'off', 'off', 'on'])}; set enable_bitmapscan = {rnd.choice(['on', 'off'])}; set enable_sort = {rnd.choice(['on', 'off'])};")
        if rnd.random() < 0.6:
            _, op, ty, other = rnd.choice(usable)
            cond = f"{ty} {op} '{wide(other)}'::{other}"
            if rnd.random() < 0.2:
                _, op, t2, other = rnd.choice(usable)
                cond += f" and {t2} {op} '{wide(other)}'::{other}"
            sql.append(f"select count(*), min(id), max(id), sum(id) from gc where {cond};")
        else:
            ty = rnd.choice([t for t in keyed if t != "circle" or used[t] == "gist"])
            p = f"point '{plain('point')}'"
            d = f"{ty} <-> {p}" if rnd.random() < 0.8 else f"{p} <-> {ty}"
            cond = f" where {ty} && '{wide(ty)}'" if ty != "point" and rnd.random() < 0.4 else " where point <@ box '(-30,-30),(30,30)'" if rnd.random() < 0.3 else ""
            # (the rows at the same distance are in no order)
            sql.append(f"select {d} from gc{cond} order by ({d}){" :plus" if ty == "circle" else ""} limit {rnd.choice([1, 5, 40, 3000])};")
if in_transaction:
    sql.append("commit;")
sql.append("select * from gc order by id;")
sql.append("drop table gc;")

name = f"/tmp/geo_{seed}.sql"
with open(name, "w") as f:
    f.write("".join(f"\\echo #{i}\n{x}\n" for i, x in enumerate(sql)))
a, b = (("\n" + run(p, "-f", name)).split("\n#") for p in (real, ours))
bad = [i for i, (x, y) in enumerate(zip(a, b)) if x != y]
if bad or len(a) != len(b):
    print(f"seed {seed}: {len(bad)} of {len(sql)} statements differ {used}")
    for i in bad[: int(os.environ.get("SHOW", "3"))]:
        n = a[i].split("\n")[0]
        x, y = a[i].split("\n"), b[i].split("\n")
        k = next((k for k, (p, q) in enumerate(zip(x, y)) if p != q), min(len(x), len(y)) - 1)
        print(f"  {sql[int(n)][:400] if n.isdigit() else n}\n    PostgreSQL: {x[k][:200]}\n    here:       {y[k][:200]}")
    sys.exit(1)
try:
    import psycopg
except ImportError:
    psycopg = None
if psycopg:
    # the send and recv functions
    from psycopg.adapt import Dumper
    from psycopg.pq import Format

    class Raw(bytes):
        pass

    con = [psycopg.connect(f"host=127.0.0.1 port={p} user=postgres dbname=postgres", autocommit=True) for p in (real, ours)]
    for ty in TYPES + ["box[]", "point[]"]:
        for _ in range(12):
            v = text(ty) if ty in TYPES else "{" + ";,"[ty != "box[]"].join(f'"{text(ty[:-2])}"' for _ in range(3)) + "}"
            got = []
            for c in con:
                oid = c.execute("select %s::regtype::oid::int", [ty]).fetchone()[0]

                class Send(Dumper):
                    format = Format.BINARY

                    def dump(self, obj):
                        return bytes(obj)

                Send.oid = oid
                c.adapters.register_dumper(Raw, Send)
                try:
                    b_ = c.cursor(binary=True).execute("select $1".replace("$1", f"'{v}'::{ty}")).pgresult.get_value(0, 0)
                    back = [c.execute("select (%b)::text", [Raw(x)]).fetchone()[0] for x in (b_,)]
                    for x in (b_[:-3], b_ + b"x"):
                        try:
                            back.append(c.execute("select (%b)::text", [Raw(x)]).fetchone()[0])
                        except psycopg.Error as e:
                            # (those of arrays have one code here)
                            back.append(e.sqlstate if ty in TYPES else "error")
                    got.append((b_, back))
                except psycopg.Error as e:
                    got.append((e.sqlstate, str(e).split("\n")[0]))
            if os.name == "nt":
                # (NaN has other bits in PostgreSQL there)
                got = [(g[0].replace(b"\x7f" + b"\xff" * 7, b"\x7f\xf8" + b"\0" * 6) if isinstance(g[0], bytes) else g[0], g[1]) for g in got]
            if got[0] != got[1]:
                print(f"seed {seed}: binary {ty} '{v}'\n  PostgreSQL: {got[0]}\n  here:       {got[1]}")
                sys.exit(1)
print(f"seed {seed}: the same ({len(sql)} statements, {used})")
