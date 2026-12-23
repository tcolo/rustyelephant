#!/usr/bin/env python3
"""Logging in, and roles used by several sessions at once.

usage: role_check.py SERVER_BINARY [PORT]

Starts its own servers: passwords (SCRAM, MD5, plain text), pg_hba.conf,
connection limits, settings of a role, a refused client that goes on
sending, GRANTs at the same time, and what is left after kill -9.
"""
import atexit
import os
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time

import psycopg

os.environ["PGPASSFILE"] = "/nonexistent"

BIN = sys.argv[1]
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 5447
failed = 0


def check(name, got, want=True):
    global failed
    ok = got == want
    failed += not ok
    print(("ok    " if ok else "FAIL  ") + name + ("" if ok else f": got {got!r}, expected {want!r}"))


class Server:
    def __init__(self, *args):
        self.dir = tempfile.mkdtemp(prefix="re-role-")
        self.args = args
        atexit.register(lambda: self.p.poll() is None and self.p.kill())
        self.start()

    def start(self):
        self.p = subprocess.Popen([BIN, "-p", str(PORT), "-D", self.dir + "/data", *self.args], stderr=open(self.dir + "/log", "ab"))
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", PORT), 1).close()
                return
            except OSError:
                time.sleep(0.05)
        sys.exit("the server did not start: " + open(self.dir + "/log").read())

    def kill(self):
        self.p.send_signal(signal.SIGKILL)
        self.p.wait()

    def hba(self, text):
        with open(self.dir + "/data/pg_hba.conf", "w") as f:
            f.write(text)

    def end(self):
        self.kill()
        shutil.rmtree(self.dir)


def connect(user="postgres", password=None, **kw):
    kw.setdefault("autocommit", True)
    return psycopg.connect(host="127.0.0.1", port=PORT, user=user, password=password, dbname="postgres", connect_timeout=20, **kw)


def login(user, password=None):
    """The role that has logged in, or why not"""
    try:
        with connect(user, password) as c:
            return c.execute("select current_user || ' ' || session_user").fetchone()[0]
    except psycopg.OperationalError as e:
        return str(e).split("FATAL:  ")[-1].strip().split("\n")[0]


def one(c, sql, *a):
    return c.execute(sql, *a).fetchone()[0]


def error(c, sql):
    try:
        c.execute(sql)
        return None
    except psycopg.Error as e:
        return e.diag.message_primary


s = Server()
a = connect()
for q in (
    "create role ann login password 'secret'",
    "create role bob login",
    "create role eve login password 'late' valid until '2001-01-01'",
    "create role nil",
    "create role staff",
    "create role joe login password 'jöe''s \"word\"' in role staff",
    "set password_encryption = 'md5'",
    "create role old login password 'md-five'",
    "reset password_encryption",
):
    a.execute(q)

# ---- trust: without pg_hba.conf, roles are believed, but must exist
check("trust", login("ann"), "ann ann")
check("trust: no such role", login("nobody"), 'role "nobody" does not exist')
check("trust: a role that cannot log in", login("nil"), 'role "nil" is not permitted to log in')

# ---- passwords
s.hba("# all have one\nhost all postgres 127.0.0.1/32 trust\nhost all +staff all scram-sha-256\nhost all bob 127.0.0.1/32 reject\nhost all old all md5\nhost all all 127.0.0.0 255.0.0.0 scram-sha-256\n")
wrong = 'password authentication failed for user "%s"'
check("scram", login("ann", "secret"), "ann ann")
check("scram: wrong password", login("ann", "Secret"), wrong % "ann")
check("scram: another's password", login("joe", "secret"), wrong % "joe")
check("scram: any characters", login("joe", "jöe's \"word\""), "joe joe")
check("scram: a role without a password", login("nil", "x"), wrong % "nil")
check("scram: no such role looks the same", login("nobody", "x"), wrong % "nobody")
check("scram: the password has expired", login("eve", "late"), wrong % "eve")
check("no password given", "fe_sendauth: no password supplied" in login("ann"), True)
check("reject", login("bob").startswith('pg_hba.conf rejects connection for host "127.0.0.1", user "bob"'))
check("md5", login("old", "md-five"), "old old")
check("md5: wrong password", login("old", "x"), wrong % "old")
s.hba("host all postgres all trust\nhost all old all scram-sha-256\nhost all all all password\n")
check("scram cannot use an MD5 password", login("old", "md-five"), wrong % "old")
check("password", login("ann", "secret"), "ann ann")
check("password: wrong", login("ann", "x"), wrong % "ann")
s.hba("host all postgres all trust\nhost other all all trust\n")
check("no entry", login("ann", "secret").startswith('no pg_hba.conf entry for host "127.0.0.1", user "ann", database "postgres"'))
s.hba("host all all all nonsense\n")
check("a file with an error lets nobody in", login("postgres"), "could not load pg_hba.conf")
s.hba("host all postgres all trust\nhost all all all md5\n")
check("md5 in the file, SCRAM in the catalog", login("ann", "secret"), "ann ann")
a.execute("alter role ann password 'changed'")
check("a changed password", (login("ann", "secret"), login("ann", "changed")), (wrong % "ann", "ann ann"))
a.execute("alter role ann password null")
check("a removed password", login("ann", "changed"), wrong % "ann")
a.execute("alter role ann password 'secret'")
stored = one(a, "select rolpassword from pg_authid where rolname = 'ann'")
check("the password is not stored", stored.startswith("SCRAM-SHA-256$4096:") and "secret" not in stored)
a.execute(f"alter role bob password '{stored}'")
check("a hashed password is taken as it is", login("bob", "secret"), "bob bob")


# ---- a client that was refused and goes on sending
def message(kind, body):
    return kind + struct.pack("!i", len(body) + 4) + body


def raw(query, password=None):
    k = socket.create_connection(("127.0.0.1", PORT), 5)
    k.settimeout(5)
    start = struct.pack("!i", 196608) + b"user\0ann\0database\0postgres\0\0"
    k.sendall(struct.pack("!i", len(start) + 4) + start)
    k.recv(1000)
    if password is not None:
        k.sendall(message(b"p", password + b"\0"))
    k.sendall(message(b"Q", query + b"\0"))
    got = b""
    try:
        while True:
            d = k.recv(1000)
            if not d:
                break
            got += d
    except OSError:
        pass
    k.close()
    return got


a.execute("create table touched (a int)")
a.execute("grant insert on touched to public")
for how, given in (("instead of an answer", None), ("after a wrong one", b"wrong")):
    got = raw(b"insert into touched values (1)", given)
    time.sleep(0.2)
    check(f"a query {how} does nothing", (b"FATAL" in got, b"INSERT" in got, one(a, "select count(*) from touched")), (True, False, 0))

# ---- limits and settings
s.hba("host all all all trust\n")
a.execute("alter role ann connection limit 2")
two = [connect("ann"), connect("ann")]
check("connection limit", login("ann"), 'too many connections for role "ann"')
two.pop().close()
time.sleep(0.3)
check("a place is free again", login("ann"), "ann ann")
two.pop().close()
a.execute("alter role ann connection limit -1")
a.execute("alter role ann set search_path = 'other'")
a.execute("alter role ann in database postgres set statement_timeout = '7s'")
a.execute("alter database postgres set statement_timeout = '3s'")
a.execute("alter role all set lock_timeout = '1s'")
with connect("ann") as c:
    show = lambda n: one(c, "show " + n)
    check("settings of the role", (show("search_path"), show("statement_timeout"), show("lock_timeout")), ("other", "7s", "1s"))
    c.execute("set search_path = 'x'")
    c.execute("reset search_path")
    check("RESET goes back to them", show("search_path"), "other")
    c.execute("set role ann")
    c.execute("discard all")
    check("so does DISCARD ALL", (show("search_path"), show("role")), ("other", "none"))
with connect("bob") as c:
    check("settings of the database", one(c, "show statement_timeout"), "3s")
a.execute("alter database postgres reset all")
a.execute("alter role all reset all")
a.execute("revoke connect on database postgres from public")
check("no CONNECT privilege", login("bob"), 'permission denied for database "postgres"')
a.execute("grant connect on database postgres to public")

# ---- privileges change under a session that is there
a.execute("create table t (a int, b int)")
a.execute("insert into t values (1, 2)")
b = connect("bob")
check("no privilege", error(b, "select * from t"), "permission denied for table t")
a.execute("grant select on t to bob")
q = "select a from t where a = %s"
check("granted", [b.execute(q, (1,), prepare=True).fetchone() for _ in range(3)], [(1,)] * 3)
a.execute("revoke select on t from bob")
check("revoked: a prepared statement", error(b, "select a from t"), "permission denied for table t")
try:
    b.execute(q, (1,), prepare=True)
    check("revoked", False)
except psycopg.errors.InsufficientPrivilege:
    check("revoked", True)
a.execute("begin")
a.execute("grant select on t to bob")
check("not before COMMIT", error(b, "select a from t"), "permission denied for table t")
a.execute("rollback")
check("not after ROLLBACK", error(b, "select a from t"), "permission denied for table t")
a.execute("grant staff to bob")
a.execute("grant select on t to staff")
check("by membership", error(b, "select a from t"), None)
b.execute("set role staff")
a.execute("revoke staff from bob")
check("SET ROLE outlives the membership", one(b, "select current_user"), "staff")
b.execute("reset role")
check("but cannot be repeated", error(b, "set role staff"), 'permission denied to set role "staff"')
a.execute("alter role bob rename to robert")
check("a session's role gets another name", one(b, "select current_user"), "robert")
a.execute("alter role robert rename to bob")
b.close()

# ---- the pid of another role's session
with connect("bob") as c, connect("joe") as d:
    pid = d.info.backend_pid
    check("pg_terminate_backend: no privilege", error(c, f"select pg_terminate_backend({pid})"), "permission denied to terminate process")
    check("pg_cancel_backend: a superuser's", error(c, f"select pg_cancel_backend({a.info.backend_pid})"), "permission denied to cancel query")
    a.execute("grant pg_signal_backend to bob")
    check("with pg_signal_backend", one(c, f"select pg_terminate_backend({pid}, 5000)"))

# ---- at the same time
N, M = 6, 12
for i in range(N * M):
    a.execute(f"create role g{i}")
errors = []


def grants(k):
    with connect() as c:
        for i in range(M):
            for _ in range(100):
                try:
                    c.execute(f"grant select on t to g{k * M + i}")
                    c.execute(f"grant staff to g{k * M + i}")
                    break
                except (psycopg.errors.InternalError, psycopg.errors.SerializationFailure) as e:
                    # tuple concurrently updated
                    errors.append(str(e))


ts = [threading.Thread(target=grants, args=(k,)) for k in range(N)]
[t.start() for t in ts]
[t.join() for t in ts]
check("GRANTs at the same time: none is lost", one(a, "select count(*) from pg_class, aclexplode(relacl) where relname = 't' and grantee::regrole::text like 'g%'"), N * M)
check("nor of memberships", one(a, "select count(*) from pg_auth_members where roleid = 'staff'::regrole and member::regrole::text like 'g%'"), N * M)
results = []


def same():
    with connect() as c:
        results.append(error(c, "create role twin"))


ts = [threading.Thread(target=same) for _ in range(6)]
[t.start() for t in ts]
[t.join() for t in ts]
check("CREATE ROLE at the same time: one succeeds", (results.count(None), one(a, "select count(*) from pg_roles where rolname = 'twin'")), (1, 1))
c, d = connect(), connect()
c.execute("begin")
c.execute("grant select on t to twin")
got = []
w = threading.Thread(target=lambda: got.append(error(d, "drop role twin")))
w.start()
time.sleep(0.4)
c.execute("commit")
w.join(20)
check("DROP ROLE and a GRANT to it", (got, one(a, "select count(*) from pg_class, aclexplode(relacl) where relname = 't' and pg_get_userbyid(grantee) like 'unknown%'")) , (['role "twin" cannot be dropped because some objects depend on it'], 0))
c.close()
d.close()

# ---- kill -9
a.execute("alter table t owner to joe")
a.execute("grant update (b) on t to bob")
a.execute("alter default privileges for role joe grant select on tables to bob")
before = a.execute("select relowner::regrole::text, relacl::text, (select string_agg(attacl::text, ' ') from pg_attribute where attrelid = 't'::regclass) from pg_class where relname = 't'").fetchone()
hashes = a.execute("select a.rolname, a.rolpassword, r.rolconfig, a.rolvaliduntil::text from pg_authid a join pg_roles r using (oid) order by 1").fetchall()
c = connect()
c.execute("begin")
c.execute("create role unfinished superuser")
c.execute("alter role joe superuser")
s.kill()
s.start()
a = connect()
check("after kill -9: owner and privileges", a.execute("select relowner::regrole::text, relacl::text, (select string_agg(attacl::text, ' ') from pg_attribute where attrelid = 't'::regclass) from pg_class where relname = 't'").fetchone(), before)
check("roles and passwords", a.execute("select a.rolname, a.rolpassword, r.rolconfig, a.rolvaliduntil::text from pg_authid a join pg_roles r using (oid) order by 1").fetchall(), hashes)
check("nothing of what was not committed", (one(a, "select count(*) from pg_roles where rolname = 'unfinished'"), one(a, "select rolsuper from pg_roles where rolname = 'joe'")), (0, False))
check("no password in the log", b"secret" not in open(s.dir + "/log", "rb").read())
s.end()

# ---- the name of the superuser
s = Server("-U", "boss", "-d", "things")
check("--superuser: postgres is nobody", login("postgres"), 'role "postgres" does not exist')
with psycopg.connect(host="127.0.0.1", port=PORT, user="boss", dbname="things") as c:
    check("--superuser", c.execute("select current_user, current_database(), rolsuper, relowner::regrole::text from pg_roles, pg_class where rolname = current_user and relname = 'pg_class'").fetchone(), ("boss", "things", True, "boss"))
s.end()

print("FAILED" if failed else "all role checks passed")
sys.exit(failed > 0)
