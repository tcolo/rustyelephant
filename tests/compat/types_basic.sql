-- Enums, domains and composite types: creating, using, altering and dropping them
-- (in a schema of its own, dropped at the end)
set client_min_messages = warning;
drop schema if exists types_basic cascade;
reset client_min_messages;
create schema types_basic;
set search_path = types_basic;

-- types of all three kinds
create type rainbow as enum ('red','orange','yellow','green','blue','purple');
select 'red'::rainbow, 'mauve'::rainbow;
select 'red'::rainbow;
create table et (col rainbow, n int);
insert into et values ('red',1),('orange',2),('blue',3),('green',4),(null,5);
select * from et order by col;
select * from et where col='orange';
select * from et where col>'orange' order by col;
select * from et where col='nope';
select min(col), max(col), count(distinct col) from et;
select enum_first(null::rainbow), enum_last('red'::rainbow), enum_range(null::rainbow), enum_range('orange'::rainbow,'green');
create index on et(col);
create unique index on et(col);
select * from et where col between 'orange' and 'green' order by 1;
alter type rainbow add value 'maroon' before 'red';
alter type rainbow rename value 'red' to 'crimson';
select * from et order by 1;
select enumlabel, enumsortorder from pg_enum where enumtypid='rainbow'::regtype order by 2;
create type rainbow as enum ('x');
drop type rainbow;
drop type rainbow cascade;
\d et
create domain posint as int check (value > 0) not null;
create domain dd as text default 'xx' constraint c1 check (length(value) < 5);
select 3::posint, '5'::posint;
select 0::posint;
select null::posint;
select '-1'::posint;
select 'abcdef'::dd;
create table dt (a posint, b dd, c int);
insert into dt(a) values (1);
insert into dt values (-1);
insert into dt(c) values (1);
insert into dt values (2,'yyyyyyy');
select * from dt;
select a+1, b||'x', a=1 from dt;
alter domain posint add constraint big check (value > 5);
alter domain posint add check (value <> 5);
alter domain posint drop constraint posint_check;
insert into dt values (-1);
insert into dt values (5);
\dD
create type comp as (a int, b text);
select row(1,'x')::comp, '(3,"a b")'::comp;
create table ct (c comp, d comp[]);
insert into ct values (row(1,'x'), array[row(2,'y')::comp]);
insert into ct values ('(5,zz)', '{"(1,a)","(2,b)"}');
select * from ct;
select (c).a, (c).b, (c).* from ct;
select c = row(1,'x')::comp from ct;
\d comp
\dT
\dT+
\d ct
select * from ct order by c desc;
create type bad as (x nosuch);
create domain bd as nosuch;
drop domain dd;
drop type comp;
set client_min_messages = warning; drop schema types_basic cascade; create schema types_basic; reset client_min_messages;

-- enums and composite types with JSON, views, ALTER TABLE and schemas
create type en as enum ('a','b');
begin;
alter type en add value 'c';
select 'a'::en;
select 'c'::en;
rollback;
begin;
alter type en add value 'c';
commit;
select 'c'::en;
begin;
create type e2 as enum();
alter type e2 add value 'z';
select 'z'::e2;
rollback;
select * from pg_input_error_info('zz','en');
select * from pg_input_error_info('a','en');
create type jc as (a int, b en, c int[]);
create type jo as (x jc, y jc[]);
select * from json_populate_record(null::jo, '{"x":{"a":1,"b":"b","c":[1,2]},"y":[{"a":2}]}');
select json_populate_record(row(1,'a','{}')::jc, '{"a":5}');
select to_json(row(1,'a','{3}')::jc), row_to_json(row(1,'a')), json_build_object('k','a'::en), to_jsonb('a'::en);
select json_agg(x) from json_populate_recordset(null::jc, '[{"a":1},{"a":2}]') x;
create table fn (a text, b text);
create table ppl (f fn, d int);
insert into ppl values (('x','y'),1);
alter table fn add column s text default '';
alter table fn add column s text;
select * from ppl;
alter table fn drop column a;
select * from ppl;
alter table fn alter column b type varchar(3);
create table self (a int);
alter table self add column b self;
alter table self add column b self[];
select fn from fn;
select ppl from ppl;
select row(ppl.*) from ppl;
select ppl.* from ppl;
select (ppl).f.b from ppl;
select (ppl.f).b, count(*) from ppl group by (ppl.f).b;
select ppl is null, ppl.f is null, ppl is not null from ppl;
create view v as select (f).b, f, row(1,2) as r, ppl from ppl;
\d+ v
create table own (id int, k en default 'b', arr en[] default '{a,b}', check (k <> 'c'));
\d own
insert into own default values;
insert into own values (1,'c');
select * from own order by k;
alter table own alter k type text;
\d own
alter table own alter k drop default;
alter table own drop constraint own_k_check;
alter table own alter k type text;
alter table own alter k type en using k::en;
select * from own;
create function ef(anyenum) returns text language sql as $$ select $1::text $$;
select ef('a'::en);
select ef(1);
create function ep(e en) returns en language plpgsql as $$ begin case e when 'a' then return 'b'; else return enum_last(e); end case; end $$;
select ep('a'), ep('b');
select array_agg(e) from unnest(enum_range(null::en)) e;
select 'a'::en = any(arr) from own;
select 'a'::en in ('a','b');
select 'a' < 'b'::en;
select 'a'::en::text || 'x';
select 'a'::text::en;
select 'a'::text = 'a'::en;
select max(e) from unnest(array['a','c','b']::en[]) e;
select e, count(*) from unnest(array['a','c','b','a']::en[]) e group by e order by e desc;
create temp table te (e en);
create type pg_temp.tt as enum ('q');
select 'q'::pg_temp.tt;
create table perm (x pg_temp.tt);
create schema s1;
create type s1.t as enum ('m');
select 'm'::s1.t;
set search_path = s1, types_basic;
select 'm'::t;
create table s1.tab (x t);
\d s1.tab
set search_path = types_basic;
\d s1.tab
\dT s1.*
alter type s1.t set schema types_basic;
\d s1.tab
alter type t rename to t9;
\d s1.tab
create type t9 as (a int);
create table t9 (a int);
create type own as (a int);
drop schema s1;
drop schema s1 cascade;
drop type en;
create type mood as enum ('sad','ok');
create table person (name text primary key, m mood);
create index on person(m);
insert into person values ('a','ok'),('b','sad');
select * from person order by m;
set enable_seqscan=off;
select * from person where m = 'ok';
alter type mood add value 'mid' before 'ok';
insert into person values ('c','mid');
select * from person where m > 'sad' order by m;

set client_min_messages = warning;
drop schema types_basic cascade;
reset search_path;
reset client_min_messages;
reset enable_seqscan;
