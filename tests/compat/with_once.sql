-- WITH queries run once: what is read twice is the same both times
create sequence sq;
create table t (a int, b text);
insert into t select g, 'v' || g from generate_series(1, 6) g;
create function note(x int) returns int language plpgsql volatile as $$ begin raise notice 'note %', x; return x; end $$;
create function said(x int) returns int language plpgsql stable as $$ begin raise notice 'said %', x; return x; end $$;

select count(*) from (with q1 (x) as (select random() from generate_series(1, 5)) select * from q1 union select * from q1) ss;
with q as (select nextval('sq') as n from generate_series(1, 3)) select x.n, y.n from q x join q y using (n) order by 1;
select last_value from sq;
with q as (select nextval('sq') as n) select (select n from q) = (select n from q) as same;
select last_value from sq;
with q as (select nextval('sq') as n) select 1 as one;
select last_value from sq;
with q as not materialized (select nextval('sq') as n) select a.n = b.n as same from q a, q b;
select last_value from sq;
with q as (select note(a) as n from t where a < 4) select x.n, y.n from q x, q y where x.n < y.n order by 1, 2;
with q as (select note(1) as n) select n from q;
with q as (select said(a) as n from t where a < 3) select n from q order by n;
with q as materialized (select said(a) as n from t where a < 3) select n from q where n = 1;
with q as (select a from t) select (select count(*) from q), (select max(a) from q where q.a < x.a) from q x order by 1, 2;
with q as materialized (select a from t) select x.a, (with r as (select a + x.a as s from q) select sum(y.s) - sum(z.s) from r y, r z) as d from t x order by 1;
select x.a, (with q as (select x.a * 10 + random() * 0 as s) select y.s = z.s and y.s::int = x.a * 10 from q y, q z) as own from t x order by 1;
select x.a, s.* from t x, lateral (with q as materialized (select x.a + g as s from generate_series(1, 2) g) select sum(q.s), count(*) filter (where q.s > 4) from q) s order by 1;
select x.a, (select string_agg(q1.n::text, ',' order by q1.n) from (with q as (select g * x.a as n from generate_series(1, 3) g) select u.n from q u join q v using (n)) q1) from t x order by 1;

-- as much as is read
with recursive r (n) as (select 1 union all select n + 1 from r) select n from r limit 5;
with recursive r (n) as (select 1 union all select n + 1 from r) select a.n, b.n as m from (select n from r limit 2) a, (select n from r limit 3) b order by 1, 2;
with recursive r (n) as (select 1 union all select n + 1 from r), s as (select n * 2 as m from r limit 4) select sum(x.m), sum(y.m) from s x, s y;
with recursive r (n) as (select 1 union all select n + 1 from r where n < 4) select a, (select sum(n) from r where n <= a) from t order by 1;
with recursive r (n) as (select 1 union all select n + 1 from r where n < 4) select x.n, y.n from r x join r y on y.n = x.n + 1 order by 1;
with recursive r (n, l) as (select a, b from t where a = 1 union all (with q as (select * from r) select t.a, q.l || t.b from q join t on t.a = q.n + 1 where not exists (select 1 from q z where z.n > 4))) select * from r order by 1;

-- where the names of a WITH query are looked for
select (with q as (select x.a) select (select max(q.a) from q, t x) from t y limit 1) from t x order by 1;
select 1 from t x where exists (with q as (select 1 as one) select * from q, t y where q.one = x.a and y.a = x.a);
with q as (select y.a) select * from q, t y;
select (with q as (select y.a) select (select a from q) from t y limit 1) from t;
with q as (select a from t for update) select * from q order by 1 limit 2;
with q (z) as (select a from t) select z from q group by z having z > 5;
with q as (select 1 as a, 2 as b) select q from q;
with q as (select 1 as a), r as (select a + 1 as a from q), s as (select q.a + r.a as a from q, r) select q.a, r.a, s.a from q, r, s;
with q as (select 1 as a), q2 as (with q as (select 2 as a) select a from q) select q.a, q2.a from q, q2;
with q as (select a from t) select * from t where a in (select a from q where a > 3) and a not in (select a from q where a > 5) order by a;
prepare p (int) as with q as (select a, random() as r from t where a <= $1) select count(*) from q x join q y on x.a = y.a and x.r = y.r;
execute p (3); execute p (5);
begin;
declare c cursor for with q as (select a, random() as r from t) select x.a, x.r = y.r as same from q x join q y using (a) order by 1;
fetch 2 from c; fetch 2 from c;
commit;
create view v as with q as (select a, random() as r from t) select x.a, x.r - y.r as d from q x join q y using (a);
select * from v order by 1;
create table made as with q as (select a, random() as r from t) select x.a, x.r - y.r as d from q x join q y using (a);
select * from made order by 1;

-- in statements that change data
create table log (id int, n bigint, m bigint);
with q as (select nextval('sq') as n) insert into log select 1, x.n, y.n from q x, q y;
with q as (select nextval('sq') as n) update log set n = (select n from q), m = (select n from q) where id = 1;
select id, n = m as same from log;
select last_value from sq;
with q as (select nextval('sq') as n), d as (insert into log select 2, n, n from q returning n) select q.n = d.n as same from q, d;
with q as (select id, random() as r from log) delete from log using q x, q y where log.id = x.id and x.id = y.id and x.r = y.r and x.id = 1 returning log.id;
with q as (select 3 as id, nextval('sq') as n) merge into log using (select a.id, a.n, b.n as m from q a, q b) s on log.id = s.id when not matched then insert values (s.id, s.n, s.m);
select id, n = m as same from log order by 1;
select last_value from sq;

explain (costs off) with q as (select a from t) select * from q where a = 1;
explain (costs off) with q as materialized (select a from t) select * from q where a = 1;
explain (costs off) with q as (select a from t where a > 2) select * from q x, q y where x.a = y.a;
explain (costs off) with q as not materialized (select a from t where a > 2) select * from q x, q y where x.a = y.a;
explain (costs off) with q as (select random() as r) select * from q;
explain (costs off) with q as (select a from t), r as (select a from q) select * from r x, r y;
explain (costs off) with recursive r (n) as (select 1 union all select n + 1 from r where n < 4) select * from r;
explain (costs off, verbose) with q as (select a, b from t) select x.a, (select count(*) from q) from q x;
explain (costs off) select * from (with q as materialized (select a from t) select a from q) s where a = 1;
explain (costs off) select a, (with q as materialized (select x.a as z) select z from q) from t x;
drop view v;
drop table t, made, log;
drop sequence sq;
drop function note(int), said(int);
