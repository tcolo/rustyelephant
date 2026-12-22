-- old and new in RETURNING
create table t(id int primary key, a int, b text);
insert into t values (1,1,'x'),(2,2,'y');
insert into t values (3,3,'z') returning old, new, old.id, new.id, old.*, new.*, *;
insert into t values (1,9,'q'),(4,4,'w') on conflict(id) do update set a=excluded.a returning old.a, new.a, a, old is null, old.* is null, old;
insert into t values (1,9,'q'),(5,4,'w') on conflict(id) do select returning old.a, new.a, a;
insert into t values (1,9,'q'),(6,6,'n') on conflict(id) do nothing returning old.a, new.a, a;
insert into t select 30 returning old.*, new.id;
insert into t default values returning old, new;
update t set a=a+1 where id<3 returning old.a, new.a, a, new.a-old.a d, old, new, t;
update t set id = id + 100 where id = 2 returning old.id, new.id, id;
update t set id = id - 100 where id = 102 returning old.id as was, new.id as is_now;
delete from t where id=3 returning old, new, old.a, new.a, a;
delete from t where id=4 returning *;
update t set b=null where id = 1 returning coalesce(old.b, 'none') || '>' || coalesce(new.b, 'none'), old.b is distinct from new.b as changed;

-- names
update t set a=a+1 where id<3 returning with (old as o, new as n) o.a, n.a, a, o, n;
update t set a=a+1 where id<3 returning with (new as "New Row") "New Row".a, old.a;
update t set a=a+1 where id<3 returning with (old as new, new as old) new.a, old.a;
update t old set a=a+1 where id<3 returning old.a, new.a;
update t set a=a+1 from (values (1)) old(x) where id=x returning old.x, new.a;
update t set a=a+1 from (values (1, 7)) v(id, x) where t.id=v.id returning old.a, new.a, v.x, *;
delete from t using (values (30, 7)) v(id, x) where t.id=v.id returning old.id, new.id, v.x, *;
update t set a=a+1 where id<3 returning with (old as o) o.a, new.a, old.a;
update t set a=a+1 where id<3 returning with (old as o, old as p) o.a;
update t set a=a+1 where id<3 returning with (new as o, new as p) o.a;
update t set a=a+1 where id<3 returning with (old as o, new as o) o.a;
update t set a=a+1 where id<3 returning with (old as t) t.a;
update t set a=a+1 where id<3 returning with (old as o);
update t set a=a+1 where id<3 returning with () a;
update t set a=a+1 where id<3 returning with (o as old) a;
update t set a=1 returning old.nope;
update t set a=1 returning o.a;
update t set a=1 returning nope;
update t set a=1 where old.a=1;
update t set a=old.a;
select old from t;
update t set a=1 returning (select max(old.a) from t z);
create table old(id int primary key, z int); insert into old values (1,2);
update old set z=3 returning old.z, new.z, old.*;
update t set a=6 from old where t.id=old.id returning old.z, new.a;
drop table old;

-- subqueries, tableoid, WITH
with u as (update t set a=id returning id, (select old.a + new.a + t.a) s, (select count(*) from t z where z.a = new.a) c, exists (select 1 from t z where z.id = old.id and z.a = old.a) e) select * from u order by id;
select t.* is null, t.* is not null from t where id = 1;
select t.*::text || '!' from t where id = 1;
select t.* = t.*, t.* from t where id = 1;
insert into t values (40) returning old.tableoid is null, new.tableoid = t.tableoid;
with u as (update t set a=77 where id<3 returning old.a as was, new.a as is_, old as o) select was, is_, o from u order by 1;
create table hist (id int, was int, is_ int, op text);
with u as (update t set a = a * 2 where id < 3 returning old.id, old.a as was, new.a as now) insert into hist select id, was, now, 'u' from u;
with d as (delete from t where id = 40 returning old.*, new.id as nid) insert into hist select id, a, nid, 'd' from d;
select * from hist order by id;
prepare p(int) as update t set a = a + $1 where id = 1 returning old.a + $1 = new.a as ok, old.a, new.a;
execute p(5);
create table snap as with u as (update t set b = 'snap' where id < 3 returning old.b as before, new.b as after) select * from u;
select * from snap order by before;

-- views: an expression of a view is NULL without the row
create view v as select id, a*2 as dbl, 'c' as c, b from t;
insert into v(id,b) values (8,'v') returning old.*, new.*, old, new, old.c;
update v set b='vv' where id=8 returning old.*, new.*, old, new, v.c;
insert into v(id,b) values (8,'w'), (9, 'x') on conflict (id) do update set b = excluded.b returning old.c, old.b, new.c, new.b;
delete from v where id in (8, 9) returning old.*, new.*, new.c, new;

-- MERGE
merge into t using (values (1),(9)) s(x) on id=x when matched then delete when not matched then insert values (x) returning merge_action(), old, new, old.id, new.id, t.*, s.x;
merge into t using (values (9)) s(x) on id=x when matched then update set a=5 returning with (old as o, new as n) o.a, n.a, *;
merge into v using (values (9), (10)) s(x) on id=x when matched then update set b='m' when not matched then insert (id) values (x) returning merge_action(), old.c, new.c, old.b, new.b, s.x;
merge into t using (values (9)) s(x) on id=x when matched then do nothing when not matched by source and id = 10 then delete returning old.id, new.id, s.x, merge_action();
merge into t as new using (values (9)) s(x) on id=x when matched then delete returning old.id, new.id;

-- no primary key, foreign keys
create table h (a int, b text); insert into h values (1, 'x'), (1, 'y');
update h set b = b || b returning old.b, new.b;
delete from h returning old.b, new.b, b;
drop view v;
drop table t, hist, snap, h;
