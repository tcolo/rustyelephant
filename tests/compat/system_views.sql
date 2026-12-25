-- The views of the information schema and the statistics views that run from
-- PostgreSQL's own definitions, over tables, types, views and functions.
create schema sv;
set search_path = sv, public;
create domain posint as int not null default 3 check (value > 0);
create domain short as varchar(12);
create type pair as (a int, b varchar(7), c numeric(8,2));
create type mood as enum ('sad','ok');
create table t1 (id int primary key, n numeric(10,3), p posint, s short default 'x', m mood, arr int[], ts timestamp(3), unique (n));
create table t2 (id int references t1, v text check (v <> ''), c pair);
create view v1 as select t1.id, upper(t2.v) as v from t1 join t2 using (id);
create sequence sq;
create function f1(a int, b text default 'q', out c int, out d posint) language sql as $$ select a, 3 $$;
create function f2(x pair) returns setof int language sql stable as $$ select x.a $$;
create function f3(variadic a int[]) returns table (q text, r int) language plpgsql immutable strict as $$ begin return; end $$;
create procedure p1(inout z int) language plpgsql as $$ begin z := 1; end $$;
\set ord 'order by 1,2,3,4'
select * from information_schema.attributes where udt_schema='sv' order by attribute_name;
select * from information_schema.domains where domain_schema='sv' order by domain_name;
select * from information_schema.domain_constraints where domain_schema='sv' :ord;
select * from information_schema.domain_udt_usage where domain_schema='sv' :ord;
select * from information_schema.column_domain_usage where table_schema='sv' :ord,5,6,7;
select * from information_schema.column_udt_usage where table_schema='sv' order by 5,6,7;
select * from information_schema.constraint_table_usage where table_schema='sv' order by 6;
select object_type, object_name, dtd_identifier from information_schema.data_type_privileges where object_schema='sv' and object_type<>'ROUTINE' :ord;
select object_type, object_name, dtd_identifier from information_schema.data_type_privileges where object_schema='sv' and object_type<>'ROUTINE' order by 1,2,3;
select object_type, object_name, collection_type_identifier, data_type, udt_name, dtd_identifier from information_schema.element_types where object_schema='sv' and object_type<>'ROUTINE' order by 1,2,3;
select substring(specific_name from '^[a-z0-9]+'), ordinal_position, parameter_mode, is_result, parameter_name, data_type, udt_schema, udt_name, dtd_identifier, parameter_default from information_schema.parameters where specific_schema='sv' order by 1,2;
select routine_name, routine_type, data_type, type_udt_schema, type_udt_name, dtd_identifier, routine_body, routine_definition, external_name, external_language, parameter_style, is_deterministic, sql_data_access, is_null_call, schema_level_routine, max_dynamic_result_sets, security_type, as_locator from information_schema.routines where routine_schema='sv' order by 1;
select * from information_schema.user_defined_types where user_defined_type_schema='sv';
select * from information_schema.view_column_usage where view_schema='sv' order by 6,7;
select * from information_schema.view_table_usage where view_schema='sv' order by 6;
select table_name, routine_schema from information_schema.view_routine_usage where table_schema='sv';
select * from information_schema.check_constraint_routine_usage where constraint_schema='sv';
select character_set_name from information_schema.character_sets;
select * from information_schema.information_schema_catalog_name;
select schemaname, tablename, rulename, definition from pg_rules where schemaname='sv';
insert into t1 values (1,2,3),(2,3,4),(3,4,5);
insert into t2 values (1,'a'),(2,'b');
update t1 set n=n+10 where id=2;
delete from t2 where id=1;
select count(*) from t1;
select count(*) from t1;
select pg_stat_force_next_flush();
begin; insert into t1 values (9,9,9); select relname, seq_scan, seq_tup_read, idx_scan, idx_tup_fetch, n_tup_ins, n_tup_upd, n_tup_del from pg_stat_xact_user_tables where schemaname='sv' order by 1; savepoint a; insert into t1 values (10,10,10); rollback to a; rollback;
select pg_stat_force_next_flush();
select relname, n_tup_ins, n_tup_upd, n_tup_del, n_live_tup, n_mod_since_analyze, n_ins_since_vacuum, vacuum_count, analyze_count, last_vacuum is null from pg_stat_user_tables where schemaname='sv' order by 1;
select relname, seq_scan>=2, seq_tup_read>=6, last_seq_scan is null, idx_scan is null from pg_stat_user_tables where schemaname='sv' order by 1;
vacuum analyze t1;
select pg_stat_force_next_flush();
select relname, n_live_tup, n_dead_tup, n_mod_since_analyze, n_ins_since_vacuum, vacuum_count, analyze_count, last_vacuum is null, last_analyze > now() - interval '1 min', last_autovacuum from pg_stat_all_tables where relname='t1' and schemaname='sv';
select relname, indexrelname from pg_stat_user_indexes where schemaname='sv' order by 2;
set enable_seqscan=off; select n from t1 where id=2; select n from t1 where id=3; reset enable_seqscan;
select pg_stat_force_next_flush();
select indexrelname, idx_scan>=2, idx_tup_read>=2, idx_tup_fetch>=2, last_idx_scan is null from pg_stat_user_indexes where schemaname='sv' and indexrelname='t1_pkey';
select relname from pg_statio_user_tables where schemaname='sv' order by 1;
select relname from pg_statio_user_sequences where schemaname='sv' order by 1;
set track_functions='all';
select * from f3(1,2); select f3(1,2); call p1(3);
select pg_stat_force_next_flush();
select funcname, calls, total_time >= self_time from pg_stat_user_functions where schemaname='sv' order by 1;
begin; select * from f3(1); select funcname, calls from pg_stat_xact_user_functions where schemaname='sv'; commit;
reset track_functions;
select pg_stat_reset_single_table_counters('t1'::regclass);
select relname, n_tup_ins, seq_scan, stats_reset is null from pg_stat_user_tables where relname='t1' and schemaname='sv';
\set VERBOSITY terse
set client_min_messages=error;
drop schema sv cascade;
-- what the views are
select viewname, definition from pg_views where schemaname = 'pg_catalog' and viewname not in ('pg_locks', 'pg_publication_sequences', 'pg_seclabels', 'pg_stat_database', 'pg_stats', 'pg_stats_ext', 'pg_stats_ext_exprs') order by 1;
select count(*) from pg_views where schemaname in ('pg_catalog', 'information_schema');
\d pg_cursors
\d pg_catalog.pg_stat_user_tables
\d+ pg_wait_events
\sv pg_cursors
create view uses as select name from pg_cursors;
select * from uses;
select pg_get_viewdef('uses');
drop view uses;
select relname, relkind, relnatts, relhasrules from pg_class where relname in ('pg_cursors', 'sql_features', 'pg_settings') order by 1;
select * from pg_wait_events order by 1, 2, 3;
select * from information_schema.sql_features order by 1, 3;
select * from information_schema.sql_sizing order by 1;
select name, abbrev, utc_offset, is_dst from pg_timezone_names where name ~ '^(Europe|America/A|Asia/K)' order by 1;
set timezone = 'Europe/Madrid';
select * from pg_timezone_abbrevs order by 1, 2;
reset timezone;
-- resets
select pg_stat_reset_shared('nothing');
select pg_stat_reset_shared('wal'), pg_stat_reset_shared(null);
select stats_reset > now() - interval '1 min' from pg_stat_wal;
select pg_stat_have_stats('bgwriter', 0, 0), pg_stat_have_stats('relation', 1, 1);
select pg_stat_have_stats('zaphod', 0, 0);
-- what is not there gives no rows
select (select count(*) from pg_prepared_xacts), (select count(*) from pg_replication_slots), (select count(*) from pg_stat_replication), (select count(*) from pg_stat_subscription), (select count(*) from pg_publication_tables), (select count(*) from pg_stat_progress_vacuum), (select count(*) from pg_stat_wal_receiver), (select count(*) from pg_user_mappings);
