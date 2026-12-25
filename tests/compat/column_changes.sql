-- what reads a table follows when its columns are renamed, added and dropped
create table t (i int, j int, k text);
create table u (i int, m int);
insert into t values (1, 2, 'x'), (3, 4, 'y');
insert into u values (1, 5), (4, 6);
create view a1 as select i, j from t;
create view a2 as select t.i, t.i+1 as z from t where i > 0 group by i, t.i+1 order by i;
create view a3 as select * from t join u using (i);
create view a4 as select * from t natural join u;
create view a5 as select s.i from (select i from t) s where s.i in (select i from u where u.m = s.i);
create view a6 as select x.i, x.k from t x where exists (select 1 from u where i = x.i);
create view a7(q) as select i from t union all select i from u order by 1;
create view w8 as with w as (select i from t) select i, count(*) as n from w group by i;
create view a9 as select (t).i as w, t as r from t;
create view a10 as select x.a, x.b from t x(a, b);
create view a11 as select a1.i, u.i as ui from a1 join u on a1.i = u.i;
create view a12 as select t.i from t left join u using (i);
create view a13 as select i from t join u using (i) where t.i > u.i;
create view a14 as select i as xx from t order by xx;
create view a15 as select max(i) over (partition by j order by i), i from t;
create view a16 as select distinct on (i) i, j from t order by i, j;
create view a17 as select i from t group by i having i > 1;
create function fa() returns setof int language sql begin atomic select i from t where i > 2; end;
create function fb() returns int language sql return (select max(i) from t);
create materialized view m1 as select i, k from t where j is not null;
alter table t rename column i to "New x";
select relname, pg_get_viewdef(oid) from pg_class where relname ~ '^(a[0-9]+|m1)$' order by length(relname), relname;
select pg_get_functiondef('fa'::regproc);
select * from w8 order by 1;
select * from fa();
select fb();
refresh materialized view m1;
select * from m1 order by 1;
alter table u rename column i to y;
select relname, pg_get_viewdef(oid) from pg_class where relname ~ '^(a[0-9]+|m1)$' order by length(relname), relname;
select * from a3 order by 1;
select * from a4 order by 1;
alter view a1 rename column i to v;
select pg_get_viewdef('a11'::regclass);
select * from a11;
alter materialized view m1 rename column i to v;
\d a1
\d m1
alter table t rename column j to i;
select pg_get_viewdef('a1'::regclass), pg_get_viewdef('a16'::regclass);
select * from a16;
select * from a3 order by 1;
alter table t rename column nope to z;
alter table t rename column k to i;
drop function fa(), fb();
drop table t, u cascade;

-- a new column is in nobody's way
create table t (i int, j int, k text);
create table u (i int, m int);
insert into t values (1, 2, 'x'), (3, 4, 'y');
insert into u values (1, 5), (4, 6);
create view b1 as select m from t join u on t.i = u.i;
create view b2 as select j, m from t natural join u;
create view b3 as select k from t where exists (select 1 from u where j = 2);
create view b4 as select i as q, j from t order by j;
create view b5 as select t from t;
create view b6 as select j, m from t natural left join (select m as mm, m from u) x;
create function fc() returns setof int language sql begin atomic select m from t join u on t.i = u.i; end;
alter table t add column m int default 100;
alter table u add column j int default 200;
alter table t add column t int, add column q int;
select * from b1;
select * from b2;
select * from b3;
select * from b4;
select * from b5 order by 1;
select * from b6 order by 1, 2;
select * from fc();
select pg_get_viewdef('b1'::regclass), pg_get_viewdef('b3'::regclass), pg_get_viewdef('b4'::regclass);
create or replace view b1 as select m, m as i, 7 as j from u;
select * from b1;
create view c1 as select i, k from t join b1 using (i);
create or replace view b1 as select m, m as i, 7 as j, 'z'::text as k from u;
select * from c1;

-- dropping: what is used, and what only has the name
alter table t drop column m;
alter table u drop column m;
create view c2 as select u.i from t join u on t.j = u.i;
alter table t drop column i;
create table d (a int, b int, c int);
insert into d values (1, 2, 3);
create view c3 as select x, y from d dd (z, x, y);
alter table d drop column a;
select * from c3;
alter table d drop column b;
create view c4 as select e.i from (select 1 as i) e, d;
create function fd() returns int language sql begin atomic select c from d; end;
alter table d drop column c;
select * from c4;
select fd();
drop function fd();
drop view c3;
create function fd() returns int language sql return (select max(c) from d);
alter table d drop column c cascade;
select fd();
select * from c4;

-- functions that write
create table w (id int, val text);
create function fw(a int) returns int language sql begin atomic
  insert into w (id, val) values (a, 'new');
  update w set val = val || id where id = a;
  delete from w where id < a;
  select count(*)::int from w where w.id >= a;
end;
alter table w rename column id to "Id";
alter table w rename column val to v2;
select fw(1), fw(2);
select * from w;

-- policies
create role col_reader;
create table p (id int, lvl int, owner name);
create table lv (who name, lvl int);
insert into p values (1, 1, 'col_reader'), (2, 5, 'x');
insert into lv values ('col_reader', 3);
alter table p enable row level security;
create policy one on p using (lvl <= (select max(lv.lvl) from lv where who = current_user and p.id > 0));
create policy two on p for insert with check (id > 0 and owner = current_user);
grant all on p, lv to col_reader;
alter table p rename column lvl to "Level";
alter table lv rename column lvl to n;
alter table p rename column id to pid;
alter table lv add column pid int;
select policyname, qual, with_check from pg_policies where tablename = 'p' order by 1;
set role col_reader;
select * from p;
insert into p values (0, 1, 'col_reader');
insert into p values (7, 2, 'col_reader');
select * from p;
reset role;
drop table p, lv;
drop role col_reader;

-- inheritance and partitions
create table par (a int, b int);
create table chi (c int) inherits (par);
create view pc as select par.a, chi.b, chi.c from par join chi using (a);
alter table par rename column a to z;
insert into chi values (1, 2, 3);
select * from pc;
select pg_get_viewdef('pc'::regclass);
alter table par add column c2 int;
select * from pc;
create table pt (a int, b int) partition by list (a);
create table pt1 partition of pt for values in (1);
create view pv as select pt1.b, pt.a from pt join pt1 on pt.b = pt1.b;
alter table pt rename column b to d;
insert into pt values (1, 9);
select * from pv;
select pg_get_viewdef('pv'::regclass);

-- all or nothing
begin;
alter table pt rename column a to c;
select pg_get_viewdef('pv'::regclass);
rollback;
select pg_get_viewdef('pv'::regclass);

-- which columns a view depends on
create table e1 (a int, b int);
create table e2 (a int, c int);
create view ev as select e1.a, e2.c from e1 join e2 on e1.b = e2.c;
create view eu as select b, c from e1 join e2 using (a);
create view ew as select e1 as r from e1;
select pg_describe_object(classid, objid, objsubid), pg_describe_object(refclassid, refobjid, refobjsubid), deptype from pg_depend where refobjid in ('e1'::regclass, 'e2'::regclass) and classid = 'pg_rewrite'::regclass order by 1, 2;
alter table e2 drop column a;
alter table e2 drop column a cascade;
select * from ev;

-- repeated items, and names in ORDER BY that a result column has too
create table o (a int, b int);
create view o1 as select a as b, b as a, count(*) as n from o group by o.b, o.a, o.a order by o.a, o.b, o.a desc;
select pg_get_viewdef('o1'::regclass);
create view o2 as select distinct on (o.b, o.b) b as a, a as c, sum(a) over (partition by b, b order by a, a) as s from o order by o.b;
select pg_get_viewdef('o2'::regclass);
create view o3 as select x.a from o x join o y on x.a = y.b full join o z using (b);
create view o4 as select z.a, b from (o x join o y using (a)) join (select 1::bigint as b, a from o) z using (a);
drop view o3, o4;
create view o4 as select a, z.b from (o x join (select a as c from o) y on x.a = y.c) join (select 1::bigint as b, a::bigint from o) z using (a) where a > 0;
select pg_get_viewdef('o4'::regclass);
drop table t, u, d, w, par, pt, e1, e2, o cascade;

-- joins with an alias
create table tt2 (a int, b int, c int);
create table tt3 (ax int8, b int2, c numeric);
create table tt4 (ay int, b int, q int);
create view v0 as select * from (tt2 cross join tt4) j(p,q,r,s,t,u);
create view v1a as select * from (tt2 natural join tt3) j;
create view v2a as select * from (tt2 join tt3 using (b,c) join tt4 using (b)) j;
create view v3 as select j.a, j.q from (tt2 join tt4 using (b)) j where j.ay > 0;
alter table tt2 add column d int;
alter table tt2 add column e int;
alter table tt3 rename c to d;
alter table tt3 add column c int;
alter table tt3 add column e int;
alter table tt4 rename ay to e;
alter table tt4 rename q to z;
insert into tt2 values (1,2,3,4,5); insert into tt3 values (1,2,3,4,5); insert into tt4 values (1,2,3);
drop table tt2, tt3, tt4 cascade;

-- how they are written
create table tt2 (a int, b int, c int);
create table tt3 (ax int8, b int2, c numeric);
create table tt4 (ay int, b int, q int);
insert into tt2 values (1,2,3); insert into tt3 values (1,2,3); insert into tt4 values (1,2,3);
create view v2 as select * from (tt2 join tt3 using (b,c) join tt4 using (b)) j;
create view v3 as select * from (tt2 join tt3 using (b,c) join tt4 using (b)) ;
create view v4(l,m,n,o,p,q,r,s,t) as select * from (tt2 join tt3 using (b) join tt4 using (b)), tt3 t(ax1,b,c1) ;
create view v5 as select j1.*, k.a as z from (tt2 natural join tt4) j1 left join (tt2 r join tt4 t using (b) as u) k using (b) where j1.b > 0 and b > 0 ;
create view v6(i,j,k,l,m,n) as select * from tt2 full join tt4 using (b) full join tt4 x using (b) order by b;
create view v7(i,j,k,l,m,n) as select * from tt2 natural join tt4 natural join tt3;
select relname, pg_get_viewdef(oid, true) from pg_class where relname ~ '^v[0-7]' order by 1;
select * from v2; select * from v3; select * from v4; select * from v5; select * from v6; select * from v7;
drop table tt2, tt3, tt4 cascade;
create table t (a int, b int);
create view w1 as select (select t from t limit 1) as x, t as y from t;
create view w3 as select j.b, t.a, t as r from (t join t s using (a, b)) j join t using (b) where exists (select 1 from t where t.a = j.a);
select pg_get_viewdef('w1'::regclass), pg_get_viewdef('w3'::regclass);
drop table t cascade;
