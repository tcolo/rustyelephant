-- statistics from elsewhere: pg_restore_*_stats(), pg_clear_*_stats(), and
-- the input of pg_ndistinct and pg_dependencies
create table si (a int, b text, c int[], d int4range, e point, f tsvector);
create index si_x on si ((a + 1), b);
create statistics si_s on a, b, (a % 3), lower(b) from si;
create statistics si_d (dependencies) on a, b from si;
select pg_restore_relation_stats('schemaname', 'public', 'relname', 'si', 'relpages', 10, 'reltuples', 1000::real, 'relallvisible', 5, 'relallfrozen', 2);
select relpages, reltuples, relallvisible, relallfrozen from pg_class where oid = 'si'::regclass;
explain select * from si;
select pg_restore_relation_stats(variadic array['schemaname', 'public', 'relname', 'si']);
select pg_restore_relation_stats('schemaname', 'public', 'relname', 'si', 'relpages', '10', 'what', 1);
select pg_restore_relation_stats('schemaname', 'public', 'relname');
select pg_restore_relation_stats(1, 2);
select pg_restore_relation_stats('schemaname', 'pg_temp', 'relname', 'none');
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si', 'attname', 'a', 'inherited', false, 'null_frac', 0.25::real, 'avg_width', 4, 'n_distinct', -0.5::real,
  'most_common_vals', '{1,2}', 'most_common_freqs', '{0.3,0.2}'::real[], 'histogram_bounds', '{3,40,500}', 'correlation', 0.5::real);
select attname, null_frac, avg_width, n_distinct, most_common_vals, most_common_freqs, histogram_bounds, correlation from pg_stats where tablename = 'si';
explain select * from si where a = 1;
explain select * from si where a = 7;
explain select * from si where a > 40;
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si', 'attname', 'c', 'inherited', false, 'most_common_elems', '{1,2}', 'most_common_elem_freqs', '{0.5,0.25,0.25,0.5,0}'::real[], 'elem_count_histogram', '{1,2,3}'::real[]);
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si', 'attnum', 4::int2, 'inherited', false, 'range_length_histogram', '{1,10}', 'range_empty_frac', 0.1::real, 'range_bounds_histogram', '{"[1,2)","[5,6)"}');
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si', 'attname', 'e', 'inherited', false, 'correlation', 1::real, 'most_common_elems', '{1}', 'most_common_elem_freqs', '{1}'::real[]);
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si', 'attname', 'f', 'inherited', true, 'most_common_elems', '{x,y}', 'most_common_elem_freqs', '{1,1,1,1}'::real[]);
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si_x', 'attname', 'expr', 'inherited', false, 'most_common_vals', '{5,x}', 'most_common_freqs', '{1,1}'::real[], 'histogram_bounds', '{1,null}');
select pg_restore_attribute_stats('schemaname', 'public', 'relname', 'si_x', 'attname', 'expr', 'inherited', false, 'histogram_bounds', '{1,2,3}');
select tablename, attname, inherited, null_frac, avg_width, n_distinct, most_common_vals, histogram_bounds, correlation, most_common_elems, most_common_elem_freqs, elem_count_histogram, range_length_histogram, range_empty_frac, range_bounds_histogram from pg_stats where tablename in ('si', 'si_x') order by tablename, attnum, inherited \gx
select pg_clear_attribute_stats('public', 'si', 'a', false);
select pg_clear_attribute_stats('public', 'si', 'ctid', false);
select pg_clear_attribute_stats('public', 'si', 'none', false);
select attname from pg_stats where tablename = 'si' order by 1;
-- the types
select '[{"attributes" : [1, 2, -1], "ndistinct" : 5}, {"ndistinct":"7","attributes":[1,-1]}]'::pg_ndistinct;
select '[{"attributes" : [2], "dependency" : -1, "degree": "0.123456789"}]'::pg_dependencies;
select s, detail from unnest(array['', '[]', '{}', '[{}]', '[{"attributes":1}]', '[{"attributes":[1,1],"ndistinct":1}]', '[{"attributes":[1],"ndistinct":1}]', '[{"attributes":[1,2],"ndistinct":1.5}]',
  '[{"attributes":[1,2],"ndistinct":1},{"attributes":[1,2],"ndistinct":1}]', '[{"attributes":[1,2],"ndistinct":1},{"attributes":[1,3],"ndistinct":1}]', '[{"attributes":[0]}]', '[[1]]', '[null]', '[{"x":1}]', '[1, 2', '"a"', '[{"attributes":[1,2],"attributes":[1,2]}]', '[{"attributes":{}}]', '[{"attributes":[{}]}]', '[{"attributes":[true]}]']) s, pg_input_error_info(s, 'pg_ndistinct');
select s, detail from unnest(array['[{"attributes":[1]}]', '[{"attributes":[1],"dependency":1,"degree":1}]', '[{"attributes":[1],"dependency":9999999,"degree":1}]', '[{"attributes":[1],"dependency":2,"degree":{}}]', '[{"attributes":[1],"dependency":2,"degree":"x"}]', '[{"attributes":[1],"dependency":2,"degree":1},{"attributes":[1],"dependency":2,"degree":0}]', '[{"attributes":[-9]}]', '[{"attributes":[-1,1]}]']) s, pg_input_error_info(s, 'pg_dependencies');
-- of CREATE STATISTICS
select pg_restore_extended_stats('schemaname', 'public', 'relname', 'si', 'statistics_schemaname', 'public', 'statistics_name', 'si_s', 'inherited', false,
  'n_distinct', '[{"attributes":[1,2],"ndistinct":4}]'::pg_ndistinct, 'dependencies', '[{"attributes":[1],"dependency":2,"degree":0.75}]'::pg_dependencies,
  'most_common_vals', '{{1,x,1,x},{2,NULL,2,NULL}}'::text[], 'most_common_freqs', '{0.5,0.1}'::float8[], 'most_common_base_freqs', '{0.2,0.01}'::float8[],
  'exprs', '[{"null_frac":"0.5","avg_width":"4","n_distinct":"-0.1","most_common_vals":"{1,2}","most_common_freqs":"{0.4,0.1}","correlation":"1"}, null]'::jsonb);
select n_distinct, dependencies, most_common_vals, most_common_val_nulls, most_common_freqs, most_common_base_freqs from pg_stats_ext where statistics_name = 'si_s';
select pg_typeof(most_common_vals), pg_typeof(most_common_val_nulls) from pg_stats_ext where statistics_name = 'si_s';
select expr, null_frac, avg_width, n_distinct, most_common_vals, correlation from pg_stats_ext_exprs where statistics_name = 'si_s';
explain select * from si where a = 1 and b = 'x';
explain select * from si where a % 3 = 1;
select pg_restore_extended_stats('schemaname', 'public', 'relname', 'si', 'statistics_schemaname', 'public', 'statistics_name', 'si_d', 'inherited', false,
  'n_distinct', '[{"attributes":[1,2],"ndistinct":4}]'::pg_ndistinct, 'dependencies', '[{"attributes":[1],"dependency":3,"degree":0.75}]'::pg_dependencies, 'most_common_vals', '{{1,x}}'::text[], 'exprs', '[]'::jsonb);
select pg_restore_extended_stats('schemaname', 'public', 'relname', 'si', 'statistics_schemaname', 'public', 'statistics_name', 'si_s', 'inherited', false, 'exprs', e) from unnest(array['{}', '[1,2]', '[{},{"x":"1"}]', '[{"null_frac":1},null]', '[{"null_frac":"x"},null]',
  '[{"most_common_vals":"{1}"},null]', '[{"most_common_elems":"{1}","most_common_elem_freqs":"{1}"},null]', '[{"range_empty_frac":"1","range_length_histogram":"{1}"},null]', '[{"histogram_bounds":"{{1},{2}}"},null]', '[{"histogram_bounds":"{1,NULL}"},{"histogram_bounds":"{a"}]']::jsonb[]) e;
select pg_restore_extended_stats('schemaname', 'public', 'relname', 'si', 'statistics_schemaname', 'public', 'statistics_name', 'si_s', 'inherited', false, 'most_common_vals', v, 'most_common_freqs', '{1}'::float8[], 'most_common_base_freqs', f)
  from (values ('{1}'::text[], '{1}'::float8[]), ('{{1}}', '{1}'), ('{{x,1,1,1}}', '{1}'), ('{{1,1,1,1}}', '{1,2}'), ('{{1,1,1,1}}', '{null}')) x(v, f);
select pg_clear_extended_stats('public', 'si', 'public', 'si_s', false);
select pg_clear_extended_stats('public', 'si', 'public', 'none', false);
select count(*) from pg_stats_ext where tablename = 'si';
select pg_clear_relation_stats('public', 'si');
select relpages, reltuples, relallvisible, relallfrozen from pg_class where oid = 'si'::regclass;
create view siv as select * from si;
select pg_clear_relation_stats('public', 'siv');
create role si_r;
grant usage on schema public to si_r;
set role si_r;
select pg_clear_relation_stats('public', 'si');
reset role;
drop role if exists si_r;
revoke all on schema public from si_r;
drop role si_r;
drop table si cascade;
