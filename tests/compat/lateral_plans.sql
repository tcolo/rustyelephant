-- LATERAL items in the join order, with conditions inside them and Memoize;
-- subqueries without FROM, OFFSET 0, full joins with constants, anti-joins
-- and what an OR over two tables says of each
create table lpa (id int primary key, g int not null, v int);
create table lpb (id int primary key, a int, v int);
create index on lpb (a);
insert into lpa select i, i % 10, i % 50 from generate_series(1, 1000) i;
insert into lpb select i, i % 1000 + 1, i % 7 from generate_series(1, 5000) i;
analyze lpa;
analyze lpb;
explain (costs off) select * from lpa a, lateral (select b.v from lpb b where b.a = a.id) s where a.id < 5;
explain (costs off) select * from lpa a left join lateral (select b.id, b.v from lpb b where b.a = a.id order by b.id desc limit 2) s on true where a.id < 5;
explain (costs off) select count(*) from lpa a, lateral generate_series(1, a.g) x;
explain (costs off) select * from lpa a join lpb b on b.a = a.id, lateral (select a.v + b.v as s offset 0) x where a.id = 7;
explain (costs off) select * from lpa t1 left join lpa t2 on true left join lateral (select * from generate_series(t2.g, 3)) s on t2.id = 1 where t1.id < 3;
explain (costs off) select * from (select 5 as x) c join lpa a on a.id = c.x;
explain (costs off) select * from (values (5, 7)) c(x, y) join lpa a on a.id = c.x join lpb b on b.id = c.y;
explain (costs off) select * from lpa a full join lpb b on a.id = b.id where coalesce(a.id, b.id) = 42;
explain (costs off) select * from lpa a full join lpb b using (id) where id = 42;
explain (costs off) select a.id from lpa a left join lpa b on a.v = b.id where b.g is null;
explain (costs off) select 1 from lpa group by ();
explain (costs off) select a.id, case when false then b.v end from lpa a left join lpb b on a.id = b.id where a.id < 9;
select a.id, s.* from lpa a left join lateral (select b.id, b.v from lpb b where b.a = a.id order by b.id desc limit 2) s on true where a.id < 4 order by 1, 2;
select count(*), sum(x) from lpa a, lateral generate_series(1, a.g) x;
select t1.id, t2.id, s from lpa t1 left join lpa t2 on t2.id < 3 left join lateral (select * from generate_series(t2.g, 3) s) s on t2.id = 1 where t1.id < 3 order by 1, 2, 3;
select a.id from lpa a where a.v in (select b.v from lpb b where b.a = a.id offset 0) and a.id < 9 order by 1;
select a.id, b.id from lpa a full join lpb b on a.id = b.id where coalesce(a.id, b.id) = 4200;
select count(*) from lpa a left join lpa b on a.v = b.id where b.g is null;
select count(*) from lpa a join lpb b on (a.id = 1 and b.id = 2) or (a.id = 3 and b.a = 4);
select 1 from lpa where false group by ();
-- a chain of outer joins with a constant: the last one must not match alone
create table lpc (x int);
create table lpd (x int);
insert into lpd values (53);
select * from lpd a left join lpd b on a.x = b.x and b.x = 53 left join (lpc c left join lpd d on c.x = d.x) on b.x = c.x;
select * from lpd a left join lpc b on a.x = b.x left join lpd c on b.x = c.x where a.x = 53;
select * from lpd a left join (lpc c left join lpd d on c.x = d.x) on a.x = c.x where a.x = 53;
drop table lpa, lpb, lpc, lpd;
