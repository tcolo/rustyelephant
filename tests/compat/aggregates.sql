-- nodeAgg.c: aggregates run through pg_aggregate's transition and final
-- functions (int8.c, numeric.c, float.c, bool.c, timestamp.c,
-- array_userfuncs.c, varlena.c support functions)
CREATE TABLE ag (g int, i2 int2, i4 int4, i8 int8, n numeric, f4 float4, f8 float8, t text, c char(3), d date, ts timestamp, tz timestamptz, iv interval, b boolean, o oid, a int[]);
INSERT INTO ag VALUES
  (1, 1, 10, 100, 1.5, 1.5, 0.1, 'b', 'x', '2024-01-02', '2024-01-02 10:00', '2024-01-02 10:00+00', '1 day', true, 5, '{1,2}'),
  (1, 2, 20, 200, 2.25, 2.5, 0.2, 'a', 'yy', '2024-01-01', '2024-01-01 10:00', '2024-01-01 10:00+00', '2 hours', true, 7, '{1,3}'),
  (1, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
  (2, 3, 30, 300, 3.125, 3.5, 0.3, 'c', 'z', '2023-12-31', '2023-12-31 10:00', '2023-12-31 10:00+00', '1 mon', false, 3, '{0}'),
  (2, -4, -40, -400, -4, -4.5, -0.4, 'aa', 'w', '2025-01-01', '2025-01-01 10:00', '2025-01-01 10:00+00', '-3 days', true, 9, '{5,5}'),
  (3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
SELECT g, count(*), count(i4), sum(i2), sum(i4), sum(i8), sum(n), sum(f4), sum(f8), sum(iv) FROM ag GROUP BY g ORDER BY g;
SELECT g, avg(i2), avg(i4), avg(i8), avg(n), avg(f4), avg(f8), avg(iv) FROM ag GROUP BY g ORDER BY g;
SELECT g, min(i2), max(i2), min(i4), max(i8), min(n), max(n), min(f4), max(f8), min(t), max(t), min(c), max(c) FROM ag GROUP BY g ORDER BY g;
SELECT g, min(d), max(d), min(ts), max(ts), min(tz), max(tz), min(iv), max(iv), min(o), max(o), min(a), max(a) FROM ag GROUP BY g ORDER BY g;
SELECT g, bool_and(b), bool_or(b), every(b), bit_and(i2), bit_or(i4), bit_xor(i8), bit_and(i4), bit_or(i2), bit_xor(i2) FROM ag GROUP BY g ORDER BY g;
SELECT g, var_pop(i2), var_samp(i4), variance(i8), stddev_pop(n), stddev_samp(i2), stddev(i4) FROM ag GROUP BY g ORDER BY g;
SELECT g, var_pop(f4), var_samp(f8), stddev_pop(f8), stddev_samp(f4), regr_count(f8, f4), regr_slope(f8, f4), corr(f8, f4), covar_pop(f8, f4) FROM ag GROUP BY g ORDER BY g;
SELECT g, array_agg(i4), array_agg(t ORDER BY t), array_agg(DISTINCT b), string_agg(t, ',' ORDER BY t DESC), string_agg(t, NULL), string_agg(DISTINCT c, '|') FROM ag GROUP BY g ORDER BY g;
SELECT g, any_value(i4) IS NOT NULL OR count(i4) = 0, count(*) FILTER (WHERE b), sum(i4) FILTER (WHERE i4 > 10), count(DISTINCT b), avg(DISTINCT i2) FROM ag GROUP BY g ORDER BY g;
SELECT count(*), sum(i4), avg(i4), min(t), max(d), bool_and(b), array_agg(i4), string_agg(t, ','), var_pop(n), stddev(f8), sum(iv), avg(iv) FROM ag WHERE false;
SELECT sum(x), avg(x), var_samp(x), stddev_pop(x) FROM (VALUES (1::numeric), ('NaN'), (2)) v(x);
SELECT sum(x), avg(x), min(x), max(x) FROM (VALUES ('Infinity'::numeric), (1)) v(x);
SELECT sum(x), avg(x) FROM (VALUES ('Infinity'::numeric), ('-Infinity')) v(x);
SELECT var_samp(x), stddev_samp(x), var_pop(x) FROM (VALUES (1::int4)) v(x);
SELECT avg(x), sum(x) FROM (VALUES (1::int4), (2), (2)) v(x);
SELECT avg(x), sum(x), var_pop(x) FROM (VALUES (9223372036854775807::int8), (9223372036854775807)) v(x);
SELECT sum(x), avg(x) FROM (VALUES (2147483647::int4), (2147483647)) v(x);
SELECT sum(x) FROM (VALUES (1e308::float8), (1e308)) v(x);
SELECT sum(x) FROM (VALUES (3e38::float4), (3e38)) v(x);
SELECT max(x), min(x) FROM (VALUES ('NaN'::float8), (1), ('Infinity')) v(x);
SELECT avg(x), sum(x) FROM (VALUES (1.10::numeric), (2.205), (3)) v(x);
SELECT max(x), min(x) FROM (VALUES ('abc'), ('abd'), ('ab')) v(x);
SELECT max(x), min(x) FROM (VALUES (ARRAY[1,2]), (ARRAY[1,2,3]), (ARRAY[0,9])) v(x);
SELECT array_agg(x), array_agg(x ORDER BY x DESC NULLS LAST) FROM (VALUES (2), (NULL), (1)) v(x);
SELECT string_agg(x, y) FROM (VALUES ('a', '-'), ('b', NULL), ('c', '+')) v(x, y);
SELECT count(x), count(*), count(DISTINCT x) FROM (VALUES (1), (1), (NULL)) v(x);
SELECT sum(i4) + 1, avg(i4)::int, count(*) * 2, max(t) || '!' FROM ag;
SELECT g, sum(i4) FROM ag GROUP BY g HAVING sum(i4) > 0 ORDER BY 1;
SELECT bit_and(x), bit_or(x), bit_xor(x) FROM (VALUES (12::int2), (10), (6)) v(x);
SELECT avg(x), var_pop(x), stddev_samp(x) FROM (VALUES (1::int2), (2), (4)) v(x);
SELECT regr_count(y, x), regr_sxx(y, x), regr_syy(y, x), regr_sxy(y, x), regr_avgx(y, x), regr_avgy(y, x), regr_r2(y, x), regr_intercept(y, x), covar_samp(y, x) FROM (VALUES (1, 2.0), (2, 4.0), (3, 7.0), (NULL, 1.0)) v(x, y);
SELECT sum(t) FROM ag;
SELECT avg(b) FROM ag;
-- which aggregate's ORDER BY / DISTINCT presorts the input (planner.c
-- adjust_group_pathkeys_for_groupagg): the others see that order
CREATE TABLE ag2 (g int, x int, y text);
INSERT INTO ag2 VALUES (1, 3, 'c'), (1, 1, 'b'), (1, 2, 'a'), (2, 5, 'e'), (2, 4, 'f');
SELECT g, array_agg(x), array_agg(y ORDER BY y) FROM ag2 GROUP BY g ORDER BY g;
SELECT g, array_agg(x), array_agg(x ORDER BY x DESC), array_agg(y ORDER BY y), array_agg(y ORDER BY y, x) FROM ag2 GROUP BY g ORDER BY g;
SELECT array_agg(y), array_agg(DISTINCT x), string_agg(y, ',' ORDER BY x) FROM ag2;
SELECT array_agg(y), array_agg(x ORDER BY x) FILTER (WHERE x > 1), array_agg(y ORDER BY y DESC) FILTER (WHERE x + 1 > 2) FROM ag2;
SELECT g, array_agg(x ORDER BY y), array_agg(y ORDER BY x DESC), array_agg(x ORDER BY x) FROM ag2 GROUP BY g ORDER BY g;
SELECT array_agg(x ORDER BY 1), array_agg(y) FROM ag2;
DROP TABLE ag, ag2;

-- Aggref: parse_agg.c checks, outer-level aggregates, grouped outer references
create table agr (a int, b text, c numeric);
insert into agr values (1,'x',1.5),(2,'y',2.5),(2,'z',null);
select count(*), sum(a), avg(c), string_agg(b, ',' order by b desc) from agr;
select a, count(distinct b) filter (where c > 2) from agr group by a order by a;
select sum(sum(a)) from agr;
select sum(a order by count(*)) from agr;
select count(*) filter (where sum(a) > 1) from agr;
select a from agr where sum(a) > 1;
select sum(a) from agr group by sum(a);
select string_agg(distinct b, ',' order by c) from agr;
select sum('1') from agr;
select max(b), min(a)::text || 'x', sum(a) + 1 from agr;
select avg(x) from agr;
select sum(a, b) from agr;
select count(*) filter (where b) from agr;
select (select sum(a)) from agr;
select array_agg(a order by a desc nulls last) from agr;
insert into agr values (sum(1),'q',1);
create table agd (a int default count(*));
update agr set a = sum(a);
drop table agr;
create table agr2 (a int);
insert into agr2 values (1);
update agr2 set a = 1 where count(*) > 0;
delete from agr2 returning sum(a);
insert into agr2 values (2) returning max(a);
select count(*) from agr2 having count(*) > sum(sum(a));
select a, sum(a) from agr2 group by a order by sum(a) + count(*);
drop table agr2;
create table agq (a int, b int);
insert into agq values (1,10),(2,20),(2,30);
select a, (select a + 1) from agq group by a order by 1;
select a, (select b) from agq group by a order by 1;
select a, (select sum(b)) from agq group by a order by 1;
select a, (select max(x) + sum(b) from (values (1),(5)) v(x)) from agq group by a order by 1;
select (select count(*) from agq i where i.a = o.a) from agq o order by 1;
select (select sum(o.b) from agq i where i.a = 1) from agq o;
select a from agq o group by a having exists (select 1 from agq i where i.b > sum(o.b));
drop table agq;
create table agq (a int, b int);
insert into agq values (1,10),(2,20),(2,30);
select (select sum(o.b)) , a from agq o;
select (select sum(o.b + i.b) from agq i) from agq o group by o.a order by 1;
select a from agq o where (select sum(o.b)) > 1;
select (select (select sum(o.b))) from agq o;
select count(*) from agq o where exists (select sum(o.b));
select a, (select count(*) + sum(o.b) from agq i where i.a = o.a) from agq o group by a order by 1;
drop table agq;
