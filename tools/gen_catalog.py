#!/usr/bin/env python3
"""Generate rustyelephant's built-in catalog tables from PostgreSQL's
bootstrap catalog data (src/include/catalog/*.dat and *.h).

This does the job of PostgreSQL's genbki.pl / Catalog.pm for the catalogs
rustyelephant needs: it applies the BKI_DEFAULT / BKI_ARRAY_DEFAULT column
defaults from the headers, creates the array types that pg_type.dat
declares with array_type_oid, and resolves the symbolic references
(type names, regproc / regprocedure names, operator names) to oids.

usage: python3 -I tools/gen_catalog.py PATH/TO/postgresql-19.0 > crates/rustyelephant-core/src/pgcat/data.rs
"""
import os
import re
import sys

SRC = sys.argv[1]
CAT = os.path.join(SRC, "src", "include", "catalog")


def parse_header(name):
    """Column list of a catalog: [(ctype, column, default, array_default)]."""
    text = open(os.path.join(CAT, name + ".h")).read()
    m = re.search(r"CATALOG\(%s,.*?\n\{(.*?)\n\} FormData_%s;" % (name, name), text, re.S)
    body = re.sub(r"/\*.*?\*/", "", m.group(1), flags=re.S)
    cols = []
    for line in body.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        mm = re.match(r"(\w+)\s+(\w+)(\[\d+\])?\s*(.*?);$", line)
        if not mm:
            continue
        ctype, col, arr, rest = mm.groups()
        d = re.search(r"BKI_DEFAULT\((.*?)\)(?:\s|$)", rest)
        ad = re.search(r"BKI_ARRAY_DEFAULT\((.*?)\)(?:\s|$)", rest)
        cols.append((ctype + ("[]" if arr else ""), col, d.group(1).strip("'") if d else None, ad.group(1).strip("'") if ad else None))
    return cols


def parse_dat(name):
    """Rows of a .dat file as dicts (a Perl array of hashes). Values are
    single-quoted and may contain braces, so scan with quote awareness."""
    text = open(os.path.join(CAT, name + ".dat")).read()
    rows, row, i, depth = [], None, 0, 0
    n = len(text)
    while i < n:
        c = text[i]
        if c == "#" and row is None:
            while i < n and text[i] != "\n":
                i += 1
            continue
        if c == "{" and row is None:
            row = {}
            i += 1
            continue
        if c == "}" and row is not None:
            rows.append(row)
            row = None
            i += 1
            continue
        if row is not None:
            m = re.compile(r"\s*(\w+)\s*=>\s*'").match(text, i)
            if m:
                key = m.group(1)
                j = m.end()
                val = []
                while text[j] != "'":
                    if text[j] == "\\":
                        val.append(text[j + 1])
                        j += 2
                    else:
                        val.append(text[j])
                        j += 1
                row[key] = "".join(val)
                i = j + 1
                continue
        i += 1
    return rows


# build-time constants genbki.pl substitutes (64-bit build)
SUBST = {"NAMEDATALEN": "64", "SIZEOF_POINTER": "8", "ALIGNOF_POINTER": "d", "FLOAT8PASSBYVAL": "t"}


def with_defaults(name, rows, array=False):
    cols = parse_header(name)
    out = []
    for r in rows:
        full = {}
        for ctype, col, d, ad in cols:
            if col in r:
                full[col] = r[col]
            elif array and ad is not None:
                full[col] = ad
            elif d is not None:
                full[col] = d
            else:
                full[col] = None
        for k, v in full.items():
            if v in SUBST:
                full[k] = SUBST[v]
        for k in ("array_type_oid", "descr"):
            if k in r:
                full[k] = r[k]
        out.append(full)
    return out


# ---------------------------------------------------------------- pg_type
types = with_defaults("pg_type", parse_dat("pg_type"))
arrays = []
for t in types:
    if "array_type_oid" in t:
        a = {
            "oid": t["array_type_oid"],
            "typname": "_" + t["typname"],
            "array_of": t["typname"],
        }
        arrays.append(a)
array_rows = with_defaults("pg_type", [{"oid": a["oid"], "typname": a["typname"]} for a in arrays], array=True)
for a, row in zip(arrays, array_rows):
    elem = next(t for t in types if t["typname"] == a["array_of"])
    row["typelem"] = elem["typname"]
    row["typalign"] = "d" if elem["typalign"] == "d" else "i"
    row["typdelim"] = elem["typdelim"]
    row["typcollation"] = elem["typcollation"]
    elem["typarray"] = row["typname"]
types += array_rows
type_oid = {t["typname"]: int(t["oid"]) for t in types}
type_oid["0"] = 0
type_oid["-"] = 0


def toid(name):
    if name is None or name in ("0", "-", "_null_"):
        return 0
    return type_oid[name]


# ---------------------------------------------------------------- pg_proc
procs = with_defaults("pg_proc", parse_dat("pg_proc"))
proc_by_name = {}
for p in procs:
    proc_by_name.setdefault(p["proname"], []).append(p)


def argtypes(p):
    s = p.get("proargtypes") or ""
    return [toid(x) for x in s.split()] if s.strip() else []


def proc_oid(ref):
    """regproc ('int4pl') or regprocedure ('int4(int8)') reference."""
    if ref in (None, "-", "0", "_null_"):
        return 0
    m = re.match(r"(\w+)\((.*)\)$", ref)
    if m:
        name, args = m.group(1), [toid(x.strip()) for x in m.group(2).split(",") if x.strip()]
        for p in proc_by_name.get(name, []):
            if argtypes(p) == args:
                return int(p["oid"])
        raise SystemExit(f"unresolved function {ref}")
    cands = proc_by_name.get(ref, [])
    if len(cands) != 1:
        raise SystemExit(f"ambiguous or unknown regproc {ref}")
    return int(cands[0]["oid"])


# ---------------------------------------------------------------- pg_operator
ops = with_defaults("pg_operator", parse_dat("pg_operator"))
op_by_sig = {}
for o in ops:
    op_by_sig[(o["oprname"], toid(o["oprleft"]), toid(o["oprright"]))] = int(o["oid"])


def op_oid(ref):
    if ref in (None, "0", "_null_"):
        return 0
    m = re.match(r"(.+)\((\w+),(\w+)\)$", ref)
    return op_by_sig[(m.group(1), toid(m.group(2)), toid(m.group(3)))]


# ---------------------------------------------------------------- pg_cast / pg_aggregate
casts = with_defaults("pg_cast", parse_dat("pg_cast"))
aggs = with_defaults("pg_aggregate", parse_dat("pg_aggregate"))
ranges = with_defaults("pg_range", parse_dat("pg_range"))

# SQL-language built-ins whose bodies are in system_functions.sql
# ("CREATE OR REPLACE FUNCTION f(args) ... RETURN expr;"); multi-statement
# BEGIN ATOMIC bodies are not taken.
SQL_TYPE = {
    "integer": "int4", "int": "int4", "bigint": "int8", "smallint": "int2", "real": "float4",
    "double precision": "float8", "boolean": "bool", "character varying": "varchar",
    "character": "bpchar", "char": "bpchar", "decimal": "numeric", "bit varying": "varbit",
    "timestamp with time zone": "timestamptz", "timestamp without time zone": "timestamp",
    "time with time zone": "timetz", "time without time zone": "time",
}


def sql_arg_type(arg):
    arg = re.sub(r"\s+DEFAULT\s+.*$", "", arg.strip(), flags=re.S | re.I)
    words = arg.split()
    if words and words[0].upper() in ("IN", "OUT", "INOUT", "VARIADIC"):
        words = words[1:]
    for cand in (" ".join(words), " ".join(words[1:])):
        t = SQL_TYPE.get(cand, cand)
        if t.endswith("[]") and "_" + t[:-2] in type_oid:
            return type_oid["_" + t[:-2]]
        if t in type_oid:
            return type_oid[t]
    return None


sql_bodies = {}
sysfuncs = open(os.path.join(SRC, "src/backend/catalog/system_functions.sql")).read()
for m in re.finditer(r'CREATE OR REPLACE FUNCTION\s+(?:pg_catalog\.)?"?(\w+)"?\s*\((.*?)\)\s*\n\s*RETURNS(.*?);\n', sysfuncs, re.S):
    name, args, rest = m.group(1), m.group(2), m.group(3)
    body = re.search(r"\nRETURN (.*)$", rest, re.S)
    if body:
        body = " ".join(body.group(1).split())
    else:
        # BEGIN ATOMIC with one SELECT, for a function returning a scalar:
        # its value is the first row's, which a LIMIT 1 scalar subquery gives
        # (the header pattern stops at the statement's own ";")
        atomic = re.search(r"\nBEGIN ATOMIC\n(.*)$", rest, re.S)
        if not atomic or "SETOF" in rest.split("\n")[0].upper():
            continue
        stmt = atomic.group(1).strip().rstrip(";")
        if ";" in stmt or not stmt.lower().startswith("select"):
            continue
        body = "(" + " ".join(stmt.split()) + " LIMIT 1)"
    argtys = [sql_arg_type(a) for a in args.split(",")] if args.strip() else []
    if None in argtys:
        continue
    sql_bodies[(name, tuple(argtys))] = body



def text_array(v):
    """array_in for a one-dimensional cstring[] literal: elements, None = NULL"""
    if v in (None, "_null_"):
        return []
    assert v[0] == "{" and v[-1] == "}", v
    out, i, body = [], 0, v[1:-1]
    while i < len(body):
        if body[i] == '"':
            j, cur = i + 1, ""
            while body[j] != '"':
                if body[j] == "\\":
                    j += 1
                cur += body[j]
                j += 1
            out.append(cur)
            i = j + 2
        else:
            j = body.find(",", i)
            j = len(body) if j < 0 else j
            item = body[i:j].strip()
            out.append(None if item.upper() == "NULL" else item)
            i = j + 1
    return out


def rs_str(s):
    return '"' + s.replace("\\", "\\\\").replace('"', '\\"') + '"'


def ch(s):
    return "'" + (s.replace("\\", "\\\\").replace("'", "\\'") if s else "\\0") + "'"


def b(s):
    return "true" if s == "t" else "false"


print("// Generated by tools/gen_catalog.py from PostgreSQL 19.0's bootstrap")
print("// catalog data (src/include/catalog/*.dat and *.h). Do not edit by hand.")
print("// Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group")
print("#![allow(clippy::all)]")
print("use super::{PgType, PgProc, PgOperator, PgCast, PgAggregate, PgRange};")
print()
print("pub static TYPES: &[PgType] = &[")
for t in sorted(types, key=lambda t: int(t["oid"])):
    print(
        f"    PgType {{ oid: {t['oid']}, name: {rs_str(t['typname'])}, len: {t['typlen']}, byval: {b(t['typbyval'])}, "
        f"typtype: {ch(t['typtype'])}, category: {ch(t['typcategory'])}, preferred: {b(t['typispreferred'])}, "
        f"delim: {ch(t['typdelim'])}, elem: {toid(t['typelem'])}, array: {toid(t.get('typarray'))}, "
        f"input: {rs_str(t['typinput'])}, output: {rs_str(t['typoutput'])}, align: {ch(t['typalign'])}, "
        f"storage: {ch(t['typstorage'])}, collation: {100 if t['typcollation'] == 'default' else (950 if t['typcollation'] == 'C' else 0)} }},"
    )
print("];")
print()
print("pub static PROCS: &[PgProc] = &[")
for p in sorted(procs, key=lambda p: int(p["oid"])):
    args = argtypes(p)
    # InsertOneProargdefaultsValue (bootstrap.c): pronargdefaults is the
    # number of proargdefaults entries
    defs = text_array(p.get("proargdefaults"))
    lang = (p.get("prolang") or "internal")
    body = None
    if lang == "sql":
        src = p.get("prosrc") or ""
        if src.lower().startswith("select "):
            body = src[7:]
        else:
            body = sql_bodies.get((p["proname"], tuple(args)))
    print(
        f"    PgProc {{ oid: {p['oid']}, name: {rs_str(p['proname'])}, args: &{args}, ret: {toid(p['prorettype'])}, "
        f"retset: {b(p['proretset'])}, strict: {b(p['proisstrict'])}, volatile: {ch(p['provolatile'])}, kind: {ch(p['prokind'])}, "
        f"variadic: {toid(p['provariadic'])}, nargdefaults: {len(defs)}, "
        f"defaults: &[{', '.join('None' if d is None else 'Some(' + rs_str(d) + ')' for d in defs)}], "
        f"src: {rs_str(p.get('prosrc') or p['proname'])}, lang: {ch(lang[0])}, "
        f"sql_body: {'None' if body is None else 'Some(' + rs_str(body) + ')'} }},"
    )
print("];")
print()
print("pub static OPERATORS: &[PgOperator] = &[")
for o in sorted(ops, key=lambda o: int(o["oid"])):
    print(
        f"    PgOperator {{ oid: {o['oid']}, name: {rs_str(o['oprname'])}, kind: {ch(o['oprkind'])}, left: {toid(o['oprleft'])}, "
        f"right: {toid(o['oprright'])}, result: {toid(o['oprresult'])}, com: {op_oid(o['oprcom'])}, negate: {op_oid(o['oprnegate'])}, "
        f"code: {proc_oid(o['oprcode'])} }},"
    )
print("];")
print()
print("pub static CASTS: &[PgCast] = &[")
for c in casts:
    print(
        f"    PgCast {{ source: {toid(c['castsource'])}, target: {toid(c['casttarget'])}, func: {proc_oid(c['castfunc'])}, "
        f"context: {ch(c['castcontext'])}, method: {ch(c['castmethod'])} }},"
    )
print("];")
print()
print("pub static AGGREGATES: &[PgAggregate] = &[")
for a in aggs:
    init = a["agginitval"]
    init = "None" if init in (None, "_null_") else f"Some({rs_str(init)})"
    sortop = op_oid(a["aggsortop"]) if a["aggsortop"] not in (None, "0") else 0
    print(
        f"    PgAggregate {{ func: {proc_oid(a['aggfnoid'])}, kind: {ch(a['aggkind'])}, transfn: {proc_oid(a['aggtransfn'])}, "
        f"finalfn: {proc_oid(a['aggfinalfn'])}, sortop: {sortop}, transtype: {toid(a['aggtranstype'])}, initval: {init} }},"
    )
print("];")
print()
print("pub static RANGES: &[PgRange] = &[")
for r in ranges:
    print(f"    PgRange {{ typid: {toid(r['rngtypid'])}, subtype: {toid(r['rngsubtype'])}, multitypid: {toid(r['rngmultitypid'])} }},")
print("];")
print()
print("/// What the planner knows of the operators: oprrest and oprjoin, by oid")
print("pub static OPERATOR_SELECTIVITY: &[(u32, &str, &str)] = &[")
for o in sorted(ops, key=lambda o: int(o["oid"])):
    rest, join = ("" if o.get(k) in (None, "-", "0") else o[k] for k in ("oprrest", "oprjoin"))
    if rest or join:
        print(f"    ({o['oid']}, {rs_str(rest)}, {rs_str(join)}),")
print("];")
print()
print("/// Functions whose cost or number of rows is not the default: procost and")
print("/// prorows, by oid")
print("pub static PROC_COSTS: &[(u32, f32, f32)] = &[")
for p in sorted(procs, key=lambda p: int(p["oid"])):
    cost, rows = float(p["procost"]), float(p["prorows"])
    if cost != 1 or rows != 0:
        print(f"    ({p['oid']}, {cost!r}, {rows!r}),")
print("];")
