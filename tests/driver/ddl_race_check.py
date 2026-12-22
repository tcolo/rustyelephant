#!/usr/bin/env python3
"""Concurrent DDL on the same tables: every statement that succeeds must
leave its change in the catalog, as with pg_restore -j.

  python3 tests/driver/ddl_race_check.py 5440
"""
import sys, threading
import psycopg

PORT = int(sys.argv[1])
ROUNDS = 15
bad = 0


def connect():
    return psycopg.connect(host="127.0.0.1", port=PORT, user="postgres", dbname="postgres", autocommit=True)


def check(name, ok, got=""):
    global bad
    bad += not ok
    print("ok   " if ok else "FAIL ", name, "" if ok else f"- {got}", flush=True)


def together(sqls, block=False):
    """Run each statement in a session of its own, all at once."""
    gate, res = threading.Barrier(len(sqls)), [None] * len(sqls)
    conns = [connect() for _ in sqls]

    def go(i):
        try:
            if block:
                conns[i].execute("begin")
            gate.wait()
            conns[i].execute(sqls[i])
            if block:
                conns[i].execute("commit")
            res[i] = "ok"
        except psycopg.Error as e:
            res[i] = f"{e.sqlstate} {e}"
    ts = [threading.Thread(target=go, args=(i,)) for i in range(len(sqls))]
    [t.start() for t in ts]
    [t.join(60) for t in ts]
    [c.close() for c in conns]
    return res


k = connect()
one = lambda q: k.execute(q).fetchall()
N = 6
for block in (False, True):
    lost, errors = [], []
    for r in range(ROUNDS):
        k.execute("drop table if exists dr_c")
        k.execute("drop table if exists dr_p")
        k.execute("create table dr_p(id int not null, a int, b int)")
        k.execute("insert into dr_p select g, g, g from generate_series(1, 50) g")
        k.execute("create table dr_c(id int, " + ", ".join(f"r{i} int" for i in range(N)) + ")")
        k.execute("alter table dr_p add constraint dr_u unique (a)")
        want = {"dr_p_pkey", "dr_uu", "dr_ck0", "dr_ck1", "dr_u", "dr_p_id_not_null"}
        res = together(["alter table dr_p add constraint dr_p_pkey primary key (id)", "alter table dr_p add constraint dr_uu unique (b)",
                        "alter table dr_p add constraint dr_ck0 check (a > 0)", "alter table dr_p add constraint dr_ck1 check (b > 0)",
                        "alter table dr_p add column extra int default 7", "create index dr_ix on dr_p (a, b)"], block)
        errors += [x for x in res if x != "ok"]
        have = {x for (x,) in one("select conname from pg_constraint where conrelid = 'dr_p'::regclass")}
        cols = {x for (x,) in one("select attname from pg_attribute where attrelid = 'dr_p'::regclass and attnum > 0 and not attisdropped")}
        idx = {x for (x,) in one("select relname from pg_class where relkind = 'i' and relname like 'dr\\_%'")}
        lost += sorted(want - have) + sorted({"extra"} - cols) + sorted({"dr_ix", "dr_p_pkey", "dr_uu", "dr_u"} - idx)
        # many children of one parent, on one table and all at once
        res = together([f"alter table dr_c add constraint dr_fk{i} foreign key (r{i}) references dr_p (a)" for i in range(N)], block)
        errors += [x for x in res if x != "ok"]
        have = {x for (x,) in one("select conname from pg_constraint where conrelid = 'dr_c'::regclass and contype = 'f'")}
        lost += sorted({f"dr_fk{i}" for i in range(N)} - have)
        if one("select count(*), sum(extra) from dr_p") != [(50, 350)]:
            lost.append("rows")
    where = "in blocks" if block else "single statements"
    check(f"{where}: no change is lost", not lost, sorted(set(lost)))
    check(f"{where}: no errors", not errors, sorted(set(errors))[:3])
k.execute("drop table dr_c")
k.execute("drop table dr_p")
sys.exit(bool(bad))
