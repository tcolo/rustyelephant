-- MERGE
create table t (id int primary key, bal int default 7, note text);
create table s (id int, delta int);
insert into t values (1, 10, 'a'), (2, 20, 'b'), (3, 30, 'c');
insert into s values (2, 5), (3, -30), (4, 40);

-- the actions
begin;
merge into t using s on t.id = s.id when matched and t.bal + s.delta = 0 then delete when matched then update set bal = t.bal + s.delta when not matched then insert values (s.id, s.delta, 'new');
select * from t order by id;
rollback;
begin;
merge into t as x using s as y on x.id = y.id when not matched by source then update set note = note || '!' when not matched by target then insert (id, note) values (y.id, 'dflt') when matched then do nothing;
select * from t order by id;
rollback;
begin;
merge into t using s on t.id = s.id when not matched by source then delete;
select * from t order by id;
rollback;
begin;
merge into t using s on t.id = s.id when matched then delete;
select * from t order by id;
rollback;
merge into t using s on t.id = s.id when matched then do nothing when not matched then do nothing;
begin;
merge into t using (select max(id) + 1 as id from t) m on false when not matched then insert values (m.id, default);
merge into t using (values (1)) v(a) on t.id = v.a when matched then update set bal = default, note = null;
select * from t order by id;
rollback;
merge into t using s on t.id = s.id when matched and false then delete when not matched and s.delta > 100 then insert values (s.id);

-- RETURNING
begin;
with m as (merge into t using s on t.id = s.id when matched and t.bal + s.delta = 0 then delete when matched then update set bal = t.bal + s.delta when not matched then insert values (s.id, s.delta, 'new') returning merge_action(), t.*, s.delta, (select merge_action() || count(*) from t) as sub) select * from m order by id;
rollback;
begin;
with m as (merge into t using s on t.id = s.id when matched then delete when not matched by source then update set bal = 0 when not matched then insert (id) values (s.id) returning *) select * from m order by 1, 3;
select * from t order by id;
rollback;
begin;
merge into t using (select 9 as id) n on t.id = n.id when not matched then insert values (n.id, 1, 'nine') returning merge_action() as act, lower(merge_action()) l, t, n;
rollback;

-- sources
begin;
merge into t using (s join (values (2, 'two'), (4, 'four')) v(k, name) on s.id = v.k) on t.id = s.id when matched then update set note = name when not matched then insert values (k, delta, name);
select * from t order by id;
merge into t using generate_series(1, 6) g on t.id = g when not matched then insert values (g, g, 'gen') when matched and g % 2 = 0 then delete;
select * from t order by id;
with src as (select id, 1 as one from t) merge into t using src on t.id = src.id when matched then update set bal = bal + one;
select * from t order by id;
rollback;
begin;
with d as (delete from s returning *) merge into t using d on t.id = d.id when matched then update set bal = d.delta when not matched then insert values (d.id, d.delta);
select * from t order by id; table s;
rollback;
with m as (merge into t using s on t.id = s.id when not matched by source and t.id = 1 then update set note = 'cte' returning t.id) select count(*) from t, m;
select * from t order by id;
create table sums as with m as (merge into t using s on t.id = s.id when matched then update set note = 'x' returning merge_action() as a, t.id, s.delta) select * from m;
select * from sums order by id;

-- conditions that are true without a source row
begin;
insert into s values (null, 1);
merge into t using s on t.id is distinct from 2 and s.id is null when matched then update set note = 'nullmatch' when not matched by source then delete;
select * from t order by id;
rollback;
begin;
merge into t using (select id as sid from s where id < 0) z on t.id = coalesce(z.sid, t.id) when matched then update set note = 'matched' when not matched by source then update set note = 'no source';
select * from t order by id;
rollback;

-- one row twice
begin;
insert into s values (2, 6);
merge into t using s on t.id = s.id when matched then update set bal = 0;
rollback;
begin;
insert into s values (2, 6);
merge into t using s on t.id = s.id when matched then delete;
rollback;
begin;
insert into s values (2, 6);
merge into t using s on t.id = s.id when matched and s.delta = 6 then update set bal = 66 when matched then do nothing;
select * from t where id = 2;
rollback;
begin;
insert into s values (4, 41);
merge into t using s on t.id = s.id when not matched then insert values (s.id, s.delta);
rollback;

-- keys, constraints, defaults, identity
create table k (a int primary key, b int unique, c int check (c > 0));
insert into k values (1, 1, 1), (2, 2, 2);
merge into k using (values (1, 5), (3, 6)) v(a, n) on k.a = v.a when matched then update set a = 10, b = n when not matched then insert values (v.a, n + 1, 3);
select * from k order by a;
merge into k using (values (2)) v(a) on k.a = v.a when matched then update set c = -1;
merge into k using (values (7)) v(a) on k.a = v.a when not matched then insert values (v.a, 1, 0);
merge into k using (values (7)) v(a) on k.a = v.a when not matched then insert values (v.a, 2);
merge into k using (values (7)) v(a) on k.a = v.a when not matched then insert values (null);
create table ident (id int generated always as identity, x int default 42, y text);
merge into ident using (values (1)) v(a) on false when not matched then insert values (v.a);
merge into ident using (values (1)) v(a) on false when not matched then insert overriding system value values (50, v.a, 'sys');
merge into ident using (values (1)) v(a) on false when not matched then insert overriding user value values (60, v.a, 'usr');
merge into ident using (values (1)) v(a) on false when not matched then insert default values;
merge into ident using (values (1)) v(a) on true when matched then update set id = 1;
merge into ident using (values (42)) v(a) on x = v.a when matched then update set y = 'found';
select * from ident order by id;
create table par (id int primary key); create table chi (id int, pid int references par on delete cascade);
insert into par values (1), (2); insert into chi values (1, 1), (2, 2);
merge into par using (values (1), (3)) v(a) on par.id = v.a when matched then delete when not matched then insert values (v.a);
table chi;
merge into chi using (values (5)) v(a) on chi.id = v.a when not matched then insert values (v.a, 77);

-- no primary key
create table h (a int, b text);
insert into h values (1, 'x'), (1, 'y'), (2, 'z');
merge into h using (values (1, 'one'), (3, 'three')) v(a, n) on h.a = v.a when matched and h.b = 'x' then delete when matched then update set b = n when not matched then insert values (v.a, n) when not matched by source then update set a = -a;
select * from h order by a, b;

-- views
create view v as select id as vid, note, bal * 2 as dbl from t where id < 100 with check option;
begin;
merge into v using s on vid = s.id when matched then update set note = 'v' || dbl when not matched then insert (vid, note) values (s.id, 'vnew') when not matched by source then delete;
select * from v order by vid;
rollback;
begin;
insert into t values (200, 1, 'hidden');
merge into v using (values (200)) q(a) on vid = q.a when matched then delete when not matched by source then update set note = 'seen' returning merge_action(), v.*, q.a;
rollback;
merge into v using (values (500)) q(a) on vid = q.a when not matched then insert (vid) values (q.a);
merge into v using s on vid = s.id when matched then update set dbl = 1;
merge into v using s on vid = s.id when not matched then insert values (1, 'x', 3);
create view agg as select count(*) as n from t;
merge into agg using s on n = s.id when matched then delete;
merge into agg using s on n = s.id when matched then do nothing when not matched then do nothing;
merge into agg using s on n = s.id when matched then do nothing when matched then update set n = 1;
merge into agg using s on n = s.id when not matched then insert values (1);

-- errors
merge into t using s on t.id = s.id when matched then insert default values;
merge into t using s on t.id = s.id when not matched then update set bal = 1;
merge into t using s on t.id = s.id when not matched by source then insert values (1);
merge into t using s on t.id = s.id when not matched then insert values (1), (2);
merge into t using s on t.id = s.id when not matched then insert select 1;
merge into t using s on t.id = s.id;
merge into t using s when matched then delete;
merge into t using t on t.id = t.id when matched then delete;
merge into t using s as t on t.id = t.id when matched then delete;
merge into nope using s on true when matched then delete;
merge into t using nope on true when matched then delete;
merge into t using (select * from s where s.id = t.id) q on true when matched then delete;
merge into t using s on t.id = s.id when matched then delete when matched and t.id = 1 then delete;
merge into t using s on t.id = s.id when not matched then insert values (t.id);
merge into t using s on t.id = s.id when not matched and t.bal = 1 then insert values (1);
merge into t using s on t.id = s.id when not matched by source and s.delta = 1 then delete;
merge into t using s on t.id = s.id when matched then update set nope = 1;
merge into t using s on t.id = s.id when matched then update set bal = 'x' || s.delta;
merge into t using s on t.id = s.id when matched then update set bal = 1, bal = 2;
merge into t using s on t.id = s.id when matched and t.bal then delete;
merge into t using s on t.id = s.id when matched and count(*) > 1 then delete;
merge into t using s on t.id = s.id when matched and row_number() over () > 1 then delete;
merge into t using s on t.id = s.id when matched and id = 1 then delete;
merge into t using s on t.id = s.id when not matched then insert values (1, 2, 'x', 4);
merge into t using s on t.id = s.id when not matched then insert (id, bal) values (1);
merge into t using s on t.id = s.id when not matched then insert (id, id) values (1, 2);
merge into t using s on t.id = s.id when not matched then insert (id, zz) values (1, 2);
merge into t using s on t.id = s.id when matched then delete returning nope;
with recursive r as (select 1) merge into t using r on true when matched then delete;
with m as (merge into t using s on t.id = s.id when matched then delete) select * from m;
select merge_action();
update t set bal = 1 returning merge_action();
begin read only;
merge into t using s on t.id = s.id when matched then delete;
rollback;

-- prepared, and subqueries
prepare p(int, int) as merge into t using (select $1 as id, $2 as d) q on t.id = q.id when matched then update set bal = bal + d when not matched then insert values (id, d, 'prep') returning merge_action(), t.*;
execute p(1, 5); execute p(8, 80); execute p(8, 1);
merge into t using s on t.id = s.id when matched and exists (select 1 from s z where z.id = t.id and z.delta > 0) then update set (bal, note) = (select sum(z.delta), 'sub' from s z where z.id <= t.id) when not matched then insert values (s.id, (select count(*) from t), 'cnt');
select * from t order by id;

-- explain
-- joins that keep the rows of the right side
create table l (a int, x text); create table r (b int, y text);
insert into l values (1, 'l1'), (2, 'l2'), (2, 'l2b'), (null, 'lnull'), (5, 'l5');
insert into r values (2, 'r2'), (2, 'r2b'), (3, 'r3'), (null, 'rnull'), (5, 'r5');
select * from l right join r on a = b order by a, x, y;
select * from l full join r on a = b order by a, x, b, y;
select * from l full join r on a = b and x <> 'l5' order by a, x, b, y;
select * from (select * from l where false) l right join r on a = b order by y;
select * from l full join (select * from r where false) r on a = b order by x;
drop table l, r;

set enable_mergejoin = off;
analyze t; analyze s; analyze h;
explain (costs off) merge into t using s on t.bal = s.id when matched then delete;
explain (costs off) with m as (merge into t using s on t.bal = s.id when matched then delete returning s.id) select * from m;
reset enable_mergejoin;

drop view v, agg;
drop table t, s, k, ident, chi, par, h, sums;
