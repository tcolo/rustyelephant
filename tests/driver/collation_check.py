"""Upper and lower case of every character in the collations C, pg_c_utf8 and
pg_unicode_fast, against a real PostgreSQL 19, and in random texts, where it
can depend on what is beside it; and the character classes of regular
expressions in C.

    python3 collation_check.py [PG_PORT] [OUR_PORT]
"""

import random
import sys

import psycopg

REF = int(sys.argv[1]) if len(sys.argv) > 1 else 5433
OURS = int(sys.argv[2]) if len(sys.argv) > 2 else 5440

CHARS = "(select i, chr(i) c from generate_series(1, 200000) i where i not between 55296 and 57343) x"
CLASSES = ["alpha", "alnum", "digit", "punct", "space", "upper", "lower", "graph", "print", "cntrl", "word", "xdigit", "blank"]


def queries():
    for coll in ['"C"', "pg_c_utf8", "pg_unicode_fast"]:
        for f in ["upper", "lower", "initcap", "casefold"]:
            if f == "casefold" and coll == '"C"':
                continue
            one, word = f"{f}(c collate {coll})", f"{f}('a' || c || 'b' collate {coll})"
            yield f"{f} in {coll}", f"select i, {one}, {word} from {CHARS} where {one} <> c or {word} <> 'a' || c || 'b' order by 1"
    # a final sigma, title case and case folding of several characters, marks
    # that do not count, digits, and what is between words
    rnd = random.Random(1)
    parts = list("aZ1 .-'\u03a3\u03c3\u03c2\u00df\u0130\u0131\u01c4\u01c5\ufb03\u1f80\u1f88\u1fb3\u0345\u0301\u00ad\u0149\u0664\u24d0\u13a0\uab70\u10d0\U0001d7ce\u4e1c")
    texts = ["".join(rnd.choices(parts, k=rnd.randint(1, 9))) for _ in range(3000)]
    values = ", ".join("('" + t.replace("'", "''") + "')" for t in texts)
    for coll in ["pg_c_utf8", "pg_unicode_fast"]:
        yield f"texts in {coll}", ", ".join(["select c"] + [f"{f}(c collate {coll})" for f in ["upper", "lower", "initcap", "casefold"]]) + f" from (values {values}) x(c) order by c collate \"C\", 2"
    for k in CLASSES:
        yield f"[[:{k}:]] in C", f"select i from {CHARS} where c ~ ('[[:{k}:]]' collate \"C\") order by 1"


def main():
    a, b = (psycopg.connect(host="127.0.0.1", port=p, user="postgres", dbname="postgres", autocommit=True) for p in (REF, OURS))
    bad = 0
    for what, q in queries():
        x, y = a.execute(q).fetchall(), b.execute(q).fetchall()
        if x != y:
            bad += 1
            print(f"DIFF {what}: {sorted(set(x) ^ set(y))[:6]}")
    a.close()
    b.close()
    print("collations: " + (f"{bad} differences" if bad else "ok"))
    return bad != 0


if __name__ == "__main__":
    sys.exit(main())
