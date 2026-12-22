-- pg_depend of constraints and indexes: what pg_restore -j orders its work by
create table dep_p (id int primary key, a int not null, b int, c text, unique (a, b), check (a > b), check (1 < 2));
create index dep_ix on dep_p (c, a);
create table dep_c (id int constraint dep_c_pk primary key, p int references dep_p, x int, y int constraint y_pos check (y > 0), constraint dep_xy foreign key (y, x) references dep_p (a, b));
create table dep_self (id int primary key, up int references dep_self);
select d.classid::regclass, coalesce((select conname::text from pg_constraint where oid = d.objid), (select relname::text from pg_class where oid = d.objid)) as obj, d.objsubid,
       d.refclassid::regclass, coalesce((select conname::text from pg_constraint where oid = d.refobjid), (select relname::text from pg_class where oid = d.refobjid)) as ref, d.refobjsubid, d.deptype
from pg_depend d
where (d.classid = 2606 and d.objid in (select oid from pg_constraint where conname like '%dep%' or conname = 'y_pos'))
   or (d.classid = 1259 and d.objid in (select oid from pg_class where relname like 'dep%' and relkind = 'i'))
order by 1, 2, 4, 5, 6, 7;
drop table dep_c, dep_p, dep_self;
