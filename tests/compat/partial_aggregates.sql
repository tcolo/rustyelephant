-- Aggregates computed in part: below a join (eager aggregation) and for each
-- partition, and finished above
set max_parallel_workers_per_gather = 0;
create table pa1 (id int primary key, a int, b int, t text);
create table pa2 (a int, b int, n numeric, f float8, l bigint, i interval, t text);
insert into pa1 select i, i % 50, i % 20, 'n' || i % 20 from generate_series(1, 400) i;
insert into pa2 select i % 60, i % 20, case when i % 9 <> 0 then i / 8.0 end, i * 0.25, i * 100000000000, i * interval '1 minute', 't' || i % 13 from generate_series(1, 4000) i;
analyze pa1; analyze pa2;
explain (verbose, costs off) select x.a, count(*), sum(y.n), avg(y.f), max(y.t) from pa1 x join pa2 y on x.b = y.b group by x.a order by x.a;
select x.a, count(*), sum(y.n), avg(y.n), avg(y.f), max(y.t) from pa1 x join pa2 y on x.b = y.b group by x.a order by x.a limit 10;
select x.b, sum(y.l), avg(y.l), stddev(y.l), variance(y.n), sum(y.i), avg(y.i), regr_slope(y.f, y.l) is not null from pa1 x join pa2 y on x.b = y.b group by x.b order by x.b limit 5;
explain (costs off) select x.a, sum(y.f) filter (where y.a > 7) from pa1 x left join pa2 y on x.b = y.b group by x.a having count(y.b) > 3 order by x.a;
select x.a, sum(y.f) filter (where y.a > 7) from pa1 x left join pa2 y on x.b = y.b group by x.a having count(y.b) > 3 order by x.a limit 5;
explain (costs off) select x.a, sum(y.f) from pa1 x right join pa2 y on x.b = y.b and x.id < 9 group by x.a order by x.a;
select x.a, sum(y.f) from pa1 x right join pa2 y on x.b = y.b and x.id < 9 group by x.a order by x.a;
-- a column that depends on the key
explain (costs off) select x.id, x.t, count(*) from pa1 x join pa2 y on x.b = y.b group by x.id order by x.id;
select x.id, x.t, count(*) from pa1 x join pa2 y on x.b = y.b group by x.id order by x.id limit 5;
explain (costs off) select y.b, count(*) from pa2 y where exists (select 1 from pa1 x where x.b = y.b) group by y.b order by y.b;
select y.b, count(*) from pa2 y where exists (select 1 from pa1 x where x.b = y.b) group by y.b order by y.b limit 4;
-- not with these
explain (costs off) select x.a, count(distinct y.a) from pa1 x join pa2 y on x.b = y.b group by x.a order by x.a;
explain (costs off) select x.a, string_agg(y.t, ',') from pa1 x join pa2 y on x.b = y.b group by x.a order by x.a;
set min_eager_agg_group_size = 1000;
explain (costs off) select x.a, count(*) from pa1 x join pa2 y on x.b = y.b group by x.a order by x.a;
reset min_eager_agg_group_size;
set enable_eager_aggregate = off;
explain (costs off) select x.a, count(*) from pa1 x join pa2 y on x.b = y.b group by x.a order by x.a;
reset enable_eager_aggregate;
-- by partition
set enable_partitionwise_aggregate = on;
create table pp (k int, g int, v int, n numeric, t text, ar int[], by bytea, r int4range) partition by range (k);
create table pp1 partition of pp for values from (0) to (10);
create table pp2 partition of pp for values from (10) to (20) partition by list (g);
create table pp2a partition of pp2 for values in (0, 1);
create table pp2b partition of pp2 default;
insert into pp select i % 20, i % 4, i, i / 4.0, 'v' || i % 7, array[i % 3, i % 5], decode(to_hex(i % 16 + 16), 'hex'), int4range(i % 9, i % 9 + 2) from generate_series(1, 2000) i;
analyze pp;
explain (costs off) select g, count(*), sum(v), avg(n) from pp group by g order by g;
select g, count(*), sum(v), avg(n), bool_and(v > 3), bit_xor(v), min(t), any_value(g) from pp group by g order by g;
explain (costs off) select k, count(*) from pp group by k;
explain (costs off, format json) select * from pp1 union all select * from pp1;
select g, length(string_agg(t, ',')), array_length(array_agg(v), 1), array_length(array_agg(ar), 1), length(string_agg(by, '\x00')), range_agg(r), range_intersect_agg(int4range(0, 50)) from pp group by g order by g;
create function pa_add(int, int) returns int language sql strict immutable as 'select $1 + $2';
create aggregate pa_sum(int) (sfunc = pa_add, stype = int, combinefunc = pa_add, parallel = safe);
create aggregate pa_plain(int) (sfunc = pa_add, stype = int);
explain (costs off) select g, pa_sum(v) from pp group by g order by g;
select g, pa_sum(v), pa_plain(v) from pp group by g order by g;
explain (costs off) select g, pa_plain(v) from pp group by g order by g;
explain (costs off, format json) select g, sum(v) from pp group by g;
drop aggregate pa_sum(int); drop aggregate pa_plain(int); drop function pa_add;
drop table pa1, pa2, pp;
