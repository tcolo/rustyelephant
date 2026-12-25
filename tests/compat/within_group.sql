-- Ordered-set and hypothetical-set aggregates: WITHIN GROUP
create table wg (id int primary key, g int, x int, f float8, n numeric(8,2), t text, i interval, d date);
insert into wg select k, k % 4, case when k % 11 = 0 then null else k * 7 % 13 end, k * 0.5, (k * 37 % 100) / 4.0, chr(97 + k % 5), make_interval(days => k % 9, hours => k % 5), date '2026-01-01' + k % 10 from generate_series(1, 60) k;
analyze wg;

select percentile_cont(0.5) within group (order by x), percentile_disc(0.5) within group (order by x), mode() within group (order by x) from wg;
select g, percentile_cont(0.25) within group (order by f), percentile_cont(0.25) within group (order by f desc), percentile_disc(0.9) within group (order by t), mode() within group (order by t desc) from wg group by g order by g;
select percentile_cont(p) within group (order by f) from (select 0.0 p union all select 1) s, wg group by p order by p;
select percentile_cont(array[0, 0.1, 0.25, 0.5, null, 0.99, 1, 0.1]) within group (order by x) from wg;
select percentile_disc(array[[0, 1, 0.5], [0.3, null, 0.7]]) within group (order by d) from wg;
select percentile_cont('[2:3]={0.2,0.8}'::float8[]) within group (order by i), percentile_disc('{}'::float8[]) within group (order by i), percentile_cont('{}'::float8[]) within group (order by i) from wg;
select percentile_cont(0.33) within group (order by i), percentile_cont(0.5) within group (order by i desc), percentile_disc(0.33) within group (order by i) from wg;
select percentile_disc(0.5) within group (order by n), pg_typeof(percentile_disc(0.5) within group (order by n)), pg_typeof(percentile_cont(0.5) within group (order by n)), pg_typeof(percentile_disc(array[0.5]) within group (order by t)) from wg;
select mode() within group (order by x nulls first), mode() within group (order by x desc), mode() within group (order by g), mode() within group (order by null::int) from wg;

-- no rows, only NULLs, NULL percentiles
select percentile_cont(0.5) within group (order by x), percentile_disc(0.5) within group (order by x), mode() within group (order by x), percentile_cont(array[0.5]) within group (order by x), percentile_disc(array[0.5]) within group (order by x), rank(1) within group (order by x), dense_rank(1) within group (order by x), percent_rank(1) within group (order by x), cume_dist(1) within group (order by x) from wg where false;
select percentile_cont(0.5) within group (order by x), mode() within group (order by x), rank(1) within group (order by x), dense_rank(1) within group (order by x), percent_rank(1) within group (order by x), cume_dist(null) within group (order by x) from wg where x is null;
select percentile_cont(null) within group (order by x), percentile_disc(null::float8) within group (order by x), percentile_cont(null::float8[]) within group (order by x) from wg;
select percentile_cont(array[0.5, null]) within group (order by x) from wg where x = 3;

-- hypothetical rows
select rank(5) within group (order by x), dense_rank(5) within group (order by x), percent_rank(5) within group (order by x), cume_dist(5) within group (order by x) from wg;
select rank(5) within group (order by x desc), rank(5) within group (order by x nulls first), rank(null) within group (order by x), rank(null) within group (order by x nulls first), dense_rank(null) within group (order by x), cume_dist(null) within group (order by x) from wg;
select g, rank('c', 5) within group (order by t, x desc), dense_rank('c', 5) within group (order by t, x desc), cume_dist('c', 5) within group (order by t desc, x) from wg group by g order by g;
select rank(5.5) within group (order by x), rank(7) within group (order by f), rank(1e1) within group (order by n), cume_dist('2026-01-04') within group (order by d) from wg;
select rank('adam'::varchar) within group (order by x::varchar) from (values ('fred'), ('jim')) v(x);
select rank(x) within group (order by x) from wg group by x order by 1;
select x, dense_rank(x + 1) within group (order by f) from wg group by x + 1, x order by 1;

-- FILTER, HAVING, grouping sets, expressions, subqueries
select g, percentile_disc(0.5) within group (order by x) filter (where x > 3), count(*) from wg group by g having percentile_cont(0.5) within group (order by f) > 15 order by g;
select g, t, percentile_cont(0.5) within group (order by f) from wg group by grouping sets ((g), (t), ()) order by g, t;
select g, t, rank(g) within group (order by x), grouping(g) from wg group by rollup (g, t) order by g, t;
select percentile_cont(g / 10.0) within group (order by f) from wg group by g order by 1;
select percentile_cont((select 0.25)) within group (order by f) + 1, percentile_disc(0.5) within group (order by (select x + max(id) from wg w where w.id = wg.id)) from wg;
select percentile_cont(max) within group (order by f) from wg, (select 0.75 max) m group by max;
select id, percentile_disc(f / 100) within group (order by k) from wg, generate_series(1, 10) k where id < 4 group by id order by id;
select (select percentile_disc(0.5) within group (order by o.x) from (values (1)) v) from wg o;
select g, (select rank(o.g) within group (order by w.x) from wg w) from wg o group by g order by g;
select percentile_disc(0.5) within group (order by x), sum(x), array_agg(x order by x) filter (where id < 9), count(distinct x) from wg;
select percentile_disc(0.5) within group (order by row(g, x)) from wg;
prepare p(float8) as select percentile_cont($1) within group (order by f) from wg;
execute p(0.1);
execute p(0.9);
create function med(int) returns float8 language sql as 'select percentile_cont(0.5) within group (order by f) from wg where g = $1';
select med(1), med(9);

-- errors
select percentile_cont(1.5) within group (order by x) from wg;
select percentile_cont(-0.1) within group (order by x) from wg where false;
select percentile_disc('nan') within group (order by x) from wg;
select percentile_disc(array[0.1, 7]) within group (order by x) from wg;
select percentile_disc(array[0.1, 7]) within group (order by x) from wg where false;
select percentile_cont(0.5) from wg;
select percentile_cont(0.5, x) from wg;
select mode() from wg;
select rank(3) from wg;
select rank() within group (order by x) from wg;
select rank(1, 2) within group (order by x) from wg;
select rank(1) within group (order by x, f) from wg;
select rank('x') within group (order by x) from wg;
select rank(1) within group (order by t) from wg;
select percentile_cont(0.5) within group (order by t) from wg;
select percentile_cont(0.5) within group (order by x, f) from wg;
select percentile_cont() within group (order by x) from wg;
select mode(1) within group (order by x) from wg;
select percentile_disc(0.5) within group (order by array[0.5], x) from wg;
select percentile_cont(0.5) within group (order by x) over () from wg;
select percentile_cont(0.5) over () from wg;
select sum() within group (order by x) from wg;
select sum(x) within group (order by x) from wg;
select abs() within group (order by x) from wg;
select row_number() within group (order by x) over () from wg;
select percentile_cont(distinct 0.5) within group (order by x) from wg;
select percentile_cont(0.5 order by x) within group (order by x) from wg;
select percentile_cont(variadic array[0.5]) within group (order by x) from wg;
select percentile_cont(x) within group (order by x) from wg;
select percentile_cont(sum(x)) within group (order by x) from wg;
select percentile_cont(0.5) within group (order by sum(x)) from wg;
select percentile_cont(rank() over ()) within group (order by x) from wg;
select id from wg where percentile_cont(0.5) within group (order by x) > 1;
select (select percentile_cont(v.q) within group (order by o.x) from (values (0.5)) v(q)) from wg o;
select percentile_cont(0.5) within group (order by generate_series(1, 2)) from wg;
select mode() within group (order by '{}'::json) from wg;
select percentile_cont(0.5) within group () from wg;

-- how it is planned and printed
set enable_hashagg = on;
explain (costs off, verbose) select percentile_cont(0.5) within group (order by x), rank(1, 'a') within group (order by x desc, t nulls first) filter (where g > 1) from wg;
explain (costs off) select g, mode() within group (order by x) from wg group by g having percentile_disc(g / 9.0) within group (order by f) > 1;
explain (costs off) select g, percentile_disc(g / 9.0) within group (order by f), sum(x order by f) from wg group by g;
explain select percentile_cont(array[0.5, 1]) within group (order by x) from wg;
create view wgv as select g, percentile_cont(0.5) within group (order by x) as m, percentile_disc(array[0.2, 0.4]) within group (order by t desc nulls last) as p, mode() within group (order by i) as o, rank(g, 'x') within group (order by x, t desc) filter (where id > 5) as r, dense_rank(1.5) within group (order by x) as dr from wg group by g;
select pg_get_viewdef('wgv'), pg_get_viewdef('wgv', true);
select * from wgv order by g;
alter table wg rename column x to y;
select pg_get_viewdef('wgv');
select * from wgv order by g;

-- made by users
create aggregate my_pdisc(float8 order by anyelement) (stype = internal, sfunc = ordered_set_transition, finalfunc = percentile_disc_final, finalfunc_extra = true, finalfunc_modify = read_write);
create aggregate my_rank(variadic "any" order by variadic "any") (stype = internal, sfunc = ordered_set_transition_multi, finalfunc = rank_final, finalfunc_extra = true, hypothetical);
select my_pdisc(0.3) within group (order by y), my_rank(4, 'b') within group (order by y, t) from wg;
select my_pdisc(0.3) from wg;
create function wsum(numeric, int) returns numeric language sql as 'select coalesce($1, 0) * 2 + coalesce($2, 0)';
create function wfin(numeric, int, int) returns text language sql as $$select $1 || '/' || $2 || '/' || coalesce($3::text, 'null')$$;
create aggregate wagg(int order by int) (sfunc = wsum, stype = numeric, finalfunc = wfin, finalfunc_extra);
select wagg(7) within group (order by y), wagg(null) within group (order by y desc) from wg where id < 9;
select aggfnoid::regprocedure, aggkind, aggnumdirectargs from pg_aggregate where aggkind <> 'n' order by 1;
select pg_get_function_arguments('my_pdisc'::regproc), pg_get_function_identity_arguments('my_rank'::regproc);
drop table wg cascade;
drop aggregate wagg(int order by int);
drop aggregate my_pdisc(float8 order by anyelement);
drop aggregate my_rank(variadic "any" order by variadic "any");
drop function wsum, wfin, med;
