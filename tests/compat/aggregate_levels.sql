-- Which query an aggregate belongs to: the lowest one that a column in its
-- arguments is from, also a column inside a subquery there
create table lo (id int primary key, x int, g int);
create table li (id int primary key, y int);
create table le (z int);
insert into lo select k, k * 7 % 10, k % 3 from generate_series(1, 9) k;
insert into li select k, k * 10 from generate_series(1, 9) k;
analyze lo; analyze li;

select (select max((select i.y from li i where i.id = o.id))) from lo o;
select (select max((select i.y from li i where i.id = o.x))), count(*) from lo o;
select g, (select max((select i.y from li i where i.id = o.id))) from lo o group by g order by g;
select (select sum((select o.x + i.y from li i where i.id = 2))) from lo o;
select (select sum((select o.x + i.y from li i where i.id = l.id)) from li l) s from lo o order by s;
select id, (select sum((select o.x + 1)) from li l) from lo o;
select id, (select sum(l.y + (select o.x)) from li l) from lo o order by id;
select id, (select count(*) filter (where exists (select from li where li.id = o.id and li.y > l.y)) from li l) from lo o order by id;
select (select string_agg((select i.y::text from li i where i.id = o.id), ',' order by (select -o.id))) from lo o;
select (select count(*) filter (where (select o.x > 4))) from lo o;
select (select count((select o))) from lo o;
select (select max((select o.x from li limit 1) + (select o.id))) from lo o;
select (select max(array(select o.x union all select i.y from li i where i.id < 3))) from lo o;
select (select bool_or(o.x in (select id from li where id > o.g))) from lo o;
select (select bool_or(o.x > all (select id from li where id < o.g))) from lo o;
select (select max((select tableoid::regclass::text from li where li.id = o.id))) from lo o;
select (select max((select o.tableoid::regclass::text))) from lo o;

-- columns in FROM, WITH, set operations and values of the subquery
select (select max((select s.v from (select o.x + 1 as v) s))) from lo o;
select (select max((select v from lateral (values (o.x), (o.id)) s(v) order by v limit 1))) from lo o;
select (select max((select k from generate_series(o.x, o.x + 2) k order by k desc limit 1))) from lo o;
select (select max((with q as (select o.x * 2 as v) select v from q))) from lo o;
select (select max((select o.x union select o.x))) from lo o;
select (select max((select i.y from li i join li j on i.id = j.id and j.id = o.id))) from lo o;
select (select max((select x from li where li.id = lo.id))) from lo;

-- more than two levels
select (select (select max((select o.x + m.id)) from li n where n.id < 3) from li m where m.id = 1) from lo o order by 1;
select (select (select max((select o.x)) from li n) from li m where m.id = 1) from lo o;
select (select count(*) from li m where m.id > (select min((select o.id)) from li)) from lo o;
select (select (select sum((select m.id from (values (1)) v)) from le) from li m) from lo o where o.id < 3;
select g, (select (select sum((select o.id)) || '-' || count((select m.y))) from li m) from lo o group by g order by g;

-- aggregates inside the arguments
select (select sum(l.y + max(o.x)) from li l) from lo o;
select (select sum((select max(o.x) + l.y)) from li l) from lo o;
select g, (select max(l.y - (select count(o.id))) from li l) from lo o group by g order by g;
select (select max((select sum(i.y) from li i where i.id <= o.id))) from lo o;
select (select sum((select sum(i.y + o.x) from li i))) from lo o;
select id, (select sum(x) from (select o.x) s) from lo o order by id;
select (select grouping(g)) from lo group by rollup (g) order by 1;
select (select percentile_disc(0.5) within group (order by (select i.y from li i where i.id = o.id))) from lo o;
select g, (select percentile_disc((select g / 4.0)) within group (order by (select o.id))) from lo o group by g order by g;

-- no rows
select (select max((select o.z))) from le o;
select (select count((select o.z)) from li) from le o;

-- where they can be
select id from lo o where (select count((select o.id)) from li) > 0;
select g from lo o group by g having (select sum((select o.id))) > 14 order by g;
select g from lo o group by g order by (select -max((select o.id)));
select g, (select max((select o.id))) + max(x) from lo o group by g order by 2;
select sum((select max((select o.id)))) over () from lo o;
select distinct (select max((select o.x)) from li) from lo o;
insert into le select (select max((select o.x))) from lo o returning z;
update le set z = (select sum((select lo.x)) from lo) returning z;
delete from le where z > (select max((select le.z)) from lo) returning z;
create view lv as select g, (select max((select i.y from li i where i.id = o.id))) as m, (select sum((select o.x + i.y from li i where i.id = l.id)) from li l) as s from lo o group by g, x;
select pg_get_viewdef('lv');
select * from lv order by g, m;
create view lw as select g, (select sum(l.y + max(o.x)) from li l) as s, (select max(l.y - (select count(o.id))) filter (where l.y > min(o.x)) from li l) as m from lo o group by g;
select pg_get_viewdef('lw');
select * from lw order by g;
create function lf(int) returns bigint language sql as 'select (select sum((select o.x + $1))) from lo o';
select lf(1), lf(100);
do $$ declare m int := 5; r int; begin select (select max((select o.x + m))) into r from lo o; raise notice '%', r; end $$;
prepare lp(int) as select (select max((select o.x + $1))) from lo o;
execute lp(1);
explain (costs off) select (select max((select i.y from li i where i.id = o.id))) from lo o;

-- errors
select max((select max(o.x))) from lo o;
select (select max((select max(o.x)))) from lo o;
select (select max(o.x + max(o.x))) from lo o;
select (select sum(o.x) filter (where count(o.id) > 1)) from lo o;
select (select sum(o.x) filter (where (select count(o.id) > 1))) from lo o;
select sum(x) filter (where (select count(o.id) > 1)) from lo o;
select avg((select avg(a.id order by (select avg(o.x) from li)) from li a)) from lo o;
select o.id, (select max((select o.x))) from lo o;
select (select max((select i.y from li i where i.id = o.id))), o.x from lo o;
select id from lo o where (select max((select o.x))) > 1;
select 1 from lo o group by (select max((select o.x)));
select id, (with c as (select 1) select count((select o.x from c))) from lo o;
select (with c as (select 1 as a) select max((select o.x + a from c)) from li) from lo o;
select (select percentile_disc((select l.id / 9.0)) within group (order by (select o.x)) from li l) from lo o;
select (select percentile_disc((select max(o.x) / 9.0)) within group (order by (select o.x)) from li l) from lo o;
select (select max((select o.nope))) from lo o;
drop view lv, lw; drop function lf; drop table lo, li, le;
