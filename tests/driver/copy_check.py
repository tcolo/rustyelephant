#!/usr/bin/env python3
"""COPY through psycopg (copy.write / write_row / read / rows, inside and
outside transactions, errors), compared between two servers:
  python3 copy_check.py REF_PORT TEST_PORT"""
import sys, psycopg
def run(port):
    out = []
    def step(f):
        try:
            out.append(f())
        except Exception as e:
            out.append(("error", type(e).__name__, str(e).split("\n")[0]))
    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as c:
        c.execute("drop table if exists dc")
        c.execute("create table dc (id int primary key, name text, v numeric)")
        def w():
            with c.cursor() as cur:
                with cur.copy("COPY dc FROM STDIN") as cp:
                    cp.write_row((1, "a\tb", 1.5))
                    cp.write_row((2, None, None))
                    cp.write(b"3\tthree\t3\n")
                return cur.rowcount
        step(w)
        def r():
            with c.cursor() as cur:
                with cur.copy("COPY dc TO STDOUT") as cp:
                    return sorted(bytes(x) for x in cp)
        step(r)
        def rows():
            with c.cursor() as cur:
                with cur.copy("COPY (SELECT id, name FROM dc ORDER BY id) TO STDOUT") as cp:
                    cp.set_types(["int4", "text"])
                    return list(cp.rows())
        step(rows)
        def dup():
            with c.cursor() as cur:
                with cur.copy("COPY dc FROM STDIN") as cp:
                    cp.write_row((1, "dup", 0))
        step(dup)
        def csv():
            with c.cursor() as cur:
                with cur.copy("COPY dc (id, name) FROM STDIN WITH (FORMAT csv)") as cp:
                    cp.write(b'10,"x,y"\n11,\n')
                return cur.rowcount
        step(csv)
        def tx():
            c.autocommit = False
            with c.cursor() as cur:
                with cur.copy("COPY dc (id) FROM STDIN") as cp:
                    cp.write(b"20\n21\n")
                cur.execute("select count(*) from dc")
                n = cur.fetchone()
            c.rollback()
            c.autocommit = True
            return n
        step(tx)
        def abort():
            with c.cursor() as cur:
                with cur.copy("COPY dc (id) FROM STDIN") as cp:
                    cp.write(b"30\n")
                    raise ValueError("stop")
        step(abort)
        step(lambda: c.execute("select count(*) from dc").fetchone())
        c.execute("drop table dc")
    return out
a, b = run(int(sys.argv[1])), run(int(sys.argv[2]))
same = 0
for x, y in zip(a, b):
    if x == y:
        same += 1
    else:
        print(f"DIFF\n  {x}\n  {y}")
print(f"{same}/{len(a)} checks identical")
sys.exit(0 if same == len(a) == len(b) else 1)
