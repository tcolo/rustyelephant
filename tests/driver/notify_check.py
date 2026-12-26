#!/usr/bin/env python3
"""LISTEN and NOTIFY between sessions: who gets which messages, in which
order and when. The same steps run on two servers and are compared.

  python3 tests/driver/notify_check.py REF_PORT OXIDE_PORT [SEED [ROUNDS]]
"""
import random, socket, struct, sys, threading, time
import psycopg

REF, OUR = int(sys.argv[1]), int(sys.argv[2])
SEED = int(sys.argv[3]) if len(sys.argv) > 3 else 1
ROUNDS = int(sys.argv[4]) if len(sys.argv) > 4 else 30
bad = 0


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


class Raw:
    """A client that sees every message of the server."""

    def __init__(self, port):
        self.s = socket.create_connection(("127.0.0.1", port))
        self.s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        p = b"user\0postgres\0database\0postgres\0\0"
        self.s.sendall(struct.pack("!ii", len(p) + 8, 196608) + p)
        self.buf = b""
        self.pid = None
        self.until_ready()

    def message(self, timeout=10.0):
        """(type, body), or None after the time"""
        self.s.settimeout(timeout)
        try:
            while len(self.buf) < 5 or len(self.buf) < 1 + struct.unpack("!i", self.buf[1:5])[0]:
                d = self.s.recv(65536)
                if not d:
                    return ("end", b"")
                self.buf += d
        except (TimeoutError, socket.timeout):
            return None
        n = 1 + struct.unpack("!i", self.buf[1:5])[0]
        t, body, self.buf = chr(self.buf[0]), self.buf[5:n], self.buf[n:]
        if t == "K":
            self.pid = struct.unpack("!i", body[:4])[0]
        return (t, body)

    def until_ready(self):
        out = []
        while True:
            m = self.message()
            if m is None or m[0] == "end":
                out.append(m)
                return out
            # (whether an error comes before ParseComplete is another matter)
            if m[0] not in "12":
                out.append(show(m))
            if m[0] == "Z":
                return out

    def send(self, t, body=b""):
        self.s.sendall(t.encode() + struct.pack("!i", len(body) + 4) + body)

    def query(self, q):
        self.send("Q", q.encode() + b"\0")
        return self.until_ready()

    def extended(self, *qs, sync=True):
        for q in qs:
            self.send("P", b"\0" + q.encode() + b"\0\0\0")
            self.send("B", b"\0\0\0\0\0\0\0\0")
            self.send("E", b"\0\0\0\0\0")
        if sync:
            self.send("S")
            return self.until_ready()

    def quiet(self, seconds=0.15):
        """What comes without a question"""
        out = []
        while (m := self.message(seconds)) is not None:
            out.append(show(m))
            if m[0] == "end":
                break
        return out


PIDS = {}


def show(m):
    t, b = m
    if t == "A":
        pid = struct.unpack("!i", b[:4])[0]
        c, p, _ = b[4:].split(b"\0")
        return ("A", PIDS.get(pid, "?"), c.decode(), p.decode() if len(p) < 60 else f"{p[:20]}... {len(p)}")
    if t == "C":
        return ("C", b[:-1].decode())
    if t == "Z":
        return ("Z", b.decode())
    if t == "E":
        return ("E", [f[1:].decode() for f in b.split(b"\0") if f[:1] == b"C"][0])
    return (t,)


def protocol(port):
    """Every message, in order"""
    out = []
    a, b, c = Raw(port), Raw(port), Raw(port)
    PIDS.clear()
    PIDS.update({a.pid: "a", b.pid: "b", c.pid: "c"})
    log = lambda what, x: out.append((what, x))
    log("listen", b.query("LISTEN ch1; LISTEN ch2"))
    log("own", b.query("NOTIFY ch1, 'mine'"))
    log("own in a string", b.query("NOTIFY ch1, 'one'; SELECT 1; NOTIFY ch2, 'two'"))
    log("send", a.query("NOTIFY ch1, 'x'; NOTIFY ch3, 'y'; NOTIFY ch2; NOTIFY ch1, 'x'"))
    log("idle gets it", b.quiet())
    log("others do not", c.quiet(0.05))
    log("block", b.query("BEGIN"))
    log("send 2", a.query("NOTIFY ch1, 'while in a block'"))
    log("nothing in a block", b.quiet())
    log("still nothing", b.query("SELECT 1"))
    log("own in a block", b.query("NOTIFY ch2, 'own'"))
    log("commit", b.query("COMMIT"))
    log("block 2", b.query("BEGIN"))
    log("send 3", a.query("NOTIFY ch1, 'seen after an error'"))
    log("error", b.query("SELECT nothing"))
    log("rollback", b.query("ROLLBACK"))
    log("block 3", b.query("BEGIN; NOTIFY ch1, 'lost'; LISTEN ch3"))
    log("rollback 3", b.query("ROLLBACK"))
    log("not listening to it", a.query("NOTIFY ch3"))
    log("quiet", b.quiet())
    log("extended", b.extended("NOTIFY ch1, 'ext'", "SELECT 1", "NOTIFY ch2, 'ext2'"))
    b.extended("SELECT 1", sync=False)
    time.sleep(0.1)
    log("send 4", a.query("NOTIFY ch1, 'before the Sync'"))
    b.send("S")
    log("after the Sync", b.until_ready())
    log("extended error", b.extended("NOTIFY ch1, 'gone'", "SELECT nothing"))
    log("extended block", b.extended("BEGIN"))
    log("send 5", a.extended("NOTIFY ch1, 'for the block'"))
    log("extended block 2", b.extended("SELECT 1"))
    log("extended commit", b.extended("COMMIT"))
    # COPY
    log("table", a.query("CREATE TABLE IF NOT EXISTS notify_t (a int); TRUNCATE notify_t"))
    b.send("Q", b"COPY notify_t FROM STDIN\0")
    log("copy", show(b.message()))
    log("send 6", a.query("NOTIFY ch1, 'during COPY'"))
    log("nothing during COPY", b.quiet())
    b.send("d", b"1\n")
    b.send("c")
    log("copy done", b.until_ready())
    log("send 7", a.query("NOTIFY ch1, 'after COPY'"))
    log("got it", b.quiet())
    b.send("Q", b"COPY notify_t FROM STDIN\0")
    b.message()
    b.send("d", b"x\n")
    b.send("c")
    log("copy fails", b.until_ready())
    log("send 8", a.query("NOTIFY ch1, 'after the error'"))
    log("got it", b.quiet())
    b.send("Q", b"COPY notify_t FROM STDIN\0")
    b.message()
    b.send("f", b"no\0")
    log("copy given up", b.until_ready())
    log("send 9", a.query("NOTIFY ch1, 'after giving up'"))
    log("got it", b.quiet())
    # a trigger that says what has changed, and at the commit
    a.query("CREATE FUNCTION notify_f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_notify('ch1', TG_OP || ' ' || new.a); RETURN new; END $$")
    a.query("CREATE TRIGGER t1 AFTER INSERT ON notify_t FOR EACH ROW EXECUTE FUNCTION notify_f()")
    a.query("CREATE CONSTRAINT TRIGGER t2 AFTER UPDATE ON notify_t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION notify_f()")
    a.query("CREATE RULE r AS ON DELETE TO notify_t DO ALSO NOTIFY ch2, 'by a rule'")
    log("inserts", a.query("INSERT INTO notify_t VALUES (5), (6), (5)"))
    log("got them", b.quiet())
    a.query("BEGIN; UPDATE notify_t SET a = 7 WHERE a = 6")
    log("not yet", b.quiet())
    a.query("COMMIT")
    log("now", b.quiet())
    log("delete", a.query("DELETE FROM notify_t WHERE a = 7"))
    log("got it", b.quiet())
    a.query("DROP TABLE notify_t; DROP FUNCTION notify_f()")
    # savepoints
    log("savepoints", a.query("BEGIN; NOTIFY ch1, '1'; SAVEPOINT s; NOTIFY ch1, '1'; NOTIFY ch1, '2'; ROLLBACK TO s; NOTIFY ch1, '3'; SAVEPOINT s2; NOTIFY ch1, '2'; NOTIFY ch1, '1'; NOTIFY ch1, '3'; RELEASE s2; NOTIFY ch1, '4'; COMMIT"))
    log("what stays", b.quiet())
    # a new listener does not get what was sent before
    a.query("NOTIFY ch9, 'old'")
    log("listen and send", c.query("BEGIN; NOTIFY ch9, 'in it'; LISTEN ch9; COMMIT"))
    log("unlisten and send", c.query("BEGIN; UNLISTEN ch9; NOTIFY ch9, 'in it 2'; COMMIT"))
    a.query("NOTIFY ch9, 'too late'")
    log("nothing", c.quiet())
    # a long payload, and many
    a.query("SELECT pg_notify('ch1', repeat('x', 7999))")
    log("long", b.quiet())
    b.query("BEGIN")
    log("usage 0", a.query("SELECT pg_notification_queue_usage()"))
    a.query("SELECT count(pg_notify('ch1', s::text || repeat('y', 100))) FROM generate_series(1, 5000) s")
    a.send("Q", b"SELECT pg_notification_queue_usage() > 0\0")
    m = [a.message() for _ in range(4)]
    log("usage", m[1])
    b.send("Q", b"COMMIT\0")
    got = b.until_ready()
    log("many", (len(got), got[:3], got[-3:], [int(x[3].split("y")[0].strip("b'")) for x in got if x[0] == "A"] == list(range(1, 5001))))
    a.send("Q", b"SELECT pg_notification_queue_usage()\0")
    log("usage after", [a.message() for _ in range(4)][1])
    # DISCARD ALL
    log("discard", b.query("DISCARD ALL"))
    a.query("NOTIFY ch1, 'nobody'")
    log("quiet", b.quiet())
    # a client that goes away
    b.query("LISTEN ch1")
    b.s.close()
    time.sleep(0.2)
    log("send to nobody", a.query("NOTIFY ch1"))
    log("queue is free", a.query("SELECT pg_notification_queue_usage() = 0"))
    return out


def rounds(port, seed):
    """Random steps of several sessions; what each gets"""
    rnd = random.Random(seed)
    s = [Raw(port) for _ in range(4)]
    PIDS.clear()
    PIDS.update({x.pid: i for i, x in enumerate(s)})
    out, block = [], [False] * 4
    for step in range(60):
        i = rnd.randrange(4)
        ch = f"c{rnd.randrange(3)}"
        q = rnd.choice(["LISTEN", "LISTEN", "UNLISTEN", "UNLISTEN *", "BEGIN", "SAVEPOINT s", "RELEASE s", "ROLLBACK TO s", "COMMIT", "COMMIT", "ROLLBACK"] + ["NOTIFY"] * 8 + ["pg_notify"] * 3 + ["SELECT 1", "SELECT nothing"])
        if q in ("LISTEN", "UNLISTEN"):
            q += " " + ch
        elif q == "NOTIFY":
            q += f" {ch}, '{rnd.randrange(3)}'"
        elif q == "pg_notify":
            q = f"SELECT pg_notify('{ch}', g::text) FROM generate_series(1, {rnd.randrange(1, 5)}) g"
        out.append((step, i, q, s[i].extended(q) if rnd.random() < 0.3 else s[i].query(q)))
        for k, x in enumerate(s):
            if k != i:
                out.append((step, "then", k, x.quiet(0.02)))
    for k, x in enumerate(s):
        out.append(("end", k, x.query("ROLLBACK")))
        x.s.close()
    return out


def differ(name, x, y):
    for p, q in zip(x, y):
        if p != q:
            check(name, False, f"\n   reference {p}\n   ours      {q}")
            return
    check(name, len(x) == len(y))


differ("each message of the protocol", protocol(REF), protocol(OUR))
for n in range(ROUNDS):
    seed = SEED * 1000 + n
    x, y = rounds(REF, seed), rounds(OUR, seed)
    if x != y:
        differ(f"random steps, seed {seed}", x, y)
check(f"{ROUNDS} rounds of random steps", True)


# many senders at once: every listener gets all, in the same order, and each
# sender's in its order
def busy(port):
    L, S, N = 5, 6, 300
    got = [[] for _ in range(L)]
    ready = threading.Barrier(L + 1)

    def listen(i):
        c = Raw(port)
        c.query("LISTEN busy")
        ready.wait()
        while len(got[i]) < S * N:
            m = c.message(30)
            if m is None:
                break
            if m[0] != "A":
                continue
            got[i].append(show(m)[3])
            # (some of the time it is busy)
            if i % 2 and len(got[i]) % 50 == 0:
                c.send("Q", b"SELECT pg_sleep(0.002)\0")

    def send(i):
        with connect(port) as c:
            for k in range(N):
                c.execute("SELECT pg_notify('busy', %s)", (f"{i} {k}",))

    ls = [threading.Thread(target=listen, args=(i,)) for i in range(L)]
    [t.start() for t in ls]
    ready.wait()
    ss = [threading.Thread(target=send, args=(i,)) for i in range(S)]
    [t.start() for t in ss]
    [t.join() for t in ss + ls]
    check("all messages of busy senders", all(len(g) == S * N for g in got), [len(g) for g in got])
    check("the listeners agree on the order", all(g == got[0] for g in got))
    check("each sender's order", all([int(x.split()[1]) for x in got[0] if x.startswith(f"{i} ")] == list(range(N)) for i in range(S)))


busy(OUR)

# what a message announces can be seen by who gets it
with connect(OUR) as a, connect(OUR) as b:
    a.execute("DROP TABLE IF EXISTS seen_t")
    a.execute("CREATE TABLE seen_t (a int)")
    c = Raw(OUR)
    c.query("LISTEN seen")
    missed = 0

    def writer():
        for i in range(500):
            with a.transaction():
                a.execute("INSERT INTO seen_t VALUES (%s)", (i,))
                a.execute("SELECT pg_notify('seen', %s)", (str(i),))

    t = threading.Thread(target=writer)
    t.start()
    for i in range(500):
        m = c.message()
        missed += m is None or b.execute("SELECT count(*) FROM seen_t WHERE a = %s", (int(show(m)[3]),)).fetchone()[0] != 1
    t.join()
    check("the change is there when the message comes", missed == 0, missed)
    a.execute("DROP TABLE seen_t")

# a listener that does not read holds up nobody, and can be ended
r = Raw(OUR)
r.query("LISTEN slow")
with connect(OUR) as a:
    t0 = time.time()
    for _ in range(20):
        a.execute("SELECT count(pg_notify('slow', g || repeat('z', 7000))) FROM generate_series(1, 300) g")
    check("senders do not wait for a slow client", time.time() - t0 < 20, time.time() - t0)
    check("the queue fills", a.execute("SELECT pg_notification_queue_usage() > 0").fetchone()[0])
    a.execute("SELECT pg_terminate_backend(%s, 5000)", (r.pid,))
    time.sleep(0.3)
    check("and is empty when it is gone", a.execute("SELECT pg_notification_queue_usage() = 0").fetchone()[0])
sys.exit(bad > 0)
