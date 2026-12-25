#!/usr/bin/env python3
"""Arrays against PostgreSQL: random arrays with several dimensions, lower
bounds and NULLs through every function and operator of arrays, subscripts and
slices, assignments in UPDATE and PL/pgSQL, sorting, grouping, joins,
aggregates, JSON and COPY.

usage: array_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]"""
import os
import random
import subprocess
import sys

real, ours, seed = sys.argv[1:4]
count = int(sys.argv[4]) if len(sys.argv) > 4 else 2000
rnd = random.Random(int(seed))
psql = os.environ.get("PSQL", "psql")
pick = rnd.choice
ELEMS = {
    "int": lambda: str(rnd.randint(-3, 9)),
    "bigint": lambda: str(rnd.randint(-3, 9)),
    "numeric": lambda: pick(["1", "1.0", "2.50", "-3", "NaN", "0"]),
    "float8": lambda: pick(["1", "1.5", "-0", "NaN", "Infinity", "2"]),
    "text": lambda: pick(["a", "B", "", "null", "x y", 'q"', "\\", "{", ",", "ab", "NULL "]),
    "bool": lambda: pick(["t", "f"]),
    "date": lambda: f"2020-01-0{rnd.randint(1, 5)}",
    "interval": lambda: pick(["1 day", "24:00:00", "1 mon"]),
}


# ---------------------------------------------------------------- values
def element(ty):
    if rnd.random() < 0.1:
        return pick(["NULL", "null"])
    v = ELEMS[ty]()
    if v == "" or v.lower() == "null" or any(c in v for c in ' "\\{},') or rnd.random() < 0.05:
        return '"' + v.replace("\\", "\\\\").replace('"', '\\"') + '"'
    return v


def shape():
    k = rnd.random()
    if k < 0.06:
        return []
    n = 1 if k < 0.5 else 2 if k < 0.83 else 3 if k < 0.96 else rnd.randint(4, 6)
    return [rnd.randint(1, 4 if n < 3 else 2) for _ in range(n)]


def body(ty, dims):
    if not dims:
        return "{}"
    if len(dims) == 1:
        return "{" + ",".join(element(ty) for _ in range(dims[0])) + "}"
    return "{" + ",".join(body(ty, dims[1:]) for _ in range(dims[0])) + "}"


def text(ty, dims=None):
    dims = shape() if dims is None else dims
    t = body(ty, dims)
    if dims and rnd.random() < 0.25:
        low = [rnd.randint(-2, 3) for _ in dims]
        t = "".join(f"[{l}:{l + d - 1}]" for l, d in zip(low, dims)) + "=" + t
    return t


def broken(t):
    i = rnd.randrange(len(t) + 1)
    return pick([t[:i] + pick('{}[]=:,"\\ x1') + t[i:], t[:i] + t[i + 1:]])


def array(ty, dims=None):
    k = rnd.random()
    if k < 0.02:
        return f"null::{ty}[]"
    t = text(ty, dims)
    if k < 0.05:
        t = broken(t)
    if k < 0.15 and ty in ("int", "bigint", "numeric"):
        d = rnd.randint(1, 3)
        rows = [f"[{','.join(ELEMS['int']() for _ in range(d if rnd.random() < 0.95 else d + 1))}]" for _ in range(rnd.randint(1, 3))]
        return f"array[{','.join(rows)}]::{ty}[]"
    return f"'{t}'::{ty}[]"


def one(ty):
    return "null::" + ty if rnd.random() < 0.08 else f"'{ELEMS[ty]()}'::{ty}"


def bound():
    return "null" if rnd.random() < 0.03 else str(rnd.randint(-3, 5))


def subs(n=None):
    n = n or pick([1, 1, 2, 2, 3, 4])
    slices = rnd.random() < 0.6
    return "".join(pick([f"[{bound()}:{bound()}]", f"[{bound()}:]", f"[:{bound()}]", "[:]", f"[{bound()}]"]) if slices else f"[{bound()}]" for _ in range(n))


FUNCTIONS = ["array_ndims(A)", "array_dims(A)", "array_length(A,I)", "array_upper(A,I)", "array_lower(A,I)", "cardinality(A)", "array_cat(A,A)", "array_append(A,E)", "array_prepend(E,A)",
             "array_remove(A,E)", "array_replace(A,E,E)", "array_position(A,E)", "array_position(A,E,I)", "array_positions(A,E)", "array_to_string(A,',')", "array_to_string(A,',','*')",
             "array_reverse(A)", "array_sort(A)", "array_sort(A,true)", "array_sort(A,true,false)", "trim_array(A,I)", "array_to_json(A)", "to_json(A)", "to_jsonb(A)", "array_larger(A,A)", "array_smaller(A,A)",
             "array_fill(E,array[I,I])", "array_fill(E,array[I,I],array[I,I])", "A::text", "A::text[]", "row(A,A)", "E = any (A)", "E < all (A)", "A is not distinct from A",
             "array(select unnest(A))", "array(select x from (values (A),(A)) v(x))", "array[A,A]", "array[A,A,A]", "array(select generate_subscripts(A,I))", "array(select generate_subscripts(A,I,true))",
             "json_populate_record(null::arr_row, json_build_object('a', A))", "A::varchar(1)[]", "greatest(A,A)", "hash_array(A)", "hash_array_extended(A,I)", "array_length(array_sample(A,I),1)", "cardinality(array_shuffle(A))"]
OPERATORS = ["=", "<>", "<", "<=", ">", ">=", "||", "@>", "<@", "&&"]


def fill(f, ty, same):
    out = ""
    for i, c in enumerate(f):
        alone = not (i and (f[i - 1].isalnum() or f[i - 1] == "_")) and not (i + 1 < len(f) and (f[i + 1].isalnum() or f[i + 1] == "_"))
        out += array(ty, same) if c == "A" and alone else one(ty) if c == "E" and alone else str(rnd.randint(-1, 4)) if c == "I" and alone else c
    return out


sql = ["set client_min_messages = warning;", "drop table if exists arr_t, arr_u cascade;", "drop type if exists arr_row cascade;", "create type arr_row as (a int[], b text[]);",
       "create table arr_t (id int primary key, i int[], t text[], n numeric[]);", "create table arr_u (id int, i int[]);"]
for n in range(150):
    sql.append(f"insert into arr_t values ({n}, {", ".join(f"'{text(t)}'" for t in ('int', 'text', 'numeric'))});")
sql += ["insert into arr_u select id, i from arr_t where id % 2 = 0;", "analyze arr_t, arr_u;"]
for k in range(count):
    ty = pick(list(ELEMS))
    # often arrays of the same dimensions, which fit to each other
    same = shape() if rnd.random() < 0.6 else None
    r = rnd.random()
    if r < 0.45:
        sql.append(f"select {fill(pick(FUNCTIONS), ty, same)};")
    elif r < 0.6:
        op = pick(OPERATORS)
        a, b = array(ty, same), array(ty, same)
        if op == "||" and rnd.random() < 0.5:
            a, b = pick([(a, one(ty)), (one(ty), b), (a, array(ty, (same or [2])[1:] or [2]))])
        sql.append(f"select {a} {op} {b};")
    elif r < 0.72:
        sql.append(f"select ({array(ty, same)}){subs(len(same) if same and rnd.random() < 0.7 else None)};")
    elif r < 0.88:
        c, t = pick([("i", "int"), ("t", "text"), ("n", "numeric")])
        s = subs()
        v = array(t, same) if ":" in s else one(t)
        w = f"where id = {rnd.randint(0, 149)}"
        sql.append(pick([f"update arr_t set {c}{s} = {v} {w} returning {c};", f"insert into arr_t (id, {c}{s}) values ({1000 + k}, {v}) returning {c};", f"update arr_t set {c}{s} = {v}, {c}{subs(1)} = {v} {w} returning {c};",
                          f"do $$ declare a {t}[] := {array(t, same)}; begin a{s} := {v}; raise warning '%', a; end $$;",
                          f"do $$ declare a {t}[] := {array(t, same)}; x {t}[]; begin foreach x slice {rnd.randint(1, 3)} in array a loop raise warning '%', x; end loop; end $$;"]))
    else:
        c = pick("it")  # (1 and 1.0 are equal: either may stand for a group)
        sql.append(pick([
            f"select id, {c} from arr_t order by {c} {pick(['', 'desc', 'nulls first'])}, id;",
            f"select {c}, count(*) from arr_t group by {c} order by 1;",
            f"select distinct {c}[1:1] x from arr_t order by 1;",
            f"select array_agg({c}{subs(1)} order by id) from arr_t where id < 20;",
            f"select array_agg({c} order by id) from arr_t where {'array_dims(' + c + ')'} = '{pick(['[1:2]', '[1:3]', '[1:2][1:2]', '[1:1]'])}';",
            f"select array_agg(distinct {c} order by {c} desc) from arr_t where array_dims({c}) = '[1:1]';",
            f"select a.id, b.id from arr_t a join arr_u b on a.i {pick(['=', '@>', '<@', '&&', '<'])} b.i where a.id < 40 order by 1, 2;",
            f"select id from arr_t where i {pick(['@>', '<@', '&&'])} {array('int')} order by id;",
            f"select min({c}), max({c}) from arr_t;",
            f"select id, x, o from arr_t, unnest({c}) with ordinality u(x, o) where id < 30 order by id, o;",
            f"select json_agg({c} order by id) from arr_t where id < 20;",
        ]))
sql += [f"select id, {c}, array_dims({c}) from arr_t order by id;" for c in "itn"]
sql += ["copy (select * from arr_t order by id) to stdout;"]

path = f"/tmp/array_check_{seed}"
open(path + ".sql", "w").write("\n".join(sql) + "\n")
for port, name in ((real, "real"), (ours, "ours")):
    subprocess.run(["bash", "-c", f"{psql} -X -a -h 127.0.0.1 -p {port} -U postgres postgres < {path}.sql > {path}.{name} 2>&1"])
a, b = (open(f"{path}.{n}").read() for n in ("real", "ours"))
if a == b:
    print(f"seed {seed}: the same, {len(sql)} statements, {a.count('ERROR:')} errors")
    sys.exit(0)
print(f"seed {seed}: DIFFERENT, see diff {path}.real {path}.ours")
sys.exit(1)
