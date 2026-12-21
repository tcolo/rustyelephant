-- COPY: text and CSV formats, options, headers, ON_ERROR, files, programs, errors and their CONTEXT lines
\! mkdir -p /tmp/rustyelephant-copy && printf 'a,b\r\n1,"x\r\ny"\r\n2,""\r\n3,\r\n' > /tmp/rustyelephant-copy/crlf.csv && printf '1\tone\n2\ttwo\n' > /tmp/rustyelephant-copy/plain.txt && printf 'caf\351\t1\n' > /tmp/rustyelephant-copy/latin1.txt && printf 'bad\377\t1\n' > /tmp/rustyelephant-copy/badutf.txt && chmod -R a+rwx /tmp/rustyelephant-copy
create table ct (id serial primary key, name text not null, qty int default 7 check (qty >= 0), note varchar(5), ts timestamp, flags bool[]);
copy ct (name, qty, note, ts, flags) from stdin;
alpha	1	a\tb	2024-01-02 03:04:05	{t,f}
be\\ta	\N	\x41\101	\N	{}
gamma	3	\N	2024-02-29	\N
\.
select * from ct order by id;
copy ct (name, qty) from stdin;
delta	-1
\.
copy ct (name, qty) from stdin;
eps	x
\.
copy ct (name, qty) from stdin;
eps
\.
copy ct (name, qty) from stdin;
eps	1	2
\.
copy ct (name, note) from stdin;
zeta	toolong
\.
copy ct (name) from stdin;
\N
\.
copy ct (id, name) from stdin;
1	dup
\.
copy ct (name, qty) from stdin with (default 'DEF');
eta	DEF
\.
copy ct (name, ts) from stdin with (default 'DEF');
theta	DEF
\.
select id, name, qty from ct order by id;
copy ct (name, qty) from stdin where qty > 5;
w1	1
w2	9
\.
select name, qty from ct where name like 'w%';
copy ct to stdout;
copy ct (name, qty) to stdout with (format csv, header, force_quote (name));
copy ct (name, note) to stdout with (format csv, force_quote *, null 'NULL');
copy (select id, name from ct where id < 3 order by id) to stdout with (delimiter '|', header);
copy ct (nosuch) from stdin;
\.
copy ct (name, name) from stdin;
\.
copy nosuch from stdin;
\.
copy ct to 'relative.txt';
copy ct (name) to program 'cat > /dev/null';
copy ct (name) to program 'exit 3';
create table prog (a int);
copy prog from program 'seq 1 3';
copy prog from program 'echo 1; exit 2';
select sum(a) from prog;
drop table prog;
copy ct to stdout (format xml);
copy ct to stdout (delimiter ',,');
copy ct to stdout (delimiter 'a');
copy ct to stdout (quote '"');
copy ct to stdout (format csv, quote ',');
copy ct to stdout (header match);
copy ct from stdin (force_quote (name));
\.
copy ct to stdout (force_not_null (name), format csv);
copy ct from stdin (on_error ignore, reject_limit 0);
\.
copy ct to stdout (on_error ignore);
copy ct to stdout (header 2);
copy ct from stdin (header -1);
\.
copy ct from stdin (header maybe);
\.
copy ct to stdout (bogus 1);
copy ct to stdout (format csv, format text);
copy ct to stdout (null 'a', delimiter 'a', format csv);
copy ct from stdin (format csv, default '', null '');
\.
copy ct (name) from stdin where count(*) > 1;
\.
copy ct to stdout where id > 1;
drop table ct;

create table cv (a int, b text);
copy cv from stdin with (format csv, header);
a,b
1,"he said ""hi"""
2,"multi
line"
3,
4,""
"5",x,
\.
copy cv from stdin with (format csv, header);
a,b
1,"he said ""hi"""
2,"multi
line"
3,
4,""
\.
select a, b, b is null as isnull from cv order by a;
copy cv to stdout with (format csv);
copy cv to stdout with (format csv, quote '''', escape '\');
copy cv to stdout;
copy cv from stdin with (format csv, header match);
a,b
7,s
\.
copy cv from stdin with (format csv, header match);
a,c
7,s
\.
copy cv from stdin with (format csv, header match);
a
\.
copy cv from stdin with (format csv, header 3);
skip1
skip2
skip3
8,eight
\.
copy cv from stdin with (format csv, force_not_null (b));
9,
\.
copy cv from stdin with (format csv, force_null (b));
10,""
\.
select a, b is null from cv where a >= 9 order by a;
copy cv from stdin with (format csv);
11,"unterminated
\.
copy cv from stdin csv header delimiter ';' null 'NULL' quote '"';
a;b
12;NULL
13;"NULL"
\.
select a, b, b is null from cv where a >= 12 order by a;
copy cv from stdin with (on_error ignore);
14	a
x	b
15	c
y	d
\.
copy cv from stdin with (on_error ignore, log_verbosity verbose);
zz	a
16	b
\.
copy cv from stdin with (on_error set_null, log_verbosity verbose);
qq	a
\.
copy cv from stdin with (on_error ignore, reject_limit 1);
r1	a
r2	b
\.
select count(*) from cv;
copy cv from '/tmp/rustyelephant-copy/crlf.csv' with (format csv, header);
copy cv from '/tmp/rustyelephant-copy/plain.txt';
copy cv (b, a) from '/tmp/rustyelephant-copy/latin1.txt' with (encoding 'latin1');
copy cv (b, a) from '/tmp/rustyelephant-copy/badutf.txt';
copy cv from '/tmp/rustyelephant-copy/nosuch.txt';
select a, b from cv where a < 4 or b like 'caf%' order by a, b;
copy cv to '/nonexistent-dir/out.txt' with (format csv, header);
copy cv from stdin;
1	x\
y
\.
copy cv from stdin;
20	ok
  \.
\.
copy cv from stdin;
21	\.
\.
begin;
copy cv from stdin;
30	tx
\.
select count(*) from cv where a = 30;
rollback;
select count(*) from cv where a = 30;
begin;
copy cv from stdin;
31	x
nope	y
\.
select 1;
rollback;
truncate cv;
copy cv from stdin;
\.
copy cv from stdin;

\.
create table one (t text);
copy one from stdin;

\.
select t = '' from one;
copy one to stdout with csv;
insert into one values ('\.');
copy one to stdout with csv;
copy one to stdout;
drop table one, cv;

create table pc (a int, b text);
\copy pc from '/tmp/rustyelephant-copy/plain.txt'
\copy pc to stdout with csv header
\copy (select a * 10, upper(b) from pc order by a) to stdout
drop table pc;
