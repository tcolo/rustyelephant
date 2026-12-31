-- joins and groups by partition, and Appends whose rows have an order
set enable_partitionwise_join = on;
set enable_partitionwise_aggregate = on;
set max_parallel_workers_per_gather = 0;
create table pwj1 (a int, b int, c text) partition by range (a);
create table pwj1_1 partition of pwj1 for values from (0) to (250);
create table pwj1_2 partition of pwj1 for values from (250) to (500);
create table pwj1_3 (c text, b int, a int);
alter table pwj1 attach partition pwj1_3 for values from (500) to (600);
insert into pwj1 select i, i % 25, to_char(i, 'FM0000') from generate_series(0, 599, 2) i;
create index pwj1_a on pwj1 (a);
create table pwj2 (a int, b int, c text) partition by range (b);
create table pwj2_1 partition of pwj2 for values from (0) to (250);
create table pwj2_2 partition of pwj2 for values from (250) to (500);
create table pwj2_3 partition of pwj2 for values from (500) to (600);
insert into pwj2 select i % 25, i, to_char(i, 'FM0000') from generate_series(0, 599, 3) i;
create index pwj2_b on pwj2 (b);
analyze pwj1, pwj2;

explain (costs off) select t1.a, t2.b from pwj1 t1 join pwj2 t2 on t1.a = t2.b where t1.b = 0 order by t1.a;
select t1.a, t2.b, t1.tableoid::regclass, t2.tableoid::regclass from pwj1 t1 join pwj2 t2 on t1.a = t2.b where t1.b = 0 order by t1.a;
explain (costs off) select t1.a, t2.b from pwj1 t1 right join pwj2 t2 on t1.a = t2.b where t2.a = 0 order by t2.b;
select t1.a, t2.b, t1.tableoid::regclass, t2.tableoid::regclass from pwj1 t1 right join pwj2 t2 on t1.a = t2.b where t2.a = 0 order by t2.b;
explain (costs off) select t1.a, t2.b from (select * from pwj1 where b = 0) t1 full join (select * from pwj2 where a = 0) t2 on t1.a = t2.b order by t1.a, t2.b;
select t1.a, t2.b from (select * from pwj1 where b = 0) t1 full join (select * from pwj2 where a = 0) t2 on t1.a = t2.b order by t1.a, t2.b;
explain (costs off) select a from pwj1 t1 where not exists (select 1 from pwj2 t2 where t1.a = t2.b) and b = 0 order by a;
select a from pwj1 t1 where not exists (select 1 from pwj2 t2 where t1.a = t2.b) and b = 0 order by a;
set enable_partitionwise_aggregate = off;
explain (costs off) select count(*) from pwj1 t1 left join pwj1 t2 on t1.a = t2.a left join pwj2 t3 on t2.a = t3.b;
set enable_partitionwise_aggregate = on;
select count(*), count(t2.a), count(t3.b) from pwj1 t1 left join pwj1 t2 on t1.a = t2.a left join pwj2 t3 on t2.a = t3.b;
-- a whole row, or a partition that is not read on the nullable side: not by
-- partition
explain (costs off) select t1, t2.b from pwj1 t1 join pwj2 t2 on t1.a = t2.b where t1.b = 0;
explain (costs off) select t1.a, t2.b from pwj1 t1 left join (select * from pwj2 where b > 250) t2 on t1.a = t2.b where t1.b = 0;

-- bounds that are not the same
create table pwj3 (a int, b int) partition by range (a);
create table pwj3_1 partition of pwj3 for values from (0) to (200);
create table pwj3_2 partition of pwj3 for values from (250) to (400);
create table pwj3_d partition of pwj3 default;
insert into pwj3 select i, i % 25 from generate_series(0, 599, 5) i;
analyze pwj3;
explain (costs off) select t1.a, t3.b from pwj1 t1 join pwj3 t3 on t1.a = t3.a where t1.b = 0;
create table pwj4 (a int, b int) partition by range (a);
create table pwj4_1 partition of pwj4 for values from (100) to (240);
create table pwj4_2 partition of pwj4 for values from (300) to (450);
insert into pwj4 select i, i % 25 from generate_series(100, 239, 5) i;
insert into pwj4 select i, i % 25 from generate_series(300, 449, 5) i;
analyze pwj4;
explain (costs off) select t1.a, t4.b from pwj1 t1 join pwj4 t4 on t1.a = t4.a where t1.b = 0;
select t1.a, t4.b from pwj1 t1 join pwj4 t4 on t1.a = t4.a where t1.b = 0 order by 1;
create table pwl1 (a int, c text) partition by list (c);
create table pwl1_1 partition of pwl1 for values in ('a', 'b');
create table pwl1_2 partition of pwl1 for values in ('c', null);
create table pwl1_3 partition of pwl1 for values in ('d', 'e');
create table pwl2 (a int, c text) partition by list (c);
create table pwl2_1 partition of pwl2 for values in ('a', 'b', 'x');
create table pwl2_2 partition of pwl2 for values in ('c');
create table pwl2_3 partition of pwl2 for values in ('d', null);
insert into pwl1 select i, case when i % 11 <> 0 then chr(97 + i % 5) end from generate_series(1, 200) i;
insert into pwl2 select i, case when i % 11 <> 0 then chr(97 + i % 4) end from generate_series(1, 90) i;
analyze pwl1, pwl2;
explain (costs off) select t1.a, t2.a from pwl1 t1 left join pwl2 t2 on t1.c = t2.c and t1.a = t2.a where t1.a < 20;
select t1.c, count(*), count(t2.a) from pwl1 t1 left join pwl2 t2 on t1.c = t2.c and t1.a = t2.a group by t1.c order by t1.c;
select count(*), count(t1.a), count(t2.a) from pwl1 t1 full join pwl2 t2 on t1.c = t2.c and t1.a = t2.a;

-- groups by partition
explain (costs off) select c, sum(a), count(*) from pwl1 group by c having avg(a) > 90 order by c, sum(a);
select c, sum(a), count(*) from pwl1 group by c having avg(a) > 90 order by c, sum(a);
explain (costs off) select t1.a, count(*) from pwj1 t1 join pwj2 t2 on t1.a = t2.b group by t1.a;
select sum(a), sum(n) from (select t1.a, count(*) n from pwj1 t1 join pwj2 t2 on t1.a = t2.b group by t1.a) s;

-- the order of partitions, and of others
explain (costs off) select a, b from pwj1 order by a limit 3;
select a, b from pwj1 order by a limit 3;
explain (costs off) select a, b from pwj1 order by a desc limit 3;
select a, b from pwj1 order by a desc limit 3;
set enable_seqscan = off;
explain (costs off) select a, b from pwj1 order by a, b;
select sum(a * r) from (select a, row_number() over (order by a, b) r from pwj1) s;
reset enable_seqscan;
create table pwi (a int, b int);
create table pwi1 (c int) inherits (pwi);
create table pwi2 () inherits (pwi);
create index on pwi (a);
create index on pwi1 (a);
create index on pwi2 (a);
insert into pwi select i * 3, i from generate_series(1, 1000) i;
insert into pwi1 select i * 3 + 1, i from generate_series(1, 1000) i;
insert into pwi2 select i * 3 + 2, i from generate_series(1, 1000) i;
analyze pwi, pwi1, pwi2;
explain (costs off) select a, b from pwi order by a limit 7;
select a, b, tableoid::regclass from pwi order by a limit 7;
select a, b, tableoid::regclass from pwi order by a desc offset 400 limit 7;
drop table pwi cascade;
drop table pwj1, pwj2, pwj3, pwj4, pwl1, pwl2;
reset enable_partitionwise_join;
reset enable_partitionwise_aggregate;
reset max_parallel_workers_per_gather;
