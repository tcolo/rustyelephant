"""Scanner errors that psql cannot send as written (unterminated literals at
the end of a query, several statements in one string): run each query
through the simple query protocol on two servers and compare the error
(SQLSTATE, message, hint, position) or the result.

usage: python3 scan_check.py REF_PORT OXIDE_PORT
"""
import sys
import psycopg

QUERIES = [
    "SELECT 'abc",
    "SELECT E'abc\\",
    "SELECT \"abc",
    "SELECT $$abc",
    "SELECT $q$abc$$",
    "SELECT B'101",
    "SELECT X'1F",
    "SELECT 1 /* never closed",
    "SELECT 1 /* a /* b */",
    "SELECT U&'a' UESCAPE",
    "SELECT U&'a' UESCAPE 'b",
    "SELECT E'\\uD83D",
    "SELECT E'\\uD83D'",
    # a syntax error before a lexical error wins, as with flex
    "SELECT FROM FROM 'abc",
    "SELECT 1 FROM t WHERE 1x",
    "SELECT 1, 2 $1x",
    # the lexical error stops the whole string before anything runs
    "SELECT 1; SELECT 'abc",
    "SELECT 1; SELECT 1x; SELECT 2",
    # comments and strings around statement separators
    "SELECT ';' AS a; SELECT 2 -- x ; y\n",
    "SELECT 'a'\n'b' AS c",
    "SELECT 'a'\r'b' AS c",
    "SELECT 'a' --c\n--d\n'b' AS c",
    "SELECT 'a' --c\n--d 'b' AS c",
    "SELECT E'\\uD83D\\'",
    "SELECT 1 \\ 2",
    "SELECT 1 AS \"x\"\"y\", U&\"\\0041\"\"\"",
    # unbalanced parentheses, which psql would hold back
    "SELECT foo(",
    "SELECT (1",
    "SELECT (1));",
    "CREATE TABLE p (a int",
]


def run(port):
    out = []
    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as c:
        notices = []
        c.add_notice_handler(lambda d: notices.append(d.message_primary))
        for q in QUERIES:
            try:
                cur = c.cursor()
                cur.execute(q.encode(), prepare=False)
                rows = []
                while True:
                    if cur.description is not None:
                        rows.append(cur.fetchall())
                    if not cur.nextset():
                        break
                out.append((q, "ok", rows, list(notices)))
            except psycopg.Error as e:
                d = e.diag
                out.append((q, d.sqlstate, d.message_primary, d.message_hint, d.statement_position))
            notices.clear()
    return out


ref, ox = run(int(sys.argv[1])), run(int(sys.argv[2]))
bad = 0
for a, b in zip(ref, ox):
    if a != b:
        bad += 1
        print("DIFF", repr(a[0]))
        print("  ref:  ", a[1:])
        print("  oxide:", b[1:])
print(f"{len(ref) - bad}/{len(ref)} checks identical")
sys.exit(1 if bad else 0)
