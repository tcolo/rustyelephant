-- INCLUDE and NULLS NOT DISTINCT
set client_min_messages=notice;
-- INCLUDE
create table inc(a int, b int, c int, d text, e numeric);
insert into inc select x, 2*x, 3*x, 'd'||x, x from generate_series(1,1000) x;
create index inc_reg on inc (a, b) include (c, d);
create index on inc (a, b) include (a, c);
create unique index inc_u on inc (a, b) include (e);
create index on inc (a) include (a desc);
create index on inc (a) include (d collate "C");
create index on inc (a) include (d text_pattern_ops);
create index on inc (a) include (a nulls first);
create index on inc (a) include ((a+1));
create index on inc (a) include (nope);
create index on inc (a) include (ctid);
create index on inc using hash (a) include (b);
create index on inc using gin (a) include (b);
create index on inc using brin (a) include (b);
\d inc
\d inc_reg
\d inc_u
select pg_get_indexdef(indexrelid), indnatts, indnkeyatts, indkey, indclass, indoption, indcollation from pg_index where indrelid='inc'::regclass order by 1;
select pg_get_indexdef('inc_reg'::regclass,k,false) from generate_series(1,5) k;
select attrelid::regclass, attnum, attname, atttypid::regtype from pg_attribute where attrelid in (select indexrelid from pg_index where indrelid='inc'::regclass) order by 1,2;
alter table inc add unique (a) include (b, d), add primary key (b) include (c);
\d inc
select conname, conkey, pg_get_constraintdef(oid), pg_get_constraintdef(oid,true) from pg_constraint where conrelid='inc'::regclass order by 1;
vacuum analyze inc;
explain (costs off) select a, b, c, d from inc where a = 5;
select a, b, c, d from inc where a = 5;
explain (costs off) select a, b, e from inc where a = 5 and e > 1;
set enable_seqscan=off;
select a, b, e from inc where a = 5 and e > 1;
update inc set e = 5.00 where a = 5;
update inc set c = -1, d = null where a = 6;
vacuum inc;
select a, b, e from inc where a = 5;
select a, b, c, d from inc where a between 5 and 7 order by a;
begin; update inc set c = -2 where a = 7; savepoint s; update inc set c = -3 where a=7; select a,b,c from inc where a = 7; rollback to s; select a,b,c from inc where a = 7; rollback; select a,b,c from inc where a = 7;
reset enable_seqscan;
insert into inc values (1,5000,3);
insert into inc values (1,1,1,'x',1) on conflict (a) do update set d='upd' returning *;
insert into inc values (1,1,1,'x',1) on conflict (a, b) do nothing;
alter table inc alter column e type text, alter column c type bigint;
\d inc
alter table inc rename column c to cc;
alter table inc drop column d;
\d inc
alter table inc drop column a;
\d inc
alter table inc drop column cc;
\d inc
create table inc2 (like inc including all);
\d inc2
drop table inc, inc2;
create table i3(a int, b int, c int, constraint cov unique(a, b) include (c), exclude (a with =) include (b, c), exclude using btree (a with =) include (nope));
create table i3(a int, b int, c int, constraint cov unique(a, b) include (c), exclude (a with =) include (b, c) where (b > 0), unique (a, b) include (c), unique(a,b));
\d i3
drop table i3;
create table i3(a int, b int, primary key (a) include (nope));
create table i3(r int4range, b int, c text); create index on i3 using gist (r) include (b); create index i3sp on i3 using spgist (r) include (c);
insert into i3 select int4range(g,g+2), g, 'c'||g from generate_series(1,2000) g; vacuum analyze i3;
\d i3
explain (costs off) select r, b from i3 where r @> 77; select r, b from i3 where r @> 77 order by b;
drop table i3;
-- partitions
create table ip(a int, b int, c int) partition by range (a);
create table ip1(c int, b int, a int); alter table ip attach partition ip1 for values from (0) to (10);
create index on ip (b) include (c) with (fillfactor=60); create unique index ipu on ip (a) include (c);
create table ip2 partition of ip for values from (10) to (20);
\d ip1
\d ip2
\d ip
alter index ip_b_c_idx set (fillfactor=70);
insert into ip values (1,2,3),(11,12,13); select * from ip where b=2; insert into ip values (1,5,6);
create index ip1x on ip1 (b); alter index ip_b_c_idx attach partition ip1x;
drop table ip;
-- nulls not distinct
create table nn(i int unique nulls not distinct, t text, unique nulls not distinct (i, t), unique nulls distinct (t));
\d nn
insert into nn values (1,'a'),(null,'b'); insert into nn values (null,'c'); insert into nn values (null,'c') on conflict (i) do update set t='z' returning *;
insert into nn values (null,'q') on conflict do nothing;
update nn set i = null where i = 1;
create unique index nnx on nn (i) nulls not distinct; create unique index nny on nn(t) nulls distinct; 
\d nn
select constraint_name, constraint_type, nulls_distinct from information_schema.table_constraints where table_name='nn' order by 1;
select pg_get_constraintdef(oid) from pg_constraint where conrelid='nn'::regclass order by 1;
drop table nn;
create table nn(i int); insert into nn values (null),(null); create unique index on nn (i) nulls not distinct; create unique index on nn (i); alter table nn add unique nulls not distinct (i);
alter table nn add unique nulls not distinct (i) deferrable;
delete from nn; alter table nn add unique nulls not distinct (i) deferrable; insert into nn values (null); insert into nn values (null); begin; set constraints all deferred; insert into nn values (null); commit;
drop table nn;
