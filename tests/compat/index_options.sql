-- WITH, USING INDEX, REPLICA IDENTITY
-- WITH
create table w(a int, b text) with (fillfactor=70, autovacuum_enabled=off);
create index w1 on w (a) with (fillfactor=50, deduplicate_items=off); create index w2 on w using hash (a) with (fillfactor=33);
create index w3 on w (a) with (buffering=on); create index w3 on w (a) with (fillfactor=5); create index w3 on w (a) with (fillfactor=50, fillfactor=60);
create index w3 on w (a) with (x.fillfactor=5); create index w3 on w (a) with (deduplicate_items=7); create index w3 on w(a) with (fillfactor);
create index w3 on w(a) with (deduplicate_items);
alter table w add constraint wu unique (a) with (fillfactor=80), add primary key (b) with (fillfactor=81), add exclude (a with =) with (fillfactor=82) where (a>1);
\d+ w
select relname, reloptions from pg_class where relname in ('w','w1','w2','w3','wu','w_pkey','w_a_excl') order by 1;
select pg_get_indexdef(indexrelid) from pg_index where indrelid='w'::regclass order by 1;
select pg_get_constraintdef(oid) from pg_constraint where conrelid='w'::regclass order by 1;
alter index w1 set (fillfactor=51); alter index w1 reset (deduplicate_items); alter index w_pkey set (fillfactor=52); alter index w1 set (nope=1); alter index w1 reset (nope); alter index w1 reset (fillfactor=1);
alter index if exists nope set (fillfactor=1); alter index nope set (fillfactor=1); alter index w set (fillfactor=11);
alter table w set (fillfactor=71, parallel_workers=2); alter table w reset (autovacuum_enabled); alter table w set (fillfactor=1); alter table w set (nope=2); alter table w reset (fillfactor=2);
select relname, reloptions from pg_class where relname in ('w','w1','w2','w3','wu','w_pkey','w_a_excl') order by 1;
create table w4 (like w including all);
\d+ w4
alter table w alter column a type bigint; alter table w rename to ww;
select relname, reloptions from pg_class where relname in ('ww','w1','w2','w3','wu','w_pkey','w_a_excl') order by 1;
create table wp(a int) partition by list (a); alter table wp set (fillfactor=50); alter table wp reset (fillfactor); drop table wp;
create table wc(a int primary key with (fillfactor=70), b int unique nulls not distinct with (fillfactor=75));
\d wc
select relname, reloptions from pg_class where relname like 'wc%' order by 1;
create table was with (fillfactor=44) as select 1 a; select reloptions from pg_class where relname='was';
drop table ww, w4, wc, was;
-- USING INDEX
create table u(a int, b varchar(10), c char); insert into u values (1,2),(3,4),(5,6);
create unique index u1 on u(a,b); alter table u add primary key using index u1;
\d u
\d u1
create unique index u2 on u(b,a) include (c) with (fillfactor=60);
alter table u drop constraint u1, add constraint u_new primary key using index u2;
\d u
\d u_new
select pg_get_constraintdef(oid) from pg_constraint where conrelid='u'::regclass and contype='p';
drop index u_new;
create unique index u3 on u(a desc); alter table u add unique using index u3;
create unique index u4 on u(b collate "POSIX"); alter table u add unique using index u4;
create index u5 on u(a); alter table u add unique using index u5;
create unique index u6 on u((a+1)); alter table u add unique using index u6;
create unique index u7 on u(a) where a>1; alter table u add unique using index u7;
create unique index u8 on u(b varchar_pattern_ops); alter table u add constraint xx unique using index u8;
alter table u add unique using index nope; alter table u add unique using index u; alter table u add unique using index u_new;
create table u_o(a int unique, b int); create unique index u_oi on u_o(b); alter table u add unique using index u_oi; alter table u add unique using index u_o_a_key;
create unique index u9 on u(a); comment on index u9 is 'hello'; alter table u add constraint uu unique using index u9 deferrable initially deferred;
\d u
create unique index ua on u(a); alter table u add constraint uu unique using index ua; alter table u add constraint u3 unique using index ua; alter table u add primary key using index ua;
alter table u add constraint u_new unique using index ua;
select conname, condeferrable, condeferred, obj_description(conindid,'pg_class') from pg_constraint where conrelid='u'::regclass and contype <> 'n' order by 1;
begin; insert into u values (1,'x','c'); commit; insert into u values (9,null);
create unique index un on u_o(b) nulls not distinct; alter table u_o add primary key using index un;
create table bad(a int, unique using index un); create table bad(a int, primary key using index un);
insert into u_o values (1,null); alter table u_o add primary key using index u_oi;
delete from u_o; insert into u_o values (2,1),(1,2); alter table u_o add primary key using index u_oi; table u_o; insert into u_o values (3,2);
\d u_o
drop table u, u_o;
create table pc(a int, b int); create unique index pcu on pc(b); create table pcc () inherits (pc); alter table pc add constraint pcpk primary key using index pcu;
\d+ pc
\d+ pcc
drop table pc cascade;
create table pp(a int) partition by hash(a); create unique index on pp (a); alter table pp add primary key using index pp_a_idx; drop table pp;
create table at(f1 int); insert into at values (42),(43); create unique index ati on at(f1); alter table at add primary key using index ati, alter f1 type bigint;
\d at
drop table at;
-- replica identity
create table r(id serial primary key, a text not null, b text not null, n text, constraint rd unique (a,b) deferrable, constraint rn unique (a,b));
create unique index rk on r(a,b); create index rnu on r(a); create unique index rnull on r(a,n); create unique index re on r(a,(3)); create unique index rp on r(a) where b<>'3';
alter table r replica identity using index rnu; alter table r replica identity using index rnull; alter table r replica identity using index re; alter table r replica identity using index rp; alter table r replica identity using index rd; alter table r replica identity using index nope; alter table r replica identity using index r;
create table ro(a int primary key); alter table r replica identity using index ro_pkey; alter table r replica identity bogus;
alter table r replica identity using index r_pkey;
\d r
alter table r replica identity using index rn;
\d r
alter table r alter a drop not null; alter table r alter id type bigint; alter table r rename constraint rn to rn2; alter table r alter a type varchar(20);
\d r
create table rl (like r including all);
\d rl
alter table r replica identity full;
\d+ r
alter table r alter b drop not null; alter table r replica identity nothing;
\d+ r
alter table r replica identity default; select relreplident from pg_class where relname='r'; select count(*) from pg_index where indrelid='r'::regclass and indisreplident;
alter table r replica identity using index r_pkey; alter table r drop constraint r_pkey; select relreplident from pg_class where relname='r';
drop table r, rl, ro;
create table rpp(id int not null) partition by list(id); create table rpp1(id int not null);
alter table only rpp attach partition rpp1 for values in (1); alter table only rpp add constraint rpk primary key (id); alter table only rpp replica identity using index rpk; alter table only rpp1 add constraint rpk1 primary key(id);
\d+ rpp
alter index rpk attach partition rpk1;
\d+ rpp
\d+ rpp1
drop table rpp;
