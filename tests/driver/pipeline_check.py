#!/usr/bin/env python3
"""The extended protocol's pipelines through psycopg: an error discards the
messages up to the next Sync, the statements before a Sync share one
implicit transaction (so a failure rolls all of them back), a deferred
constraint fails at the Sync, and explicit transactions inside pipelines,
compared between two servers:
  python3 pipeline_check.py REF_PORT TEST_PORT"""
import socket, struct, sys, psycopg


def wire(port, setup, sqls):
    """Send Parse/Bind/Execute for each statement, then one Sync, on a raw
    connection; return the backend message types up to ReadyForQuery, and
    what a following query sees"""
    s = socket.create_connection(("127.0.0.1", port))
    msg = lambda t, body=b"": t + struct.pack("!I", len(body) + 4) + body
    cstr = lambda x: x.encode() + b"\0"
    startup = struct.pack("!I", 196608) + cstr("user") + cstr("postgres") + cstr("database") + cstr("postgres") + b"\0"
    s.sendall(struct.pack("!I", len(startup) + 4) + startup)
    buf = b""

    def until_ready():
        nonlocal buf
        got = []
        while True:
            while len(buf) < 5 or len(buf) < 1 + struct.unpack("!I", buf[1:5])[0]:
                d = s.recv(65536)
                if not d:
                    return got + ["EOF"]
                buf += d
            t, n = buf[0:1].decode(), struct.unpack("!I", buf[1:5])[0]
            body, buf = buf[5:1 + n], buf[1 + n:]
            if t == "E":
                got.append("E:" + dict((f[0:1].decode(), f[1:].decode()) for f in body.split(b"\0") if f).get("C", ""))
            elif t == "Z":
                return got + ["Z:" + body.decode()]
            elif t in "CD":
                got.append(t + ":" + body.rstrip(b"\0").decode(errors="replace"))
            elif t not in "SKN":
                got.append(t)

    until_ready()
    for q in setup:
        s.sendall(msg(b"Q", cstr(q)))
        until_ready()
    m = b""
    for q in sqls:
        m += msg(b"P", cstr("") + cstr(q) + struct.pack("!H", 0))
        m += msg(b"B", cstr("") + cstr("") + struct.pack("!HHH", 0, 0, 0))
        m += msg(b"E", cstr("") + struct.pack("!I", 0))
    s.sendall(m + msg(b"S"))
    first = until_ready()
    s.sendall(msg(b"Q", cstr("select count(*) from pw")))
    second = until_ready()
    s.sendall(msg(b"Q", cstr("drop table if exists pw_child, pw")))
    until_ready()
    s.close()
    return first, second


def run(port):
    out = []

    def step(f):
        try:
            out.append(f())
        except Exception as e:
            out.append(("error", type(e).__name__, str(e).split("\n")[0]))

    with psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True) as c:
        c.execute("drop table if exists pc_child, pc")
        c.execute("create table pc (id int primary key)")
        count = lambda: c.execute("select count(*) from pc").fetchone()
        # executemany runs in a pipeline: the duplicate rolls back the batch
        def dup():
            with c.cursor() as cur:
                cur.executemany("insert into pc values (%s)", [(1,), (1,), (2,)])
        step(dup)
        step(count)
        def ok():
            with c.cursor() as cur:
                cur.executemany("insert into pc values (%s)", [(1,), (2,), (3,)])
                return cur.rowcount
        step(ok)
        step(count)
        # an explicit pipeline: results, then an error that discards the rest
        def pipe():
            try:
                with c.pipeline():
                    c.execute("insert into pc values (4)")
                    c.execute("select 1/0")
                    c.execute("insert into pc values (5)")
            except psycopg.Error as e:
                return type(e).__name__
        step(pipe)
        step(count)
        # inside an explicit transaction a pipeline does not commit on its own
        def explicit():
            with c.transaction():
                with c.cursor() as cur:
                    cur.executemany("insert into pc values (%s)", [(10,), (11,)])
                n = c.execute("select count(*) from pc").fetchone()
                raise psycopg.Rollback()
            return n
        step(explicit)
        step(count)
        step(lambda: c.execute("select 'still usable'").fetchone())
        # on the wire: an error discards the rest of the pipeline, and the
        # implicit block rolls back what ran before it
        setup = ["drop table if exists pw_child, pw", "create table pw (id int primary key)"]
        step(lambda: wire(port, setup, ["insert into pw values (1)", "insert into pw values (1)", "insert into pw values (2)"]))
        # a deferred foreign key fails at the Sync's commit
        fk = setup + ["create table pw_child (id int references pw deferrable initially deferred)"]
        step(lambda: wire(port, fk, ["insert into pw values (1)", "insert into pw_child values (99)"]))
        # so does one before the statement runs: parameters and names
        step(lambda: tuple([x for x in g if x not in "12"] for g in wire(port, setup, ["insert into pw values (1)", "select nothing"])))
        step(lambda: tuple([x for x in g if x not in "12"] for g in wire(port, setup, ["begin", "insert into pw values (1)", "select nothing", "commit"])))
        # BEGIN inside a pipeline makes the block explicit: no commit at Sync
        step(lambda: wire(port, setup, ["begin", "insert into pw values (1)"]))
        c.execute("drop table pc")
        # (the drop at the end of the last one was in the block that it left)
        c.execute("drop table if exists pw_child, pw")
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
