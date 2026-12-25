-- materialized views: matview.c, createas.c
create table mv_t (id int primary key, kind text not null, amt numeric);
insert into mv_t values (1, 'x', 2), (2, 'x', 3), (3, 'y', 5), (4, 'y', 7), (5, 'z', null);
create view mv_v as select kind, sum(amt) as total from mv_t group by kind;

-- without data
create materialized view mv_a as select kind, sum(amt) as total from mv_t group by kind with no data;
select relkind, relispopulated, relhasrules, reltuples from pg_class where oid = 'mv_a'::regclass;
select * from mv_a;
select count(*) from mv_a where total > 3;
explain (costs off) select * from mv_a;
select nothing from mv_a;
create view mv_over as select * from mv_a;
select * from mv_over;
insert into mv_t select 10, kind, total from mv_a;
copy mv_a to stdout;
refresh materialized view concurrently mv_a;
refresh materialized view mv_a;
select relispopulated from pg_class where oid = 'mv_a'::regclass;
select * from mv_a order by kind;
select * from mv_over order by kind;
copy (select * from mv_a order by kind) to stdout;
copy mv_a (kind) to '/dev/null';
refresh materialized view mv_a with no data;
select * from mv_a;
refresh materialized view mv_a with data;

-- refresh sees new rows, nothing else does
insert into mv_t values (6, 'z', 11), (7, 'w', 1);
select * from mv_a order by kind;
refresh materialized view concurrently mv_a;
create index mv_a_plain on mv_a (kind);
create unique index mv_a_part on mv_a (kind) where total > 0;
create unique index mv_a_expr on mv_a ((kind || 'a'));
refresh materialized view concurrently mv_a;
create unique index mv_a_kind on mv_a (kind);
refresh materialized view concurrently mv_a;
select * from mv_a order by kind;
delete from mv_t where id = 7;
update mv_t set amt = 100 where id = 1;
refresh materialized view concurrently mv_a with no data;
refresh materialized view concurrently mv_a;
select * from mv_a order by kind;
drop index mv_a_plain;
set enable_seqscan = off;
explain (costs off) select * from mv_a where kind = 'y';
select * from mv_a where kind = 'y';
reset enable_seqscan;

-- options, columns, names
create materialized view mv_b (k, t) with (fillfactor = 70) as select * from mv_v order by kind;
select * from mv_b order by k;
create materialized view mv_b as select 1;
create materialized view if not exists mv_b as select 1;
create materialized view mv_c (a, b, c) as select 1, 2;
create materialized view mv_c as select 1 as a, 2 as a;
create materialized view mv_c (x) as select 42 as i, 'foo' as u, null as n, 1.5::numeric(4,2) as d, 'ab'::varchar(5) as v;
select * from mv_c;
select attname, format_type(atttypid, atttypmod) from pg_attribute where attrelid = 'mv_c'::regclass and attnum > 0 order by attnum;
create materialized view mv_d as values (1, 'a'), (2, 'b') with data;
select * from mv_d;
create materialized view mv_e as table mv_d;
create materialized view mv_f using heap as (select column1 from mv_d) with no data;
create materialized view mv_ff using nothing as select 1;
create unlogged materialized view mv_g as select 1;
create materialized view mv_g as with d as (delete from mv_t returning *) select * from d;
create temp table mv_temp (a int);
create materialized view mv_g as select * from mv_temp;
create temp materialized view mv_g as select 1;
create materialized view mv_g as select 1/0 as x;
create materialized view mv_g as select 1/0 as x with no data;
refresh materialized view mv_g;
drop materialized view mv_g;
create materialized view mv_g as select row(1, 2);

-- nothing else changes them
insert into mv_a values ('q', 1);
update mv_a set total = 1;
delete from mv_a;
delete from mv_over;
merge into mv_a using mv_t on true when matched then delete;
truncate mv_a;
truncate mv_t, mv_a;
copy mv_a from stdin;
\.
select * from mv_a for update;
select * from mv_a, mv_t for share of mv_a;
begin;
lock table mv_a;
rollback;
begin;
lock table mv_over;
rollback;
create trigger mv_trig before insert on mv_a for each row execute function suppress_redundant_updates_trigger();
create table mv_child () inherits (mv_a);
create table mv_ref (k text references mv_a (kind));
with x as (insert into mv_a values ('q', 1) returning *) select * from x;
explain insert into mv_a values ('q', 1);
select pg_relation_is_updatable('mv_a'::regclass, true), pg_relation_is_updatable('mv_over'::regclass, true);

-- ALTER
alter materialized view mv_a add column x int;
alter table mv_a add primary key (kind);
alter materialized view mv_a alter column total set not null;
alter materialized view mv_a alter column total set default 1;
alter materialized view mv_a alter column total type int;
alter table mv_a drop column total;
alter table mv_a disable trigger all;
alter table mv_a enable row level security;
alter materialized view mv_a inherit mv_t;
alter table mv_t inherit mv_a;
alter view mv_a rename to mv_z;
alter materialized view mv_t rename to mv_z;
alter materialized view mv_v rename to mv_z;
alter materialized view if exists mv_none rename to mv_z;
alter materialized view mv_none rename to mv_z;
alter materialized view mv_c rename column i to j;
alter materialized view mv_c rename x to j;
alter materialized view mv_c set (fillfactor = 50);
alter materialized view mv_c reset (fillfactor);
alter materialized view mv_c rename to mv_cc;
create schema mv_s;
alter materialized view mv_cc set schema mv_s;
refresh materialized view mv_s.mv_cc;
select * from mv_s.mv_cc;
select pg_get_viewdef('mv_s.mv_cc'::regclass);
alter table mv_s.mv_cc set schema public;

-- what is renamed below them
create table mv_base (a int, b int);
insert into mv_base values (1, 2);
create materialized view mv_r as select a, b from mv_base;
alter table mv_base rename to mv_base2;
alter table mv_base2 set schema mv_s;
insert into mv_s.mv_base2 values (3, 4);
refresh materialized view mv_r;
select * from mv_r order by a;
select pg_get_viewdef('mv_r'::regclass, true);
alter table mv_s.mv_base2 add column c int;
alter table mv_s.mv_base2 drop column b;
alter table mv_s.mv_base2 alter column b type bigint;

-- dependencies
drop table mv_t;
drop view mv_v;
drop materialized view mv_a;
drop table mv_a;
drop view mv_a;
drop materialized view mv_t;
drop materialized view mv_v;
drop sequence mv_a;
drop materialized view mv_none;
drop materialized view if exists mv_none, mv_r;
begin;
drop table mv_t cascade;
select relname from pg_class where relname like 'mv\_%' and relkind in ('m', 'v') order by 1;
rollback;
begin;
drop materialized view mv_a, mv_b cascade;
rollback;
create function mv_fun(int) returns int language sql immutable as 'select $1 + 1';
create materialized view mv_h as select mv_fun(id) as f from mv_t;
drop function mv_fun(int);
create function mv_rows() returns setof mv_h language sql as 'select * from mv_h';
drop materialized view mv_h;
drop function mv_fun(int) cascade;

-- the catalogs
comment on materialized view mv_a is 'totals';
comment on column mv_a.total is 'the sum';
comment on table mv_a is 'no';
comment on materialized view mv_t is 'no';
select obj_description('mv_a'::regclass), col_description('mv_a'::regclass, 2);
select schemaname, matviewname, hasindexes, ispopulated, definition from pg_matviews order by 2;
select count(*) from pg_tables where tablename like 'mv\_a%';
select table_name from information_schema.tables where table_name like 'mv\_%' order by 1;
select count(*) from information_schema.columns where table_name = 'mv_a';
select tablename, indexname, indexdef from pg_indexes where tablename = 'mv_a' order by 2;
select pg_get_ruledef(oid) from pg_rewrite where ev_class = 'mv_a'::regclass;
select pg_describe_object(classid, objid, objsubid), pg_describe_object(refclassid, refobjid, refobjsubid), deptype from pg_depend where objid in ('mv_a'::regclass, (select oid from pg_rewrite where ev_class = 'mv_a'::regclass)) order by 1, 2;
select pg_describe_object(1259, 'mv_a'::regclass, 0), pg_describe_object(1259, 'mv_a'::regclass, 2);

-- statistics
analyze mv_a;
select reltuples from pg_class where oid = 'mv_a'::regclass;
select attname, n_distinct from pg_stats where tablename = 'mv_a' order by 1;
vacuum mv_a;
reindex table mv_a;
reindex index mv_a_kind;
create statistics mv_stat on kind, total from mv_a;
select pg_get_statisticsobjdef(oid) from pg_statistic_ext where stxname = 'mv_stat';
create table mv_like (like mv_a including indexes);
select count(*) from pg_indexes where tablename = 'mv_like';

-- duplicates
create table mv_dup (a int, b int);
insert into mv_dup values (1, 10);
create materialized view mv_dups as select * from mv_dup;
create unique index on mv_dups (a);
insert into mv_dup select * from mv_dup;
refresh materialized view mv_dups;
refresh materialized view concurrently mv_dups;
truncate mv_dup;
insert into mv_dup values (null, 1), (null, 1), (null, 2), (4, 4);
refresh materialized view concurrently mv_dups;
select * from mv_dups order by a, b;
refresh materialized view concurrently mv_dups;
select * from mv_dups order by a, b;

-- transactions
begin;
insert into mv_t values (20, 'new', 20);
refresh materialized view mv_a;
select * from mv_a order by kind;
savepoint s;
insert into mv_t values (21, 'newer', 21);
refresh materialized view concurrently mv_a;
select * from mv_a order by kind;
rollback to s;
select * from mv_a order by kind;
rollback;
select * from mv_a order by kind;

-- in functions
create function mv_refresh() returns bigint language plpgsql as $$
begin
  refresh materialized view mv_a;
  create materialized view mv_in as select 1 as x;
  return (select count(*) from mv_a);
end $$;
select mv_refresh();
select * from mv_in;
drop materialized view mv_in;
refresh materialized view mv_t;
refresh materialized view mv_v;
refresh materialized view mv_none;
refresh materialized view mv_a_kind;
explain (costs off) create materialized view mv_x as select * from mv_t where id = 1;
explain (costs off) create materialized view mv_a as select 1;
prepare p as select * from mv_a order by kind;
execute p;
refresh materialized view mv_a;
execute p;
deallocate p;

-- privileges: the query runs as the owner
create role mv_owner;
create role mv_reader;
create role mv_keeper;
grant create, usage on schema public to mv_owner;
create table mv_secret (a int);
insert into mv_secret values (1);
create function mv_who() returns text language sql stable as 'select current_user::text || '' '' || pg_catalog.current_setting(''search_path'')';
set role mv_owner;
create materialized view mv_p as select * from mv_secret;
create materialized view mv_p as select * from mv_secret with no data;
refresh materialized view mv_p;
reset role;
refresh materialized view mv_p;
grant select on mv_secret to mv_owner;
refresh materialized view mv_p;
set role mv_owner;
create materialized view mv_w as select public.mv_who() as w;
select * from mv_w;
grant select on mv_w to mv_reader;
grant select, maintain on mv_w to mv_keeper;
reset role;
refresh materialized view mv_w;
select * from mv_w;
select relacl from pg_class where relname = 'mv_w';
select has_table_privilege('mv_reader', 'mv_w', 'maintain'), has_table_privilege('mv_keeper', 'mv_w', 'maintain');
set role mv_reader;
select * from mv_w;
select * from mv_p;
refresh materialized view mv_w;
alter materialized view mv_w rename to mv_w2;
drop materialized view mv_w;
create index on mv_w (w);
set role mv_keeper;
refresh materialized view mv_w;
select * from mv_w;
reset role;
alter materialized view mv_w owner to mv_reader;
select pg_get_userbyid(relowner) from pg_class where relname = 'mv_w';
refresh materialized view mv_w;
select * from mv_w;
drop owned by mv_owner, mv_reader, mv_keeper cascade;
drop role mv_owner, mv_reader, mv_keeper;

drop schema mv_s cascade;
drop table mv_t, mv_dup, mv_secret, mv_like cascade;
drop function mv_refresh(), mv_who();
drop materialized view mv_d, mv_cc cascade;
select relname from pg_class where relname like 'mv\_%' order by 1;

-- queries that change something themselves
create table mv_log (n int);
create function mv_logs() returns int language plpgsql as $$ begin insert into public.mv_log values (1); return (select count(*) from public.mv_log); end $$;
create materialized view mv_l as select mv_logs() as n, g from generate_series(1, 3) g;
create unique index mv_l_g on mv_l (g);
select * from mv_l order by g;
refresh materialized view mv_l;
select * from mv_l order by g;
set enable_seqscan = off;
select * from mv_l where g = 2;
reset enable_seqscan;
refresh materialized view concurrently mv_l;
select * from mv_l order by g;
select count(*) from mv_log;
create function mv_drops() returns bool language plpgsql as $$ begin execute 'drop index if exists public.mv_i'; return true; end $$;
create materialized view mv_m as select 1 as i where mv_drops();
create unique index mv_i on mv_m (i);
refresh materialized view concurrently mv_m;
select count(*) from pg_indexes where indexname = 'mv_i';
drop table mv_log;
drop function mv_logs() cascade;
drop materialized view mv_m;
explain create materialized view if not exists mv_m as select 1;
create materialized view mv_m as select 1 as one;
explain create materialized view if not exists mv_m as select 1;
drop materialized view mv_m;

-- what the owner's functions may not do when somebody else refreshes
create role mv_owner;
create role mv_group;
grant create, usage on schema public to mv_owner;
set session authorization mv_owner;
create function mv_grab() returns void language plpgsql as $$ begin execute 'grant mv_group to mv_owner'; end $$;
create table mv_trojan (a int primary key);
create function mv_trojan() returns trigger language plpgsql as $$ begin perform public.mv_grab(); return null; end $$;
create constraint trigger t after insert on mv_trojan initially deferred for each row execute function mv_trojan();
create function mv_act(what int) returns boolean language plpgsql as $$
begin
  case what
    when 1 then perform public.mv_grab();
    when 2 then insert into public.mv_trojan values (1);
    when 3 then set role postgres;
    when 4 then set session authorization postgres;
    when 5 then create temp table mv_tmp (a int);
    when 6 then create domain pg_temp.mv_dom as int;
    when 7 then execute 'reset role';
  end case;
  return true;
end $$;
create materialized view mv_1 as select mv_act(1) with no data;
create materialized view mv_2 as select mv_act(2) with no data;
create materialized view mv_3 as select mv_act(3) with no data;
create materialized view mv_4 as select mv_act(4) with no data;
create materialized view mv_5 as select mv_act(5) with no data;
create materialized view mv_6 as select mv_act(6) with no data;
create materialized view mv_7 as select mv_act(7) with no data;
\set VERBOSITY terse
refresh materialized view mv_2;
reset session authorization;
refresh materialized view mv_1;
refresh materialized view mv_2;
begin;
set constraints all immediate;
refresh materialized view mv_2;
commit;
refresh materialized view mv_3;
refresh materialized view mv_4;
refresh materialized view mv_5;
refresh materialized view mv_6;
refresh materialized view mv_7;
\set VERBOSITY default
select current_user, session_user, count(*) from pg_auth_members where roleid = 'mv_group'::regrole;
drop owned by mv_owner cascade;
drop role mv_owner, mv_group;
