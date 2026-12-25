-- EXCLUDE constraints, on conflict, deferrable keys
create table ex1(id int, r int4range, x int, exclude using gist (r with &&) , exclude (x with =), constraint nn exclude using hash (id with =) where (id > 5));
\d ex1
insert into ex1 values (1,'[1,5)',1),(1,'[5,9)',2);
insert into ex1 values (2,'[4,6)',3);
insert into ex1 values (2,'[40,60)',2);
insert into ex1 values (6,'[100,101)',10);
insert into ex1 values (6,'[102,103)',11);
insert into ex1 values (null,null,null),(null,null,null),(8,'empty',20),(9,'empty',21);
update ex1 set r='[8,10)' where x=1;
update ex1 set r='[20,30)' where x=1;
insert into ex1 values (77,'[21,22)',77) on conflict do nothing;
insert into ex1 values (77,'[21,22)',77) on conflict on constraint ex1_r_excl do nothing;
insert into ex1 values (77,'[21,22)',77) on conflict on constraint ex1_r_excl do update set x=1;
insert into ex1 values (77,'[21,22)',77) on conflict (r) do nothing;
insert into ex1 values (70,'[200,300)',70),(71,'[250,260)',71) on conflict do nothing returning *;
select * from ex1 order by x, id;
select conname, contype, conkey, conexclop, pg_get_constraintdef(oid), condeferrable from pg_constraint where conrelid='ex1'::regclass order by 1;
select indisunique, indisexclusion, indimmediate, pg_get_indexdef(indexrelid) from pg_index where indrelid='ex1'::regclass order by 4;
select constraint_name, constraint_type, is_deferrable from information_schema.table_constraints where table_name='ex1' order by 1;
create table ex2(a int primary key, b int unique deferrable, c int, exclude (c with =) deferrable initially deferred);
\d ex2
insert into ex2 values (1,1,1),(2,2,2);
update ex2 set b = 3-b;
select * from ex2 order by a;
insert into ex2 values (3,1,3);
begin; insert into ex2 values (3,3,1); insert into ex2 values (4,4,4); commit;
begin; insert into ex2 values (3,3,1); update ex2 set c=9 where a=1; commit;
begin; set constraints all deferred; insert into ex2 values (5,1,5); set constraints all immediate; rollback;
begin; set constraints ex2_b_key deferred; insert into ex2 values (5,1,5); delete from ex2 where a=1; commit;
insert into ex2 values (6,1,5) on conflict (b) do nothing;
insert into ex2 values (6,1,5) on conflict (b) do update set c=1;
select * from ex2 order by a;
create table ex3 (like ex1 including indexes, like ex2 including indexes);
create table ex3 (like ex1 including indexes);
\d ex3
alter table ex3 add constraint zz exclude using gist (int4range(x,x+5) with &&);
insert into ex3 values (1,'[1,2)',1);
insert into ex3 values (1,'[3,4)',4);
\d ex3
alter table ex3 drop constraint zz;
insert into ex3 values (1,'[3,4)',4);
alter table ex3 add constraint zz exclude using gist (int4range(x,x+5) with &&);
alter table ex3 add constraint zz exclude using gist (x with <);
alter table ex3 add constraint zz exclude (x with <);
alter table ex3 add constraint zz exclude (x with +);
alter table ex3 add constraint zz exclude (nope with =);
alter table ex3 add exclude (x with =);
alter table ex3 rename constraint ex3_x_excl to foo;
drop index foo;
create index on ex3 (x with =);
drop table ex1, ex2, ex3;
-- temporal
create table tp(id int4range, v daterange, constraint tp_pk primary key (id, v without overlaps));
\d tp
insert into tp values ('[1,2)','[2020-01-01,2021-01-01)'),('[1,2)','[2021-01-01,2022-01-01)');
insert into tp values ('[1,2)','[2021-06-01,2023-01-01)');
insert into tp values ('[1,2)','empty');
insert into tp values ('[1,2)',null);
insert into tp values ('[2,3)','[2021-06-01,)');
update tp set v='[2020-06-01,2022-01-01)' where v @> '2021-02-01'::date and id='[1,2)';
select * from tp order by 1,2;
create table fk1(id int primary key, pid int4range, v daterange, constraint fk1_fk foreign key (pid, period v) references tp (id, period v));
\d fk1
\d tp
insert into fk1 values (1,'[1,2)','[2020-05-01,2021-05-01)');
insert into fk1 values (2,'[1,2)','[2020-05-01,2022-05-01)');
insert into fk1 values (3,'[4,5)','[2020-05-01,2022-05-01)');
insert into fk1 values (4,null,'[2020-05-01,2022-05-01)');
delete from tp where id='[1,2)';
update tp set v='[2020-02-01,2021-01-01)' where id='[1,2)' and v @> '2020-02-01'::date;
update tp set v='[2020-06-01,2021-01-01)' where id='[1,2)' and v @> '2020-03-01'::date;
delete from tp where id='[2,3)';
select conname,contype,conperiod,conkey,confkey,pg_get_constraintdef(oid) from pg_constraint where conrelid in ('tp'::regclass,'fk1'::regclass) and contype<>'n' order by 1;
alter table fk1 drop constraint fk1_fk;
insert into fk1 values (3,'[4,5)','[2020-05-01,2022-05-01)');
alter table fk1 add foreign key (pid, period v) references tp;
delete from fk1 where id=3;
alter table fk1 add foreign key (pid, period v) references tp;
alter table fk1 add foreign key (pid, v) references tp;
alter table fk1 add foreign key (pid, period v) references tp(id, v);
alter table fk1 add foreign key (pid, v) references tp(id, period v);
alter table fk1 add foreign key (pid, period v) references tp on delete cascade;
drop table fk1, tp;
create table tq(id int4range, a int, v daterange, unique(id, v without overlaps), exclude using gist (id with =, v with &&) where (a>1));
\d tq
insert into tq values (null,1,'[2020-01-01,2021-01-01)'),(null,1,'[2020-01-01,2021-01-01)');
insert into tq values ('[1,2)',1,'[2020-01-01,2021-01-01)'),('[1,2)',1,'[2020-01-01,2021-01-01)');
create table tr(id int, v daterange, primary key (id, v without overlaps));
create table tr(id int4range, v date, primary key (id, v without overlaps));
create table tr(v daterange, primary key (v without overlaps));
drop table tq;
create table pp(a int, r int4range, exclude using gist (r with &&)) partition by range (a);
create table pp(a int, r int4range, exclude (a with =)) partition by range (a);
create table pp1 partition of pp for values from (1) to (10);
\d pp1
\d pp
insert into pp values (1),(1);
drop table pp;
create table r(a int primary key, b int, unique(a), constraint nn unique(b), unique(b), constraint n2 unique (b) deferrable, unique (b, a), unique(a,b), exclude (b with =), constraint e2 exclude (b with =));
\d r
drop table r;
create table r(a int unique, b int constraint foo unique, constraint pk primary key (a), unique (b));
\d r
drop table r;
create table pt(id int4range, v int4multirange, unique (id, v without overlaps), exclude using gist (id with =, v with &&) where (upper(id) > 3)) partition by list (id);
create table pt1 partition of pt for values in ('[1,2)'); create table pt2 (id int4range, v int4multirange); alter table pt attach partition pt2 default;
\d pt1
\d pt2
drop table pt;
create table pt(id int, v int, exclude (id with =), unique (id), unique (id, v)) partition by list (id);
create table pt1 partition of pt for values in (1); 
\d pt1
drop table pt;
begin; select 1/0; begin; rollback;
