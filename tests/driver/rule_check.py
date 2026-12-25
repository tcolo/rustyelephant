#!/usr/bin/env python3
"""Rules against PostgreSQL: random tables, views and rules (ALSO and
INSTEAD, with conditions, several actions, OLD and NEW in expressions,
subqueries, joins, WITH, RETURNING), then random INSERT, UPDATE and DELETE on
them, and what is in all tables after each; pg_get_ruledef() too.

(A few of a thousand rounds differ where the UPDATE of an action finds several
rows of OLD for one row: which of them counts depends on the plan.)

usage: rule_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [ROUNDS]"""
import difflib
import os
import random
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")


class Gen:
    def __init__(self, rnd):
        self.r = rnd
        self.out = []

    def pick(self, *v):
        return self.r.choice(v)

    def num(self, cols):
        """an integer expression over these columns"""
        r = self.r
        k = r.randint(0, 9)
        if k < 4 and cols:
            return r.choice(cols)
        if k < 6:
            return str(r.randint(0, 9))
        if k == 6:
            return "(%s + %s)" % (self.num(cols), self.num(cols))
        if k == 7:
            return "coalesce(%s, %s)" % (self.num(cols), self.num([]))
        if k == 8:
            return "case when %s then %s else %s end" % (self.cond(cols), self.num(cols), self.num(cols))
        return "(select %s(%s) from t3 z where z.a %s %s)" % (self.pick("max", "min", "count"), self.pick("z.a", "z.b"), self.pick("=", "<", ">"), self.num(cols))

    def text(self, cols):
        n = self.num(cols)
        return self.pick("%s::text" % n, "'x' || %s" % n, "'lit'", "null", "repeat('ab', (%s %% 3)::int)" % n)

    def cond(self, cols):
        r = self.r
        k = r.randint(0, 7)
        a, b = (r.choice(cols) if cols else "1"), str(r.randint(0, 9))
        if k < 4:
            return "%s %s %s" % (a, self.pick("=", "<", ">", "<>", "is distinct from"), b)
        if k == 4:
            return "%s is %snull" % (a, self.pick("", "not "))
        if k == 5:
            return "(%s or %s)" % (self.cond(cols), self.cond(cols))
        if k == 6:
            return "(%s and not %s)" % (self.cond(cols), self.cond(cols))
        return "exists (select 1 from t3 y where y.a = %s)" % a

    def values(self, cols):
        return "%s, %s, %s" % (self.num(cols), self.num(cols), self.text(cols))

    def action(self, event, instead_returning):
        r = self.r
        have = {"insert": ["new"], "delete": ["old"], "update": ["old", "new"]}[event]
        cols = [h + "." + c for h in have for c in "ab"]
        t = self.pick("t2", "t3", "lg")
        ret = ""
        if instead_returning:
            t = "t2"
            ret = " returning " + self.pick("*", "t2.a, t2.b, t2.c", "b, a, c || '!'")
        if not instead_returning and r.random() < 0.1:
            return self.pick("select %s as n, x.* from t3 x where %s" % (self.num(cols), self.cond(cols + ["x.a"])), "select %s" % self.values(cols), "values (%s), (%s)" % (self.num(cols), self.num(cols)))
        k = r.randint(0, 9)
        w = "with q as (select a + 1 as a, b from t3 where a < 7) " if r.random() < 0.12 else ""
        qt = "q" if w else "t3"
        if k < 5:
            s = r.randint(0, 5)
            if s < 3:
                return w + "insert into %s values (%s)%s" % (t, self.values(cols), ret)
            if s == 3:
                return w + "insert into %s(b, a) select %s, x.a from %s x where %s%s" % (t, self.num(cols + ["x.b"]), qt, self.cond(cols + ["x.a"]), ret)
            if s == 4:
                return "insert into %s values (%s), (%s)%s" % (t, self.values(cols), self.values(cols), ret)
            return "insert into %s(a, c) select %s, count(*)::text from t3 x where %s%s" % (t, self.pick("max(x.b)", "7"), self.cond(["x.a", "x.b"]), ret)
        if k < 8:
            if r.random() < 0.3:
                # (one row at most)
                return w + "update %s set b = %s from (select max(a) as a from %s) x where %s.a = %s and %s%s" % (t, self.num(cols + ["x.a"]), qt, t, r.choice(cols), self.cond(cols + ["x.a"]), ret)
            return "update %s set %s where %s.a = %s%s" % (t, self.pick("b = %s" % self.num(cols), "c = %s" % self.text(cols), "(a, b) = (%s, %s)" % (self.num(cols), self.num(cols + [t + ".b"]))), t, r.choice(cols), ret)
        if r.random() < 0.3:
            return "delete from %s using generate_series(1, 9) g where %s.a = g and g = %s%s" % (t, t, r.choice(cols), ret)
        return "delete from %s where %s.a = %s%s" % (t, t, r.choice(cols), ret)

    def rule(self, i):
        r = self.r
        rel = self.pick("t1", "t1", "v1", "v2")
        event = self.pick("insert", "update", "delete")
        have = {"insert": ["new"], "delete": ["old"], "update": ["old", "new"]}[event]
        cols = [h + "." + c for h in have for c in "ab"]
        how = self.pick("also", "instead", "also") if rel != "v2" else "instead"
        qual = " where " + self.cond(cols) if r.random() < 0.35 and rel != "v2" else ""
        if event == "update" and how == "instead" and rel == "t1":
            # (PostgreSQL 19 takes OLD for NEW in the condition that leaves the
            # other rows to the statement, if this changes the table through a
            # view: CopyAndAddInvertedQual() with rt_index 2)
            qual = ""
        k = r.randint(0, 9)
        if k == 0 and rel != "v2":
            act = "nothing"
        elif k < 3:
            act = "(%s; %s)" % (self.action(event, False), self.action(event, False))
        else:
            act = self.action(event, how == "instead" and not qual and r.random() < 0.5)
        return "create rule r%d as on %s to %s%s do %s %s;" % (i, event, rel, qual, how, act)

    def dml(self):
        r = self.r
        if r.random() < 0.25:
            # rules of the table under a view
            ret = " returning " + self.pick("*", "x, y, c", "old.x, new.x as n, y") if r.random() < 0.3 else ""
            return self.pick(
                "insert into v3(x, y) values (%s, %s)%s;" % (self.num([]), self.num([]), ret),
                "insert into v3 select c, a, b from t3%s;" % ret,
                "insert into v4(a) values (%s), (3);" % self.num([]),
                "update v3 set y = %s where %s%s;" % (self.num(["x", "y"]), self.cond(["x", "y"]), ret),
                "update v3 q set x = q.y, c = 'v' where %s;" % self.cond(["q.x", "q.y"]),
                "update v4 set b = %s where %s;" % (self.num(["a", "n"]), self.cond(["a", "b"])),
                "delete from v3 where %s%s;" % (self.cond(["x", "y"]), ret),
                "delete from v4 where %s;" % self.cond(["a", "b", "n"]),
            )
        rel = self.pick("t1", "t1", "v1", "v2")
        ret = " returning " + self.pick("*", "a, b", "c, a + 1 as n", "old.a, new.b as nb, c") if r.random() < 0.3 else ""
        k = r.randint(0, 9)
        w = "with d(a, b) as (values (%s, %s), (%s, 5)) " % (self.num([]), self.num([]), r.randint(0, 9)) if r.random() < 0.15 else ""
        src = "d" if w else "t3"
        if k < 4:
            s = r.randint(0, 5)
            if s == 0:
                return "insert into %s values (%s), (%s)%s;" % (rel, self.values([]), self.values([]), ret)
            if s == 1:
                return w + "insert into %s(b, a) select x.a, %s from %s x where %s%s;" % (rel, self.num(["x.a", "x.b"]), src, self.cond(["x.a", "x.b"]), ret)
            if s == 2:
                return "insert into %s(a) values (%s)%s;" % (rel, self.num([]), ret)
            if s == 3:
                return "insert into %s values (%s, default, 'd')%s;" % (rel, self.num([]), ret)
            return "insert into %s values (%s)%s;" % (rel, self.values([]), ret)
        if k < 7:
            if r.random() < 0.25:
                return w + "update %s m set b = m.b + x.a from (select max(a) as a from %s) x where %s%s;" % (rel, src, self.cond(["m.a", "x.a"]), ret.replace("a", "m.a", 1) if "a, b" in ret else "")
            return "update %s set %s where %s%s;" % (rel, self.pick("a = %s" % self.num(["a", "b"]), "b = %s" % self.num(["a", "b"]), "b = a, a = b", "c = %s" % self.text(["a", "b"]), "b = default"), self.cond(["a", "b"]), ret)
        if r.random() < 0.2:
            return "delete from %s using (select max(a) as a from t3) x where %s.a = x.a;" % (rel, rel)
        return "delete from %s where %s%s;" % (rel, self.cond(["a", "b"]), ret)

    def round(self):
        r = self.r
        o = ["drop table if exists t1, t2, t3, lg cascade;"]
        o.append("create table t1(a int, b int default 3, c text);")
        o.append("create table t2(a int, b int default 4, c text);")
        o.append("create table t3(a int, b int, c text);")
        o.append("create table lg(a int, b int, c text, n int default 1);")
        for t in ("t1", "t2", "t3"):
            o.append("insert into %s values %s;" % (t, ", ".join("(%d, %d, 'r%d')" % (r.randint(0, 9), r.randint(0, 9), i) for i in range(r.randint(1, 6)))))
        o.append("create view v1 as select a, b, c from t2;")
        o.append("create view v3 as select c, a as x, b as y from t1 where b is distinct from 7;")
        o.append("create view v4 as select y as b, x as a, x + 1 as n from v3;")
        o.append("create view v2 as select t1.a, t3.b, t1.c from t1 join t3 using (a);")
        rules = [self.rule(i) for i in range(r.randint(1, 5))]
        o += rules
        o.append("select tablename, rulename, definition from pg_rules where rulename ~ '^r\\d' order by 1, 2;")
        for i in range(r.randint(3, 7)):
            # (a rule that copies t3 into itself must not go on for ever)
            o.append("delete from t3 where (select count(*) from t3) > 30;")
            o.append(self.dml())
            o.append("select 't1', * from t1 union all select 't2', * from t2 union all select 't3', * from t3 union all select 'lg', a, b, c || n from lg order by 1, 2, 3, 4;")
        if r.random() < 0.3:
            o.append("alter table t2 rename column b to bb;")
            o.append("alter table t1 rename to t1x;")
            o.append("select tablename, rulename, definition from pg_rules where rulename ~ '^r\\d' order by 1, 2;")
            o.append("alter table t1x rename to t1;")
        return o


def blocks(port, stmts):
    sql = "\\set VERBOSITY terse\nset client_min_messages = warning;\n"
    for i, s in enumerate(stmts):
        sql += "\\echo ==%d\n%s\n" % (i, s)
    p = subprocess.run([psql, "-X", "-q", "-h", "localhost", "-p", str(port), "-U", "postgres", "postgres"], input=sql, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    out = {}
    cur = None
    for line in p.stdout.split("\n"):
        if line.startswith("=="):
            cur = int(line[2:])
            out[cur] = []
        elif cur is not None:
            out[cur].append(line.split("ERROR:")[-1] if "ERROR:" in line else line)
    return out


def main():
    a, b, seed = int(sys.argv[1]), int(sys.argv[2]), int(sys.argv[3])
    rounds = int(sys.argv[4]) if len(sys.argv) > 4 else 100
    g = Gen(random.Random(seed))
    stmts, starts = [], []
    for _ in range(rounds):
        starts.append(len(stmts))
        stmts += g.round()
    x, y = blocks(a, stmts), blocks(b, stmts)
    bad = 0
    for n, s in enumerate(starts):
        end = starts[n + 1] if n + 1 < len(starts) else len(stmts)
        for i in range(s, end):
            p, q = x.get(i), y.get(i)
            if not stmts[i].startswith("select"):
                # (the order in which rows are found is not the same)
                p, q = sorted(p or []), sorted(q or [])
            if p != q:
                bad += 1
                if bad <= int(os.environ.get("SHOW", "5")):
                    print("---- round", n)
                    print("\n".join(stmts[s : i + 1] if os.environ.get("ALL") else [t for t in stmts[s:i] if t.startswith("create rule")] + [stmts[i]]))
                    print("\n".join(list(difflib.unified_diff(p or [], q or [], "PostgreSQL", "rustyelephant", n=1, lineterm=""))[:24]))
                break
    print("%d rounds, %d statements, %d rounds differ" % (rounds, len(stmts), bad))
    sys.exit(bad > 0)


main()
