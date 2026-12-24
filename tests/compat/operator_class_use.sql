-- Operator classes of users in indexes, partition keys and ORDER BY USING
-- Compared with PostgreSQL 19 (see run.sh)
drop schema if exists oc cascade; 
create schema oc; set search_path=oc,public;
create function part_hashint4_noop(value int4, seed int8) returns int8 as $$ select value + seed; $$ language sql strict immutable parallel safe;
create operator class part_test_int4_ops for type int4 using hash as operator 1 =, function 2 part_hashint4_noop(int4, int8);
create function part_hashtext_length(value text, seed int8) returns int8 as $$ select length(coalesce(value, ''))::int8 $$ language sql strict immutable parallel safe;
create operator class part_test_text_ops for type text using hash as operator 1 =, function 2 part_hashtext_length(text, int8);
create table hp (a int, b text) partition by hash (a part_test_int4_ops, b part_test_text_ops);
create table hp0 partition of hp for values with (modulus 4, remainder 0);
create table hp1 partition of hp for values with (modulus 4, remainder 1);
create table hp2 partition of hp for values with (modulus 4, remainder 2);
create table hp3 partition of hp for values with (modulus 4, remainder 3);
insert into hp select g, repeat('x',g%7) from generate_series(1,30) g; insert into hp values (null,'a'),(5,null);
select tableoid::regclass, count(*), sum(a) from hp group by 1 order by 1;
select satisfies_hash_partition('hp'::regclass,4,0,3,''::text);
explain (costs off) select * from hp where a=5 and b='abc';
select tableoid::regclass,* from hp where a=5 and b='xxxxx';
\d hp
select pg_get_partkeydef('hp'::regclass);
create operator class bad_ops for type int4 using hash as operator 1 =;
create table pt(i int) partition by hash (i bad_ops);
create table pt(i int) partition by hash (i nono_ops);
create table pt(i text) partition by hash (i part_test_int4_ops);
create table pt(i int) partition by range (i part_test_int4_ops);
drop operator class part_test_int4_ops using hash;
create function my_int4_sort(int4,int4) returns int language sql as $$ select case when $1 = $2 then 0 when $1 > $2 then 1 else -1 end; $$;
create operator class test_int4_ops for type int4 using btree as operator 1 < (int4,int4), operator 2 <= (int4,int4), operator 3 = (int4,int4), operator 4 >= (int4,int4), operator 5 > (int4,int4), function 1 my_int4_sort(int4,int4);
create table partkey_t (a int4) partition by range (a test_int4_ops);
create table partkey_t_1 partition of partkey_t for values from (0) to (1000);
insert into partkey_t values (100); insert into partkey_t values (200);insert into partkey_t values (2000);
create table i (a int, b text);
create index i1 on i (a test_int4_ops);
create unique index i2 on i (a test_int4_ops desc);
create index i3 on i (b test_int4_ops);
create index i4 on i (b nono);
create index i5 on i (a oc.test_int4_ops, b text_pattern_ops);
create index i6 on i (b varchar_ops);
\d i
select indexrelid::regclass, indclass[0]::int>=16384 from pg_index where indrelid='i'::regclass order by 1;
insert into i values (1,'a'); insert into i values (1,'b'); insert into i values (2,'b') on conflict (a test_int4_ops) do nothing;insert into i values (2,'c') on conflict (a test_int4_ops) do nothing;
select * from i order by a;
set enable_seqscan=off;
explain (costs off) select * from i where a=1;
reset enable_seqscan;
alter operator class test_int4_ops using btree rename to other_ops;
\d i
create table l (like i including all);
\d l
set search_path=public;
select pg_get_indexdef('oc.i5'::regclass), pg_get_partkeydef('oc.partkey_t'::regclass);
set search_path=oc,public;
drop operator class other_ops using btree;
select pg_describe_object(classid,objid,objsubid) a, pg_describe_object(refclassid,refobjid,refobjsubid) b, deptype from pg_depend where refclassid in (2616) and refobjid>=16384 and classid=1259 order by a collate "C",b collate "C";
drop function my_int4_sort(int,int) cascade;
select * from i order by a using <; select * from i order by a using >; select * from i order by a using =; select * from i order by b using ~<~;
select * from i order by a using <=;
create type ct as (f1 int, f2 text);
create function same(ct,ct) returns bool language sql as 'select $1.f1 is not distinct from $2.f1 and $1.f2 is not distinct from $2.f2';
create operator = (function=same,leftarg=ct,rightarg=ct);
create function cthash(ct,int8) returns int8 language sql as 'select hashint4extended($1.f1,$2)';
create operator class ct_hash_ops default for type ct using hash as operator 1 =(ct,ct), function 2 cthash(ct,int8);
create table tab8 (a ct,b int) partition by hash(a);
create table tab8_1 partition of tab8 for values with (modulus 2, remainder 0);
create table tab8_2 partition of tab8 for values with (modulus 2, remainder 1);
insert into tab8 select row(g,'x')::ct,g from generate_series(1,10) g;
select tableoid::regclass,b from tab8 order by b;
\d tab8
drop type ct;
drop schema oc cascade;
