create table h(a int, b text); create index h_a on h(a); create index h_b on h(b desc); create index h_p on h(a) where a > 1; create index h_h on h using hash(a);
insert into h values (3,'c'),(1,'a'),(2,'b'); select * from h; cluster h; cluster h using h_a; select * from h; select indexrelid::regclass from pg_index where indisclustered;
\d h
cluster h_b on h; select * from h; insert into h values (9,'a0'); cluster h; select * from h; select a from h where a = 9; select a from h where b='a';
alter table h cluster on h_a; \d h
alter table h set without cluster; cluster h; cluster h using h_p; cluster h using h_h; cluster h using nope; cluster nope; repack h; repack h using index; repack h using index h_a; select * from h; repack h using index;
create table k(id int primary key, v int); insert into k values (2,1),(1,2); cluster k using k_pkey; select * from k; \d k
cluster (verbose off) k; cluster (foo) k; begin; cluster; rollback;
create table pt(a int) partition by range(a); create table pt1 partition of pt for values from (0) to (10); create table pt2 partition of pt for values from (10) to (20); create index pti on pt(a);
insert into pt values (5),(3),(15),(12); cluster pt; cluster pt using pti; select * from pt; alter table pt cluster on pti; alter table pt set without cluster; repack pt using index; select indexrelid::regclass from pg_index where indisclustered;
create view vh as select 1 as x; cluster vh; drop view vh; drop table h, k, pt;
create table q(a int, b text); insert into q values (2,'b'),(null,'n'),(1,'z'),(2,'a'),(3,null); create index q1 on q(a desc nulls last, b); create index q2 on q((coalesce(b,'m')));
cluster q using q1; select * from q; cluster q using q2; select * from q; update q set b = 'y' where a = 1; cluster q; select * from q; select * from q where a = 2 order by b; drop table q;
