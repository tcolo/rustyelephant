-- Domains: constraints, defaults, domains over domains, arrays and composite types
-- (in a schema of its own, dropped at the end)
set client_min_messages = warning;
drop schema if exists types_domain cascade;
reset client_min_messages;
create schema types_domain;
set search_path = types_domain;

-- domains
create domain d1 as int check (value > 0);
create domain d2 as d1 check (value < 100) default 7;
create domain arrd as int[] check (array_length(value,1) = 2);
create table t (a d1, b d2, c arrd, d d1[]);
insert into t(a) values (3);
insert into t values (1, 200, '{1,2}', '{1,2}');
insert into t values (1, -2, '{1,2}', '{1,2}');
insert into t values (1, 2, '{1}', '{1,2}');
insert into t values (1, 2, '{1,2}', array[4,5]);
insert into t values (1, 2, array[1,2], array[4,5]::d1[]);
select * from t;
update t set a = a - 10;
update t set c[2] = 9;
update t set c[3] = 9;
select c[1], c from t;
update t set b = default;
select * from t;
select 5::d2 + 1, pg_typeof(5::d2), pg_typeof(5::d2+1);
select pg_typeof(c), pg_typeof(c[1]), pg_typeof(d) from t limit 1;
select coalesce(a, 4) , case when a > 1 then a else b end, a = b, a in (1,2), a::text, a::numeric from t;
select array[a,b] from t;
select a from t union select 1.5;
select max(a), sum(a) from t;
create domain vc as varchar(3);
select 'abcd'::vc;
select 'abcd'::text::vc;
create table v (x vc);
insert into v values ('abcd');
insert into v values ('abc');
select x || 'z' from v;
create domain nn as text not null;
create table n (a int, b nn);
insert into n(a) values (1);
insert into n values (1,'x');
select * from n left join t on false;
select n2.b from n left join n n2 on n2.a = 5;
create function f(d1) returns d2 language sql as 'select $1 * 2';
select f(3);
select f(-3);
select f(60);
create function g(x d1) returns d1 language plpgsql as $$ declare y d2 := 5; begin y := x; return y - 3; end $$;
select g(10);
select g(2);
select g(1000);
\copy t(a) from stdin
5
-5
\.
create domain bad as int check (value > (select 1));
create domain bad as int check (nosuch > 1);
create domain bad as int default 'x';
create domain bad as int unique;
create domain bad as int not null null;
create domain bad as int references t;
create domain d1 as int;
create domain anyx as anyelement;
create domain bad int constraint a check (value > 1) constraint a check (value > 2);
alter domain d1 set not null;
alter domain d1 drop constraint nosuch;
alter domain d1 drop constraint if exists nosuch;
alter domain d1 add constraint x check (value > 2);
alter domain d1 add constraint x check (value > 2) not valid;
alter domain d1 validate constraint x;
alter domain d1 rename constraint x to y;
alter domain d1 set default 3;
alter domain d1 drop default;
alter domain d1 rename to dd1;
alter domain d1 owner to postgres;
\dD
select conname, pg_get_constraintdef(oid), contype, convalidated from pg_constraint where connamespace = 'types_domain'::regnamespace and contypid <> 0 order by 1;
drop domain dd1;
drop domain dd1 cascade;
\d t
create domain ordered as int check (value >= 0);
select 1::ordered < 2::ordered;
create index on n(b);
select * from n where b = 'x';
select * from n order by b;
comment on domain ordered is 'hi';
comment on constraint ordered_check on domain ordered is 'c';
select obj_description('ordered'::regtype,'pg_type');
create domain money2 as numeric(5,2);
select 1234.567::money2;
select 12.345::money2;
create table m(x money2);
insert into m values (1.005);
select * from m;
select pg_input_is_valid('5','ordered'), pg_input_is_valid('-5','ordered'), pg_input_is_valid('junk','ordered'), pg_input_is_valid('5','nosuch');
create type comp as (a d2, b int);
select row(500,1)::comp;
select '(500,1)'::comp;
select '(5,1)'::comp;
prepare p(ordered) as select $1;
execute p(1);
execute p(-1);
set client_min_messages = warning; drop schema types_domain cascade; create schema types_domain; reset client_min_messages;

-- domains in arrays, rows and PL/pgSQL
create type two as (a int, b int);
create type en as enum ('a','b');
create domain di as int check (value > 0);
create domain dt as two check ((value).a > 0);
create table cc as select row(1,2)::two t, 'a'::en e, 3::di d, array['a','b']::en[] ae;
\d cc
select * from cc;
select * from unnest(array[(1,2),null,(3,4)]::two[]) with ordinality as x(p,q,o);
select x from unnest(array[(1,2),null]::two[]) x;
select * from cc, unnest(array[t, t]) u where u.a = 1;
select * from unnest(array[(1,2)]::dt[]);
do $$ declare x two; y dt := (1,2); begin x.a := 1; y.a := y.a + 1; raise notice '% %', x, y; y.a := -1; end $$;
do $$ declare x dt; begin raise notice '%', x; x := null; x := (1,2); raise notice '%', x.b; select -1, 2 into x; end $$;
do $$ declare r cc; begin select * into r from cc; r.t.a := 5; raise notice '%', r; r.t.zz := 5; end $$;
do $$ declare r cc; begin r.t.a := q.t.a + 1; end $$;
do $$ declare r cc; begin r.d := r.t.a + 1; end $$;
do $$ declare r two[]; begin r[1] := (1,2); r[1].b := 9; r[2].a := 3; raise notice '%', r; r[1].c := 2; end $$;
do $$ declare i int; begin i := x.y.z; end $$;
do $$ declare i int; begin i.a := 1; end $$;
do $$ declare x di; begin null; end $$;
create domain dn as int not null;
do $$ declare x dn; begin null; end $$;
do $$ declare x dn := 1; begin x := null; end $$;
create function f(x dt) returns dt language plpgsql as $$ begin x.a := x.a - 1; return x; end $$;
select f((3,4));
select (f((3,4))).a;
select f((1,4));
select * from f((3,4));
select f(row(0,1));
create function g() returns setof dt language plpgsql as $$ begin return next (1,2)::dt; return query select 3,4; end $$;
select * from g();
select g();
create function h(di) returns di language sql as 'select $1 - 1';
select h(2);
select h(1);
create view vv as select cc from cc;
\d+ vv
select cc.t is not null, (cc.*) is null from cc;
insert into cc(t.a, t.b) values (7, 8);
select * from cc;
update cc set t.a = 9 where (t).a = 7 returning t;
insert into cc (ae[2]) values ('a');
select ae from cc;
drop type two cascade;
drop type en, di, dn cascade;
\d cc

set client_min_messages = warning;
drop schema types_domain cascade;
reset search_path;
reset client_min_messages;
