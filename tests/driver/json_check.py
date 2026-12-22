#!/usr/bin/env python3
"""json and jsonb through psycopg: Python objects as text and binary
parameters, results in text and binary format, arrays of jsonb, invalid
values, operators with bound parameters, and COPY, compared between two
servers:
  python3 json_check.py REF_PORT TEST_PORT"""
import sys, psycopg
from psycopg.types.json import Json, Jsonb

DOC = {"b": [1, 2.5, None, True, "x\n\"y\" é 😄"], "a": {"k": {}}, "": [], "long key": -1}


def run(port):
    out = []

    def step(f):
        try:
            out.append(f())
        except Exception as e:
            out.append(("error", type(e).__name__, str(e).split("\n")[0]))

    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as c:
        c.execute("drop table if exists dj")
        c.execute("create table dj (id int primary key, j json, b jsonb)")

        def insert(fmt, base):
            with c.cursor() as cur:
                cur.executemany(f"insert into dj values (%s, {fmt}, {fmt})", [(base, Json(DOC), Jsonb(DOC)), (base + 1, Json(None), Jsonb([])), (base + 2, None, None)])
                return cur.rowcount
        step(lambda: insert("%t", 1))
        step(lambda: insert("%b", 11))
        for binary in (False, True):
            def read(binary=binary):
                with c.cursor(binary=binary) as cur:
                    cur.execute("select id, j, b, j::text, b::text, array[b, '1'] from dj order by id")
                    return [d.type_code for d in cur.description], cur.fetchall()
            step(read)
        step(lambda: c.execute("select id from dj where b @> %s order by id", (Jsonb({"a": {}}),)).fetchall())
        step(lambda: c.execute("select b -> %s, b ->> %s from dj where id = 1", ("a", "long key")).fetchone())
        step(lambda: c.execute("select b #> %s, b ?| %s, b - %s::text from dj where id = 1", (["b", "0"], ["zz", "a"], "b")).fetchone())
        step(lambda: c.execute("update dj set b = jsonb_set(b, '{a}', %s) || %s where id = 1 returning b", (Jsonb([1]), Jsonb({"z": 1}))).fetchone())
        step(lambda: c.execute("select * from jsonb_to_recordset(%s) as t(x int, y text)", (Jsonb([{"x": 1, "y": "p"}, {"x": 2}]),)).fetchall())
        step(lambda: c.execute("select json_agg(t) from (select id, b from dj order by id) t").fetchone())
        step(lambda: c.execute("select json_build_object('n', %s::int, 's', %s::text)", (5, "q")).fetchone())
        step(lambda: c.execute("select %s::jsonb[]", ([Jsonb({"a": 1}), Jsonb(2), None],)).fetchone())
        step(lambda: c.execute("select %b::jsonb[]", ([Jsonb({"a": 1}), Jsonb(2), None],)).fetchone())
        step(lambda: c.execute("select %s::jsonb", ("{bad",)).fetchone())
        step(lambda: c.execute("select %b::jsonb", (Jsonb("x", dumps=lambda o: "{bad"),)).fetchone())

        def copy():
            with c.cursor() as cur:
                with cur.copy("COPY dj FROM STDIN") as cp:
                    cp.write_row((50, Json(DOC), Jsonb(DOC)))
                with cur.copy("COPY (SELECT * FROM dj WHERE id >= 50) TO STDOUT") as cp:
                    return b"".join(bytes(x) for x in cp)
        step(copy)
        c.execute("drop table dj")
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
