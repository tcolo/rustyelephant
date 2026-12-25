-- values that are larger than a row can be
create table b(id int primary key, a text, j jsonb, x bytea, n int);
create function noise(seed int, n int) returns text language sql immutable as $$ select substr(string_agg(md5(seed||'_'||i), ''), 1, n) from generate_series(1, n/32+1) i $$;
insert into b select g, noise(g, 20000), jsonb_build_object('k', noise(g+1, 9000), 'v', g), decode(noise(g+2, 8000),'hex'), g from generate_series(1,20) g;
insert into b values (100, repeat('abc', 500000), null, null, 1), (101, noise(5, 3000000), null, null, 2);
select id, length(a), md5(a), md5(j::text), md5(x), n from b order by id;
update b set n = n + 1; update b set a = a || 'z' where id % 3 = 0; update b set j = j || '{"q":1}' where id = 4;
begin; update b set a = noise(id, 50000); delete from b where id = 2; savepoint s; update b set a = 'short'; rollback to s; select sum(length(a)) from b; rollback;
select id, length(a), md5(a), md5(j::text), md5(x), n from b order by id;
update b set id = id + 1000 where id < 5; delete from b where id = 9;
select id, length(a), md5(a) from b where a like '%z' order by id;
create index on b (md5(a)); select id from b where md5(a) = md5(noise(7,20000));
select sum(n) from b; select a from b where id=1001 \gset
select length(:'a');
create table c as select * from b; select count(*), md5(string_agg(a, '' order by id)) from c;
truncate b; select count(*) from b; insert into b values (1, noise(1,10000)); select md5(a) from b;
create table nokey(a text); insert into nokey select noise(g, 5000) from generate_series(1,10) g; delete from nokey where a = noise(3,5000); select count(*), md5(string_agg(a,'' order by a)) from nokey;
drop table b, c, nokey; drop function noise;
-- STORAGE and COMPRESSION
create table s1(a text storage external, b text storage main compression pglz, c text compression pglz, d int, e text storage default compression default, f numeric storage plain);
\d+ s1
create table s2(a int storage external);
create table s2(a int compression pglz);
create table s2(a text storage foo);
create table s2(a text compression foo);
create table s2(a text compression lz4);
alter table s1 alter a set storage plain, alter c set compression default, alter d set storage plain;
alter table s1 alter d set storage main;
alter table s1 alter d set compression pglz;
alter table s1 alter zz set storage main;
\d+ s1
create table s3(like s1 including storage), s3b(like s1);
create table s3(like s1 including storage);
create table s4(like s1 including compression including storage);
\d+ s3
\d+ s4
create table p1(a text storage main); create table p2(a text);
create table ch(x int) inherits(p1); create table ch2() inherits (p1,p2);
create table ch3(a text storage external compression pglz) inherits (p1);
\d+ ch
\d+ ch3
alter table p1 alter a set storage external; 
\d+ ch
alter table p1 alter a set compression pglz;
\d+ ch
alter table ch3 alter a type varchar;
\d+ ch3
insert into s1 values (repeat('x',7000), repeat('y',100000), repeat('z',100000), 1, md5('e'), 5);
select length(a), length(b), length(c), d, e, f from s1;
alter table s1 set (toast_tuple_target = 200);
insert into s1(b) select string_agg(md5(i::text),'') from generate_series(1,200) i;
select length(b), md5(b) from s1;
create index on s1(e);
select attname, attstorage, attcompression from pg_attribute where attrelid in ('s1'::regclass,'s1_e_idx'::regclass) and attnum > 0 order by attrelid, attnum;
drop table s1, s3, s4, p1, p2, ch, ch3;
-- a subquery in an expression of PL/pgSQL, and VACUUM in a transaction
create table one(id int primary key, a text); insert into one select g, repeat(md5(g::text), 300) from generate_series(1, 20) g;
do $$ declare s int := 0; begin for i in 1..20 loop s := s + (select length(a) from one where id = i); end loop; raise notice '%', s; end $$;
begin; vacuum one; select 1; rollback;
drop table one;
-- materialized views
create table mt(id int primary key, a text); insert into mt select g, repeat(md5(g::text), 1000) from generate_series(1,5) g;
create materialized view mv as select id, a || 'x' b from mt; create unique index on mv(id);
select id, length(b), md5(b) from mv order by id;
alter materialized view mv alter b set storage external;
alter materialized view mv alter b set compression pglz;
\d+ mv
update mt set a = a || id where id > 3; refresh materialized view concurrently mv; select id, length(b), md5(b) from mv order by id;
refresh materialized view mv; select id, length(b), md5(b) from mv order by id;
drop materialized view mv; drop table mt;
