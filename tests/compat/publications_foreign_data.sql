-- Publications, foreign data and unlogged tables

create schema s; create schema "S 2"; create table t(a int primary key, b text, "C c" int not null, d int); create unique index tu on t("C c"); create table s.x(q int); create table p(a int primary key, b int) partition by range (a); create table p1 partition of p for values from (0) to (10); create unlogged table un(a int primary key, b serial); create sequence sq;
insert into t select g, 'v' || g, g from generate_series(1, 6) g; insert into un(a) values (1),(2);
create publication p_all for all tables; create publication p_exc for all tables except (table t, s.x) with (publish = 'insert'); create publication p_seq for all sequences; create publication "P mix" for table t (a, "C c") where (a > 2 and b like 'v%'), only s.x, tables in schema "S 2" with (publish_via_partition_root); create publication p_empty with (publish = '', publish_generated_columns = stored); create publication p_part for table p where (a > 0);
create publication "P m2" for table t where (a > 2 and "C c" <> 7), only s.x, tables in schema "S 2" with (publish_via_partition_root); create publication p_cols for table t (a, "C c");
comment on publication p_seq is 'seqs'; alter table t replica identity using index tu;
create foreign data wrapper fw options (debug 'true', "O pt" 'a''b'); create server "S r" type 'ty' version '1.2' foreign data wrapper fw options (host 'h', port '1'); create user mapping for postgres server "S r" options ("user" 'u', password 'p\w'); create user mapping for public server "S r";
create foreign table ft(a int options (n '1') not null, b text default 'x' check (b <> ''), c int generated always as (a + 1) stored) server "S r" options (tab 't 1'); create foreign table s.ft2() inherits (s.x) server "S r"; create foreign table p2 partition of p1 for values from (10) to (20) server "S r"; create table p3(a int not null, b int) partition by range(a); create foreign table p31 partition of p3 for values from (10) to (20) server "S r";
comment on server "S r" is 'srv'; comment on foreign table ft is 'ftab'; comment on column ft.a is 'col'; comment on foreign data wrapper fw is 'w'; grant usage on foreign server "S r" to pg_monitor; grant select on ft to pg_monitor;
alter table t alter column a set statistics 55; alter table t alter column b set (n_distinct = -0.5); alter table t alter column d set statistics 0;
create subscription s1 connection 'dbname=x user=''a b''' publication p_all, "P mix" with (connect = false); create subscription "S 2" connection '' publication x with (connect = false, slot_name = none, binary, streaming = off, two_phase, failover, origin = none, disable_on_error, run_as_owner, synchronous_commit = local, wal_receiver_timeout = '7s', password_required = false, max_retention_duration = 9);
alter subscription s1 enable; alter subscription s1 skip (lsn = '0/12'); comment on subscription s1 is 'sub';
select pubname, puballtables, puballsequences, pubinsert, pubupdate, pubviaroot, pubgencols, obj_description(oid) from pg_publication order by 1; select * from pg_publication_tables order by 1, 2, 3; select fdwname, fdwoptions, srvname, srvtype, srvversion, srvoptions, srvacl from pg_foreign_data_wrapper w, pg_foreign_server s where s.srvfdw = w.oid; select ftrelid::regclass, ftoptions from pg_foreign_table order by 1; select usename, umoptions from pg_user_mappings order by 1; select subname, subenabled, subbinary, substream, subtwophasestate, suborigin, subconninfo, subslotname, subpublications, submaxretention, subwalrcvtimeout, obj_description(oid) from pg_subscription order by 1; select attrelid::regclass, attname, attstattarget from pg_attribute where attstattarget is not null order by 1, 2; select relname, relpersistence, relreplident from pg_class where relname in ('t', 'un', 'un_pkey', 'un_b_seq') order by 1; select * from un; select * from t;
\d t
\d+ ft
\dRp+
\des+
\det+
\deu+
\dew+
select * from ft; insert into ft values (1); update p set a = 11 where a = 10; insert into p values (1), (15); analyze ft; truncate ft; explain select * from ft;
update t set b = 'q' where a = 1; alter table t replica identity nothing; update t set b = 'q' where a = 1; delete from t where a = 1; insert into t values (9, 'x', 9);
alter publication p_cols set table t (a, b) where (a > 1); alter publication p_cols add table t; alter publication p_cols drop table s.x; alter publication p_cols set (publish = 'insert, nothing'); alter publication p_cols rename to p_c2; alter table t drop column b; alter table t drop column b cascade; select * from pg_publication_tables where pubname = 'p_c2';
alter table t alter column a type bigint; alter table un set logged; alter table t set unlogged; alter foreign table ft options (set tab 'x', drop nope); alter foreign table ft options (set tab 'x', add more '1'); alter foreign table ft alter column a options (set n '2'); alter foreign table ft add column z int options (k 'v'); \d ft
alter server "S r" options (drop port) version '2'; alter user mapping for public server "S r" options (add x '1'); alter foreign data wrapper fw options (debug 'false'); alter foreign data wrapper fw no validator;
drop foreign data wrapper fw; drop server "S r"; drop user mapping for postgres server "S r"; drop user mapping for postgres server "S r"; drop user mapping if exists for postgres server "S r"; drop foreign table t; drop table ft; drop foreign table ft;
import foreign schema x from server "S r" into public;
alter subscription s1 disable; alter subscription s1 set (slot_name = none); drop subscription s1; drop subscription "S 2";
drop publication p_all, p_exc, p_seq, "P m2", p_empty, p_c2; drop publication p_part; drop foreign data wrapper fw cascade; drop table t cascade; drop table p, un, p3; drop sequence sq; drop schema s cascade; drop schema "S 2" cascade; drop publication if exists "P mix", p_cols;
