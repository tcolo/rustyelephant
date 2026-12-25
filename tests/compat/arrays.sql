-- arrays of several dimensions, slices, and the operators between arrays
create table arr (id int primary key, i int[], t text[][], v varchar(3)[], n numeric(5,2)[4], c char(2) array[3], ts timestamp(0)[]);
\d arr
insert into arr values (1, '{{1,2},{3,4}}', array[['a','b'],['c',null]], '{abc}', '{1.234,5}', '{x}', '{2020-01-01 10:20:30.7}');
insert into arr (id, i[2:3], t[1][2]) values (2, '{7,8}', 'z');
insert into arr (id, i[0:1][1:2]) values (3, '{1,2,3,4}');
insert into arr (id, v) values (4, '{abcd}');
insert into arr (id, i[2]) values (4, now());
insert into arr (id, i[1:2]) values (4, now());
insert into arr (id, i['a']) values (4, 1);
insert into arr (id, i[:2]) values (4, '{1,2}');
insert into arr (id, i[1:2]) values (4, '{1}');
select * from arr order by id;
update arr set i[2][2] = 40, i[1][1] = 10 where id = 1 returning i;
update arr set i[2][3] = 1 where id = 1;
update arr set i[2] = 1 where id = 1;
update arr set i[:][2:2] = '{20,41}' where id = 1 returning i;
update arr set i[6] = 9, i[0] = 5 where id = 2 returning i;
update arr set i[8:9] = '{1,2}' where id = 2 returning i, array_dims(i);
select i[1], i[1][1], i[1:1], i[:1][:1], i[2:][1:], i[1:2][2], i[5:6], i[null:2], (i[2:2])[1:1][1:1] from arr where id = 1;
select array_dims(i), array_ndims(i), cardinality(i), array_length(i, 2), array_upper(i, 1), array_lower(i, 1) from arr order by id;
create view arr_v as select i[1:2] a, i[:][2] b, i[id] c, (i[1:2])[1:1] d, array[[1, id], [2, 3]] e, i @> array[1] f from arr;
select pg_get_viewdef('arr_v');
select * from arr_v order by a;
select '{{1,2},{3}}'::int[];
select '[2:3][0:1]={{1,2},{3,4}}'::int[], '[1:2]={1,2,3}'::int[];
select array[[1,2],[3]];
select array[array[1,2], '{3,4}'], array['{1,2}'::int[], null];
select '{1}'::int[][][][][][][], '{{{{{{{1}}}}}}}'::int[];
select ('{{1,2},{3,4}}'::int[])['a':1];
select ('{1}'::jsonb)[1:2];
select array[1,2] || array[[3,4]], array[[1,2]] || array[3,4], 0 || array[1,2], array[[1]] || 1;
select array[[1,2]] || array[1];
select array[[1,2],[3,4]] @> array[4,1], array[1,null] @> array[null]::int[], array[1] <@ array[[1]], array[1,2] && array[[3],[2]], '{}'::int[] <@ '{1}';
explain (costs off) select * from arr where i @> array[1] and t && array['a'];
-- both forms of the elements' length
select '{abc,d}'::text[]::varchar(2)[], array[['abc','d']]::char(2)[], '{1.26}'::text[]::numeric(3,1)[];
create table arr_copy as select v, n, c, ts from arr;
\d arr_copy
alter table arr alter v type varchar(1)[];
alter table arr alter v type varchar(1)[] using v::varchar(1)[];
select v from arr order by id;
-- aggregates and subqueries
select array_agg(i order by id) from arr where id = 1;
select array_agg(i order by id) from arr;
select array_agg(x) from (values (array[1,2]), (array[3,4])) q(x);
select array_agg(x) from (values (array[1,2]), (null)) q(x);
select array_agg(x) from (values ('{}'::int[])) q(x);
select array(select array[g, g * 2] from generate_series(1, 3) g);
select array_agg(distinct x order by x desc), string_agg(distinct x::text, ',' order by x::text desc) from (values (1), (3), (2), (3)) q(x);
select array_agg(distinct x order by x desc nulls last) filter (where x is distinct from 2) from (values (1), (3), (2), (null), (3)) q(x);
-- functions
select array_replace('{{1,2},{2,3}}'::int[], 2, 9), array_position(array[1,null,3], null), array_reverse('{{1,2},{3,4}}'::int[]), array_sort('{{3,4},{1,2}}'::int[]);
select array_position('{{1}}'::int[], 1);
select array_remove('{{1}}'::int[], 1);
select array_fill(7, array[2,2], array[0,3]), trim_array('{{1,2},{3,4},{5,6}}'::int[], 1), unnest('{{1,2},{3,4}}'::int[]);
select generate_subscripts('{{1,2,3},{3,4,5}}'::int[], 2);
select array(select '11 22'::int2vector from generate_series(1, 2)), array(select '1 2'::oidvector);
select hash_array('{{1,2}}'::int[]), hash_array(array['1 mon'::interval]), interval_hash('1 mon');
-- JSON
select to_json('{{1,2},{3,4}}'::int[]), to_jsonb('[0:1][2:2]={{a},{b}}'::text[]), array_to_json('{{1,2},{3,4}}'::int[], true);
create type arr_row as (a int[], b text[]);
select * from json_populate_record(null::arr_row, '{"a": [[1,2],[3,4]], "b": ["x", null]}');
select * from json_populate_record(null::arr_row, '{"a": [[1,2],[3]]}');
select * from jsonb_populate_record(null::arr_row, '{"a": [[1,2],3]}');
select json_object('{{a,1},{b,2}}'), json_object('{a,b}', '{1,2}');
select json_object('{{a,1,2}}');
-- PL/pgSQL
do $$
declare a int[] := '{{1,2},{3,4}}'; b int[]; x int[]; e int[] := '{}'; r arr_row;
begin
  a[2][1] := 30; a[1:1][1:2] := '{8,9}'; b[1][2] := 5; b[1:1][2:2] := '{6}';
  r.a[2:3] := array[1,2]; r.b[1][1] := 'q';
  raise notice '% % % %', a, b, r, a[1:2][2:2];
  foreach x slice 1 in array a loop raise notice '%', x; end loop;
  foreach x slice 2 in array a loop raise notice '%', x; end loop;
  e[1][1] := 1;
end $$;
do $$ declare x int[]; begin foreach x slice 3 in array '{{1,2}}'::int[] loop end loop; end $$;
-- COALESCE stops at the first value
create sequence arr_seq;
select coalesce(1, nextval('arr_seq')), coalesce(x, 1 / (x - 1)) from (values (1), (null)) q(x);
select nextval('arr_seq');
drop table arr, arr_copy cascade; drop type arr_row; drop sequence arr_seq;
