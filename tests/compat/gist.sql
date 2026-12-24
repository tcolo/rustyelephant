-- GiST, SP-GiST and hash indexes
-- Compared with PostgreSQL 19 (see run.sh)
drop schema if exists gs cascade; create schema gs; set search_path=gs,public;
create table r (id int primary key, ir int4range, nr numrange, mr int4multirange, t text);
insert into r select g, int4range(g, g+g%10), numrange(g, g+3.5), int4multirange(int4range(g,g+2),int4range(g+5,g+7)), 't'||g%50 from generate_series(1,2000) g;
insert into r select 3000+g, 'empty','empty','{}','e' from generate_series(1,20) g;
insert into r select 4000+g, int4range(null,g*100), numrange(g*100,null), int4multirange(int4range(null,g)), null from generate_series(1,20) g;
insert into r values (5000,null,null,null,null);
create index r_ir on r using gist (ir);
create index r_nr on r using gist (nr range_ops);
create index r_mr on r using gist (mr);
create index r_two on r using gist (ir, nr) where id > 100;
create index r_t on r using hash (t);
create index r_sp on r using spgist (nr);
create unique index on r using gist (ir);
create index on r using hash (id, t);
create index on r using spgist (ir, nr);
create index on r using gist (ir desc);
create index on r using gist (ir nulls first);
create index on r using hash (t desc);
create index on r using gist (id);
create index on r using gist (t);
create index on r using nope (t);
create index on r using heap (t);
create index on r using gist (ir multirange_ops);
create index on r using gist (ir int4_ops);
analyze r;
\d r
select indexrelid::regclass, indclass, (select amname from pg_am a, pg_class c where a.oid=c.relam and c.oid=indexrelid) from pg_index where indrelid='r'::regclass order by indexrelid::regclass::text collate "C";
set enable_seqscan=off; 
explain (costs off) select id from r where ir @> 77;
explain (costs off) select id from r where ir && int4range(77,80) and id<90;
explain (costs off) select ir from r where ir && int4range(77,80);
explain (costs off) select id from r where int4range(77,80) @> ir;
explain (costs off) select id from r where 77 <@ mr;
explain (costs off) select id from r where t='t7';
explain (costs off) select id from r where nr = numrange(10,13.5);
explain (costs off) select id from r where ir is null;
set enable_bitmapscan=off;
explain (costs off) select id from r where ir @> 77;
explain (costs off) select ir from r where ir && int4range(77,80);
explain (costs off) select id from r where t='t7';
explain (costs off) select mr from r where mr @> 5;
create temp table q(n int, w int4range);
insert into q values (1,'[5,9)'),(2,'empty'),(3,'(,20)'),(4,'[1990,)'),(5,'[500,500]'),(6,'(,)'),(7,'[3000,4000)');
do $$ declare o text; a bigint; b bigint; c record; e text; begin
 foreach o in array array['&&','@>','<@','<<','>>','&<','&>','-|-','='] loop for c in select * from q order by n loop
  foreach e in array array['ir','mr'] loop
   if e='mr' and o='=' then continue; end if;
   set local enable_seqscan=off; set local enable_indexscan=on;
   execute format('select count(*), sum(id) from r where %I %s %L::int4range',e,o,c.w) into a,b;
   raise notice '% % %: % %',e,o,c.w,a,b;
   if o not in ('&<','&>') then execute format('select count(*), sum(id) from r where %L::int4range %s %I',c.w,o,e) into a,b; raise notice 'rev % % %: % %',e,o,c.w,a,b; end if;
  end loop; end loop; end loop; end $$;
select count(*) from r where ir @> 1500; select count(*) from r where mr @> 1500; select count(*) from r where nr @> 1500.2; select count(*) from r where ir is not null; select id from r where ir is null;
select id from r where ir='empty' order by id limit 3;
update r set ir=int4range(100000,100010) where id=5; select id from r where ir @> 100001; select count(*) from r where ir=int4range(5,10);
delete from r where ir @> 100001; select id from r where ir @> 100001;
begin; insert into r values (7000,'[200000,200005)'); select id from r where ir && '[200001,200002)'; savepoint a; delete from r where id=7000; select id from r where ir && '[200001,200002)'; rollback to a; select id from r where ir && '[200001,200002)'; rollback; select id from r where ir && '[200001,200002)';
select id from r where t='t7' and id<100 order by id; select id from r where t is null order by id limit 2;
create table l (like r including all); \d l
create table p (a int, w int4range) partition by range (a); create index on p using gist (w); create table p1 partition of p for values from (0) to (10); \d p1
create table p2 (a int, w int4range); create index p2w on p2 using gist (w); alter table p attach partition p2 for values from (10) to (20); \d p2
drop schema gs cascade;
