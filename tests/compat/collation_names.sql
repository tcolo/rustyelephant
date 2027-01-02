-- Collations of users in stored definitions: names after renaming, and DROP
create schema cs; create collation cs.low (locale='C'); create collation mine from pg_unicode_fast; create collation "Odd Name" (provider=builtin, locale='C.UTF-8');
comment on collation mine is 'my own';
create domain dd as text collate cs.low; create type ct as (a text collate mine, b int, c varchar(5) collate "Odd Name");
create table t (a text collate mine, b text collate cs.low default ('x' collate "C") check (b collate "Odd Name" <> 'ß'), c ct, d dd, e varchar(10) collate "POSIX" not null, n int);
create index i1 on t (a, b collate "C" desc, (a||'x') collate mine, upper(d)) ; alter index i1 alter column 3 set statistics 321; alter index i1 set (fillfactor=60);
create unique index i2 on t (upper(a collate cs.low)) where b collate mine = 'q';
create view v as select a collate cs.low as x, a||'y' as y, case when b < 'z' collate "Odd Name" then a end z from t;
create materialized view mv as select a, b from t;
create table pt (a text collate mine, b text) partition by list (a collate cs.low) ;
create table pt2 (a text collate mine, b text) partition by range (a collate cs.low, b collate mine);
create table pt2_1 partition of pt2 for values from ('a','b') to ('c','d');
create table pt3 (a text collate mine, b text, primary key (b)) partition by hash (b); create table pt3_1 partition of pt3 for values with (modulus 1, remainder 0);
create table ch (z int) inherits (t);
create function f(x text) returns text language sql return upper(x collate mine);
create rule r as on insert to v do instead insert into t(a,e) values (new.x collate mine, 'e');
insert into t(a,b,e) values ('straße','a','b'),('é','b','c');
\d+ t
\d+ i1
\d i2
\d+ v
\d mv
\d+ pt
\d+ pt2
\d ch
\d ct
\dD+ dd
\dO Odd*
select f('ß'), upper(a), upper(a collate cs.low) from t order by 1;
select pg_get_functiondef('f'::regproc);
alter collation cs.low rename to "LOW x"; alter collation mine set schema cs; alter schema cs rename to "C s";
\d+ t
\d+ v
\d i1
\d+ pt
\d+ pt2
\d dd
select pg_get_functiondef('f'::regproc);
insert into v(x) values ('wß');
select * from v;
drop collation "C s".mine;
drop collation "C s".mine cascade;
\d t
\d v
\d pt2
\d pt3
\d ct
drop view if exists v; drop collation if exists "C s"."LOW x" restrict;
\d t
\d+ pt
set client_min_messages = warning;
-- a composite type is a relation, too
create table ct (a int);
create table cl (like ct); \d cl
select * from ct;
insert into ct values (1);
drop table ct;
create view ct as select 1;
create index on ct (b);
drop schema if exists "C s" cascade; drop table if exists t, pt, pt2, pt3, ch, cl cascade;
drop function if exists f(text); drop type if exists ct cascade; drop domain if exists dd cascade;
drop collation if exists mine, "Odd Name" cascade;
\d
\dT
\dO
