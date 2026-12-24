-- results that go out as they come, or wait on disk; and what works on them
set work_mem = '64kB';
create table st (id int primary key, a int, t text);
insert into st select i, i * 7919 % 1000, repeat('x', i % 50) || i from generate_series(1, 5000) i;
analyze st;
begin;
declare c scroll cursor for select id, t from st order by id;
fetch 2 from c;
move 3000 in c;
fetch 2 from c;
fetch backward 3 from c;
fetch absolute 4999 from c;
fetch 5 from c;
fetch last from c;
fetch first from c;
fetch absolute -10 from c;
fetch relative -4000 from c;
move backward all in c;
fetch next from c;
close c;
commit;
declare h cursor with hold for select id from st order by a, id;
fetch 3 from h;
move 4000 in h;
fetch 3 from h;
close h;
-- INTERSECT and EXCEPT, in memory and on disk
select count(*), sum(x) from (select a x from st intersect select id from st) s;
select count(*), sum(x) from (select a x from st intersect all select id % 300 from st) s;
select count(*), sum(x) from (select a x from st except select id from st where id < 500) s;
select count(*), sum(x) from (select a x from st except all select id from st) s;
select count(*), sum(length(t)) from (select id, t from st except select id, t from st where id % 3 = 0) s;
select count(*), sum(length(t)) from (select id % 2000, t from st intersect all select id, t from st) s;
select x, y from (values (1, null), (1, null), (2, 'a')) v(x, y) except all values (1, null) order by 1;
select x, y from (values (1, null), (1, null), (2, 'a')) v(x, y) intersect values (1, null) order by 1;
-- recursion over more rows than work_mem
with recursive r(n, id, t) as (select 1, id, t from st union all select n + 1, id, t from r where n < 4) select n, count(*), sum(length(t)) from r group by n order by n;
with recursive r(n, x) as (select 1, a from st union select n + 1, (x * 2) % 1000 from r where n < 5) select n, count(*) from r group by n order by n;
with recursive r(n) as (select 1 union all select n + 1 from r for update) select * from r;
with recursive r(n) as (select 1 union all select n + 1 from r) select n from r limit 5;
-- aggregates that sort their input
select md5(string_agg(t, ',' order by t collate "C" desc)), count(distinct t), sum(distinct a) from st;
select a % 3, count(distinct a), md5(array_agg(id order by t collate "C")::text) from st group by 1 order by 1;
-- windows on disk
select id, s, l, c from (select id, sum(a) over (order by t collate "C", id) s, lag(t, 2000) over (order by id) l, count(*) over (partition by a % 7 order by id rows between 3000 preceding and 1 following) c from st) x where id % 1111 = 0 order by id;
-- INSERT ... SELECT
create table st2 (like st including all);
insert into st2 select id + 5000, a, t from st;
insert into st2 select * from st2 where id > 9990 returning id;
insert into st2 select id, a, t from st where id < 4 returning *;
insert into st2 select id * 10, id, t from st2 on conflict do nothing;
select count(*), sum(id), sum(a) from st2;
insert into st2 select id + 100000, 1 / (id - 4000), t from st;
select count(*) from st2;
create table st3 (id int, a int) partition by hash (a);
create table st3a partition of st3 for values with (modulus 2, remainder 0);
create table st3b partition of st3 for values with (modulus 2, remainder 1);
insert into st3 select id, a from st;
select (select count(*) from st3a) > 0, (select count(*) from st3b) > 0, count(*), sum(id) from st3;
create table st4 as select * from st;
select count(*), md5(string_agg(t, '' order by id)) from st4;
-- errors in the middle of a result
select 10 / (id - 3) from st order by id;
begin;
select 10 / (id - 3) from st order by id;
select 1;
rollback;
copy (select id, 10 / (3 - id) from st where id < 6 order by id) to stdout;
copy (select id, t from st where id < 4 order by id) to stdout with (format csv, header);
copy (select a from st3 where id < 5 order by id) to stdout;
copy st2 (id, a) from stdin;
1	x
\.
drop table st, st2, st3, st4;
