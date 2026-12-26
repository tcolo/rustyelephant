-- BRIN indexes: classes, options, plans, and what they find while rows change
create table b1(id int primary key, a int, d date, t text, r int4range, i inet, x box, f float8, u uuid);
insert into b1 select g, g/10, date '2020-01-01' + g/50, 'k' || lpad((g/7)::text, 6, '0'), int4range(g, g+5), inet '10.0.0.0' + g, box(point(g,g), point(g+1,g+1)), g/3.0, lpad(to_hex(g),32,'0')::uuid from generate_series(1,20000) g;
create index b1_mm on b1 using brin(a, d, t, f, u) with (pages_per_range = 4);
create index b1_in on b1 using brin(r, i, x) with (pages_per_range = 4);
create index b1_bl on b1 using brin(id int4_bloom_ops, t text_bloom_ops(n_distinct_per_range=100, false_positive_rate=0.05)) with (pages_per_range = 4);
create index b1_mu on b1 using brin(a int4_minmax_multi_ops(values_per_range=16)) with (pages_per_range = 8, autosummarize = on);
\d b1
\d+ b1_mu
vacuum analyze b1;
explain (costs off) select * from b1 where a = 77;
set enable_seqscan = off;
explain (costs off) select * from b1 where a between 77 and 79 and d > '2020-01-01';
select count(*) from b1 where a = 77; select count(*) from b1 where a between 77 and 79; select count(*) from b1 where a < 10; select count(*) from b1 where d = '2020-03-01'; select count(*) from b1 where t = 'k000100'; select count(*) from b1 where t > 'k002850';
select count(*) from b1 where r @> 500; select count(*) from b1 where r && int4range(100,120); select count(*) from b1 where r << int4range(100,120); select count(*) from b1 where i <<= '10.0.1.0/24'; select count(*) from b1 where i = '10.0.1.7'; select count(*) from b1 where x && box '(5,5),(9,9)'; select count(*) from b1 where x <@ box '(5,5),(9,9)'; select count(*) from b1 where x @> point '(8.5,8.5)'; select count(*) from b1 where r < int4range(50,60);
explain (costs off) select count(*) from b1 where r @> 500; explain (costs off) select count(*) from b1 where t = 'k000100';
update b1 set a = -5 where id = 10000; select id from b1 where a = -5; begin; update b1 set a = -7 where id = 10001; select id from b1 where a < 0 order by 1; rollback; select id from b1 where a < 0 order by 1;
insert into b1(id, a) values (30000, 123456), (-5, 99999), (15000000, null); select id from b1 where a > 50000 order by 1; select id from b1 where a is null; select count(*) from b1 where a is not null;
select brin_summarize_new_values('b1_mm') is not null; select id from b1 where a > 50000 order by 1;
select brin_desummarize_range('b1_mm', 0); select id from b1 where a = 3; select brin_summarize_range('b1_mm', 0); select id from b1 where a = 3;
select brin_summarize_range('b1_mm', -1); select brin_summarize_new_values('b1'); select brin_summarize_new_values('b1_pkey'); select brin_desummarize_range('b1_mm', 4294967295);
create unique index on b1 using brin(a); create index on b1 using brin(a) include (d); create index on b1 using brin(a desc); create index on b1 using brin(a int4_minmax_multi_ops(values_per_range=2)); create index on b1 using brin(t text_bloom_ops(false_positive_rate=0.5)); create index on b1 using brin(a) with (pages_per_range=0); create index on b1 using brin(a int4_minmax_ops(foo=1)); create table xx(a int, exclude using brin (a with =)); create index on b1 using brin((a+1)) where id > 5;
truncate b1; insert into b1(id,a) values (1,1),(2,2); select id from b1 where a = 2; vacuum b1; reindex table b1; select id from b1 where a = 2; drop table b1;
create table e1(f float4, c cidr, b character, t timestamp, x box, c6 char(6)); create index e1_i on e1 using brin(f,c,b,t,x,c6); create index e1_b on e1(f); create index e1_c on e1(c); set enable_seqscan=off;
explain (verbose, costs off) select 1 from e1 where f > 1::float8; explain (verbose,costs off) select 1 from e1 where c = '10/8'::inet; explain (verbose,costs off) select 1 from e1 where b = 'W'::bpchar; explain (verbose,costs off) select 1 from e1 where c6 = 'W'::bpchar;  explain (verbose,costs off) select 1 from e1 where x @> '(1,2)'::point;
drop table e1;
create table z(a int, b int, c cidr); insert into z select g, g % 100, network(('10.0.0.0'::inet + g * 256)::text::cidr) from generate_series(1,50000) g; create index z_i on z using brin(a, c inet_minmax_ops, b int4_bloom_ops) with (pages_per_range=4); vacuum analyze z; set enable_seqscan=off;
explain (costs off) select * from z where a in (5, 40000); select * from z where a in (5, 40000) order by a; explain (costs off) select * from z where a in (5, 40000) and b = 5; select a from z where a in (5, 40000, null) and b = 5; select count(*) from z where a in (1, 2, 3) or a > 49990; select count(*) from z where a not in (5) and a < 9; drop table z;
