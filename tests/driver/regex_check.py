#!/usr/bin/env python3
"""Regular expressions against PostgreSQL: random patterns with everything that
the three syntaxes have (greedy and lazy quantifiers in all mixtures, captures,
back references, lookaround, classes, options), what they match, where, and
what their parentheses hold.

usage: regex_check.py PORT_POSTGRESQL PORT_RUSTYELEPHANT SEED [PATTERNS]"""
import os
import random
import subprocess
import sys

psql = os.environ.get("PSQL", "psql")
a, b, seed = sys.argv[1], sys.argv[2], int(sys.argv[3])
count = int(sys.argv[4]) if len(sys.argv) > 4 else 3000
rnd = random.Random(seed)


class Pattern:
    """A random pattern, in the syntax of advanced expressions or of basic
    ones"""

    def __init__(self, basic):
        self.basic = basic
        self.closed = []
        self.groups = 0
        self.text = self.branches(rnd.choice([1, 2, 2, 3]), False)

    def branches(self, depth, look):
        n = 1 if self.basic else rnd.choice([1, 1, 1, 2, 3])
        return "|".join(self.branch(depth, look) for _ in range(n))

    def branch(self, depth, look):
        return "".join(self.piece(depth, look) for _ in range(rnd.choice([0, 1, 1, 2, 2, 3, 4]) if depth < 3 else rnd.randint(1, 4)))

    def piece(self, depth, look):
        if rnd.random() < 0.1:
            return self.constraint(depth, look)
        return self.atom(depth, look) + self.quantifier()

    def constraint(self, depth, look):
        if self.basic:
            return rnd.choice(["^", "$", r"\<", r"\>", "[[:<:]]", "[[:>:]]"])
        if depth > 0 and rnd.random() < 0.5:
            return rnd.choice(["(?=", "(?!", "(?<=", "(?<!"]) + self.branches(depth - 1, True) + ")"
        return rnd.choice(["^", "$", r"\A", r"\Z", r"\m", r"\M", r"\y", r"\Y", "[[:<:]]", "[[:>:]]"])

    def atom(self, depth, look):
        r = rnd.random()
        if r < 0.45 or depth == 0:
            return rnd.choice(["a", "b", "c", "a", "b", ".", "[ab]", "[^a]", "[[:alpha:]]", "[a-c]", " ", "ab"] + ([] if self.basic else [r"\w", r"\s", r"\W", r"\d", r"[\w ]", r"\n"]))
        if r < 0.6 and self.closed and not look:
            return "\\" + str(rnd.choice(self.closed))
        left, right = (r"\(", r"\)") if self.basic else ("(", ")")
        if not self.basic and rnd.random() < 0.3:
            return "(?:" + self.branches(depth - 1, look) + ")"
        if not look:
            self.groups += 1
        n = self.groups
        t = left + self.branches(depth - 1, look) + right
        if not look and n < 10:
            self.closed.append(n)
        return t

    def quantifier(self):
        if rnd.random() < 0.5:
            return ""
        if self.basic:
            return rnd.choice(["*", "*", r"\{1,2\}", r"\{2\}", r"\{0,1\}", r"\{1,\}"])
        q = rnd.choice(["*", "+", "?", "*", "+", "?", "{2}", "{0,1}", "{1,2}", "{1,}", "{0,2}", "{0}", "{1}", "{2,3}"])
        return q + ("?" if rnd.random() < 0.35 and q not in ("{2}", "{0}", "{1}") else "")


def text():
    return "".join(rnd.choice("aaabbbc  \n1" if rnd.random() < 0.3 else "aabbc ") for _ in range(rnd.choice([0, 1, 2, 3, 4, 6, 8, 12])))


def quoted(s):
    return "E'" + s.replace("\\", "\\\\").replace("'", "''").replace("\n", "\\n") + "'"


sql = []
for _ in range(count):
    basic = rnd.random() < 0.15
    p = quoted(Pattern(basic).text)
    flags = ("b" if basic else "") + rnd.choice(["", "", "", "i", "n", "p", "w", "x", "s"])
    s = ", ".join("(%d, %s)" % (i, quoted(text())) for i in range(5))
    f = rnd.randint(0, 5)
    if f == 0 and not basic:
        sql.append(f"select i, s ~ {p}, s ~* {p} from (values {s}) v(i, s) order by i;")
    elif f == 1:
        sql.append(f"select i, regexp_replace(s, {p}, '<\\&>', 'g{flags}') from (values {s}) v(i, s) order by i;")
    elif f == 2:
        sql.append(f"select i, regexp_split_to_array(s, {p}, '{flags}') from (values {s}) v(i, s) order by i;")
    elif f == 3:
        sql.append(f"select i, regexp_instr(s, {p}, 1, 1, 0, '{flags}'), regexp_instr(s, {p}, 1, 1, 1, '{flags}'), regexp_count(s, {p}, 1, '{flags}') from (values {s}) v(i, s) order by i;")
    else:
        sql.append(f"select i, regexp_matches(s, {p}, '{rnd.choice(['', 'g'])}{flags}') from (values {s}) v(i, s) order by i;")


def run(port):
    r = subprocess.run([psql, "-h", "127.0.0.1", "-p", port, "-U", "postgres", "-X", "-q", "-A", "-t", "postgres"], input="set statement_timeout = '20s';\n" + "".join(f"{s}\n\\echo ---{i}\n" for i, s in enumerate(sql)), stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    return r.stdout.split("---")


x, y = run(a), run(b)
bad = 0
for i, s in enumerate(sql):
    p, q = (v[i].split("\n", 1)[-1].replace("<stdin>:", "") if i < len(v) else "(nothing)" for v in (x, y))
    # (the line of the error)
    p, q = ("\n".join(l.split("ERROR:")[-1] for l in v.split("\n")) for v in (p, q))
    if p != q:
        bad += 1
        if bad <= 10:
            print(s, "\n  PostgreSQL:", p.strip(), "\n  rustyelephant:", q.strip())
errors = sum("ERROR" in v for v in x)
print(f"{count} patterns, {errors} errors, {bad} different")
sys.exit(bad > 0)
