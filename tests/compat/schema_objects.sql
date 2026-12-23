-- Schemas: renaming and moving what is in them, functions, DROP SCHEMA
create schema a; create schema b;
create table a.t (id int primary key, v text);
create table b.t (id int primary key, r int references a.t, s serial);
insert into a.t values (1,'one'),(2,'two');
insert into b.t values (1,1),(2,2);
create function a.f(x int) returns int language sql as 'select x + 1';
create function b.f(x int) returns int language sql as 'select x + 100';
create function f(x int) returns int language sql as 'select x + 1000';
select a.f(1), b.f(1), f(1), public.f(1);
select c.f(1);
select a.g(1);
select a.f('x'::text);
set search_path = b, a, public;
select f(1);
select * from f(5);
select a.f(5), * from a.f(6);
show search_path;
create view a.v as select f(id) as x, 't'::regclass::text as r from t where id in (select r from b.t);
create view w as select * from a.v;
\d+ a.v
\d+ w
select * from w;
reset search_path;
select * from b.w;
select pg_get_viewdef('a.v'::regclass, true);
select n.nspname, c.relname, c.relkind from pg_class c join pg_namespace n on n.oid = c.relnamespace where n.nspname in ('a','b') order by 1,2;
select n.nspname, p.proname from pg_proc p join pg_namespace n on n.oid = p.pronamespace where proname = 'f' order by 1;
select conname, connamespace::regnamespace, conrelid::regclass, confrelid::regclass, pg_get_constraintdef(oid) from pg_constraint where connamespace::regnamespace::text in ('a','b') order by 2,1;
select table_schema, table_name, column_name, column_default from information_schema.columns where table_schema in ('a','b') order by 1,2,3;
select constraint_schema, constraint_name, table_name from information_schema.table_constraints where table_schema in ('a','b') order by 1,2;
select schemaname, tablename, indexname, indexdef from pg_indexes where schemaname in ('a','b') order by 1,2,3;
alter table a.t rename to tt;
select pg_get_viewdef('a.v'::regclass, true);
select * from a.v;
\d b.t
alter table a.tt set schema b;
\d b.t
\d b.tt
select pg_get_viewdef('a.v'::regclass, true);
select * from a.v;
alter table b.t set schema a;
\d a.t
insert into a.t values (3, 7);
insert into a.t values (3, 1);
select * from a.t;
alter function a.f(int) set schema b;
alter function a.f(int) rename to ff;
alter function a.ff(int) set schema b;
select b.ff(1);
alter function b.f(int) rename to fff;
select pg_get_viewdef('a.v'::regclass, true);
select * from a.v;
alter table a.v set schema b;
alter view b.v rename to vv;
select pg_get_viewdef('b.w'::regclass, true);
alter schema b rename to c;
alter schema nope rename to c;
alter schema c rename to a;
alter schema c rename to pg_x;
alter schema c owner to postgres;
alter schema c owner to nobody;
\d c.w
select * from c.w;
select pg_get_viewdef('c.vv'::regclass, true);
\d a.t
create sequence c.sq;
alter sequence c.sq set schema a;
alter sequence a.sq rename to sq2;
select nextval('a.sq2');
alter sequence a.t_s_seq set schema c;
comment on schema a is 'the a';
select obj_description('a'::regnamespace);
comment on schema a is null;
select obj_description('a'::regnamespace);
comment on schema zz is null;
drop schema a, c;
drop schema a;
drop schema c;
drop schema a, c cascade;
\dn
drop function f(int);
create schema fk
  create table fk.t2 (b int, a int references t1 deferrable initially deferred not enforced references t3 deferrable initially deferred, constraint fk foreign key (a) references t1 not deferrable)
  create table fk.t1 (a int primary key) create table t3 (a int primary key);
\d fk.t2
drop schema fk cascade;
create schema x create view nos.v as select 1;
create schema x create table nos.v (a int);
create schema x create sequence nos.v;
create schema x create table t(a int) create index on nos.t (a);
create schema x create view v as select c from (values (1)) q(a);
create schema x; create schema y;
set search_path = x;
create table t (a int primary key, n text);
insert into t values (1, 'a'), (2, 'b');
create table y.t (a int, n text);
create view v as select t.*, (select max(a) from t) from t where exists (select from y.t yt where yt.a = t.a) or t.n = 'a';
create view w as select x.t.a, t.n from t order by t.a;
create view row_ as select t from t;
create function atom(k int) returns text language sql begin atomic select n from t where t.a = k; end;
create function ret(k int) returns text language sql return (select n from t where t.a = k);
create function upd(k int) returns void language sql begin atomic update t set n = t.n || 'z' where t.a = k; insert into t values (k + 10, 'new') on conflict (a) do update set n = t.n || excluded.n; delete from t using y.t o where t.a = o.a; end;
create table dflt (z int default length(atom(1)), chk int check (length(ret(2)) > 0));
create table seqd (z int default nextval('sq'));
create sequence sq;
create table seqd (z int default nextval('sq'), k regclass default 't'::regclass);
reset search_path;
select * from x.v; select * from x.w; select * from x.row_;
select x.atom(1), x.ret(2), x.upd(1);
insert into x.dflt default values returning *;
insert into x.seqd default values returning *;
\d x.seqd
\d x.dflt
alter table x.t rename to renamed;
select pg_get_viewdef('x.w'::regclass);
select pg_get_functiondef('x.atom'::regproc);
select x.atom(1), x.ret(2), x.upd(1);
select * from x.renamed order by 1;
alter schema x rename to z;
select z.atom(1), z.ret(2), z.upd(1);
insert into z.dflt default values returning *;
insert into z.seqd default values returning *;
\d z.seqd
\d z.dflt
alter function z.atom(int) set schema public;
\d z.dflt
insert into z.dflt default values returning *;
alter sequence z.sq rename to sq2;
\d z.seqd
alter table z.renamed set schema y;
alter table y.t set schema public;
select * from z.v;
drop schema z;
drop schema z cascade;
drop schema y cascade;
drop table t;
-- public goes and comes back, in a block: it must stay what it is
begin;
drop schema public cascade;
select current_schemas(true), current_schema() is null as none;
savepoint s;
create table pp (a int);
rollback to s;
create table public.pp (a int);
rollback to s;
create schema public;
create table pp (a int);
select * from public.pp;
select obj_description('public'::regnamespace);
rollback;
select 'public'::regnamespace::oid;
create schema q;
create function q.a1(k int) returns int language sql as 'select a1.k + $1';
create function q.a2(k int) returns int language plpgsql as 'declare z int = 3; begin return a2.k + z; end';
create function q.a3(k int, out m int, out n int) language sql as 'select a3.k, 2';
create procedure q.p1(inout k int) language plpgsql as 'begin k := p1.k + 1; end';
select q.a1(1), q.a2(2), q.a3(3), (select m from q.a3(4));
call q.p1(5);
create function q.err() returns int language sql as 'select 1/0';
create function q.err2() returns int language plpgsql as 'begin return 1/0; end';
select q.err2();
set search_path = q;
call p1(1);
select a1(1) + a2(2);
select a1('x');
select a1(1,2);
select public.a1(1);
select b.a1(1);
drop function a1(text);
drop function a1(int);
drop function q.a1(int);
create or replace function a2(k int) returns text language sql as 'select 1';
create or replace function a2(k int) returns int language sql as 'select 1';
create function a2(k int) returns int language sql as 'select 1';
alter function a2(int) rename to a3;
alter function a2(int) rename to a1;
create function count(int) returns int language sql as 'select 42';
select count(1);
select q.count(1);
reset search_path;
do $$ begin execute 'create table q.dyn (a int)'; insert into q.dyn values (1); perform * from q.dyn; raise notice '%', (select count(*) from q.dyn);
 set local search_path = q; insert into dyn values (2); raise notice '%', (select sum(a) from dyn); begin insert into nope values (1); exception when undefined_table then raise notice '% %', sqlstate, sqlerrm; end; end $$;
show search_path;
create function q.setp() returns text language plpgsql set search_path = q as $$ begin return (select string_agg(a::text, ',' order by a) from dyn) || current_schema(); end $$;
select q.setp(), current_schema();
create function q.many() returns int language plpgsql as $$ declare n int; begin
  create schema m1; create table m1.t as select 1 as a; create schema m2; create table m2.t as select 2 as a;
  for i in 1..2 loop execute 'set local search_path = m' || i; select a into n from t; raise notice '%', n; end loop; return n; end $$;
select q.many();
drop schema q cascade;
drop schema m1, m2 cascade;
create schema s;
create table s.a (id int primary key); create table s.b (id int references s.a);
insert into s.b values (1);
insert into s.a values (null);
delete from s.a; 
alter table s.a add constraint c check (id > 0), add column z int default 3 not null;
alter table s.a rename column z to zz;
alter table s.a rename constraint c to cc;
alter index s.a_pkey rename to a_pk;
alter index s.nope rename to x;
alter index if exists nos.nope rename to x;
alter table s.a drop constraint a_pk;
alter table s.a drop constraint a_pk cascade;
drop table s.a, s.b;
create table s.big as select g as i, 'x' || g as t from generate_series(1, 5) g;
create unique index on s.big (i);
insert into s.big values (1, 'dup');
select tableoid::regclass, i from s.big where i = 2;
select s.big from s.big limit 1;
select big.i, s.big.t from s.big limit 1;
select x.big.i from s.big;
select count(*) from s.big a, s.big b where a.i = b.i;
select * from s.big for update of big nowait;
select * from s.big for update of s.big;
comment on table s.big is 'x'; comment on column s.big.i is 'y'; comment on index s.big_i_idx is 'z'; comment on index s.nope is 'z'; comment on column s.big.nope is 'y';
select obj_description('s.big'::regclass), col_description('s.big'::regclass, 1), obj_description('s.big_i_idx'::regclass);
\d+ s.big
create view s.up as select * from s.big where i > 2 with check option;
select table_schema, table_name, is_updatable from information_schema.views where table_schema = 's';
select schema_name from information_schema.schemata where schema_name !~ '_temp_' order by 1;
drop table s.big;
drop table s.big cascade;
drop schema s;
