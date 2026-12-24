-- date_part() to the last digit, over 60,000 values
create table ms as select i, '2000-01-01'::timestamptz + i*interval '7919 s 104729 us' t from generate_series(1,60000) i;
select md5(string_agg(date_part('milliseconds', t)::text,';' order by i)) a from ms; select md5(string_agg(date_part('second', t)::text,';' order by i)) b from ms; select md5(string_agg(date_part('epoch', t)::text,';' order by i)) c from ms;
select md5(string_agg(date_part('milliseconds', t::time)::text,';' order by i)) d from ms; select md5(string_agg(date_part('second', t::timetz)::text,';' order by i)) e from ms; select md5(string_agg(date_part('epoch', t::timetz)::text,';' order by i)) f from ms; select md5(string_agg(date_part('epoch', t::time)::text,';' order by i)) g from ms;
select md5(string_agg(date_part('milliseconds', t-'2000-01-01')::text,';' order by i)) h from ms; select md5(string_agg(date_part('second', t-'2000-01-01')::text,';' order by i)) i from ms; select md5(string_agg(date_part('epoch', t-'2000-01-01')::text,';' order by i)) j from ms; select md5(string_agg(date_part('milliseconds', '1990-01-01'-t)::text,';' order by i)) k from ms;
select md5(string_agg(date_part('julian', t)::text,';' order by i)) l from ms;
select md5(string_agg(extract(julian from t)::text,';' order by i)) m from ms;
select i, t, date_part('julian',t) from ms where i%7001=0; 
select md5(string_agg(date_part('epoch', (i%400-200)*interval '1 mon' + (i%77-30)*interval '1 day' + (t-'2000-01-01'))::text,';' order by i)) n from ms;
select sum(length(v::text)), md5(string_agg(v::text,';' order by i)) from (select i, (i*7919.0*104729)::float8/2^(i%60) v from ms) x; select md5(string_agg(v::text,';' order by i)) from (select i, ((i*7919)::float8/2^(i%30))::float4 v from ms) x; select md5(string_agg(v::text,';' order by i)) from (select i, (i*104729.0*2^(i%50+10))::float8 v from ms) x;
drop table ms;
