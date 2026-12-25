-- pg_prepared_statements, pg_cursors, pg_settings, SHOW and SET
prepare q1 as select 1 as a;
select name, statement, parameter_types, result_types, from_sql, generic_plans, custom_plans from pg_prepared_statements;
prepare q2(text, int[]) as select $1 || 'x' as x, $2;
create temp table tt(a int, b text);
prepare q3(int) as delete from tt where a = $1;
prepare q4 as insert into tt values ($1, $2);
prepare q5(int) as update tt set a = 1 where a = $1 returning b;
execute q2('a', '{1}'); execute q2('a', '{1}'); execute q1;
select name, statement, parameter_types, result_types, from_sql, generic_plans, custom_plans, prepare_time <= now() from pg_prepared_statements order by name;
deallocate q1; select name from pg_prepared_statements order by 1; deallocate all; select count(*) from pg_prepared_statements;
begin;
declare c1 cursor for select 1; declare c2 scroll cursor for select * from tt order by a;
declare c3 no scroll cursor with hold for select 2; declare c4 binary cursor for select a from tt; declare c5 cursor for select a, count(*) from tt group by a;
select name, statement, is_holdable, is_binary, is_scrollable, creation_time = now() from pg_cursors order by 1;
fetch backward 1 from c3;
rollback; begin;
declare c3 no scroll cursor with hold for select 2; close all; declare c6 cursor with hold for select 5; commit;
select name, is_holdable from pg_cursors; close c6; select * from pg_cursors;
do $$ declare c cursor for select 7; x int; begin open c; perform 1; raise notice '%', (select row(statement, is_holdable) from pg_cursors); end $$;
show maintenance_work_mem; set maintenance_work_mem = '1000'; set maintenance_work_mem='2GB'; show maintenance_work_mem; select setting, unit, source, reset_val from pg_settings where name='maintenance_work_mem';
reset maintenance_work_mem; show maintenance_work_mem;
set port = 1; set wal_level='x'; set block_size=1; set log_connections=on; set checkpoint_timeout=5; set nope=1; set synchronous_commit='maybe'; set synchronous_commit='false'; show synchronous_commit; set vacuum_cost_delay = '20000'; set vacuum_cost_delay='1.5ms'; show vacuum_cost_delay; set array_nulls=3; set geqo_seed='x'; set geqo_threshold='5 kB'; set maintenance_work_mem='5 xB'; set statement_timeout='1.5 h'; show statement_timeout; set statement_timeout=0;
select name, setting from pg_settings where name like 'geqo%' order by 1;
begin; set local geqo_effort=3; select setting, source from pg_settings where name='geqo_effort'; rollback; select setting, source from pg_settings where name='geqo_effort';
select set_config('geqo_effort','4',false); show geqo_effort; reset all; show geqo_effort;
create role svr; set role svr; select count(*) from pg_settings where name='config_file'; show config_file; select current_setting('data_directory'); select * from pg_hba_file_rules; select * from pg_config; set track_functions='all'; reset role; drop role svr;
select pg_settings_get_flags('datestyle'), pg_settings_get_flags('nope');
show datestyle;

select name, unit, category, short_desc, extra_desc, context, vartype, min_val, max_val, enumvals, boot_val from pg_settings where name not like '%.%' order by lower(name);
select name, pg_settings_get_flags(name) from pg_settings where pg_settings_get_flags(name) <> '{}' order by lower(name);
\dconfig work*
\dconfig+ geqo_effort
set custom."bad-guc" = 1;
declare c no scroll cursor with hold for select g from generate_series(1, 5) g;
fetch 3 from c;
fetch absolute 5 from c;
fetch prior from c;
close c;
declare c no scroll cursor with hold for select g from generate_series(1, 5) g;
fetch 3 from c;
fetch absolute 2 from c;
close c;
