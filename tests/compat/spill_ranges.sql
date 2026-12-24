-- sorts, groupings and joins of ranges that go to disk
create type spw as range(subtype=text, collation="C"); create domain spd as int; create type spdr as range(subtype=spd);
create table sp as select i, int4range(i*7919%100003, i*7919%100003 + i%50) r, int8multirange(int8range(i%1000,i%1000+3), int8range(5000+i%7,null)) m, spw(md5((i%5000)::text), null) w, spdr((i%900)::spd,(i%900+9)::spd,'(]') d, repeat('x',100) pad from generate_series(1,60000) i;
set work_mem='64kB'; set enable_indexscan=off;
select md5(string_agg(r::text||m::text||w::text||d::text||i, ',' order by r, m desc, w, d, i)) from sp;
select count(*), sum(n), md5(string_agg(r::text||n, ',' order by r)) from (select r, count(*) n from sp group by r) x;
set enable_sort=off; select count(*), sum(n), md5(string_agg(w::text||n, ',' order by w)) from (select w, count(*) n from sp group by w) x;
select count(*), sum(n), md5(string_agg(m::text||d::text||n, ',' order by m, d)) from (select m, d, count(*) n from sp group by m, d) x; reset enable_sort;
set enable_mergejoin=off; set enable_nestloop=off; select count(*), sum(a.i::bigint*b.i%977) from sp a join sp b on a.r=b.r and a.w=b.w; select count(*) from sp a join sp b on a.m=b.m and a.d=b.d where a.i<20000;
set enable_hashjoin=off; set enable_mergejoin=on; select count(*), sum(a.i::bigint*b.i%977) from sp a join sp b on a.r=b.r and a.w=b.w;
select range_agg(r), range_intersect_agg(m) from (select r, m from sp order by i limit 30000) x where r <@ int4range(100,400);
drop table sp; drop type spdr; drop domain spd; drop type spw;
