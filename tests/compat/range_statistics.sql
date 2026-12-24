-- ANALYZE of ranges, and their rows in pg_type
create type fr2 as range(subtype=float8); create type tx2 as range(subtype=text);
create temp table st(id int, a int4range, b numrange, c int8multirange, d tstzrange, e fr2, f tx2, g daterange);
insert into st select i, case when i%10=0 then null when i%7=0 then 'empty' else int4range(i%50,i%50+i%9+1) end, numrange(i,i*1.5), int8multirange(int8range(i,i+2),int8range(i+5,null)), tstzrange('2020-01-01','2020-01-02'::timestamptz+i*interval '1h'), fr2(i,i+1), tx2('a','b'||i), 'empty' from generate_series(1,1000) i;
analyze st;
select attname, null_frac, avg_width, n_distinct, most_common_vals, left(histogram_bounds::text,60) h, correlation, left(range_length_histogram::text,70) l, range_empty_frac, left(range_bounds_histogram::text,90) b from pg_stats where tablename='st' and attname<>'id' order by attname;
select relpages, reltuples from pg_class where relname='st';
select typname, typanalyze, typtype, typcategory, typalign, typinput, typarray::regtype from pg_type where typname in ('fr2','fmultirange','int4range') order by 1;
drop table st; drop type fr2; drop type tx2;
