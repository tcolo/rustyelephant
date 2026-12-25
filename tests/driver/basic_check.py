#!/usr/bin/env python3
"""The types uuid, inet, cidr, macaddr, macaddr8, money, xid, xid8, pg_lsn,
oid8, and the forms of SQL/JSON, against PostgreSQL: random values, good and
bad, with their operators, functions, casts and aggregates; tables with
indexes on them that change; and random JSON_VALUE(), JSON_QUERY(),
JSON_EXISTS(), JSON_TABLE(), constructors and IS JSON.

(There is no SP-GiST index here: with one on inet, PostgreSQL 19 does not find
all addresses that overlap an IPv6 network.)

usage: basic_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [STATEMENTS]"""
import os
import random
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")


def q(s):
    return "'" + s.replace("'", "''") + "'"


class Gen:
    def __init__(self, rnd):
        self.r = rnd

    def uuid(self):
        r = self.r
        h = "%032x" % r.getrandbits(128) if r.random() < 0.7 else "%032x" % r.choice([0, 1, 2**128 - 1, 2**127])
        form = r.randint(0, 5)
        if form < 3:
            h = "-".join([h[:8], h[8:12], h[12:16], h[16:20], h[20:]])
        if form == 3:
            h = "{" + h + "}"
        if form == 4:
            h = "-".join(h[i : i + 4] for i in range(0, 32, 4))
        if r.random() < 0.05:
            h = h[:-1] + r.choice("g-} ")
        return h.upper() if r.random() < 0.2 else h

    def inet(self, cidr=False):
        r = self.r
        if r.random() < 0.65:
            b = [r.choice([0, 1, 10, 127, 128, 192, 255, r.randint(0, 255)]) for _ in range(4)]
            bits = r.choice([0, 1, 7, 8, 9, 16, 20, 24, 28, 31, 32])
            if cidr:
                n = int.from_bytes(bytes(b), "big") >> (32 - bits) << (32 - bits)
                b = list(n.to_bytes(4, "big"))
            a = ".".join(map(str, b))
        else:
            n = r.choice([0, 1, r.getrandbits(128), 0xFFFF << 32 | r.getrandbits(32), r.getrandbits(16) << 112])
            bits = r.choice([0, 1, 16, 47, 48, 64, 65, 96, 112, 127, 128])
            if cidr:
                n = n >> (128 - bits) << (128 - bits)
            import ipaddress

            i = ipaddress.IPv6Address(n)
            a = i.exploded if r.random() < 0.3 else str(i)
        if r.random() < 0.04:
            a += r.choice([".", ":", "x", "/", "/200", "."])
        return a + ("/%d" % bits if cidr or r.random() < 0.6 else "")

    def mac(self, n):
        r = self.r
        b = ["%02x" % r.choice([0, 1, 255, r.randint(0, 255)]) for _ in range(n)]
        s = r.choice([":", "-", ""]).join(b)
        if r.random() < 0.1:
            s = s[:-1] + r.choice("g:-")
        return s

    def money(self):
        r = self.r
        v = r.choice([0, 1, 99, 100, r.randint(-10**6, 10**6), r.randint(-9 * 10**18, 9 * 10**18)])
        s = "%d.%02d" % (abs(v) // 100, abs(v) % 100)
        if r.random() < 0.3:
            s = "{:,}".format(abs(v) // 100) + r.choice(["", ".5", ".555"])
        s = r.choice(["", "$"]) + s
        return r.choice(["-" + s, "(" + s + ")"]) if v < 0 else s

    def lsn(self):
        r = self.r
        return "%X/%X" % (r.choice([0, 1, r.getrandbits(32)]), r.choice([0, 1, 2**32 - 1, r.getrandbits(32)]))

    def big(self):
        r = self.r
        return str(r.choice([0, 1, 2, 2**32, 2**63, 2**64 - 1, r.getrandbits(64), 2**64, -1]))

    def xid(self):
        return str(self.r.choice([0, 1, 2, 3, 2**32 - 1, self.r.getrandbits(32), 2**32]))

    def value(self, t):
        return q({
            "uuid": self.uuid, "inet": self.inet, "cidr": lambda: self.inet(True), "macaddr": lambda: self.mac(6), "macaddr8": lambda: self.mac(self.r.choice([6, 8, 8])),
            "money": self.money, "pg_lsn": self.lsn, "xid8": self.big, "oid8": self.big, "xid": self.xid,
        }[t]()) + "::" + t

    # ------------------------------------------------------------------
    def json(self, depth=0):
        r = self.r
        k = r.randint(0, 9 if depth < 3 else 6)
        if k == 0:
            return "null"
        if k == 1:
            return r.choice(["true", "false"])
        if k in (2, 3):
            return r.choice(["0", "1", "2", "-3", "1.5", "1e2", "12345678901234567890"])
        if k in (4, 5, 6):
            return '"%s"' % r.choice(["", "a", "abc", "1", "2.5", "t", "null", "[1]", '{\\"a\\": 1}', "2024-01-02", "12:34:56", "2024-01-02 03:04:05+02", "ä"])
        if k == 7 or k == 9:
            return "{" + ", ".join('"%s": %s' % (r.choice("abcd"), self.json(depth + 1)) for _ in range(r.randint(0, 4))) + "}"
        return "[" + ", ".join(self.json(depth + 1) for _ in range(r.randint(0, 4))) + "]"

    def path(self):
        r = self.r
        p = r.choice(["$", "$", "strict $", "lax $"])
        for _ in range(r.randint(0, 3)):
            p += r.choice([".a", ".b", ".c", ".*", "[*]", "[0]", "[1 to 2]", "[last]", ".**", ".type()", ".size()", ".double()", ".datetime()", ".string()",
                           " ? (@ > $x)", " ? (@.a == $y)", " ? (exists (@.b))", ".keyvalue()", ".date()", ".bigint()"])
        return q(p if r.random() < 0.95 else p + r.choice(["[", ".a.", " ?"]))

    def passing(self):
        return self.r.choice(["", "", "", " PASSING 1 AS x", " PASSING 1.5 AS x, 'a' AS y", " PASSING jsonb '[1]' AS y, 2 AS x", " PASSING date '2024-01-02' AS x", " PASSING NULL::int AS x, true AS y"])

    TYPES = ["int", "text", "json", "jsonb", "numeric", "numeric(4,1)", "date", "varchar(2)", "char(3)", "int[]", "text[]", "boolean", "timestamptz", "bk_dom", "bk_row", "float8", "bit(2)", "name", "bytea"]

    def default(self):
        return self.r.choice(["DEFAULT '1'", "DEFAULT 1", "DEFAULT NULL", "DEFAULT 1 + 1", "DEFAULT abs(-1)", "DEFAULT jsonb '{\"a\": 1}'", "DEFAULT '{1,2}'", "DEFAULT true"])

    def behavior(self, kinds, empty=True):
        r = self.r
        one = lambda: self.default() if r.random() < 0.4 else r.choice(kinds)
        s = ""
        if empty and r.random() < 0.35:
            s += " %s ON EMPTY" % one()
        if r.random() < 0.5:
            s += " %s ON ERROR" % one()
        return s

    def func(self, item):
        r = self.r
        k = r.randint(0, 2)
        ret = " RETURNING " + r.choice(self.TYPES) if r.random() < 0.6 else ""
        if k == 0:
            return "JSON_EXISTS(%s, %s%s%s)" % (item, self.path(), self.passing(), r.choice(["", " ERROR ON ERROR", " TRUE ON ERROR", " UNKNOWN ON ERROR"]))
        if k == 1:
            return "JSON_VALUE(%s, %s%s%s%s)" % (item, self.path(), self.passing(), ret, self.behavior(["NULL", "ERROR"]))
        w = r.choice(["", "", " WITHOUT WRAPPER", " WITH WRAPPER", " WITH CONDITIONAL WRAPPER", " WITH UNCONDITIONAL ARRAY WRAPPER"])
        o = r.choice(["", "", " KEEP QUOTES", " OMIT QUOTES"])
        return "JSON_QUERY(%s, %s%s%s%s%s%s)" % (item, self.path(), self.passing(), ret, w, o, self.behavior(["NULL", "ERROR", "EMPTY", "EMPTY ARRAY", "EMPTY OBJECT"]))

    def scalar(self):
        r = self.r
        return r.choice(["1", "'a'", "NULL", "2.50", "true", "jsonb '[1, 2]'", "json '{\"b\" : 1}'", "ARRAY[1, 2]", "ROW(1, 'x')", "date '2024-01-02'", "'{\"z\": 1}' FORMAT JSON", "timestamptz '2024-01-02 03:04:05+00'", "uuid '00000000-0000-0000-0000-000000000001'", "'x'::bk_enum"])

    def nulls(self):
        return self.r.choice(["", " NULL ON NULL", " ABSENT ON NULL"])

    def ctor(self):
        r = self.r
        ret = r.choice(["", "", " RETURNING jsonb", " RETURNING text", " RETURNING varchar(9)", " RETURNING bytea", " RETURNING json"])
        unique = r.choice(["", "", " WITH UNIQUE KEYS", " WITH UNIQUE", " WITHOUT UNIQUE KEYS"])
        k = r.randint(0, 6)
        if k == 0:
            pairs = ", ".join("%s%s%s" % (r.choice(["'a'", "'b'", "1", "'a' || 'b'", "NULL"][: 4 if r.random() < 0.9 else 5]), r.choice([": ", " : ", " VALUE "]), self.scalar()) for _ in range(r.randint(1, 4)))
            return "JSON_OBJECT(%s%s%s%s)" % (pairs, self.nulls(), unique, ret)
        if k == 1:
            return "JSON_ARRAY(%s%s%s)" % (", ".join(self.scalar() for _ in range(r.randint(1, 4))), self.nulls(), ret)
        if k == 2:
            return "JSON_ARRAY(SELECT %s FROM generate_series(1, %d) g%s)" % (r.choice(["g", "NULLIF(g, 2)", "jsonb_build_array(g)", "'x' || g"]), r.randint(0, 3), ret)
        if k == 3:
            return "(SELECT JSON_OBJECTAGG(%s: %s%s%s%s) FROM generate_series(1, 4) g)" % (r.choice(["g", "g % 3", "'k' || g"]), r.choice(["g", "NULLIF(g, 2)", "to_jsonb(g)"]), self.nulls(), unique, ret)
        if k == 4:
            return "(SELECT JSON_ARRAYAGG(%s%s%s%s) FROM generate_series(1, 4) g)" % (r.choice(["g", "NULLIF(g, 2)", "g::text", "to_jsonb(g)"]), r.choice(["", " ORDER BY g DESC"]), self.nulls(), ret)
        if k == 5:
            return r.choice(["JSON(%s%s)" % (q(self.json()), r.choice(["", " WITH UNIQUE KEYS"])), "JSON_SCALAR(%s)" % self.scalar().replace(" FORMAT JSON", "")])
        return "JSON_SERIALIZE(%s%s)" % (q(self.json()), r.choice(["", " RETURNING bytea", " RETURNING varchar(8)"]))

    def predicate(self):
        r = self.r
        s = self.json() if r.random() < 0.7 else r.choice(["", " ", "{", "[1,]", "{\"a\": 1, \"a\": 2}", "[{\"a\": 1, \"a\": 2}]", "nul", " [1] ", "'"])
        return "%s%s IS %sJSON%s%s" % (q(s), r.choice(["", "::json", "::jsonb", "::bytea"]) if s.strip() and s[0] in "[{" and s[-1] in "]}" and "," not in s[-2:] else "", r.choice(["", "NOT "]), r.choice(["", " VALUE", " OBJECT", " ARRAY", " SCALAR"]), r.choice(["", " WITH UNIQUE KEYS"]))

    def columns(self, depth, n):
        r = self.r
        cols = []
        for _ in range(r.randint(1, 3)):
            n[0] += 1
            name = "c%d" % n[0]
            k = r.randint(0, 7)
            path = r.choice(["", " PATH " + r.choice(["'$'", "'$.a'", "'$.b'", "'$[*]'", "'$.type()'", "'strict $.a'", "'$ ? (@ > $x)'"])])
            if k == 0 and depth < 2:
                cols.append("NESTED %s%s COLUMNS (%s)" % (r.choice(["PATH ", ""]), r.choice(["'$[*]'", "'$.a[*]'", "'$.*'", "'strict $.b'"]), self.columns(depth + 1, n)))
            elif k == 1 and not any("ORDINALITY" in c and "NESTED" not in c for c in cols):
                cols.append(name + " FOR ORDINALITY")
            elif k == 2:
                cols.append("%s %s EXISTS%s%s" % (name, r.choice(["boolean", "int", "text"]), path, r.choice(["", " TRUE ON ERROR", " ERROR ON ERROR"])))
            elif k == 3:
                cols.append("%s %s%s%s%s" % (name, r.choice(["text FORMAT JSON", "json", "jsonb", "int[]", "varchar(3) FORMAT JSON"]), path, r.choice(["", " WITH WRAPPER", " OMIT QUOTES"]), self.behavior(["NULL", "ERROR", "EMPTY ARRAY"])))
            else:
                cols.append("%s %s%s%s" % (name, r.choice(["int", "text", "numeric", "date", "bk_dom", "boolean"]), path, self.behavior(["NULL", "ERROR"])))
        return ", ".join(cols)

    def table(self):
        return "JSON_TABLE(jsonb %s, %s PASSING 1 AS x, 'a' AS y COLUMNS (%s)%s)" % (q(self.json()), self.path(), self.columns(0, [0]), self.r.choice(["", " ERROR ON ERROR", " EMPTY ON ERROR"]))

    # ------------------------------------------------------------------
    def statement(self):
        r = self.r
        k = r.randint(0, 13)
        cmp = ["=", "<>", "<", "<=", ">", ">="]
        if k == 0:
            t = r.choice(["uuid", "inet", "cidr", "macaddr", "macaddr8", "money", "pg_lsn", "xid8", "oid8"])
            a, b = self.value(t), self.value(t)
            return "SELECT %s, %s %s %s;" % (a, a, r.choice(cmp), b)
        if k == 1:
            t, u = r.choice(["inet", "cidr"]), r.choice(["inet", "cidr"])
            return "SELECT %s %s %s;" % (self.value(t), r.choice(["<<", "<<=", ">>", ">>=", "&&", "&", "|", "-"]), self.value(u))
        if k == 2:
            t = r.choice(["inet", "cidr"])
            f = r.choice(["host", "text", "abbrev", "broadcast", "netmask", "hostmask", "network", "masklen", "family", "~", "hashinet", "cidr", "inet"])
            return "SELECT %s(%s);" % (f, self.value(t))
        if k == 3:
            return r.choice(["SELECT set_masklen(%s, %d);" % (self.value("inet"), r.choice([-1, 0, 8, 24, 32, 33, 64, 129])), "SELECT inet_merge(%s, %s);" % (self.value("inet"), self.value("inet")),
                             "SELECT %s %s %d;" % (self.value("inet"), r.choice("+-"), r.choice([0, 1, 255, 256, 2**32, 2**62])), "SELECT inet_same_family(%s, %s);" % (self.value("inet"), self.value("cidr"))])
        if k == 4:
            t = r.choice(["macaddr", "macaddr8"])
            return r.choice(["SELECT trunc(%s), ~ %s;" % (self.value(t), self.value(t)), "SELECT %s %s %s;" % (self.value(t), r.choice("&|"), self.value(t)), "SELECT macaddr8_set7bit(%s), %s::macaddr;" % (self.value("macaddr8"), self.value("macaddr8"))])
        if k == 5:
            m = self.value("money")
            return r.choice(["SELECT %s %s %s;" % (m, r.choice("+-/"), self.value("money")), "SELECT %s %s %s;" % (m, r.choice("*/"), r.choice(["2", "0", "0.5::float8", "-3::int2", "7::int8", "1e30::float8"])), "SELECT cash_words(%s);" % m, "SELECT %s::numeric, (%s)::money;" % (m, r.choice(["1.005", "12", "123456789012::int8", "-0.5"]))])
        if k == 6:
            return r.choice(["SELECT %s - %s;" % (self.value("pg_lsn"), self.value("pg_lsn")), "SELECT %s %s %s::numeric;" % (self.value("pg_lsn"), r.choice("+-"), r.choice(["0", "1", "1e19", "4294967296", "'NaN'"])), "SELECT %s = %s, %s::xid;" % (self.value("xid"), self.value("xid"), self.value("xid8"))])
        if k == 7:
            t = r.choice(["uuid", "inet", "macaddr", "money", "pg_lsn", "xid8"])
            v = ", ".join("(%s)" % self.value(t) for _ in range(5))
            f = "count(DISTINCT x)" if t in ("uuid", "macaddr") else "min(x), max(x)"
            return "SELECT %s, array_agg(x ORDER BY x) FROM (VALUES %s) v(x);" % (f + (", sum(x)" if t == "money" else ""), v)
        if k == 8:
            t, c = r.choice([("uuid", "u"), ("inet", "i"), ("cidr", "c"), ("macaddr", "m"), ("money", "y")])
            ops = cmp + (["<<", "<<=", ">>", ">>=", "&&"] if t in ("inet", "cidr") else [])
            return "SELECT count(*), min(id) FROM bk_t WHERE %s %s %s;" % (c, r.choice(ops), self.value(t))
        if k == 9:
            return r.choice([
                "INSERT INTO bk_t(u, i, c, m, y) SELECT %s, %s + g, %s, %s, %s FROM generate_series(1, %d) g;" % (self.value("uuid"), self.value("inet"), self.value("cidr"), self.value("macaddr"), self.value("money"), r.randint(1, 20)),
                "DELETE FROM bk_t WHERE id %% 7 = %d;" % r.randint(0, 6),
                "UPDATE bk_t SET i = set_masklen(i, 24), y = y * 2 WHERE id %% 5 = %d AND family(i) = 4 AND y < '1000000';" % r.randint(0, 4)])
        if k in (10, 11):
            item = r.choice(["jsonb " + q(self.json())] * 4 + [q(self.json()), "json " + q(self.json()), "NULL::jsonb", q(self.json()) + " FORMAT JSON"])
            return "SELECT %s;" % self.func(item)
        if k == 12:
            return "SELECT %s;" % r.choice([self.ctor, self.ctor, self.predicate])()
        return "SELECT * FROM %s;" % self.table()


SETUP = """SET timezone = 'UTC'; SET extra_float_digits = 1;
DROP TABLE IF EXISTS bk_t; DROP DOMAIN IF EXISTS bk_dom; DROP TYPE IF EXISTS bk_row, bk_enum;
CREATE DOMAIN bk_dom AS int CHECK (value < 100) NOT NULL; CREATE TYPE bk_row AS (a int, b text); CREATE TYPE bk_enum AS ENUM ('x', 'y');
CREATE TABLE bk_t(id serial, u uuid, i inet, c cidr, m macaddr, y money);
CREATE INDEX ON bk_t(u); CREATE INDEX ON bk_t(i); CREATE INDEX ON bk_t USING gist(c inet_ops); CREATE INDEX ON bk_t(m); CREATE INDEX ON bk_t USING hash(y);
"""


def run(port, sql):
    env = dict(os.environ, PGOPTIONS="")
    p = subprocess.run([psql, "-X", "-A", "-t", "-h", "localhost", "-p", port, "-U", "postgres", "postgres"], input=sql, capture_output=True, text=True, env=env)
    return p.stdout + p.stderr


def main():
    a, b, seed = sys.argv[1:4]
    n = int(sys.argv[4]) if len(sys.argv) > 4 else 3000
    g = Gen(random.Random(int(seed)))
    stmts = [g.statement() for _ in range(n)]
    # each statement's own output: errors go where results go
    sql = "\\set VERBOSITY sqlstate\n" + SETUP + "\\o /dev/stdout\n"
    if os.environ.get("MESSAGES"):
        sql = sql.replace("sqlstate", "terse")
    parts = [sql]
    for i, s in enumerate(stmts):
        if i % 60 == 0:
            parts.append("SET enable_seqscan = %s; SET enable_bitmapscan = %s;\n" % (g.r.choice(["on", "off"]), g.r.choice(["on", "off"])))
        parts.append("\\echo #%d\n%s\n\\echo = :SQLSTATE :LAST_ERROR_MESSAGE\n" % (i, s))
    parts.append("DROP TABLE bk_t; DROP DOMAIN bk_dom; DROP TYPE bk_row, bk_enum;\n")
    text = "".join(parts)

    def results(port):
        out = run(port, text)
        d = {}
        k = None
        for line in out.split("\n"):
            if line.startswith("#") and line[1:].isdigit():
                k = int(line[1:])
                d[k] = []
            elif k is not None and not line.startswith(("ERROR", "psql", "LINE", "NOTICE", "WARNING", " ")):
                # (the message is that of the last error, some time ago)
                d[k].append("ok" if line.startswith("= 00000") else line)
        return d

    x, y = results(a), results(b)
    bad = [i for i in range(n) if x.get(i) != y.get(i)]
    for i in bad[:25]:
        print(stmts[i])
        print("  postgres     ", x.get(i))
        print("  rustyelephant", y.get(i))
    ok = sum(1 for i in range(n) if any(l == "ok" for l in x.get(i, [])))
    print("seed %s: %d statements, %d without an error, %d differences" % (seed, n, ok, len(bad)))
    sys.exit(bool(bad))


main()
