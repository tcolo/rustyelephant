-- Temporary tables, views and sequences
create table t (id int primary key, v text);
insert into t values (1, 'permanent');
create temp table t (id int, v text);
insert into t values (1, 'temporary');
select * from t; select * from public.t; select * from pg_temp.t;
select t.v, public.t.v from t join public.t using (id);
create temporary table t (a int);
create temp table if not exists t (a int);
create temp table public.x (a int);
create temp table pg_temp.x (a int);
create table pg_temp.y (a serial primary key, b text unique);
create local temp table z (a int); create local temporary table z2 (a int);
create temp index on t (id);
create or replace temp table t (a int);
create temp function f() returns int language sql as 'select 1';
select relname, relkind, relpersistence, relnamespace = pg_my_temp_schema() as mine from pg_class where relnamespace = pg_my_temp_schema() order by 1;
select 't'::regclass, 'public.t'::regclass, 'pg_temp.t'::regclass, pg_table_is_visible('public.t'::regclass), pg_table_is_visible('pg_temp.t'::regclass);
select replace(current_schemas(true)::text, pg_my_temp_schema()::regnamespace::text, 'mine'), current_schemas(false), current_schema();
select pg_is_other_temp_schema(pg_my_temp_schema()), pg_is_other_temp_schema('public'::regnamespace);
select table_name, table_type, table_schema = pg_my_temp_schema()::regnamespace::text as mine from information_schema.tables where table_name in ('t', 'x', 'y', 'z') order by 1, 2;
insert into y (b) values ('a'), ('b'); insert into y (b) values ('a');
select * from y; update y set b = 'c' where a = 1 returning *; delete from y where a = 2;
select pg_get_serial_sequence('y', 'a') is not null, nextval('y_a_seq');
create index on y (b); alter table y add column c int default 5; alter table y rename to yy; select * from yy;
alter table yy set schema public; alter table public.t set schema pg_temp; alter sequence yy.a set schema public;
create view y_view as select * from yy;
create view y_view2 as select * from y_view, public.t;
create view public.y_view3 as select * from yy;
create temp view plain as select 1 as one; create or replace temp view plain as select 2 as one; select * from plain;
create view public.of_t as select * from public.t;
select relname, relpersistence from pg_class where relname in ('y_view', 'y_view2', 'plain', 'of_t') order by 1;
create temp sequence sq; select nextval('sq'), nextval('pg_temp.sq'); create sequence pg_temp.sq2; select nextval('sq2');
create view with_seq as select last_value from sq;
create function uses_temp() returns bigint language sql begin atomic select count(*) from yy; end;
select uses_temp();
create function pg_temp.mine(int) returns int language sql as 'select $1 + 1';
select pg_temp.mine(1); select mine(1); select pg_temp.nope(1);
create function plain_fn() returns text language plpgsql as $$ begin create temp table made (a int); insert into made values (1), (2); return (select sum(a) from made); end $$;
select plain_fn(); select * from made; drop table made; select plain_fn();
-- foreign keys stay on one side
create temp table child (id int references public.t);
create table child (id int references pg_temp.yy);
create temp table parent (id int primary key); create temp table child (id int references parent on delete cascade);
insert into parent values (1); insert into child values (1), (2); insert into child values (1); delete from parent; select * from child;
drop table parent; drop table parent cascade;
-- ON COMMIT
create table oc (a int) on commit drop;
create temp table od (a int) on commit drop; select * from od;
begin; create temp table od (a int) on commit drop; insert into od values (1); select * from od; commit; select * from od;
begin; create temp table od (a) on commit drop as select 5; select * from od; rollback; select * from od;
create temp table dr (a int primary key) on commit delete rows; insert into dr values (1); select * from dr;
begin; insert into dr values (1), (2); select * from dr; commit; select * from dr;
begin; insert into dr values (3); savepoint s; insert into dr values (4); rollback to s; select * from dr; commit; select * from dr;
create temp table pr (a int) on commit preserve rows; insert into pr values (1); select * from pr;
create temp table dr2 (a) on commit delete rows as select 1; select * from dr2;
begin; savepoint s; create temp table gone (a int) on commit drop; rollback to s; commit; select * from gone;
create temp table dc (a int references dr); begin; insert into dr values (1); insert into dc values (1); commit; drop table dc;
create temp table on_as on commit drop as select 1 as a;
create temp table bad (a int) on commit keep rows;
create temp table w1 with (fillfactor = 50) on commit preserve rows as select 1 as a; select * from w1;
select 1 as a into temp i1; select 2 as a into temporary table i2; select * from i1, i2; select 1 as a into temp public.i3;
create table c1 as select 1 as a; create temp table c1 as select 2 as a; select * from c1; drop table c1; select * from c1; drop table c1;
-- read-only transactions
begin read only; insert into yy (b) values ('ro'); select b from yy order by a; update yy set b = 'x' where b = 'ro'; insert into public.t values (9, 'no'); rollback;
begin read only; create temp table ro (a int); rollback;
begin read only; with w as (insert into yy (b) values ('w') returning *) insert into pr select a from w returning a > 0; rollback;
-- the search path
set search_path = public, pg_temp; select * from t; select 'pg_temp.t'::regclass::text ~ '^pg_temp_\d+\.t$', 't'::regclass; explain (costs off, verbose) select * from pg_temp.t; create table made_public (a int); select relpersistence from pg_class where relname = 'made_public'; drop table made_public;
set search_path = pg_temp; create table made_temp (a int); select relpersistence from pg_class where relname = 'made_temp'; select * from t; create function in_temp() returns int language sql as 'select 1'; select in_temp(); select pg_temp.in_temp(); reset search_path;
explain (costs off, verbose) select * from t; explain (costs off) select * from t;
create temp table pg_class_ (a int); create temp table pg_type (oid int); select count(*) from pg_type; select count(*) > 10 from pg_catalog.pg_type; drop table pg_type;
create schema tmpin create temp table a (a int);
copy t from stdin;
2	copied
\.
copy t to stdout; truncate t; select count(*) from t;
begin; create temp table rolled (a int); rollback; select * from rolled;
prepare p as select v from t; insert into t values (5, 'temp'); execute p; drop table t; execute p; deallocate p;
discard temp; select * from yy; select * from t; select uses_temp(); select * from y_view;
create temp table again (a int); insert into again values (1); select * from again; discard all; select * from again;
select count(*) from pg_class where relnamespace = pg_my_temp_schema();
drop view of_t; drop function plain_fn(); drop table t;
-- a sequence that only a constant names
create temp sequence tseq;
create view seq_view as select nextval('tseq') as n;
create view seq_view2 as select 'pg_temp.tseq'::regclass is not null as n;
select * from seq_view;
create view public.seq_view3 as select nextval('tseq');
drop view seq_view, seq_view2; drop sequence tseq;
-- the name in the context of an error
create temp table cp (a int);
copy cp from stdin;
1
x
\.
drop table cp;
-- pg_temp in commands that change or drop something
create temp table tt(a int); insert into pg_temp.tt values (1); select * from pg_temp.tt;
create index on pg_temp.tt (a); alter table pg_temp.tt add b int; truncate pg_temp.tt; comment on table pg_temp.tt is 'x';
create view pg_temp.vv as select 1; drop view pg_temp.vv; create temp sequence ss; drop sequence pg_temp.ss;
drop index pg_temp.tt_a_idx; drop table pg_temp.tt; drop table if exists pg_temp.tt; drop table pg_temp.nope;
create type pg_temp.ty as (a int); drop type pg_temp.ty; create function pg_temp.fu() returns int language sql as 'select 1'; select pg_temp.fu(); drop function pg_temp.fu();
