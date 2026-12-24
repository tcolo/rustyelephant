-- WITHOUT OVERLAPS, PERIOD foreign keys, partitions, copies

-- partitions
create table tpp(id int4range, v daterange, n text, constraint tpp_pk primary key (id, v without overlaps)) partition by list (id);
create table tpp1 partition of tpp for values in ('[1,2)','[2,3)');
create table tpp2 partition of tpp for values in ('[3,4)','[4,5)');
\d tpp1
insert into tpp values ('[1,2)','[2000-01-01,2000-02-02)','one'),('[1,2)','[2000-02-02,2000-03-03)','two'),('[3,4)','[2000-01-01,2010-01-01)','three');
insert into tpp values ('[3,4)','[2005-01-01,2006-01-01)','bad');
create table fkp(id int4range, v daterange, pid int4range, constraint fkp_pk primary key (id, v without overlaps), constraint fkp_fk foreign key (pid, period v) references tpp(id, period v)) partition by list (id);
create table fkp1 partition of fkp for values in ('[1,2)');
create table fkp2 partition of fkp for values in ('[2,3)');
insert into fkp values ('[1,2)','[2000-01-15,2000-02-20)','[1,2)');
insert into fkp values ('[1,2)','[2000-02-20,2001-02-20)','[1,2)');
insert into fkp values ('[2,3)','[2002-01-01,2003-01-01)','[3,4)');
update tpp set v='[2000-01-01,2000-02-01)' where n='one';
delete from tpp where n='three';
delete from tpp where n='two';
update tpp set id='[4,5)' where n='three';
\d fkp
\d tpp
alter table fkp drop constraint fkp_fk;
alter table fkp add constraint fkp_fk foreign key (pid, period v) references tpp(id, period v) deferrable initially deferred;
begin; delete from tpp where n='three'; insert into tpp values ('[3,4)','[2000-01-01,2002-06-01)','a'),('[3,4)','[2002-06-01,2010-01-01)','b'); commit;
begin; delete from tpp where n='a'; select 1; commit;
begin; set constraints all immediate; delete from tpp where n='a'; commit;
alter table tpp detach partition tpp2;
drop table fkp, tpp;
-- copies, types, renames
create table t1(id int, v int4range, w nummultirange, a int, unique(v without overlaps));
create table t1(id int4range, v int4range, w nummultirange, a int, constraint u1 unique(id, w without overlaps), constraint x1 exclude using gist (v with &&, id with =) deferrable);
create table t2 (like t1 including all);
\d t2
insert into t2 values ('[1,2)','[1,5)','{[1,2),[5,6)}',1);
insert into t2 values ('[1,2)','[6,7)','{[5.5,9)}',1);
insert into t2 values ('[1,2)','[6,7)','{}',1);
insert into t2 values ('[1,2)','[3,7)','{[7,8)}',1);
update t2 set v = '[2,6)';
insert into t2 values ('[1,2)','[6,7)','{[7,8)}',2);
update t2 set v = case a when 1 then '[6,7)' else '[2,6)' end::int4range;
select * from t2 order by a;
alter table t2 alter column id type int4range using id * '[1,1]'::int4range;
alter table t2 alter column v type int4range using '[1,2)';
alter table t2 rename column v to vv;
alter table t2 rename constraint t2_v_id_excl to zzz;
\d t2
alter table t2 drop column vv;
\d t2
explain (costs off) select * from t2 where id = '[1,2)' and w && '{[1,2)}';
create index on t2 using gist (id) where a > 1;
reindex table t2;
truncate t2;
drop table t1, t2;
-- key without overlaps on expressions / checks
create table w(id int4range, v daterange);
insert into w values ('[1,2)','[2000-01-01,2001-01-01)'),('[1,2)','[2000-06-01,2002-01-01)');
alter table w add constraint wpk primary key (id, v without overlaps);
delete from w where v @> '2001-06-01'::date;
alter table w add constraint wpk primary key (id, v without overlaps);
\d w
insert into w values ('[1,2)','[2000-06-01,2002-01-01)') on conflict do nothing;
insert into w values ('[1,2)','[2000-06-01,2002-01-01)') on conflict (id, v) do nothing;
insert into w values ('[1,2)','[2000-06-01,2002-01-01)') on conflict on constraint wpk do nothing;
insert into w values ('[1,2)','[2000-06-01,2002-01-01)') on conflict on constraint wpk do update set id='[3,4)';
insert into w values ('[1,2)','[2000-06-01,2002-01-01)') on conflict (id,v) do update set id='[3,4)';
table w;
explain (costs off) select * from w where id='[1,2)' and v @> '2000-02-02'::date;
select conname,contype,conkey,conexclop::regoperator[],conperiod from pg_constraint where conrelid='w'::regclass order by 1;
select indexrelid::regclass, indisunique, indisprimary, indisexclusion, indimmediate, indclass from pg_index where indrelid='w'::regclass;
create table wc(id int4range, v daterange, foreign key (id, v) references w (id, v));
create table wc(id int4range, v daterange, foreign key (id, v) references w);
create table wc(id int4range, v daterange, foreign key (id, period v) references w (id));
create table wc(id int4range, v daterange, foreign key (id, period v) references w (v, period id));
create table wc(id int4range, v int4range, foreign key (id, period v) references w );
create table wc(id int4range, v daterange, foreign key (id, period v) references w on update set null);
drop table w;
-- deferrable primary key and self-made
create table d(a int primary key deferrable, b int);
insert into d values (1,1),(2,2);
create table dd(a int references d);
create table dd(a int references d(a));
create table du(a int unique deferrable initially immediate, b int unique not deferrable, c int unique initially deferred, d int unique not deferrable initially deferred);
create table du(a int unique deferrable initially immediate, b int unique not deferrable, c int unique initially deferred);
\d du
create table dd(a int references du(a));
begin; insert into du values (1,1,1),(2,2,1); update du set c=2 where a=2; commit;
begin; insert into du values (3,3,1); savepoint s; insert into du values (4,4,1); rollback to s; update du set c=7 where a=3; commit;
begin; insert into du values (8,8,1); commit;
copy du from stdin;
9	9	1
\.
copy du from stdin;
1	9	11
\.
insert into du values (20,20,20),(20,21,21);
alter table du alter constraint du_c_key deferrable;
drop table d, du;
create table c1(a int, exclude (a with =)); create table c2() inherits (c1); insert into c1 values (1); insert into c2 values (1);
drop table c1 cascade;
create table e1(a int, b text, exclude (lower(b) with =, a with =) where (a > 0) deferrable);
\d e1
insert into e1 values (1,'x'),(1,'X');
insert into e1 values (0,'x'),(0,'X');
drop table e1;
create table pu(i int unique deferrable) partition by range(i);
create table pu1 partition of pu for values from (0) to (10);
create table pu2 partition of pu for values from (20) to (30);
select conname, conrelid::regclass, condeferrable, condeferred from pg_constraint where conrelid::regclass::text like 'pu%' order by 1;
begin; insert into pu values (1); savepoint f; insert into pu values (1); rollback to f; set constraints pu_i_key deferred; insert into pu values (1); commit;
begin; insert into pu values (1); set constraints all deferred; insert into pu values (1); commit;
\d pu1
drop table pu;
create table tkq(a int, primary key (a, b without overlaps));
create table tkq(a int, primary key (b));
create table tkq(a int, unique (a,b));
create table tkq(a int, exclude (b with =));
create table tkq(a int, foreign key (b) references tkq);
create table tkq(a int); alter table tkq add primary key (b);
drop table tkq;
