-- DROP TABLE with several tables, partitions and children, some of them missing
create table p (a int) partition by list (a); create table p1 partition of p for values in (1); create table o (a int); create table oc () inherits (o);
begin; drop table o, p cascade; \d
rollback;
begin; drop table p, o cascade; \d
rollback;
begin; drop table p, oc cascade; \d
rollback;
begin; drop table p, oc; \d
rollback;
begin; drop table if exists nope, p; \d
rollback;
begin; drop table if exists p, o, oc cascade; \d
rollback;
begin; drop table o, p, p1 cascade; \d
rollback;
begin; drop table p, p1; \d
rollback;
drop table p, o cascade;
create collation mine (locale='C');
create table pt3 (a text collate mine, b text, primary key (b)) partition by hash (b); create table pt3_1 partition of pt3 for values with (modulus 1, remainder 0);
drop collation mine cascade;
\d pt3
\d pt3_1
select inhrelid::regclass, inhparent::regclass from pg_inherits;
drop table pt3;
\d
drop table if exists pt3_1;
create type at as (x int, y text); create table pt4 (a at, b text) partition by hash (b); create table pt4_1 partition of pt4 for values with (modulus 1, remainder 0);
create table aa (a at); create table ab () inherits (aa); create table ac (a at) inherits (aa);
drop type at cascade;
\d+ pt4
\d ab
\d ac
drop table pt4, aa cascade;
\d
