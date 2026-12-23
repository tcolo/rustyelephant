#!/usr/bin/env python3
"""Triggers through a driver: what they raise, when deferred ones run, and
what concurrent sessions leave behind. Every step runs on a reference
PostgreSQL 19 and on rustyelephant and must give the same.

  python3 tests/driver/trigger_check.py 5433 5440
"""
import sys, threading
import psycopg

SETUP = """
drop table if exists tc_item, tc_total, tc_log cascade;
create table tc_item(id int primary key, grp int, qty int);
create table tc_total(grp int primary key, qty int, n int);
create table tc_log(id bigint generated always as identity primary key, item int, op text);
create or replace function tc_sum() returns trigger language plpgsql as $$
begin
  if TG_OP <> 'INSERT' then update tc_total set qty = qty - old.qty, n = n - 1 where grp = old.grp; end if;
  if TG_OP <> 'DELETE' then
    insert into tc_total values (new.grp, new.qty, 1)
      on conflict (grp) do update set qty = tc_total.qty + excluded.qty, n = tc_total.n + 1;
  end if;
  return null;
end $$;
create or replace function tc_note() returns trigger language plpgsql as $$
begin
  raise notice '% % %', TG_NAME, TG_OP, coalesce(new.id, old.id);
  if new.qty < 0 then
    raise exception 'quantity % is negative', new.qty using errcode = '22003', hint = 'use a positive one', column = 'qty';
  end if;
  insert into tc_log(item, op) values (coalesce(new.id, old.id), TG_OP);
  return coalesce(new, old);
end $$;
create trigger tc_a before insert or update or delete on tc_item for each row execute function tc_note();
create trigger tc_b after insert or update or delete on tc_item for each row execute function tc_sum();
create or replace function tc_even() returns trigger language plpgsql as $$
begin
  raise notice 'checking group %', new.grp;
  if (select sum(qty) % 2 from tc_item where grp = new.grp) <> 0 then
    raise exception 'group % is odd', new.grp using errcode = '23514', constraint = TG_NAME, table = TG_TABLE_NAME;
  end if;
  return null;
end $$;
"""
DROP = "drop table tc_item, tc_total, tc_log; drop function tc_sum, tc_note, tc_even"


class Session:
    def __init__(self, port):
        self.notes = []
        self.c = psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)
        self.c.add_notice_handler(lambda d: self.notes.append((d.severity, d.message_primary)))

    def run(self, f):
        self.notes.clear()
        try:
            r = f(self.c)
        except psycopg.Error as e:
            d = e.diag
            r = (e.sqlstate, d.message_primary, d.message_hint, d.context, d.column_name, d.constraint_name, d.table_name)
        return r, list(self.notes), self.c.info.transaction_status.name


def q(sql, *args, **kw):
    def f(c):
        cur = c.execute(sql, args or None, **kw)
        return (cur.statusmessage, cur.fetchall() if cur.description else None)
    return f


def many(c):
    with c.cursor() as cur:
        cur.executemany("insert into tc_item values (%s, %s, %s) returning id", [(i, 1, 2) for i in range(10, 15)], returning=True)
        out = []
        while True:
            out.append(cur.fetchall())
            if not cur.nextset():
                return out


def pipeline(c):
    with c.pipeline():
        a = c.execute("insert into tc_item values (20, 2, 2)")
        b = c.execute("update tc_item set qty = 4 where id = 20 returning qty")
        t = c.execute("select qty, n from tc_total where grp = 2")
        return a.statusmessage, b.fetchall(), t.fetchall()


def copy(c):
    with c.cursor() as cur:
        with cur.copy("copy tc_item from stdin") as cp:
            for i in range(30, 34):
                cp.write_row((i, 3, i))
        return cur.statusmessage


STEPS = [
    q("insert into tc_item values (%s, %s, %s) returning *", 1, 1, 10),
    q("insert into tc_item values (%s, %s, %s)", 2, 1, -1),
    q("update tc_item set qty = qty + %s where id = %s returning qty", 5, 1, prepare=True),
    q("update tc_item set qty = qty + %s where id = %s returning qty", 5, 1, prepare=True),
    many, pipeline, copy,
    q("delete from tc_item where id = %s", 1),
    q("select * from tc_total order by grp"),
    q("select op, count(*) from tc_log group by op order by op"),
    q("create constraint trigger tc_c after insert or update on tc_item deferrable initially deferred for each row execute function tc_even()"),
    # the check of a single statement comes with its commit
    q("insert into tc_item values (%s, 9, 2)", 40),
    q("insert into tc_item values (%s, 9, 3)", 41),
    q("select count(*) from tc_item where grp = 9"),
    q("begin"), q("insert into tc_item values (41, 9, 3)"), q("insert into tc_item values (42, 9, 3)"), q("commit"),
    q("begin"), q("insert into tc_item values (43, 9, 3)"), q("set constraints tc_c immediate"), q("rollback"),
    q("begin"), q("insert into tc_item values (43, 9, 3)"), q("commit"),
    # the same with the extended protocol
    q("begin", prepare=True), q("insert into tc_item values (%s, 9, 3)", 43), q("commit", prepare=True),
    q("select * from tc_item where grp = 9 order by id"),
    q("begin"), q("select 1 / 0"), q("rollback and chain"), q("select 1"), q("select 1 / 0", prepare=True), q("select 1"), q("rollback"),
    q("begin; insert into tc_item values (43, 9, 3); commit; select 1"), q("select 1"),
    q("begin; select 1; select 1 / 0; select 2"), q("rollback; begin; select 3"), q("commit"),
]


def concurrent(port, fails):
    """many sessions move rows between groups: the totals stay exact"""
    c = psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)
    c.execute("set client_min_messages = warning")
    c.execute("drop trigger tc_c on tc_item; truncate tc_item, tc_total, tc_log")
    c.execute("insert into tc_item select i, i % 3, i from generate_series(1, 60) i")
    c.execute("truncate tc_log")
    done = []

    def work(k):
        s = psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True)
        s.execute("set client_min_messages = warning")
        for i in range(60):
            while True:
                try:
                    r = s.execute("update tc_item set grp = (grp + 1) %% 3, qty = qty + 1 where id = %s", ((i * 7 + k * 13) % 60 + 1,))
                    done.append(r.rowcount)
                    break
                except psycopg.errors.DeadlockDetected:
                    pass
        s.close()

    ts = [threading.Thread(target=work, args=(k,)) for k in range(6)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    want = c.execute("select grp, sum(qty)::int, count(*)::int from tc_item group by grp order by grp").fetchall()
    got = c.execute("select * from tc_total where n > 0 order by grp").fetchall()
    logged = c.execute("select count(*) from tc_log").fetchone()[0]
    if want != got or logged != 360 or sum(done) != 360 or sum(w[1] for w in want) != 60 * 61 // 2 + 360:
        fails.append(f"port {port}: rows {want}, totals {got}, logged {logged} of {sum(done)}")
    c.close()


def main():
    ports = [int(p) for p in sys.argv[1:3]]
    fails, sessions = [], []
    for p in ports:
        s = Session(p)
        s.c.execute(SETUP)
        sessions.append(s)
    for i, f in enumerate(STEPS):
        a, b = (s.run(f) for s in sessions)
        if a != b:
            fails.append(f"step {i}:\n  PostgreSQL     {a}\n  rustyelephant  {b}")
    for p in ports:
        concurrent(p, fails)
    for s in sessions:
        s.c.execute(DROP)
    print("\n".join(fails) if fails else f"ok: {len(STEPS)} steps and the concurrent totals")
    sys.exit(bool(fails))


main()
