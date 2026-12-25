-- What a subquery of EXISTS returns does not matter (simplify_EXISTS_query()),
-- so it is not computed
create table e1 (a int primary key, b int);
insert into e1 select k, k % 3 from generate_series(1, 6) k;
create table e2 (a int, c int);
insert into e2 values (1, 0), (2, 1), (2, 0), (5, null);
analyze e1; analyze e2;
create sequence es;

select a from e1 where exists (select 1 / 0) order by a;
select exists (select 1 / 0), not exists (select 1 / (a - a) from e1), exists (select 1 / 0 from e1 where a > 6);
select exists (select (select a from e1));
select a, exists (select 1 / c from e2 where e2.a = e1.a) from e1 order by a;
select a, exists (select 1 / c from e2 where e2.a <> e1.a and e2.a < e1.b) from e1 order by a;
select a from e1 where exists (select 1 / c from e2 where e2.a = e1.a) order by a;
select a from e1 where a = 1 or exists (select 1 / c from e2 where e2.a = e1.a) order by a;
select a from e1 where exists (select nextval('es') from e2) order by a;
select nextval('es');
select exists (select nextval('es') from e2 group by nextval('es')), exists (select distinct 1 / c from e2), exists (select distinct on (1 / c) 1 / c from e2 order by 1 / c, a);
select nextval('es');

-- ORDER BY, GROUP BY and LIMIT
select exists (select a from e2 order by 1 / c), exists (select 1 / c from e2 group by 1 / c), exists (select a from e2 order by 1 / c limit 1), exists (select 1 / c from e2 limit null);
select exists (select 1 / c from e2 limit 0);
select exists (select 1 / c from e2 limit 1 + 1), exists (select a / a from e2 limit 2 - 2);
prepare el(int) as select exists (select a from e2 limit $1);
execute el(0);
execute el(1);
select exists (select * from e2), exists (select from e2), exists (table e2), exists (select from e1 where false);

-- where it does matter, and what is not of the select list
select exists (select count(*) from e2 where false), exists (select sum(1 / c) from e2 where c > 5);
select exists (select sum(1 / c) from e2);
select exists (select a from e2 group by a having count(*) > 2), exists (select a from e2 group by a having count(*) > 1);
select exists (select 1 / c from e2 offset 1);
select exists (select a from e2 offset 4), exists (select a from e2 offset 3);
select exists (select a from e1 where 1 / (a - 1) > 0);
select exists (select a from e1 where false union select a from e2 where a > 9);
select exists (select 1 / 0 union select 2);
select exists (values (1 / 0));
select exists (select generate_series(1, 0)), exists (select generate_series(1, 2)), exists (select unnest('{}'::int[]) from e2);
select exists (select row_number() over () from e2), exists (select row_number() over (order by a) from e2 where a > 9);
select exists (select 1 / c from e2 for update);
select exists (select 1 from (select 1 / c as d from e2) s);
select exists (select 1 from (select 1 / c as d from e2) s where d > 0);
select exists (with q as (select 1 / 0 as x) select x from q);
select exists (with q as (select a from e1) select 1 / 0 from q);
select exists (with q as (select 1 / 0 as x) select a from e1);

-- columns of a subquery in FROM that nothing reads are not computed either
select count(*) from (select a, 1 / c as d from e2) s;
select a from (select a, 1 / c as d from e2 order by a, c limit 5) s;
select a from (select a, 1 / c as d from e2 order by 1 / c limit 5) s;
select a from (select distinct a, 1 / c as d from e2) s;
select a from (select distinct on (a) a, 1 / c as d from e2 order by a, c desc) s;
select a from (select a, nextval('es') as d from e2 limit 2) s;
select a from (select a, 1 / c as d from e2 limit 5) s where d > 0;
select s.a, e1.b from e1 join (select a, 1 / c as d from e2 limit 5) s on s.a = e1.a order by 1, 2;
select (select);
select 1 where exists (select);
select from (select) s;
select where false;
select union select;
explain (costs off, verbose) select a from (select a, 1 / c as d, a::text as t from e2 limit 5) s;

-- the names there still have to exist, and need privileges
select exists (select nope from e2);
select exists (select a from e2 order by 9);
select exists (select a, count(*) from e2);
create role exr;
grant select (a) on e2 to exr;
set role exr;
select exists (select a from e2);
select exists (select c from e2);
reset role;
create view ev as select a, exists (select 1 / c, e2.a from e2 where e2.a = e1.a order by c limit 2) as x from e1;
select pg_get_viewdef('ev');
select * from ev order by a;
create function ef(int) returns bool language sql as 'select exists (select 1 / 0 from e2 where a = $1)';
select ef(1), ef(9);
do $$ begin if exists (select 1 / c from e2) then raise notice 'there'; end if; end $$;

explain (costs off) select exists (select b from e1 order by b limit 1);
explain (costs off, verbose) select a, exists (select 1 / c, e2.a from e2 where e2.c < e1.a) from e1;
explain (costs off) select a from e1 where a = 1 or exists (select distinct 1 / c from e2 where e2.a = e1.a);
explain (costs off, verbose) select exists (select);
explain (costs off, verbose) select exists (select a from e1 where b = 2 group by a);

-- NaN in the regression aggregates
select corr(g, 'NaN'), regr_r2(g, 'NaN'), regr_slope(g, 'NaN'), regr_intercept(g, 'NaN'), regr_sxy(g, 'NaN') from generate_series(1, 30) g;
select corr('NaN', g), regr_r2('NaN', g), regr_slope('NaN', g), regr_r2(g, case when g = 3 then 'Infinity'::float8 else g end) from generate_series(1, 30) g;
select corr('NaN', 'NaN'), regr_r2('NaN', 'NaN'), regr_r2(1, 'NaN'), regr_r2(1, g), regr_r2(g, 1), regr_r2(g, g * 2) from generate_series(1, 30) g;
drop view ev; drop function ef; drop table e1, e2; drop role exr; drop sequence es;
