#!/usr/bin/env python3
"""Rules against PostgreSQL: random ON INSERT, UPDATE and DELETE rules on
tables and views, DO ALSO and DO INSTEAD, with and without conditions, whose
actions change other tables that may have rules, too; then random statements,
some with RETURNING, WITH or FROM. The rows, tags, errors and definitions have
to be the same, and those that a dropped and renamed column leaves.

usage: rule_mix_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [ROUNDS]"""
import os
import random
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")
TABLES = ["ta", "tb", "tc", "tl"]


class Gen:
    def __init__(self, rnd):
        self.r = rnd

    def value(self, refs):
        r = self.r
        k = r.randint(0, 9)
        if refs and k < 5:
            return r.choice(refs)
        if refs and k < 7:
            return f"{r.choice(refs)} {r.choice(['+', '*', '-'])} {r.randint(1, 3)}"
        if k == 7:
            return "NULL"
        if refs and k == 8:
            return f"coalesce({r.choice(refs)}, {r.randint(0, 9)})"
        if k == 9 and r.random() < 0.3:
            return f"(SELECT count(*)::int FROM {r.choice(TABLES)})"
        return str(r.randint(0, 9))

    def cond(self, refs, deep=True):
        r = self.r
        a = r.choice(refs)
        k = r.randint(0, 7)
        if k < 3:
            return f"{a} {r.choice(['<', '>', '=', '<>', '<=', '>='])} {self.value(refs if r.random() < 0.4 else [])}"
        if k == 3:
            return f"{a} IS {r.choice(['', 'NOT '])}NULL"
        if k == 4:
            return f"{a} IS DISTINCT FROM {r.choice(refs)}"
        if k == 5:
            return f"{a} IN ({r.randint(0, 5)}, {r.randint(0, 9)}, {r.choice(refs)})"
        if k == 6 and deep:
            return f"EXISTS (SELECT 1 FROM {r.choice(TABLES)} s WHERE s.a = {a})"
        if deep:
            return f"({self.cond(refs, False)} {r.choice(['AND', 'OR'])} {self.cond(refs, False)})"
        return f"{a} % 2 = {r.randint(0, 1)}"

    def event_refs(self, event):
        new = ["new.a", "new.b", "new.c"]
        old = ["old.a", "old.b", "old.c"]
        return {"INSERT": new, "DELETE": old, "UPDATE": new + old}[event]

    def action(self, event, targets, returning=False):
        r = self.r
        refs = self.event_refs(event)
        t = r.choice(targets)
        ret = " RETURNING " + r.choice(["a, b, c", "a, b + 1, c", "c, b, a", f"{t}.*"]) if returning else ""
        k = r.randint(0, 9)
        if k < 3:
            n = r.randint(1, 3)
            return f"INSERT INTO {t} ({', '.join('abc'[:n])}) VALUES ({', '.join(self.value(refs) for _ in range(n))}){ret}"
        if k < 4:
            rows = ", ".join(f"({self.value(refs)}, {self.value(refs)})" for _ in range(2))
            return f"INSERT INTO {t} (a, b) VALUES {rows}{ret}"
        if k < 6:
            w = f" WHERE {self.cond(refs + ['s.a', 's.b'])}" if r.random() < 0.7 else ""
            src = r.choice([t, r.choice(TABLES)])
            return f"INSERT INTO {t} (a, b, c) SELECT {self.value(refs + ['s.a', 's.b'])}, {self.value(refs)}, s.c FROM {src} s{w}{ret}"
        if k < 8:
            frm = f" FROM {r.choice(TABLES)} s" if r.random() < 0.3 else ""
            more = f" AND s.a = {t}.b" if frm else ""
            sets = f"{r.choice('bc')} = {self.value(refs + [t + '.a', t + '.b'])}" if not frm else f"b = {self.value(refs)}"
            return f"UPDATE {t} SET {sets}{frm} WHERE {t}.a = {r.choice(refs)}{more}{ret}"
        use = f" USING {r.choice(TABLES)} s" if r.random() < 0.3 else ""
        more = f" AND s.b = {t}.b" if use else ""
        return f"DELETE FROM {t}{use} WHERE {t}.a = {r.choice(refs)}{more}{ret}"

    def rule(self, n):
        r = self.r
        rel = r.choice(["ta", "tb", "tc", "va", "vb", "va", "vb"])
        event = r.choice(["INSERT", "UPDATE", "DELETE"])
        # (no loops: later tables only, and now and then one)
        later = {"va": ["ta", "tb", "tl"], "vb": ["tb", "tc", "tl"], "ta": ["tb", "tc", "tl"], "tb": ["tc", "tl"], "tc": ["tl"]}[rel]
        targets = TABLES if r.random() < 0.04 else later
        qual = f" WHERE {self.cond(self.event_refs(event))}" if r.random() < 0.4 else ""
        how = r.choice(["ALSO", "INSTEAD", "INSTEAD", ""])
        if qual and how == "INSTEAD" and event == "UPDATE" and rel in ("ta", "tb"):
            # (through a view, PostgreSQL 19 can take the new value of a column
            # for OLD in such a condition: CopyAndAddInvertedQual() replaces the
            # range table's second entry, which is then the table itself)
            qual = f" WHERE {self.cond(['new.a', 'new.b', 'new.c'])}"
        k = r.randint(0, 9)
        if k == 0:
            act = "NOTHING"
        elif k < 7:
            act = self.action(event, targets, how == "INSTEAD" and not qual and r.random() < 0.5)
        else:
            act = "(" + "; ".join(self.action(event, targets) for _ in range(r.randint(2, 3))) + ")"
        return f"CREATE OR REPLACE RULE r{n % 7} AS ON {event} TO {rel}{qual} DO {how} {act}"

    def statement(self):
        r = self.r
        t = r.choice(["ta", "tb", "tc", "va", "vb"])
        own = [f"{t}.a", f"{t}.b", f"{t}.c"]
        ret = " RETURNING " + r.choice(["*", f"{t}.a, {t}.b", f"{t}.a + 1 AS x, {t}.*", f"{t}.c"]) if r.random() < 0.3 else ""
        k = r.randint(0, 9)
        if k < 2:
            rows = ", ".join(f"({r.randint(0, 9)}, {self.value([])}, {r.choice(['DEFAULT', '3', 'NULL', '1 + 1'])})" for _ in range(r.randint(1, 3)))
            s = f"INSERT INTO {t} VALUES {rows}{ret}"
        elif k < 3:
            s = f"INSERT INTO {t} (b, a) VALUES ({self.value([])}, {r.randint(0, 9)}){ret}"
        elif k < 4:
            s = f"INSERT INTO {t} (a, c) SELECT s.a, s.b + 1 FROM {r.choice(TABLES)} s WHERE s.a < {r.randint(1, 9)}{ret}"
        elif k < 7:
            frm, w = "", self.cond(own)
            if r.random() < 0.25:
                frm, w = f" FROM {r.choice(TABLES)} z", f"z.a = {t}.a AND {w}"
            sets = ", ".join(f"{c} = {self.value([] if frm else own)}" for c in r.sample("abc", r.randint(1, 2)))
            s = f"UPDATE {t} SET {sets}{frm} WHERE {w}{ret}" if frm or r.random() < 0.85 else f"UPDATE {t} SET {sets}{ret}"
        else:
            use, w = "", self.cond(own)
            if r.random() < 0.25:
                use, w = f" USING {r.choice(TABLES)} z", f"z.a = {t}.a AND {w}"
            s = f"DELETE FROM {t}{use} WHERE {w}{ret}"
        if r.random() < 0.07:
            s = f"WITH w AS (SELECT 1 AS one) {s}"
        elif r.random() < 0.07 and ret:
            s = f"WITH w AS ({s}) SELECT count(*) FROM w"
        return s


SHOW = "SELECT 'ta', * FROM ta UNION ALL SELECT 'tb', * FROM tb UNION ALL SELECT 'tc', * FROM tc UNION ALL SELECT 'tl', * FROM tl ORDER BY 1, 2, 3, 4, 5"


def script(rnd):
    g = Gen(rnd)
    out = ["\\set VERBOSITY terse", "SET client_min_messages = error", "DROP SCHEMA IF EXISTS rulecheck CASCADE", "CREATE SCHEMA rulecheck", "SET search_path = rulecheck"]
    for t in TABLES:
        out.append(f"CREATE TABLE {t} (a int, b int, c int DEFAULT 7, d int GENERATED ALWAYS AS (a * 10) STORED)")
        out.append(f"INSERT INTO {t} SELECT i, nullif(i % 4, 2), i / 2 FROM generate_series(1, {rnd.randint(3, 6)}) i")
    out.append("CREATE VIEW va AS SELECT a, b, c FROM ta")
    out.append("CREATE VIEW vb AS SELECT ta.a, tb.b, ta.c FROM ta JOIN tb ON ta.a = tb.a" if rnd.random() < 0.5 else "CREATE VIEW vb AS SELECT b AS a, a AS b, c FROM tb WHERE a > 1")
    for n in range(rnd.randint(1, 5)):
        out.append(g.rule(n))
    out.append("SELECT tablename, rulename, definition FROM pg_rules WHERE schemaname = 'rulecheck' ORDER BY 1, 2")
    out.append("SELECT rulename, pg_get_ruledef(oid, true) FROM pg_rewrite WHERE ev_class::regclass::text ~ '^[tv][abc]$' ORDER BY ev_class::regclass::text, 1")
    for n in range(rnd.randint(3, 7)):
        s = g.statement()
        out += ["BEGIN", s, "SELECT count(*), sum(a), sum(b), sum(c) FROM tl", SHOW, rnd.choice(["COMMIT", "COMMIT", "ROLLBACK"])]
        if rnd.random() < 0.1:
            out.append(rnd.choice(["ALTER TABLE tb RENAME b TO bb", "ALTER TABLE tl DROP COLUMN c", "ALTER TABLE tl DROP COLUMN c CASCADE", "ALTER TABLE tb RENAME TO tx", "ALTER RULE r1 ON ta RENAME TO q1", "ALTER TABLE ta DISABLE RULE r0", "DROP TABLE tb", "DROP TABLE tl CASCADE"]))
            out.append("SELECT tablename, rulename, definition FROM pg_rules WHERE schemaname = 'rulecheck' ORDER BY 1, 2")
    return out


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    rounds = int(sys.argv[4]) if len(sys.argv) > 4 else 60
    bad = 0
    for i in range(rounds):
        rnd = random.Random(f"{sys.argv[3]}/{i}")
        text = "".join(s + ("\n" if s.startswith("\\") else ";\n") for s in script(rnd))
        outs = []
        for port in sys.argv[1:3]:
            p = subprocess.run(["sh", "-c", f"{psql} -X -a -h 127.0.0.1 -p {port} -U postgres -d postgres 2>&1"], input=text, capture_output=True, text=True)
            outs.append(p.stdout)
        # (RETURNING has no order)
        if sorted(outs[0].split("\n")) != sorted(outs[1].split("\n")):
            bad += 1
            for name, o in zip(("ref", "own"), outs):
                with open(f"/tmp/rule_mix.{i}.{name}", "w") as f:
                    f.write(o)
            print(f"round {i}: different, see /tmp/rule_mix.{i}.ref and .own")
    print(f"{rounds} rounds, {bad} different")
    sys.exit(bad > 0)


main()
