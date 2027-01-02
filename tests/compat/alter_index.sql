-- ALTER INDEX ... ALTER COLUMN ... SET STATISTICS, SET TABLESPACE and the other variants
create table ai (a int, b text, c int);
create index ai_i on ai (a, (b || 'x'), (c + 1)) include (c);
alter index ai_i alter column 2 set statistics 400;
alter index ai_i alter 3 set statistics 20000;
alter index ai_i alter column 1 set statistics 10;
alter index ai_i alter column 4 set statistics 10;
alter index ai_i alter column 5 set statistics 10;
alter index ai_i alter column 0 set statistics 10;
alter index ai_i alter column 2 set statistics -2;
alter index ai_i alter column 2 set statistics default;
alter index ai_i alter column 2 set statistics 5;
alter index nope alter column 2 set statistics 5;
alter index if exists nope alter column 2 set statistics 5;
alter index ai alter column 2 set statistics 5;
alter table ai_i alter column 2 set statistics 7;
alter table ai_i alter column expr set statistics 8;
alter table ai alter column 1 set statistics 5;
alter index ai_i alter column 2 set (n_distinct = 5);
select attnum, attname, attstattarget from pg_attribute where attrelid = 'ai_i'::regclass order by 1;
\d+ ai_i
insert into ai select i, 'v' || i % 50, i % 7 from generate_series(1, 1000) i;
analyze ai;
select attname, n_distinct, array_length(most_common_vals::text::text[], 1) from pg_stats where tablename = 'ai_i' order by 1;
alter index ai_i set tablespace pg_default;
alter index ai_i set tablespace nope;
alter index if exists nope set tablespace pg_default;
alter index ai_i set (fillfactor = 50), set tablespace pg_default;
alter index ai_i set (fillfactor = 5);
alter index ai_i reset (fillfactor);
alter index ai_i rename to ai_j;
alter index ai_j alter column 2 set statistics 9;
reindex index ai_j;
\d+ ai_j
create table ai2 (like ai including all);
\d+ ai2_a_expr_expr1_c_idx
alter table ai alter a type bigint;
\d+ ai_j
alter table ai_j set (fillfactor = 70), set tablespace pg_default;
alter table ai_j owner to postgres;
alter table ai_j add column x int;
alter table ai_j alter column a type int;
alter table ai_j rename to ai_k;
alter index ai_k alter column nope set statistics 5;
alter index ai_k alter column 3 set statistics 5, alter column 2 set statistics 6;
\d+ ai_k
drop table ai, ai2;
-- ALTER INDEX with a table, and ALTER TABLE with what it cannot change
create table at1 (a int); create index at1_i on at1 (a); create view atv as select a from at1;
alter index at1 rename to at2;
alter index if exists at1 rename to at3;
alter index atv rename to atw;
\d at2
alter table atw alter a set not null;
alter table atw alter a drop not null;
alter table atw drop column a;
alter table pg_class alter relname drop not null;

drop table at2 cascade;
\d
