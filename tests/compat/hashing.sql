-- values that are equal but do not look the same meet in hash tables, and
-- scans leave out only what nobody reads
create type hcolor as enum ('red', 'green', 'blue');
create table h1 (id int, n numeric, f float8, i interval, z timetz, b varbit, j jsonb, a numeric[], e hcolor, t text, y bytea, d date);
insert into h1 values
 (1, 1.0, 0, '1 day', '10:00+02', '101', '{"a": 1.0}', '{1.0,2}', 'red', 'x', '\x01', '2000-01-01'),
 (2, 1.00, '-0', '24 hours', '10:00+02', '101', '{"a": 1.00}', '{1.00,2.0}', 'red', 'x', '\x01', '2000-01-01'),
 (3, 1, 'NaN', '1 mon', '09:00+01', '1010', '[1]', '{1,null}', 'blue', 'X', '\x0100', 'infinity'),
 (4, 'NaN', 'NaN', '30 days', '10:00+02', '1', '[1.0]', '{1,null}', 'green', '', '', '-infinity'),
 (5, 100, 1e2, '720 hours', null, null, 'null', '{}', null, null, null, null),
 (6, 1e2, 100.0, '-1 day', '08:00+00', '', '"a"', '{}', 'blue', 'a', '\x', '2000-01-01'),
 (7, null, null, null, null, null, null, null, null, null, null, null),
 (8, 0.10, 0.1, '0', '23:59:59+00', '0', 'true', '{0.1}', 'red', 'é', '\xff', '1999-12-31'),
 (9, 0.1, 0.1::float4, '0 days', '23:59:59+00', '00', 'true', '{0.10}', 'red', 'é', '\xff', '1999-12-31');
analyze h1;
set enable_sort = off; set enable_mergejoin = off; set enable_nestloop = off;
select min(id), count(*) from h1 group by n order by 1;
select min(id), count(*) from h1 group by f order by 1;
select min(id), count(*) from h1 group by i order by 1;
select min(id), count(*) from h1 group by z order by 1;
select min(id), count(*) from h1 group by b order by 1;
select min(id), count(*) from h1 group by j order by 1;
select min(id), count(*) from h1 group by a order by 1;
select min(id), count(*) from h1 group by e order by 1;
select min(id), count(*) from h1 group by t order by 1;
select min(id), count(*) from h1 group by y, d order by 1;
select x.id, y.id from h1 x join h1 y on x.n = y.n order by 1, 2;
select x.id, y.id from h1 x join h1 y on x.f = y.f order by 1, 2;
select x.id, y.id from h1 x join h1 y on x.i = y.i and x.id <> y.id order by 1, 2;
select x.id, y.id from h1 x left join h1 y on x.z = y.z and x.t < y.t order by 1, 2;
select x.id, y.id from h1 x full join h1 y on x.j = y.j and x.a = y.a order by 1, 2;
select x.id, y.id from h1 x join h1 y on x.n::int8 = y.id where x.n <> 'NaN' order by 1, 2;
select x.id, y.id from h1 x join h1 y on x.id + 1 = y.id * 2 order by 1, 2;
select x.id, y.id from h1 x join h1 y on (x.n, x.e) = (y.n, y.e) order by 1, 2;
select id from h1 x where n in (select n + 0.00 from h1 where id < 5) order by 1;
select id from h1 x where exists (select from h1 y where y.b = x.b and y.id > 1) order by 1;
select id from h1 x where not exists (select from h1 y where y.y = x.y and y.id <> x.id) order by 1;
select count(*) from (select n, f from h1 union select f::numeric, n::float8 from h1) s;
select count(*) from (select row(n, i) from h1 intersect select row(n, i) from h1 where id > 1) s;
-- which columns are read
select count(*) from h1;
select count(*) from h1 where t is not null and d < 'infinity';
select (select max(y.t) from h1 y where y.id < x.id) from h1 x where x.f > 0 order by x.id;
select x from h1 x where id in (1, 5) order by id;
select x.t from h1 x, lateral (select x.n + y.id as s from h1 y where y.id = x.id) l where l.s > 2 order by 1;
select sum(id) over (partition by t), t from h1 order by id;
with w as (select * from h1) select t, count(e) from w group by t order by t;
update h1 set t = t || 'z' where n = 1 returning id, t, j;
delete from h1 using h1 y where h1.id = y.id + 1 and y.t = 'xz' returning h1;
select id, t from h1 where f = 100 for update;
drop table h1; drop type hcolor;
-- ranges
create table h2 (id int, r int4range, n numrange, m nummultirange);
insert into h2 values (1, '[1,5]', '[1.0,2.5)', '{[1,2),[3,4]}'), (2, '[1,6)', '[1.00,2.50)', '{[1.0,2.0),[3,4.0]}'), (3, 'empty', '[1,2.5]', '{}'),
 (4, '(5,5)', '(,1)', '{(,1)}'), (5, '(,)', '(,1.0)', '{(,1.0)}'), (6, null, null, null);
analyze h2;
select min(id), count(*) from h2 group by r order by 1;
select min(id), count(*) from h2 group by n order by 1;
select min(id), count(*) from h2 group by m order by 1;
select x.id, y.id from h2 x join h2 y on x.n = y.n order by 1, 2;
select x.id, y.id from h2 x join h2 y on x.m = y.m and x.r = y.r order by 1, 2;
drop table h2;
