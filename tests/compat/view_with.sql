-- pg_get_viewdef: WITH, and set operations inside other queries
create table t (a int, b text);
create table u (a int, c numeric);
insert into t values (1, 'x'), (2, 'y'), (3, null);
insert into u values (1, 1.5), (3, 2.5);

create view s1 as select (select a from t where t.a = x.a union select x.a) from t x;
create view s2 as select * from (select 1 as a union select 2::bigint) s where a = 2;
create view s3 as select 1 as a, 'x' as b union all select null, null;
create view s4 as select a from t where exists (select 1 from t y where y.a = t.a except select 2 where t.a > 3 order by 1);
create view s5 as select * from (values (1), (2.5)) v(x) union select 3;
create view s6 as select * from (select null as z union select 1) q where z > 0;
create view s7 as select 'a' as l union (select 'b' union all select null) union select 'c'::varchar;
create view s8 as select '1' as n union select 2 order by 1;
create view s9 as (select a from t order by a limit 1) union all (select a from u order by a desc limit 1);
create view s10 as select x.a, y.n from t x, lateral (select x.a + 1 as n union all select u.a from u where u.a = x.a) y;

create view w1 as with q as (select a, b from t where a > 1) select * from q;
create view w2 as with q (x) as (select a, b from t), r as materialized (select x from q), s (p, q) as not materialized (select 1, 'z') select q.x, r.x as y, s.* from q, r, s where q.x = r.x;
create view w3 as with recursive n (i) as (select 1 union all select i + 1 from n where i < 5) select i, i * 2 as d from n order by i;
create view w4 as with recursive b as (select x from c), c as (select 1 as x union all select x + 1 from c where x < 3), "A a" as (select * from b) select "A a".x, c.x as y from "A a", c;
create view w5 as select a, (with q as (select u.c from u where u.a = t.a) select c from q) as c from t;
create view w6 as with q as (select 1 as a) (select a from q union select a from t) order by 1 limit 3;
create view w7 as with t as (select a from t where a < 3) select t.a, z.b from t join public.t z on z.a = t.a;
create view w8 as with q as (with r as (select a from u) select a + 1 as n from r) select * from q where n in (with q as (select 2 as n) select n from q);
create view w9 as select * from (with q as (select a from t) select a from q z(k) join t on k = a) s, u;
create view w10 as with q as (select count(*) as n, max(a) as m from t) select n, m, (select max(c) from u where u.a = q.m) from q;
create view w11 as (with q as (select 1 as a) select a from q) union all select a from t union (with q as (select 7 as a) select a from q);
create view w12 as with q as (values (1, 'a'), (2, 'b')) select column1 as i, column2 as s from q;
create view w13 as with q as (select a, b from t) select q.a, r.a as ra, q.b from q join q r using (b) where q.a = r.a;
create view w14 as with recursive n as (select 1 as i, null as p union all select i + 1, 'r' || i::text from n where i < 3) select * from n;
create view w15 as with q as (select a, null as z, 'l' as l from t) select * from q where z is null and l = 'l';
create view w16 as with u as (select 5 as a), v as (select * from u) select v.a, (select count(*) from public.u) as n from v;
create view w17 as with q as (select t.a, row_number() over w as rn from t window w as (order by t.a)) select a from q where rn = 1;
create view w18 as with q as (select a from t) select (select array_agg(q.a order by q.a) from q) as l, exists (select 1 from q where q.a > x.a) as e from t x;
create view w19 as with recursive q as (select a from t union select u.a + 10 from u join q on q.a = u.a) select * from q;
create view w20 (one, two) as with q as (select 1 as a, 2 as b) select a, b from q;
create materialized view w21 as with q as (select a from t) select sum(a) as s from q;
create view w22 as with q as (select a, b from t) select distinct on (b) a, b from q order by b, a desc;
create view w23 as with q as (select a from t) select a from q group by a having count(*) > 0;

select relname, pg_get_viewdef(oid) from pg_class where relname ~ '^[sw][0-9]+$' order by left(relname, 1), length(relname), relname;
select relname, pg_get_viewdef(oid, true) from pg_class where relname ~ '^[sw][0-9]+$' order by left(relname, 1), length(relname), relname;
select * from s1 order by 1; select * from s2; select * from s7 order by 1; select * from s8; select * from s9; select * from s10 order by 1, 2;
select * from w1 order by 1; select * from w2 order by 1; select * from w3; select * from w4 order by 1, 2; select * from w5 order by 1; select * from w6; select * from w7 order by 1;
select * from w8; select * from w9 order by 1, 2, 3; select * from w10; select * from w11 order by 1; select * from w12; select * from w13 order by 1; select * from w14; select * from w15 order by 1;
select * from w16; select * from w17; select * from w18; select * from w19 order by 1; select * from w20; select * from w21; select * from w22; select * from w23 order by 1;
\d+ w3
select definition from pg_views where viewname = 'w2';

-- what the definition says makes the same view
do $$
declare r record; x text; y text;
begin
  for r in select relname, pg_get_viewdef(oid) as d from pg_class where relkind = 'v' and relname ~ '^[sw][0-9]+$' order by 1 loop
    execute 'create view copy (' || (select string_agg(quote_ident(attname), ', ' order by attnum) from pg_attribute where attrelid = r.relname::regclass) || ') as ' || r.d;
    y := pg_get_viewdef('copy'::regclass);
    if r.d <> y then raise notice '%: % %', r.relname, r.d, y; end if;
    execute 'select coalesce(string_agg(v::text, '';'' order by v::text), '''') from ' || r.relname || ' v' into x;
    execute 'select coalesce(string_agg(v::text, '';'' order by v::text), '''') from copy v' into y;
    if x <> y then raise notice '%: % %', r.relname, x, y; end if;
    drop view copy;
  end loop;
end $$;

-- the tables change
alter table t rename column a to id;
alter table u add column b text;
alter table u rename column c to id;
select relname, pg_get_viewdef(oid) from pg_class where relname ~ '^w([1-9]|1[0-9]|2[0-3])$' order by length(relname), relname;
select * from w5 order by 1; select * from w7 order by 1; select * from w9 order by 1, 2, 3; select * from w13 order by 1; select * from w19 order by 1;
alter table t rename to t2;
alter table u drop column id;
select pg_get_viewdef('w7'::regclass), pg_get_viewdef('w16'::regclass);
drop table t2, u cascade;
drop view s2, s3, s5, s6, s7, s8, w3, w4, w12, w14, w20;

-- CREATE RECURSIVE VIEW
create recursive view nums (n) as values (1) union all select n + 1 from nums where n < 5;
select * from nums;
\d+ nums
create or replace recursive view nums (n) as values (1) union all select n + 1 from nums where n < 3 -- fewer
;
select * from nums;
create or replace recursive view nums (n, m) as select 1, 2 union all select n + 1, m * 2 from nums where n < 3;
table nums;
create or replace recursive view nums (n) as select 1;
create temp recursive view "T n" ("a b", c) as select 1, 'x'::text union select "a b" + 1, c || 'y' from "T n" where "a b" < 3;
select * from "T n" order by 1;
select pg_get_viewdef('"T n"'::regclass);
create schema sv;
create recursive view sv.r (i) with (security_barrier) as select 1 union all select i + 1 from r where i < 2;
select * from sv.r;
select pg_get_viewdef('sv.r'::regclass), (select reloptions from pg_class where oid = 'sv.r'::regclass);
create recursive view one (i) as select 1;
select * from one;
create recursive view bad as select 1;
create recursive view bad (i, j) as select 1;
create recursive view bad (i) as select 1, 2;
create recursive view bad (i) as select 1 union all select i + 1 from bad where i < 3 with check option;
create recursive view bad (i) as select 1 union all select i + 1 from bad where i < 3 with local check option;
create recursive view bad2 (i) with (check_option = local) as select 1;
create recursive view bad (i) as select i from bad;
create recursive view bad (i) as select x from nowhere;
create recursive table bad (i int);
insert into nums values (1);
drop view nums, "T n", one, bad;
drop schema sv cascade;

-- WITH queries that nothing reads, names beside them, and set operations of queries with WITH
create table t (a int, b text);
create table u (a int);
insert into t values (1, 'x'), (2, 'y');
insert into u values (7);
with q as (select nosuch) select 1;
with q as (select 1), r (x, y) as (select 2) select 1;
with recursive q as (select 1 as a union all select nosuch from q) select 1;
with q as (select 1 / 0) select 1;
with q as (select a from t), r as (select nosuch from q) select 1;
create view n1 as with q as (select * from t) select 1 as one;
alter table t rename column b to c;
alter table t add column d int;
select pg_get_viewdef('n1'::regclass);
create view n2 as with u as (select 5 as a) select (select a from public.u) as p, a from u;
select * from n2;
alter table t rename to t2;
alter table u rename to t;
select * from n2;
select pg_get_viewdef('n2'::regclass);
create view n3 as with x as (select 1 as a) select x.a, t.a as b from x, t;
alter table t rename to x;
select * from n3;
create table t3 (a int);
insert into t3 values (4);
create view n4 as select t2.a, t9.a as b, z.a as c from t2, t3 t9, lateral (select t2.a from t3 t2) z;
alter table t2 rename to t9;
select * from n4 order by 1;
alter table t9 rename to t2;
drop table t3 cascade;
select 1 as a union (with q as (select 7 as a) select a from q) order by 1;
(with q as (select 1 as a) select a from q) except (with q as (select 7 as a) select a from q);
create function fn() returns setof int language sql begin atomic with x as (select 1 as a) select a from x union all select a from public.x; end;
alter table x rename to y;
select * from fn();
select pg_get_functiondef('fn'::regproc);
alter table y rename column a to z;
select * from fn();
create role with_reader;
grant select on y to with_reader;
set role with_reader;
with q as (select * from t2) select 1;
with y as (select 1 as z) select y.z, p.z from y, public.y p;
with y as (select 1 as z) select y.z from y;
with t2 as (select 1 as z) select t2.a from public.t2;
reset role;
drop function fn();
drop table t2, y cascade;
drop role with_reader;

-- functions depend on what their WITH queries read
create table t (a int);
create table u (a int);
insert into t values (3);
create function fd() returns int language sql begin atomic with q as (select max(a) as m from t), r as (select a from u) select m from q; end;
alter table t rename column a to b;
alter table u rename column a to b;
select fd();
select pg_get_functiondef('fd'::regproc);
drop table t;
drop table u;
alter table u drop column b;
drop function fd();
drop table t, u;
