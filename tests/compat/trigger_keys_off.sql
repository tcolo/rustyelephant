create table p(a int primary key); create table c(a int references p on delete cascade);
alter table c disable trigger all; insert into c values (5); alter table c enable trigger all; insert into c values (6);
alter table p disable trigger all; insert into p values (7); insert into c values (7); delete from p where a = 7; select * from c; alter table p enable trigger all; alter table p disable trigger user; delete from p; 

delete from c;
alter table c disable trigger all; insert into c values (5);
alter table c drop constraint c_a_fkey; delete from c; alter table c add constraint c_a_fkey foreign key (a) references p; insert into c values (5);
alter table p disable trigger all; insert into p values (1); insert into c values (1), (1); update p set a = 2; select * from c; alter table p enable trigger all; update p set a = 3; insert into c values (3); update p set a = 4;
begin; alter table c disable trigger all; insert into c values (9); rollback; insert into c values (9);
begin; alter table c disable trigger all; copy c from stdin;
8
\.
select * from c order by a; rollback;
select tgname from pg_trigger where not tgisinternal;
drop table c, p;
create table p(a int primary key); create table c(a int references p); insert into c values (1); drop table c, p;
create table t(a int); create view v as select a from t; alter table v disable trigger all; alter view v disable trigger all; alter table nosuch disable trigger all; drop table t cascade;
create view v2 as select 1 a; alter table v2 enable replica trigger x; alter table v2 enable trigger user; drop view v2;
