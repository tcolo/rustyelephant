-- small functions of misc.c, dbsize.c, mbutils.c, arrayfuncs.c, array_userfuncs.c and the btree support functions
\set VERBOSITY default
select getdatabaseencoding();
select num_nulls(1,null,'a'), num_nonnulls(1,null,'a'), num_nulls(variadic array[1,null,3]), num_nonnulls(variadic '{}'::int[]), num_nulls(variadic null::int[]);
select num_nulls();
select error_on_null(1); select error_on_null(null::int);
select pg_size_bytes(x), x from unnest(array['1','123bytes','1kB','1MB',' 1 GB','1.5 GB ','1TB','3000 TB','1e6 MB','-1','-1.5kb','.5 tb','1e','1.','1e+2 kB']) x;
select pg_size_bytes('1 AB'); select pg_size_bytes('1 AB A'); select pg_size_bytes(''); select pg_size_bytes('kb'); select pg_size_bytes('-.'); select pg_size_bytes('9223372036854775807.9'); select pg_size_bytes('1e'); select pg_size_bytes('-. kb'); select pg_size_bytes('.+912');select pg_size_bytes('1 e');
select float4send(1.5::float4), float8send(-0.1), int2send(5::int2), int4send(-2), int8send(77), boolsend(true), textsend('abc');
select array_dims(array[1,2,3]), array_dims('[2:4]={1,2,3}'::int[]), array_dims('{}'::int[]), array_ndims(array[1]), array_ndims('{}'::int[]);
select array_replace(array[1,null,3,null],null,7), array_replace(array['a','b'],'b',null), array_replace('[0:1]={1,2}'::int[],1,9), array_replace(null::int[],1,2);
select array_positions(array[1,2,1,null],1), array_positions(array[1,null,null],null), array_positions('[5:7]={1,2,1}'::int[],1), array_positions(array[1],5);
select array_position(array[1,2,1,2],2,3), array_position(array[1,2],2,99), array_position(array[1,2],1,null);
select array_reverse(array[1,2,3]), array_reverse('[2:4]={a,b,c}'::text[]), array_reverse('{}'::int[]);
select array_sort(array[3,1,null,2]), array_sort(array[3,1,null,2],true), array_sort(array[3,1,null,2],true,false), array_sort(array[3,1,null,2],false,true), array_sort('[2:4]={c,a,b}'::text[]);
select trim_array(array[1,2,3],2), trim_array('[5:8]={1,2,3,4}'::int[],1), trim_array(array[1,2],0), trim_array(array[1],1);
select trim_array(array[1,2],3); select trim_array(array[1,2],-1);
select array_fill(7,array[3]), array_fill(null::text,array[2]), array_fill(7,array[2],array[5]), array_fill(1,array[0]), array_fill('x'::text,'{}'::int[]);
select array_fill(1,null); select array_fill(1,array[2],null); select array_fill(1,array[null::int]); select array_fill(1,array[2],array[1,2]); select array_fill(1,array[-1]);
select width_bucket(5,array[1,3,5,10]), width_bucket(0,array[1,3]), width_bucket(3.5::float8,array[1,3,5]::float8[]), width_bucket('b'::text,array['a','c']), width_bucket('NaN'::float8,array[1]::float8[]), width_bucket(5,'{}'::int[]);
select width_bucket(5,array[1,null]);
select pg_char_to_encoding('UTF8'), pg_char_to_encoding('latin1'), pg_encoding_to_char(6), pg_encoding_to_char(-1);
select int4pl(1,2), int4mi(5,3), int8mul(3,4), float8lt(1,2), texteq('a','a'), numeric_add(1.5,2), int4um(3), textcat('a','b'), date_pl_interval('2020-01-01','1 day'), int4eq(null,1);
select int4pl(2147483647,1);
select btint4cmp(1,2), bttextcmp('b','a'), numeric_cmp(1,1), int4larger(1,2), int4smaller(1,2), text_larger('a','b'), numeric_smaller(1,2), date_cmp('2020-01-01','2019-01-01'), timestamp_larger('2020-01-01','2021-01-01'), float8larger(1,'NaN');
select date_part('epoch','12:34:56.789012-07'::timetz), extract(epoch from '12:34:56.789012-07'::timetz);
select g, pg_encoding_to_char(g), pg_char_to_encoding(pg_encoding_to_char(g)) from generate_series(-1,45) g;
select pg_char_to_encoding('ISO-8859-1'), pg_char_to_encoding('Windows-1252'), pg_char_to_encoding('nope');
select btint48cmp(1,2), btfloat8cmp('nan','inf'), interval_cmp('30 days','1 month'), btarraycmp(array[1,2],array[1]), bpcharcmp('a ','a'), jsonb_cmp('1','2'), btboolcmp(true,false), interval_larger('30 days','1 month'), array_larger(array[1],array[2]), interval_smaller('30 days','1 month'), numeric_larger(1.0,1.00), numeric_smaller(1.0,1.00), timetz_larger('12:00+01','12:00+01'), timestamp_smaller('2020-01-01','infinity');
