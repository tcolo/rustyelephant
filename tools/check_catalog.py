#!/usr/bin/env python3
"""Check generated catalog data (pgcat/data.rs) against a live PostgreSQL
server's pg_type, pg_proc, pg_operator, pg_cast and pg_aggregate.

usage: python3 -I tools/check_catalog.py crates/rustyelephant-core/src/pgcat/data.rs PORT
"""
import re
import sys

import psycopg

data = open(sys.argv[1]).read()
c = psycopg.connect(f"host=127.0.0.1 port={sys.argv[2]} user=postgres dbname=postgres")
VAL = r'("(?:[^"\\]|\\.)*"|\'(?:\\.|[^\'])\'|&\[[^\]]*\]|Some\("(?:[^"\\]|\\.)*"\)|None|[\w.-]+)'


def rows(kind):
    for r in re.findall(r"%s \{ (.*?) \},\n" % kind, data):
        yield {m.group(1): m.group(2) for m in re.finditer(r"(\w+): " + VAL, r)}


def ch(x):
    return "'%s'" % x


def bl(x):
    return "true" if x else "false"


failures = 0


def report(what, live, gen):
    global failures
    diff = live ^ gen
    failures += len(diff)
    print(f"{what}: live {len(live)}, generated {len(gen)}, differences {len(diff)}")
    for d in sorted(diff, key=str)[:5]:
        print("   ", "live" if d in live else "generated", d)


report(
    "pg_type",
    {(str(o), f'"{n}"', str(l), bl(bv), ch(cat), bl(p), str(e), str(a), f'"{i}"', ch(al), ch(st))
     for o, n, l, bv, cat, p, e, a, i, al, st in c.execute(
         "select oid::int, typname, typlen, typbyval, typcategory, typispreferred, typelem::int, typarray::int,"
         " typinput::text, typalign, typstorage from pg_type where oid < 10000 and (typrelid = 0 or oid in (71, 75, 81, 83))")},
    {(t["oid"], t["name"], t["len"], t["byval"], t["category"], t["preferred"], t["elem"], t["array"], t["input"], t["align"], t["storage"])
     for t in rows("PgType")},
)
report(
    "pg_proc",
    {(str(o), f'"{n}"', "&[" + ", ".join(str(x) for x in a) + "]", str(r), bl(rs), bl(s), ch(v), ch(k), str(var), str(nd), ch(lang[0]))
     for o, n, a, r, rs, s, v, k, var, nd, lang in c.execute(
         "select oid::int, proname, array(select x::int from unnest(proargtypes) x), prorettype::int, proretset,"
         " proisstrict, provolatile, prokind, provariadic::int, pronargdefaults, (select lanname from pg_language l where l.oid = prolang) from pg_proc where oid < 10000")},
    {(p["oid"], p["name"], p["args"], p["ret"], p["retset"], p["strict"], p["volatile"], p["kind"], p["variadic"], p["nargdefaults"], p["lang"]) for p in rows("PgProc")},
)
report(
    "pg_operator",
    {(str(o), f'"{n}"', ch(k), str(l), str(r), str(res), str(cm), str(ng), str(cd))
     for o, n, k, l, r, res, cm, ng, cd in c.execute(
         "select oid::int, oprname, oprkind, oprleft::int, oprright::int, oprresult::int, oprcom::int,"
         " oprnegate::int, oprcode::oid::int from pg_operator")},
    {(o["oid"], o["name"], o["kind"], o["left"], o["right"], o["result"], o["com"], o["negate"], o["code"]) for o in rows("PgOperator")},
)
report(
    "pg_range",
    {(str(a), str(b), str(m)) for a, b, m in c.execute("select rngtypid::int, rngsubtype::int, rngmultitypid::int from pg_range")},
    {(x["typid"], x["subtype"], x["multitypid"]) for x in rows("PgRange")},
)
report(
    "pg_cast",
    {(str(s), str(t), str(f), ch(x), ch(m)) for s, t, f, x, m in c.execute(
        "select castsource::int, casttarget::int, castfunc::int, castcontext, castmethod from pg_cast")},
    {(x["source"], x["target"], x["func"], x["context"], x["method"]) for x in rows("PgCast")},
)
report(
    "pg_aggregate",
    {(str(f), ch(k), str(t), str(fi), str(so), str(tt))
     for f, k, t, fi, so, tt in c.execute(
         "select aggfnoid::oid::int, aggkind, aggtransfn::oid::int, aggfinalfn::oid::int, aggsortop::int, aggtranstype::int from pg_aggregate")},
    {(a["func"], a["kind"], a["transfn"], a["finalfn"], a["sortop"], a["transtype"]) for a in rows("PgAggregate")},
)
sys.exit(1 if failures else 0)
