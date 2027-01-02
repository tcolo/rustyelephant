-- COPY ... TO with FORMAT json and FORCE_ARRAY
create table cj (a int, "b ""q""" text, c numeric(6,2), d timestamptz, e jsonb, f json, g int[], h bytea, i bool, j date, g1 int generated always as (a * 2) stored);
set timezone to 'UTC';
insert into cj values (1, E'tab\tnew\nline "x" \\ /', 1.50, '2026-01-02 03:04:05.5+00', '{"k": [1, 2]}', '{"z" :  1}', '{{1,2},{3,null}}', '\xdead', true, '2026-01-02'),
  (2, null, 'nan', 'infinity', null, null, '{}', '', false, '-infinity'), (null, 'ä€😀', null, null, '"s"', '[1,
2]', null, null, null, null);
copy cj to stdout (format json);
copy cj to stdout json;
copy cj to stdout with json;
copy cj to stdout (format json, force_array);
copy cj (i, a) to stdout (format json, force_array on);
copy cj (g1) to stdout (format json);
copy (select * from cj) to stdout (format json);
copy (select a as x, a + 1, row(a, i) r, 'k' from cj order by a) to stdout (format json, force_array true);
copy (select a from cj where false) to stdout (format json);
copy (select a from cj where false) to stdout (format json, force_array);
copy (values (1, 'a'), (2, null)) to stdout (format json);
copy (select) to stdout (format json);
copy (insert into cj (a) values (7) returning a, g1) to stdout (format json, force_array);
copy cj to stdout (format json, force_array false);
copy cj to stdout (format json, encoding 'latin1');
copy (select a from cj) to stdout (format json, encoding 'latin1');
-- errors
copy cj to stdout (format json, delimiter '|');
copy cj to stdout (format json, null 'x');
copy cj to stdout (format json, default 'x');
copy cj to stdout (format json, header);
copy cj to stdout (format json, header false);
copy cj to stdout (format json, quote 'x');
copy cj to stdout (format json, escape 'x');
copy cj to stdout (format json, force_quote *);
copy cj to stdout (format json, force_quote (a));
copy cj to stdout (format json, force_null (a));
copy cj to stdout (format json, freeze);
copy cj to stdout (format json, on_error ignore);
copy cj to stdout (format json, force_array maybe);
copy cj to stdout (format json, force_array, force_array);
copy cj to stdout (format csv, force_array);
copy cj to stdout (format csv, force_array false);
copy cj to stdout (force_array);
copy cj from stdin (format json);
\.
copy cj to '/tmp/cj_out.json' (format json, force_array);
create table cjl (l text);
copy cjl from '/tmp/cj_out.json' (format csv, delimiter e'\x01', quote e'\x02');
select * from cjl;
create table cjp (a int, b text) partition by list (a);
create table cjp1 partition of cjp for values in (1);
insert into cjp values (1, 'x');
copy cjp to stdout (format json);
drop table cj;
drop table cjl;
drop table cjp;
