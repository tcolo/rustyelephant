-- a function in RETURNING sees the row just written, and those before it,
-- and can change them; a subquery sees none of that
create table rf(id int primary key, n int);
create table rfp(id int, n int) partition by list (id);
create table rfp1 partition of rfp for values in (1);
create table rfp2 partition of rfp for values in (2, 3, 4, 5);
alter table rfp add primary key (id);
insert into rf values (1, 1), (2, 2), (3, 3);
insert into rfp select * from rf;
create function total(r regclass) returns bigint language plpgsql as $$ declare x bigint; begin execute 'select sum(n) from ' || r into x; return x; end $$;
create function total_stable() returns bigint language sql stable as 'select sum(n) from rf';
create function seen(i int) returns text language sql as 'select r::text from rf r where id = i';
create function add_one(i int) returns int language sql as 'update rf set n = n + 1 where id = i returning n';
insert into rf values (4, 4), (5, 5) returning id, seen(id), total('rf'), total_stable(), (select count(*) from rf);
update rf set n = n + 10 where id = 1 returning old.n, n, seen(id), total('rf'), total_stable(), (select sum(n) from rf);
update rf set n = n + 10 from (values (2, 'x')) v(x, y) where id = x returning y, rf, total('rf');
delete from rf where id = 5 returning id, seen(id), total('rf'), exists (select from rf where id = 5);
delete from rf using (values (4)) v(x) where id = x returning x, rf, total('rf');
insert into rf values (1, 0), (9, 9) on conflict (id) do update set n = 0 returning old, new, total('rf');
insert into rf values (1, 0), (10, 9) on conflict do nothing returning id, total('rf');
insert into rf values (1, 0), (11, 9) on conflict (id) do select returning id, n, total('rf');
merge into rf using (values (1, 100), (8, 8)) v(a, b) on id = a when matched then update set n = b when not matched then insert values (a, b) returning merge_action(), id, seen(id), total('rf');
merge into rf using (values (8)) v(a) on id = a when matched then delete returning merge_action(), old, total('rf'), seen(a);
with u as (update rf set n = n + 1 where id = 1 returning id, total('rf')) select *, (select sum(n) from rf) from u;
-- it changes the row
insert into rf values (20, 1) returning n, add_one(20);
update rf set n = n * 2 where id = 20 returning n, add_one(20);
delete from rf where id = 20 returning n, add_one(20);
select * from rf order by id;
-- partitions
update rfp set n = n + 10 where id = 1 returning id, n, total('rfp');
insert into rfp values (4, 7), (5, 7) returning id, tableoid::regclass, total('rfp');
insert into rfp values (1, 7), (5, 8) on conflict (id) do update set n = excluded.n returning old.n, new.n, total('rfp');
delete from rfp where id = 1 returning id, total('rfp');
update rfp set id = 1 where id = 2 returning old, new, total('rfp');
merge into rfp using (values (1, 50), (2, 60)) v(a, b) on id = a when matched then update set n = b when not matched then insert values (a, b) returning merge_action(), id, total('rfp');
merge into rfp using (values (1)) v(a) on id = a when matched then delete returning merge_action(), old, total('rfp');
delete from rfp using rf where rf.id = rfp.id and rf.id = 3 returning rf, rfp, total('rfp');
-- an error stops before the next row
create function boom(i int) returns int language plpgsql as $$ begin raise notice 'returning %', i; if i = 32 then raise 'no %', i; end if; return i; end $$;
insert into rf values (31), (1), (30) returning boom(id);
insert into rf values (31), (32), (30) returning boom(id);
update rf set n = 0 where id = 1 returning boom(id), 1 / n;
-- triggers
create function tr() returns trigger language plpgsql as $$ begin raise notice '% % %', tg_when, tg_op, coalesce(new.id, old.id); if tg_op = 'DELETE' then return old; end if; new.n := new.n + 1000; return new; end $$;
create trigger b before insert or update or delete on rf for each row execute function tr();
create trigger a after insert or update or delete on rf for each row execute function tr();
insert into rf values (40, 1), (41, 1) returning boom(id), n, seen(id), total('rf');
update rf set n = 5 where id = 40 returning boom(id), old.n, n, seen(id);
update rf set n = 6 from (values (41)) v(x) where id = x returning boom(x), n, seen(id);
delete from rf where id = 40 returning boom(id), seen(id);
-- a BEFORE trigger of a row sees what the statement did to those before it
create function noisy(i int) returns bool language plpgsql as $$ begin raise notice 'where %', i; return true; end $$;
update rf set n = 7 where id in (1, 2) and noisy(id);
delete from rf where id in (1, 2) and noisy(id) returning boom(id);
-- a view with INSTEAD OF triggers
create view rv as select * from rf;
create function iv() returns trigger language plpgsql as $$ begin if tg_op = 'INSERT' then insert into rf values (new.id, new.n); return new; elsif tg_op = 'UPDATE' then update rf set n = new.n where id = old.id; return new; end if; delete from rf where id = old.id; return old; end $$;
create trigger i instead of insert or update or delete on rv for each row execute function iv();
insert into rv values (50, 1) returning id, seen(id);
update rv set n = 2 where id = 50 returning id, seen(id);
delete from rv where id = 50 returning id, seen(id);
drop view rv;
drop table rf, rfp;
drop function total, total_stable, seen, add_one, boom, tr, noisy, iv;
