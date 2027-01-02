-- event triggers: which commands and dropped objects they are told of
create function et_start() returns event_trigger language plpgsql as $$
begin raise notice 'start % %', tg_event, tg_tag; end $$;
create function et_end() returns event_trigger language plpgsql as $$
declare r record;
begin
  raise notice 'end %', tg_tag;
  for r in select * from pg_event_trigger_ddl_commands() loop
    raise notice '  % | % | % | % | %', r.command_tag, r.object_type, r.schema_name, r.object_identity, r.objsubid;
  end loop;
end $$;
create function et_drop() returns event_trigger language plpgsql as $$
declare r record;
begin
  raise notice 'dropped by %', tg_tag;
  -- (the triggers of foreign keys have numbers in their names; of a range
  -- type's functions and cast nothing is said here)
  for r in select * from pg_event_trigger_dropped_objects() order by object_type collate "C", object_identity collate "C" loop
    continue when r.schema_name = 'pg_toast' or r.object_identity like '%RI_Con%' or r.object_identity like '%rng%';
    raise notice '  % % % | % | % | % | % | % %', r.original, r.normal, r.is_temporary, r.object_type, r.schema_name, r.object_name, r.object_identity, r.address_names, r.address_args;
  end loop;
end $$;
create function et_rewrite() returns event_trigger language plpgsql as $$
begin raise notice 'rewrite % %', pg_event_trigger_table_rewrite_oid()::regclass, pg_event_trigger_table_rewrite_reason(); end $$;
create event trigger et1 on ddl_command_start execute function et_start();
create event trigger et2 on ddl_command_end execute function et_end();
create event trigger et3 on sql_drop execute function et_drop();
create event trigger et4 on table_rewrite execute function et_rewrite();
select evtname, evtevent, evtowner::regrole, evtfoid::regproc, evtenabled, evttags from pg_event_trigger order by 1;
select dathasloginevt from pg_database where datname = current_database();
create schema et;
set search_path to et;
create table t1 (a int primary key, b text default 'x' not null, c int unique check (c > 0), d serial);
create table if not exists t1 (a int);
create table t2 (a int references t1, b int generated always as identity, constraint u unique (a, b));
create table t3 (like t1 including all);
create table t4 as select 1 as x;
select 1 as y into t5;
create temp table tt (a int default 1);
create sequence s1;
alter sequence s1 increment 2;
alter sequence s1 owned by t4.x;
create view v1 as select a, b from t1;
create or replace view v1 as select a, b from t1;
create or replace view v1 as select a, b, c from t1;
alter view v1 rename to v2;
alter view v2 alter a set default 1;
create materialized view mv as select * from t4;
refresh materialized view mv;
create index i1 on t1 (b);
create unique index concurrently i2 on t1 (b, d);
alter index i1 rename to i3;
alter table t1 add column e int;
alter table t1 add column f int default 1;
alter table t1 add column g serial;
alter table t1 add constraint ck check (e > 0);
alter table t1 add constraint uq unique (e);
alter table t1 rename column e to e2;
alter table t1 rename constraint ck to ck2;
alter table t1 alter column e2 type bigint;
alter table t1 alter column b type varchar(10);
alter table t1 alter column b type varchar(20);
alter table t1 alter column b type text;
alter table t1 alter column e2 set not null;
alter table t1 alter column e2 set default random() * 10;
alter table t1 add column h float default random();
alter table t1 set unlogged;
alter table t1 set logged;
alter table t2 alter column b type bigint;
alter table t4 rename to t6;
alter table t6 set schema public;
alter table public.t6 set schema et;
create function f1(int, text) returns int language sql as 'select 1';
create or replace function f1(int, text) returns int language sql as 'select 2';
alter function f1(int, text) rename to f2;
alter function f2(int, text) immutable;
create procedure p1() language sql as 'select 1';
create aggregate ag (int) (sfunc = int4pl, stype = int);
create type comp as (a int, b text);
alter type comp add attribute c int;
create type en as enum ('a');
alter type en add value 'b';
alter type en rename value 'a' to 'z';
create type rng as range (subtype = int);
create domain dom as int check (value > 0);
alter domain dom set not null;
alter domain dom add constraint dc check (value < 10);
create operator ### (leftarg = int, rightarg = int, function = int4pl);
create operator class oc for type int using btree as storage int;
create operator family ofa using btree;
create function trf() returns trigger language plpgsql as 'begin return null; end';
create trigger tr before insert on t1 for each row execute function trf();
alter trigger tr on t1 rename to tr2;
alter table t1 disable trigger tr2;
create rule ru as on insert to t6 do nothing;
create policy po on t1 using (true);
alter policy po on t1 to public;
alter table t1 enable row level security;
create statistics st on a, b from t1;
alter statistics st set statistics 10;
comment on table t1 is 'x';
comment on column t1.a is 'x';
comment on function f2(int, text) is 'x';
comment on table t1 is null;
comment on schema et is 'x';
grant select on t1 to public;
grant usage on schema et to public;
grant execute on function f2(int, text) to public;
revoke select on t1 from public;
alter default privileges grant select on tables to public;
alter default privileges revoke select on tables from public;
create cast (comp as en) with inout;
create text search configuration tc (copy = english);
create text search dictionary td (template = simple);
create foreign data wrapper fw;
create server se foreign data wrapper fw;
create user mapping for current_user server se;
alter server se options (add x '1');
create publication pu;
alter publication pu add table t2;
create table part (a int, b int) partition by range (a);
create table part1 partition of part for values from (1) to (10);
create index parti on part (b);
create table part2 (a int, b int);
alter table part attach partition part2 for values from (10) to (20);
alter table part detach partition part2;
create table par (a int);
create table chi (b int) inherits (par);
alter table par add column c int;
-- a command in a function, and a DO
do $$ begin create table indo (a int); drop table indo; end $$;
-- drops
drop index i3;
alter table t1 drop column h;
alter table t1 drop constraint ck2;
alter table t1 alter b drop default;
alter table t1 alter b drop not null;
drop trigger tr2 on t1;
drop rule ru on t6;
drop policy po on t1;
drop statistics st;
drop view v2;
drop materialized view mv;
drop table t3;
drop table if exists nope;
drop function f2(int, text);
drop procedure p1();
drop aggregate ag (int);
drop cast (comp as en);
drop type comp, en;
drop type rng;
drop domain dom;
drop operator ### (int, int);
drop operator class oc using btree;
drop operator family ofa using btree;
drop text search configuration tc;
drop text search dictionary td;
drop server se cascade;
drop foreign data wrapper fw;
drop publication pu;
drop sequence s1;
drop table part;
drop table par cascade;
drop table t1 cascade;
drop table tt;
drop schema et cascade;
reset search_path;
-- rules of the commands
drop function et_start();
alter event trigger et1 disable;
create table public.x1 (a int);
alter event trigger et1 enable always;
set session_replication_role = replica;
create table public.x2 (a int);
reset session_replication_role;
comment on event trigger et1 is 'hello';
select obj_description(oid, 'pg_event_trigger') from pg_event_trigger where evtname = 'et1';
select pg_event_trigger_ddl_commands();
select * from pg_event_trigger_dropped_objects();
select pg_event_trigger_table_rewrite_reason();
-- what a trigger defines is there, and its error stops the command
create or replace function et_start() returns event_trigger language plpgsql as $$
begin if tg_tag = 'CREATE TABLE' then raise exception 'no tables'; end if; end $$;
create table public.x3 (a int);
select to_regclass('public.x3');
create or replace function et_start() returns event_trigger language plpgsql as $$
begin if tg_tag = 'CREATE SEQUENCE' then create table if not exists public.by_trigger (a int); end if; end $$;
create sequence public.sq;
select to_regclass('public.by_trigger');
set event_triggers = off;
drop sequence public.sq;
reset event_triggers;
drop function et_start() cascade;
drop event trigger et2, et3;
drop event trigger et4;
drop function et_end(), et_drop(), et_rewrite();
drop table public.x1, public.x2, public.by_trigger;
select count(*) from pg_event_trigger;
-- a login
create table public.logins (who text);
create function et_login() returns event_trigger language plpgsql as $$
begin insert into public.logins values (session_user); raise notice '% %', tg_event, tg_tag; end $$;
create event trigger etl on login when tag in ('login') execute function et_login();
create event trigger etl on login execute function et_login();
\c
select count(*) from public.logins;
select dathasloginevt from pg_database where datname = current_database();
alter event trigger etl disable;
\c
select count(*) from public.logins;
drop event trigger etl;
drop function et_login();
drop table public.logins;

-- what an ALTER TABLE ... DROP IDENTITY and a partition's key say
create function dropped() returns event_trigger language plpgsql as $$ declare r record; begin
  for r in select * from pg_event_trigger_dropped_objects() order by object_type collate "C", object_identity collate "C" loop
    raise notice '% % % %', r.original, r.normal, r.object_type, r.object_identity;
  end loop; end $$;
create event trigger dropped on sql_drop execute function dropped();
create schema ev;
create table ev.parted (id int primary key) partition by range (id);
create table ev.part_1_10 partition of ev.parted (id) for values from (1) to (10);
create table ev.id (col_d int not null generated always as identity, s serial);
alter table ev.id alter s drop default;
alter table ev.id alter col_d drop identity;
drop schema ev cascade;
-- it cannot be called
select dropped();
do $$ begin perform dropped(); end $$;
drop event trigger dropped;
drop function dropped;
