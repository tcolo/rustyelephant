create type pt as (id int, name text);
create table p1 of pt; create table if not exists p1 of pt; \d p1
create table p2 of pt (id with options primary key, unique(name)); create table p3 of pt (primary key(id), name with options default 'x');
\d p2
\d p3
create table p4 of pt (zz with options not null); create table p4 of pt (id primary key, id not null);
insert into p1 values (1,'a'); insert into p3(id) values (4);
create function nl(pt) returns int language sql as $$ select length($1.name) $$;
select id, nl(p1) from p1; select nl(p3) from p3; select p3::pt from p3; select (p3::pt).name from p3;
alter table p1 add column z int; alter table p1 drop column id; alter table p1 rename id to y; alter table p1 alter name type varchar;
alter type pt add attribute z int; alter type pt add attribute z int cascade; \d p1
select * from p1; alter type pt rename attribute z to zz cascade; select * from p3; alter type pt drop attribute zz cascade;  alter type pt alter attribute id type int8 cascade; \d p2
alter table p1 not of; alter table p1 not of; \d p1
alter table p1 of pt; alter table p1 not of; alter table p1 add x int; alter table p1 of pt;
create table st(a int); create table p5 of st; create type en as enum('a'); create table p5 of en; create table p5 of nothing;
alter table p2 inherit st; 
create table par(a int, b text); create table chi(c int) inherits (par); insert into chi values (1,'q',3);
select chi::par from chi; create function pf(par) returns text language sql as 'select $1.b'; select pf(chi) from chi; select chi.pf from chi;
drop type pt; drop type pt cascade; drop table chi, par, st cascade; drop type en; 
select 5::information_schema.cardinal_number, 'abc'::information_schema.sql_identifier, 'YES'::information_schema.yes_or_no;
select (-5)::information_schema.cardinal_number; select 'yep'::information_schema.yes_or_no; select pg_typeof('a'::information_schema.character_data);
create table isd(a information_schema.sql_identifier, b information_schema.time_stamp default now()); insert into isd values ('q'); select a from isd where a = 'q'; \d isd
drop table isd;
