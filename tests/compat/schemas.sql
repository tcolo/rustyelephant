-- Schemas: CREATE SCHEMA, qualified names and the search path
create schema s1;
create schema s1;
create schema if not exists s1;
create schema pg_foo;
create schema s2 authorization nobody;
create schema "Odd Name";
create table s1.t (id serial primary key, a int unique, b text default 'x' check (b <> ''), c int not null);
create table nos.t (a int);
create table s1.t (a int);
create table if not exists s1.t (a int);
create table t (id int primary key, z text);
insert into s1.t (a, c) values (1, 2), (2, 3) returning *;
insert into t values (1, 'pub');
select * from s1.t;
select * from t;
select s1.t.a, t.b from s1.t where s1.t.c > 2;
select t.id, t.z from public.t;
select s1.t.* from s1.t;
select * from s1.t, public.t where s1.t.id = public.t.id;
select t.id from s1.t, public.t;
select * from s1.nope;
select * from nos.t;
insert into s1.t (a, c) values (1, 5);
insert into s1.t (a, c, b) values (7, 5, '');
insert into s1.t (a) values (9);
update s1.t set a = 10 where t.id = 1 returning t.*;
delete from s1.t x where x.id = 2 returning x.id;
create index on s1.t (c);
create index foo on s1.t (b);
create index foo on t (z);
\d s1.t
\dn
show search_path;
set search_path = s1, public;
select current_schema, current_schemas(true), current_schemas(false);
select * from t;
create table u (x int references t (id) on delete cascade);
\d u
\d public.t
insert into u values (99);
insert into u values (1);
delete from t where id = 1;
table u;
create view v as select t.id, p.z from t join public.t p using (id);
select pg_get_viewdef('v');
reset search_path;
select pg_get_viewdef('s1.v'::regclass);
select 's1.v'::regclass, 'v'::regclass;
select 't'::regclass, 's1.t'::regclass, 's1.t_id_seq'::regclass;
select nextval('s1.t_id_seq');
set search_path = 's1';
select 't'::regclass, 'public.t'::regclass, to_regclass('v'), to_regclass('nope.x'), to_regclass('t_pkey');
select pg_get_expr(adbin, adrelid) from pg_attrdef;
select nextval('t_id_seq');
set search_path = '';
show search_path;
select current_schema;
select * from t;
create table t9 (a int);
select 1;
set search_path = nosuch;
create table t9 (a int);
select current_schemas(true);
reset search_path;
drop schema s1;
drop schema s1 restrict;
drop schema s1 cascade;
drop schema s1;
drop schema if exists s1;
drop schema "Odd Name";
drop table t;
create schema app
  create table users (id int primary key, name text)
  create view names as select name from users
  create index on users (name)
  create sequence ids start 5
  create table posts (id int, u int references users);
\d app.users
\d app.posts
\d app.names
create schema app2 create table other.x (a int);
create schema if not exists app create table x (a int);
create schema authorization postgres;
create schema app3 create function f() returns int language sql as 'select 1';
set search_path to app, public;
create function add_user(i int, n text) returns void language plpgsql as $$
begin
  insert into users values (i, n);
end $$;
select add_user(1, 'x');
create or replace function app.tr() returns trigger language plpgsql as $$
begin
  raise notice '% % % %', tg_table_schema, tg_table_name, tg_op, tg_relname;
  return new;
end $$;
create trigger tg before insert on users for each row when (new.id > 0) execute function tr();
insert into users values (2, 'y');
select pg_get_triggerdef(oid), pg_get_triggerdef(oid, true) from pg_trigger where tgname = 'tg';
\df
\d users
reset search_path;
\df app.*
set search_path = app;
reset search_path;
select pg_get_functiondef('app.add_user'::regproc);
select 'app.tr'::regproc, 'app.add_user(int,text)'::regprocedure, 'nos.tr'::regproc;
select to_regprocedure('app.add_user(int,text)'), to_regproc('add_user');
select pg_function_is_visible('app.tr'::regproc), pg_table_is_visible('app.users'::regclass);
create function app.names2() returns setof app.users language sql as 'select * from app.users';
select * from app.names2();
\sf app.names2
prepare p as select count(*) from users;
set search_path = app;
prepare p as select count(*) from users;
execute p;
reset search_path;
execute p;
begin;
set local search_path = app;
declare c cursor for select * from users order by id;
fetch 1 from c;
commit;
create table app.d (a int default nextval('app.ids'), b int generated always as identity, c serial, d text default lower('X'));
insert into app.d default values returning *;
\d app.d
select pg_get_serial_sequence('app.d', 'c'), pg_get_serial_sequence('app.d', 'b');
alter sequence app.ids owned by app.d.a;
alter sequence app.ids owned by none;
create sequence app.q owned by app.d.a;
create sequence q2 owned by app.d.a;
alter table app.d rename to dd;
\d app.dd
alter table app.dd set schema public;
\d dd
insert into dd default values returning *;
alter table dd set schema app;
alter table dd set schema nope;
create table dd_c_seq (a int);
alter table app.dd set schema public;
drop table dd_c_seq;
truncate app.users;
truncate app.users, app.posts;
truncate app.users cascade;
lock table app.users;
vacuum app.users;
analyze app.nope;
analyze nope.nope;
drop table nos.x;
drop table if exists nos.x, app.nope;
drop view if exists nos.x;
drop index nos.x;
drop index if exists nos.x;
drop sequence if exists nos.x;
drop function if exists nos.x();
drop function nos.x();
drop table app.nope;
drop view app.nope;
drop index app.users_name_idx;
drop index app.users_name_idx;
copy app.users from stdin;
5	copied
\.
copy app.users to stdout;
copy app.nope to stdout;
insert into app.users as u values (5, 'q') on conflict (id) do update set name = excluded.name || u.name returning *;
merge into app.users t using app.dd s on t.id = s.a when not matched then insert values (77, 'm') returning t.*;
with users as (select 1 as x) select * from users;
with users as (select 1 as x) select * from app.users order by id;
with u as (insert into app.users values (8, 'cte') returning *) select * from u;
drop schema app;
drop schema app cascade;
drop schema postgres;
create table public.users (a int);
with users as (select 1 as x) select * from public.users;
drop table users;
