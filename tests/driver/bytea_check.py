#!/usr/bin/env python3
"""bytea through psycopg: Python bytes as binary parameters, bytea results
in text and binary format, every byte value, empty and large values,
bytea_output = escape, arrays of bytea, and COPY, compared between two
servers:
  python3 bytea_check.py REF_PORT TEST_PORT"""
import sys, psycopg

ALL = bytes(range(256))
# rows must fit in half a page until TOAST is ported (README)
BIG = bytes((i * 7 + 3) % 256 for i in range(3_000))


def run(port):
    out = []

    def step(f):
        try:
            out.append(f())
        except Exception as e:
            out.append(("error", type(e).__name__, str(e).split("\n")[0]))

    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as c:
        c.execute("drop table if exists db")
        c.execute("create table db (id int primary key, b bytea)")

        def insert():
            with c.cursor() as cur:
                cur.executemany("insert into db values (%s, %s)", [(1, ALL), (2, b""), (3, None), (4, BIG), (5, b"\\x00'\"")])
                return cur.rowcount
        step(insert)
        # text-format results, decoded by psycopg's bytea loader
        step(lambda: [(r[0], bytes(r[1]) if r[1] is not None else None) for r in c.execute("select id, b from db where id <> 4 order by id")])
        step(lambda: c.execute("select octet_length(b), md5(b) from db where id = 4").fetchone())
        # binary-format results
        def binary():
            with c.cursor(binary=True) as cur:
                cur.execute("select id, b from db order by id")
                return [(r[0], None if r[1] is None else (len(r[1]), bytes(r[1][:16]), bytes(r[1][-4:]))) for r in cur]
        step(binary)
        # binary parameters compared server-side
        step(lambda: c.execute("select id from db where b = %s", (ALL,)).fetchall())
        step(lambda: c.execute("select %s::bytea || %s::bytea, get_byte(%s, 1)", (b"\x01", b"\xff", b"\x00\x7f")).fetchone())
        step(lambda: c.execute("select position(%s in b) from db where id = 1", (b"\x10\x11",)).fetchone())
        step(lambda: c.execute("select encode(%s, 'base64'), sha256(%s)", (b"hello", b"hello")).fetchone())
        # the escape output format, as psycopg's loader reads it
        def escape():
            c.execute("set bytea_output = escape")
            try:
                return [bytes(r[0]) for r in c.execute("select b from db where id in (1, 5) order by id")]
            finally:
                c.execute("reset bytea_output")
        step(escape)
        step(lambda: c.execute("select array[%s::bytea, %s::bytea, null]", (b"\x01\x02", b"a\\b")).fetchone())
        def copy_out():
            with c.cursor() as cur:
                with cur.copy("COPY (SELECT id, b FROM db WHERE id IN (1, 2, 3, 5) ORDER BY id) TO STDOUT") as cp:
                    return b"".join(bytes(x) for x in cp)
        step(copy_out)
        def copy_in():
            with c.cursor() as cur:
                with cur.copy("COPY db FROM STDIN") as cp:
                    cp.write_row((10, b"\x00\xff\\"))
                    cp.write_row((11, None))
            return [(r[0], None if r[1] is None else bytes(r[1])) for r in c.execute("select id, b from db where id >= 10 order by id")]
        step(copy_in)
        step(lambda: c.execute("select %s::text::bytea", ("\\xzz",)).fetchone())
        c.execute("drop table db")
    return out


def main():
    a, b = run(int(sys.argv[1])), run(int(sys.argv[2]))
    same = sum(x == y for x, y in zip(a, b))
    for i, (x, y) in enumerate(zip(a, b)):
        if x != y:
            print(f"check {i}:\n  ref:  {x!r}\n  test: {y!r}")
    print(f"{same}/{len(a)} checks identical")
    sys.exit(0 if same == len(a) == len(b) else 1)


main()
