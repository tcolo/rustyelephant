select array_agg(x order by x using >) from generate_series(1,3) x;
select array_agg(x order by x using =) from generate_series(1,3) x;
select array_agg(x order by x using <=) from generate_series(1,3) x;
select sum(x) over (order by x using =) from generate_series(1,3) x;
select sum(x) over (order by x using >) from generate_series(1,3) x;
select x from generate_series(1,3) x order by x using =;
select array_agg(t order by t using ~>~) from unnest(array['a','B','c']) t;
select t from unnest(array['a','B','c']) t order by t using ~<~;
select rank() over (order by t using ~<~), t from unnest(array['a','B','c']) t;
SELECT float8_combine('{3,60,200}'::float8[], '{2,180,200}'::float8[]);
SELECT float8_combine('{3,60}'::float8[], '{2,180,200}'::float8[]);
SELECT float8_regr_combine('{1,1e308,0,1,0,0,1e308,1}'::float8[], '{1,1e308,0,1,0,0,1e308,1}'::float8[]);
SELECT float8_regr_combine('{1,Infinity,NaN,1,0,NaN,Infinity,1}'::float8[], '{1,1,0,1,0,0,1,1}'::float8[]);
create function g5(int8,int4) returns int8 language sql strict as 'select $1+$2';
create aggregate s5(int4) (sfunc = g5(int8, int4), stype = int8, initcond='0');
select s5(x) from generate_series(1,4) x;
drop aggregate s5(int4); drop function g5;
select 1 as a union select 2 union select 3 order by a using >;
select 1 as a union select 2 union select 3 order by 1 using =;
select string_agg(distinct x::text, ',' order by x::text using >) from generate_series(1,3) x;
create view vv as select array_agg(x order by x using >, x+1 using < nulls first) from generate_series(1,3) x; select pg_get_viewdef('vv'); drop view vv;
-- functions side by side
select * from rows from(generate_series(1,3), unnest(array['a','b'])) with ordinality as t(n, s, o);
select * from unnest(array[1,2], array['x','y','z']) as u(a, b);
select * from rows from(json_to_record('{"a":1,"b":"x"}') as (a int, b text), generate_series(1,2)) as r(a, b, g);
select t.i, f.* from generate_series(1,2) t(i), rows from(generate_series(1,t.i), generate_series(5,6)) f;
create view rf as select * from rows from(generate_series(1,3), unnest(array['a','b'])) with ordinality as t(n, s, o);
select pg_get_viewdef('rf'); select * from rf; drop view rf;
select * from (values (1,2),(1,3)) v(a,b) group by 1,2 order by 1,2;
-- joins without parentheses
select * from (values (1),(2)) a(x) left join (values (2),(3)) b(y) join (values (3),(2)) c(z) on y = z on x = y order by 1;
-- a condition that is not lost
create table emp1(id serial primary key not null, code int); create unique index on emp1(code); insert into emp1 values (1,1),(2,2);
select 1 from emp1 full join (select emp1 t2 from emp1 t2 join emp1 t3 on t2.id = t3.id where false) s on true where false;
select count(*) from emp1 full join (select t2.id from emp1 t2 join emp1 t3 on t2.id = t3.id where t2.code > 1) s on true where s.id is not null;
drop table emp1;
-- equal is not the same
create type t_rec as (x numeric); create table pdt(id int, a t_rec); insert into pdt values (1,row(1.00)),(2,row(1.0));
select * from (select id, a, count(*) over (partition by a) as cnt from pdt) s where a *= row(1.0)::t_rec;
select * from (select distinct on (a) id, a from pdt order by a, id) s where a *= row(1.0)::t_rec;
select * from (select a from pdt intersect select a from pdt) s where a *= row(1.0)::t_rec;
select a, count(*) from pdt group by a having a *= row(1.0)::t_rec;
select a *= row(1.0)::t_rec, a *<> row(1.0)::t_rec, a *< row(1.0)::t_rec, a *>= row(1.0)::t_rec from pdt order by id;
drop table pdt; drop type t_rec;
create type n1 as (x numeric);
with v(x) as (values (1.0),(1.00),(-5),(0),(0.0001),(123456789.123),('NaN'),('Infinity'),('-Infinity'),(1e300),(1e-90),(0.00)) select a.x, b.x, row(a.x)::n1 *< row(b.x)::n1 from v a, v b where not row(a.x)::n1 *= row(b.x)::n1 order by a.x::text, b.x::text;
drop type n1;
