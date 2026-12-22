#!/usr/bin/env python3
"""Foreign keys under concurrency: every scenario runs on a reference
PostgreSQL 19 and on rustyelephant, and must block the same steps, give the
same SQLSTATEs and leave the same rows. Then a stress run looks for orphans.

  python3 tests/driver/fk_race_check.py 5433 5440

Sessions run at repeatable read, the level rustyelephant implements.
"""
import random, sys, threading, time
import psycopg

T = "create table p(id int primary key, u int unique, note text); insert into p values (1,10,'x'),(2,20,'y'); "
C = T + "create table c(id int primary key, pid int references p {act}); "
S = [
    # name, setup, steps (session, sql)
    ("child first, commits", C.format(act=""), ["a insert into c values(1,1)", "b delete from p where id=1", "a commit", "b commit"]),
    ("child first, rolls back", C.format(act=""), ["a insert into c values(1,1)", "b delete from p where id=1", "a rollback", "b commit"]),
    ("parent first, commits", C.format(act=""), ["a delete from p where id=1", "b insert into c values(1,1)", "a commit", "b commit"]),
    ("parent first, rolls back", C.format(act=""), ["a delete from p where id=1", "b insert into c values(1,1)", "a rollback", "b commit"]),
    ("other parent row", C.format(act=""), ["a insert into c values(1,1)", "b delete from p where id=2", "b commit", "a commit"]),
    ("parent key update", C.format(act=""), ["a insert into c values(1,1)", "b update p set id=5 where id=1", "a commit", "b commit"]),
    ("parent non-key update, child first", C.format(act=""), ["a insert into c values(1,1)", "b update p set note='z' where id=1", "b commit", "a commit"]),
    ("parent non-key update, parent first", C.format(act=""), ["a update p set note='z' where id=1", "b insert into c values(1,1)", "b commit", "a commit"]),
    ("two children share the lock", C.format(act=""), ["a insert into c values(1,1)", "b insert into c values(2,1)", "b commit", "a commit"]),
    ("child update moves reference", C.format(act="") + "insert into c values(1,2);", ["a update c set pid=1 where id=1", "b delete from p where id=1", "a commit", "b commit"]),
    ("child committed after parent's snapshot", C.format(act=""), ["b select count(*) from p", "a insert into c values(1,1)", "a commit", "b delete from p where id=1", "b commit"]),
    ("parent deleted after child's snapshot", C.format(act=""), ["b select count(*) from p", "a delete from p where id=1", "a commit", "b insert into c values(1,1)", "b commit"]),
    ("unique column reference", T + "create table c(id int primary key, pu int references p(u));", ["a insert into c values(1,10)", "b update p set u=11 where id=1", "a commit", "b commit"]),
    ("cascade, child first", C.format(act="on delete cascade"), ["a insert into c values(1,1)", "b delete from p where id=1", "a commit", "b commit"]),
    ("cascade, parent first", C.format(act="on delete cascade") + "insert into c values(9,1);", ["a delete from p where id=1", "b insert into c values(1,1)", "a commit", "b commit"]),
    ("set null, child first", C.format(act="on delete set null"), ["a insert into c values(1,1)", "b delete from p where id=1", "a commit", "b commit"]),
    ("restrict, child first", C.format(act="on delete restrict"), ["a insert into c values(1,1)", "b delete from p where id=1", "a commit", "b commit"]),
    ("last child being deleted", C.format(act="") + "insert into c values(1,1);", ["a delete from c where id=1", "b delete from p where id=1", "a commit", "b commit"]),
    ("last child delete undone", C.format(act="") + "insert into c values(1,1);", ["a delete from c where id=1", "b delete from p where id=1", "a rollback", "b commit"]),
    ("restrict, last child being deleted", C.format(act="on delete restrict") + "insert into c values(1,1);", ["a delete from c where id=1", "b delete from p where id=1", "a commit", "b commit"]),
    ("deferred check at commit", C.format(act="deferrable initially deferred"), ["a insert into c values(1,1)", "b delete from p where id=1", "a commit", "b commit"]),
    ("set constraints immediate waits", C.format(act="deferrable initially deferred"), ["a insert into c values(1,1)", "b delete from p where id=1", "a set constraints all immediate", "b commit", "a commit"]),
    ("savepoint rollback frees the key", C.format(act=""), ["a savepoint s", "a insert into c values(1,1)", "a rollback to s", "b delete from p where id=1", "b commit", "a commit"]),
    ("create table with a foreign key", T, ["a delete from p where id=1", "b create table c(id int primary key, pid int references p)", "a commit", "b insert into c values(1,1)", "b commit"]),
    # the re-inserted parent row is only there if its transaction commits
    ("parent put back, then not", C.format(act="on delete cascade"), ["a select count(*) from p", "b delete from p where id=1", "b commit", "d insert into p values(1,10,'z')", "a insert into c values(1,1)", "d rollback", "a commit"]),
    ("add foreign key", T + "create table c(id int primary key, pid int); insert into c values(1,1);", ["a delete from p where id=1", "b alter table c add foreign key(pid) references p", "a commit", "b commit"]),
]


# Scenarios whose outcome differs on purpose: both are safe
KNOWN = {
    "last child being deleted": "allows the delete once the child is gone; PostgreSQL asks for a retry (40001)",
    "restrict, last child being deleted": "the same",
    "create table with a foreign key": "the missing parent row is 23503 at once; PostgreSQL gives 40001 first",
}


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", **kw)


def reset(port, setup):
    with connect(port, autocommit=True) as k:
        k.execute("set client_min_messages=error") if port == REF else None
        k.execute("drop table if exists c")
        k.execute("drop table if exists p")
        for s in filter(str.strip, setup.split(";")):
            k.execute(s)


class Sess:
    def __init__(self, port):
        self.k = connect(port, autocommit=True)
        self.k.execute("begin isolation level repeatable read")
        self.t, self.out = None, None

    def run(self, sql):
        self.join()
        self.out = None

        def go():
            try:
                self.out = self.k.execute(sql).statusmessage
            except psycopg.Error as e:
                self.out = e.sqlstate
        self.t = threading.Thread(target=go, daemon=True)
        self.t.start()
        self.t.join(0.25)
        return self.t.is_alive()

    def join(self):
        if self.t:
            self.t.join(10)
            if self.t.is_alive():
                raise RuntimeError("stuck")


def scenario(port, setup, steps):
    reset(port, setup)
    ss, log, waiting = {}, [], []
    for name in "abd":
        ss[name] = Sess(port)
    try:
        for st in steps:
            who, sql = st.split(" ", 1)
            blocked = ss[who].run(sql)
            log.append((st, "waits" if blocked else ss[who].out))
            if blocked:
                waiting.append(who)
            for w in list(waiting):
                if w != who or not blocked:
                    ss[w].t.join(0.25)
                    if not ss[w].t.is_alive():
                        log.append((w, "then " + str(ss[w].out)))
                        waiting.remove(w)
    except RuntimeError as e:
        log.append(("", str(e)))
    for s in ss.values():
        s.k.close()
    with connect(port, autocommit=True) as k:
        rows = [k.execute(f"select * from {t} order by 1").fetchall() for t in "pc" if k.execute("select 1 from pg_class where relname=%s", (t,)).fetchone()]
    return log, rows


def stress(port, act, secs=4, threads=8):
    reset(port, f"create table p(id int primary key); create table c(id serial primary key, pid int references p {act})")
    stop, errs, n = time.time() + secs, set(), [0] * threads
    find = "select count(*) from c left join p on p.id=c.pid where c.pid is not null and p.id is null"
    seen = [0]

    # most orphans do not last until the end
    def watch():
        with connect(port, autocommit=True) as k:
            while time.time() < stop:
                seen[0] = max(seen[0], k.execute(find).fetchone()[0])
                time.sleep(0.005)

    def work(i):
        r = random.Random(i)
        with connect(port, autocommit=True) as k:
            while time.time() < stop:
                try:
                    if r.random() < 0.5:
                        k.execute("begin isolation level repeatable read")
                    for _ in range(r.randint(1, 3)):
                        x = r.randint(1, 5)
                        q = r.random()
                        k.execute(f"insert into p values({x}) " if q < .25 else f"insert into c(pid) values({x})" if q < .6
                                  else f"delete from p where id={x}" if q < .8 else f"delete from c where pid={x}" if q < .9
                                  else f"update c set pid={x} where id=(select max(id) from c)")
                        n[i] += 1
                    k.execute("commit")
                except psycopg.Error as e:
                    errs.add(e.sqlstate)
                    k.execute("rollback")
    ts = [threading.Thread(target=work, args=(i,), daemon=True) for i in range(threads)] + [threading.Thread(target=watch, daemon=True)]
    [t.start() for t in ts]
    [t.join(secs + 20) for t in ts]
    stuck = sum(t.is_alive() for t in ts)
    if stuck:
        return f"{stuck} sessions stuck", 1
    with connect(port, autocommit=True) as k:
        orphans = max(seen[0], k.execute(find).fetchone()[0])
    odd = errs - {"23503", "23505", "40001", "40P01", "23001", "25P02"}
    return f"{sum(n)} statements, orphans {orphans}, unexpected errors {sorted(map(str, odd))}", orphans or bool(odd)


def deadlock(port):
    """Two sessions delete each other's referenced rows. One must fail with
    40P01, and the other go on without waiting for the loser's ROLLBACK."""
    reset(port, C.format(act=""))
    a, b = Sess(port), Sess(port)
    a.run("insert into c values(1,1)")
    b.run("insert into c values(2,2)")
    a.run("delete from p where id=2")
    b.run("delete from p where id=1")
    a.t.join(5), b.t.join(5)
    outs = sorted(str(s.out) for s in (a, b))
    a.k.close(), b.k.close()
    return outs


REF, NEW = int(sys.argv[1]), int(sys.argv[2])
bad = 0
for name, setup, steps in S:
    a, b = scenario(REF, setup, steps), scenario(NEW, setup, steps)
    if a == b:
        print("ok   ", name)
    elif name in KNOWN and b[0][-1][1] != "stuck":
        print("known", name, "-", KNOWN[name])
    else:
        bad += 1
        print("DIFF ", name, "\n   ref:", a, "\n   new:", b)
a, b = deadlock(REF), deadlock(NEW)
bad += a != b
print("ok   " if a == b else f"DIFF  {a} {b}", "deadlock: one victim, the other session goes on")
for act in ("", "on delete cascade", "on delete set null", "deferrable initially deferred"):
    msg, fail = stress(NEW, act)
    bad += bool(fail)
    print("ok   " if not fail else "FAIL ", "stress", act or "no action", "-", msg)
reset(REF, ""), reset(NEW, "")  # leave no tables behind
sys.exit(bool(bad))
