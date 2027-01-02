-- CREATE, ALTER and DROP COLLATION, and what has a collation: columns, domains,
-- composite types, indexes, partition keys, views and expressions
create collation a1 (locale='C.UTF-8');
create collation a2 (locale='c.utf-8');
create collation a3 (locale='en_US');
create collation a5 (locale='C');
create collation a6 (locale='posix');
create collation a7 (lc_collate='C', lc_ctype='C.UTF-8');
create collation a8 (provider=icu, locale='und');
create collation a9 (provider=builtin, locale='C.UTF8');
create collation a10 (provider=builtin, locale='en');
create collation a11 (provider=libc, locale='C', version='5');
create collation a12 (provider=builtin, locale='C', deterministic=false);
create collation a13 (provider=builtin, locale='C', rules='x');
create collation a14 from "C.utf8";
create collation a15 from unicode;
create collation a16 from "default";
create collation a17 (lc_collate='C.UTF-8', lc_ctype='C');
select collname, collprovider, collisdeterministic, collencoding, collcollate, collctype, colllocale, collicurules, collversion, pg_collation_actual_version(oid) from pg_collation where oid>16383 order by 1;
select 'x' collate a15 < 'y';
select 'x' < 'y' collate unicode;
alter collation a11 refresh version;
alter collation a9 refresh version;
alter collation "default" refresh version;
alter collation "C" refresh version;
drop collation "C";
drop collation if exists zz, a1;
drop collation "C";
create table ctt (a text collate a5);
drop collation a5;
create view cvv as select 'x' collate a6 as c;
create domain cdd as text collate a7;
create type ctc as (a text collate a9);
create index cii on ctt (a collate a14);
create function cff(text) returns text language sql begin atomic select $1 collate a17; end;
create table ctp (a text) partition by range (a collate a9);
create table ctk (a text check (a < 'x' collate a9), b text default ('x' collate a9));
drop collation a5, a6,a7,a9,a14,a17 ;
drop collation a5, a6,a7,a9,a14,a17 cascade;
drop table ctt, ctp, ctk;
\dO
select 'C'::regcollation, '"default"'::regcollation::oid, 'nope'::regcollation;
select to_regcollation('C'), to_regcollation('no');
select pg_collation_for('a' collate "C"), pg_collation_for(1);
select collation for ('x' collate "POSIX");
select collation for ('x');
create table ct (a text collate "C", b text collate "POSIX", c text, n int);
create table cl (like ct);
\d cl
create view cv as select a, b, lower((c||c) collate "POSIX") from ct;
\d cv
\d+ cv
select table_name, column_name, collation_name from information_schema.columns where table_name in ('ct','cv') order by 1, ordinal_position;
create table c_as as select a, b||'x' as b, c from ct;
\d c_as
create table c_bad as select a||b as x from ct;
create view c_bad as select a||b as x from ct;
create materialized view cm as select b from ct;
\d cm
insert into ct values ('a','b','c',1),('x','y','z',2);
select * from ct where a < b;
select * from ct where a < b collate "C" order by b;
select a || b from ct order by 1;
select a || b from ct group by 1;
select a, b from ct order by a || b;
select string_agg(a, b order by a||b) from ct;
select row_number() over (order by a||b) from ct;
select a from ct union select b from ct;
select a from ct union all select b from ct order by 1;
select a from ct union all select b from ct;
select coalesce(a,b) < 'x' from ct;
select case when a < 'b' collate "POSIX" then a else b end < 'x' from ct;
select case a when 'a' then 'x' end < 'y' collate "POSIX" from ct;
select (a, b) < (b, a) from ct;
select (a, b) < ('b', 'c') from ct;
select a in ('a' collate "POSIX", 'b') from ct;
select a in (b, 'b') from ct;
select a = any(array[b]) from ct;
select upper(a||b), lower(a||b), initcap(a||b), a||b like 'x', a||b ~ 'x', a||b ilike 'x' from ct;
select upper(a||b) from ct;
select a||b like 'x' from ct;
select a||b ~ 'x' from ct;
select a||b ilike 'x' from ct;
select a from ct where a = (select b from ct limit 1);
select * from (select a||b as q from ct) s where q < 'x';
select * from (select a||b as q from ct) s where q < 'x' collate "C";
with recursive r(x) as (select a from ct union all select x||'a' collate "POSIX" from r where length(x) < 4) select * from r;
values ('a' collate "C"), ('b' collate "POSIX");
select * from (values ('a' collate "C"), ('b')) v order by 1;
create index on ct (a collate "POSIX", b, c collate "C", (a||c), (b||c) collate "C");
create index on ct ((a||b));
create index on ct (n collate "C");
\d ct
select indcollation, indnkeyatts from pg_index where indrelid='ct'::regclass;
create table cp (a text collate "C", b text) partition by range (a collate "POSIX", b, (a||'x'));
\d cp
select partcollation from pg_partitioned_table where partrelid = 'cp'::regclass;
create table cp1 (b text, a text);
alter table cp attach partition cp1 for values from ('a','a','a') to ('b','b','b');
create table ci1 (a text collate "POSIX") inherits (ct);
create table ci2 (like ct); alter table ci2 alter a type text; alter table ci2 inherit ct;
alter table ct alter a type varchar collate "POSIX";
alter table ct alter n type int collate "C";
alter table ct add z text collate "C" collate "POSIX";
alter table ct add z text collate "nope";
alter table ct add z text collate "C" not null default 'x' check (z < 'y');
\d ct
create domain cd as text collate "C" check (value < 'z');
create domain cd2 as int collate "C";
\dD cd
create table ce (d cd, e cd collate "POSIX");
\d ce
select d < e from ce; insert into ce values ('a','b'); select d < e from ce;
create type cty as (x text collate "C", y text);
\d cty
create table cu (r cty); insert into cu values (row('a','b'));
select (r).x < 'b' collate "C", (r).x < ((r).y collate "POSIX"), (r).x < (select b from ct limit 1) from cu;
alter type cty alter attribute y type text collate "POSIX"; \d cty
create type cr as range (subtype = text, collation = "POSIX"); select rngcollation from pg_range where rngtypid = 'cr'::regtype;
select conname, pg_get_constraintdef(oid) from pg_constraint where conrelid = 'ct'::regclass order by 1;
insert into ct values (1) on conflict (a collate "C") do nothing;
create unique index on ct (c collate "POSIX");
insert into ct values ('q','q','q',3,'q') on conflict (c) do nothing;
insert into ct values ('q','q','q',3,'q') on conflict (c collate "C") do nothing;
insert into ct values ('q','q','q',3,'q') on conflict (c collate "POSIX") do nothing;
set client_min_messages = warning;
drop table if exists ct, cl, c_as, cp, cp1, ce, cu, ci1, ci2 cascade;
drop materialized view if exists cm; drop view if exists cv, cvv, c_bad;
drop type if exists cty, cr, ctc cascade; drop domain if exists cd, cdd cascade; drop function if exists cff;
drop collation if exists a1, a2, a5, a6, a7, a9, a11, a14, a17 cascade;
\d
\dT
\dO
