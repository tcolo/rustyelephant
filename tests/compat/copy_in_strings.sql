create table c3 (c int check (c > 0));
select 0\; copy c3 from stdin\; copy c3 from stdin\; select 1;
1
\.
2
\.
select * from c3;
begin\; copy c3 from stdin\; select count(*) from c3\; rollback;
5
\.
select * from c3;
copy c3 from stdin\; copy c3 from stdin\; select 1;
6
\.
-7
\.
select * from c3;
copy c3 from stdin\; select 1/0;
8
\.
select * from c3;
insert into c3 values (9)\; copy c3 from stdin\; insert into c3 values (11);
10
\.
select * from c3;
copy c3 from stdin;
-10
\.
copy c3 from stdin;
12
\.
select * from c3;
drop table c3;
