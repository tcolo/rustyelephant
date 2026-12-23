#!/usr/bin/env python3
"""PL/pgSQL through the extended protocol, compared with a reference
PostgreSQL 19: results, notices with all their fields, errors with theirs.
Then, on the second server only: functions under concurrency (no change may
be lost, handlers only undo their own block) and cancelling an endless loop.

  python3 tests/driver/plpgsql_check.py 5433 5440
"""
import random, sys, threading, time
import psycopg


def connect(port, **kw):
    return psycopg.connect(host="127.0.0.1", port=port, user="postgres", dbname="postgres", autocommit=True, **kw)


DROP = "drop table if exists pla, pll cascade; drop function if exists pl_move, pl_get, pl_note, pl_fail, pl_upsert, pl_rows, pl_cur; drop procedure if exists pl_proc"
SETUP = DROP + """;
create table pla(id int primary key, bal bigint not null check (bal > -1000000));
create table pll(id bigint generated always as identity, src int references pla, what text);
insert into pla select g, 1000 from generate_series(1, 20) g;
create function pl_get(p int) returns bigint language plpgsql stable as $$ declare b bigint; begin select bal into strict b from pla where id = p; return b; end $$;
create function pl_note(t text, n int) returns int language plpgsql as $$
begin
  for i in 1..n loop raise notice 'note % %', i, t using detail = 'd' || i, hint = 'h', errcode = 'P1234'; end loop;
  raise warning 'é';
  return n;
end $$;
create function pl_fail(how int) returns int language plpgsql as $$
begin
  raise notice 'before';
  case how
    when 1 then raise exception 'own %', how using errcode = 'AB123', detail = 'dd', hint = 'hh', column = 'c', constraint = 'k', table = 't', schema = 's', datatype = 'y';
    when 2 then insert into pla values (1, 1);
    when 3 then insert into pla values (99, null);
    when 4 then insert into pla values (99, -1000001);
    when 5 then insert into pll(src) values (77);
    when 6 then delete from pll; insert into pll(src) values (1); delete from pla where id = 1;
    when 7 then perform nosuch(1);
    when 8 then perform 1 / (how - 8);
    when 9 then return pl_fail(8) + 1;
  end case;
  return how;
end $$;
create function pl_rows(n int) returns table(a int, b text, c numeric) language plpgsql as $$
begin for i in 1..n loop a := i; b := repeat('x', i); c := i / 4.0; return next; end loop; end $$;
create function pl_move(src int, dst int, amount bigint) returns text language plpgsql as $$
declare a int := least(src, dst); b int := greatest(src, dst); n int;
begin
  perform 1 from pla where id in (a, b);
  update pla set bal = bal + case when id = src then -amount else amount end where id = a;
  begin
    update pla set bal = bal + case when id = src then -amount else amount end where id = b;
    insert into pll(src, what) values (src, 'moved');
    if amount % 5 = 0 then raise exception 'undone'; end if;
  exception when raise_exception then
    -- only the block is undone: put the first half back
    update pla set bal = bal - case when id = src then -amount else amount end where id = a;
    insert into pll(src, what) values (src, 'undone');
    return 'undone';
  end;
  return 'moved';
end $$;
create function pl_upsert(k int) returns void language plpgsql as $$
begin
  loop
    update pla set bal = bal + 1 where id = k;
    if found then return; end if;
    begin
      insert into pla values (k, 1);
      return;
    exception when unique_violation then null;
    end;
  end loop;
end $$;
create function pl_cur(refcursor) returns refcursor language plpgsql as $$ begin open $1 for select id, bal from pla order by id; return $1; end $$;
create procedure pl_proc(inout a int, b text default 'z') language plpgsql as $$ begin a := a * 2; raise info 'proc % %', a, b; end $$
"""
Q = [
    ("select pl_get(%s)", (3,)),
    ("select pl_get(%s)", (300,)),
    ("select pl_note(%s, %s)", ("x", 2)),
    ("select pl_note(what, 1) from (values ('a'), ('b')) v(what)", ()),
    ("select * from pl_rows(%s)", (4,)),
    ("select pl_rows(%s)", (2,)),
    ("select a, c from pl_rows(%s) where b like %s", (9, "xxx%")),
    ("call pl_proc(%s)", (4,)),
    ("call pl_proc(%s, %s)", (4, "é")),
    ("do $$ begin raise notice 'in do'; perform pl_note('nested', 1); end $$", ()),
    ("select pl_move(1, 2, %s), pl_move(3, 4, 5)", (7,)),
    ("select pl_upsert(%s)", (21,)),
    ("select what, count(*) from pll group by 1 order by 1", ()),
] + [("select pl_fail(%s)", (i,)) for i in range(11)]


def fields(d):
    return tuple(getattr(d, a) for a in ("severity", "sqlstate", "message_primary", "message_detail", "message_hint", "statement_position", "internal_position", "internal_query", "context", "schema_name", "table_name", "column_name", "datatype_name", "constraint_name"))


def protocol(port):
    out = []
    with connect(port) as k:
        k.execute("set client_min_messages = error; " + SETUP + "; reset client_min_messages")
        notes = []
        k.add_notice_handler(lambda d: notes.append(fields(d)))
        for binary in (False, True):
            for q, args in Q:
                cur = k.cursor(binary=binary)
                notes.clear()
                try:
                    for _ in range(2):
                        cur.execute(q, args, prepare=True)
                    r = (cur.fetchall() if cur.description else None,)
                except psycopg.Error as e:
                    r = fields(e.diag)
                out.append((q, args, r, tuple(notes)))
        with k.transaction():
            name, = k.execute("select pl_cur('cur')").fetchone()
            out.append((name, k.execute("fetch 3 from cur").fetchall(), k.execute("fetch all from cur").fetchall()))
        out.append(k.execute("select * from pla order by id").fetchall())
    return out


def stress(port, block):
    with connect(port) as k:
        k.execute("set client_min_messages = error; " + SETUP)
    done, errs, lock = {"moved": 0, "undone": 0, "up": 0}, [], threading.Lock()

    def work(seed):
        rnd = random.Random(seed)
        with connect(port) as k:
            for n in range(120):
                a, b = rnd.sample(range(1, 9), 2)
                key = 1000 + n // 3
                while True:
                    try:
                        if block:
                            k.execute("begin")
                        r, = k.execute("select pl_move(%s, %s, %s)", (a, b, rnd.randint(1, 9))).fetchone()
                        k.execute("select pl_upsert(%s)", (key,))
                        if block:
                            k.execute("commit")
                        with lock:
                            done[r] += 1
                            done["up"] += 1
                        break
                    except psycopg.Error as e:
                        if block:
                            k.execute("rollback")
                        if e.sqlstate != "40P01" or not block:
                            errs.append((e.sqlstate, str(e)[:120]))
                            break

    ts = [threading.Thread(target=work, args=(i,)) for i in range(6)]
    [t.start() for t in ts]
    [t.join() for t in ts]
    with connect(port) as k:
        total, = k.execute("select sum(bal)::int from pla where id < 21").fetchone()
        ups = k.execute("select count(*)::int, sum(bal)::int from pla where id >= 1000").fetchone()
        log = dict(k.execute("select what, count(*)::int from pll group by 1").fetchall())
    good = total == 20000 and ups == (40, 720) and log == {w: done[w] for w in ("moved", "undone")} and not errs
    return good, (total, ups, log, done, errs[:3])


def late_key(port):
    """the key is committed by another session while the function runs"""
    with connect(port) as k, connect(port) as other:
        k.execute("set client_min_messages = error; " + SETUP + """;
create function pl_late() returns void language plpgsql as $$ begin perform pg_sleep(0.5); perform pl_upsert(500); end $$""")
        k.execute("set statement_timeout = 10000")
        t = threading.Timer(0.2, lambda: other.execute("insert into pla values (500, 10)"))
        t.start()
        try:
            k.execute("select pl_late()")
            out = k.execute("select bal::int from pla where id = 500").fetchone()
        except psycopg.Error as e:
            out = e.sqlstate
        t.join()
        k.execute("drop function pl_late")
    return out == (11,), out


def cancel(port):
    out = []
    for q in ("do $$ begin loop null; end loop; end $$", "do $$ begin loop begin perform 1; exception when others then null; end; end loop; end $$", "select pg_sleep(30)"):
        with connect(port) as k:
            t = threading.Timer(0.3, k.cancel)
            t.start()
            t0 = time.time()
            try:
                k.execute(q)
                out.append("finished")
            except psycopg.Error as e:
                out.append(e.sqlstate if time.time() - t0 < 5 else "late")
            out.append(k.execute("select 1").fetchone())
    return out == ["57014", (1,)] * 3, out


bad = 0
for p in sys.argv[1:3]:
    ok, what = late_key(int(p))
    bad += not ok
    print("ok   " if ok else "FAIL ", f"a key that comes late, {p}: {what}")
ref, new = (protocol(int(p)) for p in sys.argv[1:3])
for i, (a, b) in enumerate(zip(ref, new)):
    bad += a != b
    print("ok   " if a == b else "DIFF ", i, "" if a == b else f"\n   ref: {a}\n   new: {b}")
for block in (False, True):
    ok, what = stress(int(sys.argv[2]), block)
    bad += not ok
    print("ok   " if ok else "FAIL ", f"six sessions, {'in blocks' if block else 'single statements'}: {what}")
ok, what = cancel(int(sys.argv[2]))
bad += not ok
print("ok   " if ok else "FAIL ", f"cancel: {what}")
for p in sys.argv[1:3]:
    with connect(int(p)) as k:
        k.execute(DROP)
sys.exit(bad > 0)
