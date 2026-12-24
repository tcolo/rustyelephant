-- CREATE, ALTER and DROP OPERATOR, and what uses operators
create type cx as (r float8, i float8);
create function cx_add(cx, cx) returns cx language sql immutable as 'select row($1.r+$2.r, $1.i+$2.i)::public.cx';
create function cx_eq(a cx, b cx) returns boolean language plpgsql immutable strict as 'begin return a.r=b.r and a.i=b.i; end';
create function cx_ne(a cx, b cx) returns boolean language sql immutable strict as 'select not cx_eq($1,$2)';
create function cx_abs(cx) returns float8 language sql immutable strict as 'select sqrt($1.r*$1.r+$1.i*$1.i)';
create operator + (leftarg=cx, rightarg=cx, function=cx_add, commutator=+);
create operator === (leftarg=cx, rightarg=cx, procedure=cx_eq, commutator= ===, negator= !==, restrict=eqsel, join=eqjoinsel);
select row(1,2)::cx !== row(1,2)::cx;
create operator !== (leftarg=cx, rightarg=cx, procedure=cx_ne);
create operator @@@ (rightarg=cx, function=cx_abs);
create operator ### (leftarg=int4, rightarg=int4, function=int4pl);
create operator <-< (leftarg=int4, rightarg=int4, function=int4lt, restrict=scalarltsel);
select '(1,2)'::cx + '(3,4)'::cx, '(1,2)'::cx === '(1,2)', '(1,2)'::cx !== '(1,2)', @@@ '(3,4)'::cx, 3 ### 4, 3 <-< 4;
select oprname, oprleft::regtype, oprright::regtype, oprresult::regtype, oprcom::regoperator, oprnegate::regoperator, oprcode, oprrest, oprjoin, oprcanmerge, oprcanhash, oprkind from pg_operator where oid>16383 order by oprname::text collate "C",1,2;
create table t(a int, b cx); insert into t select g, row(g, g%3)::cx from generate_series(1,20) g;
select a from t where b === row(4,1)::cx; select a from t where a <-< 4 order by a; select sum(a ### 1) from t;
explain (costs off, verbose) select a from t where b === row(4,1)::cx and a <-< 4 and a ### 1 = 3;
select t1.a, t2.a from t t1 join t t2 on t1.b === t2.b and t1.a <-< 5 order by 1;
select '(1,2)'::cx === any (array['(1,1)'::cx,'(1,2)']), '(1,2)'::cx === all (array['(1,1)'::cx,'(1,2)']), 1 <-< any(array[0,null]), 1 <-< any('{}'::int[]), 5 <-< all(array[6,7]);
create view v as select a, b + b as bb, a operator(public.###) 1 as c, @@@ b d from t where b === b or a = 3;
select pg_get_viewdef('v'::regclass); select * from v order by a limit 3;
create index on t ((a ### 1)); \d t
drop function cx_add(cx,cx);
drop operator +(cx,cx);
drop operator ###(int,int);
drop operator if exists ###(int,text), nosuch.###(int,int), ###(nosuch,int);
drop operator =(int,int);
create schema s1; alter operator + (cx,cx) set schema s1; select '(1,2)'::cx + '(3,4)'::cx; select '(1,2)'::cx operator(s1.+) '(3,4)'::cx; select * from v order by a limit 2;
select pg_get_viewdef('v'::regclass);
set search_path=s1; select * from public.v order by a limit 2; select pg_get_viewdef('public.v'::regclass); reset search_path;
alter schema s1 rename to s2; select pg_get_viewdef('v'::regclass); select 'pg_catalog.+(int,int)'::regoperator, '+(int4,int8)'::regoperator, 's2.+(cx,cx)'::regoperator, '###'::regoper, 's2.+'::regoper;
select '+'::regoper; select '+(int)'::regoperator; select to_regoperator('###(int,text)'), to_regoper('nosuch');
comment on operator ###(int,int) is 'plus'; select obj_description('###(int,int)'::regoperator,'pg_operator');
\do ###
\do+ +
select pg_describe_object(classid,objid,objsubid), pg_describe_object(refclassid,refobjid,refobjsubid), deptype from pg_depend where classid='pg_operator'::regclass and objid>16383 order by 1 collate "C",2 collate "C";
create operator === (leftarg=cx, rightarg=cx, procedure=cx_eq);
create operator +- (leftarg=int4, rightarg=int4, function=int4pl); create operator = (leftarg=int4, rightarg=int4, function=nosuch);
create operator %% (leftarg=int4, function=int4pl); create operator %% (rightarg=int4, function=int4pl); create operator %% (rightarg=int4, function=int4abs, foo=3, "Commutator" = 1, commutator = %%);
create operator %% (rightarg=int4, function=int4abs, negator=!!!);
select * from t order by a using <-<;
drop schema s2 cascade; drop type cx cascade; drop table t cascade;
select count(*) from pg_operator where oid>16383; drop operator ###(int,int), <-<(int,int); 
