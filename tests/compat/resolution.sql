-- Operator and function resolution (parse_oper.c / parse_func.c port)
CREATE TABLE rs (i2 int2, i4 int4, i8 int8, f4 float4, f8 float8, n numeric(10,2), t text, v varchar(10), c char(4), d date, ts timestamp, tz timestamptz, iv interval, b bool, a int4[]);
INSERT INTO rs VALUES (2, 40, 800, 1.5, 2.25, 3.50, 'abc', 'Abc', 'ab', '2024-02-29', '2024-02-29 10:00', '2024-02-29 10:00+00', '1 day', true, '{1,2,3}');

-- cross-type arithmetic picks the operator, result types follow pg_operator
SELECT pg_typeof(i2 + i2), pg_typeof(i2 + i4), pg_typeof(i4 + i8), pg_typeof(i2 * i8), pg_typeof(f4 + f8), pg_typeof(f4 * f4) FROM rs;
SELECT pg_typeof(i4 + n), pg_typeof(i8 / n), pg_typeof(f4 + n), pg_typeof(n % 3), pg_typeof(i4 % i2), pg_typeof(i4 / 2) FROM rs;
SELECT i2 + i4, i4 + i8, i2 * i8, f4 + f8, i8 / n, n % 3, i4 % i2, i4 / 3, -i4, +n FROM rs;
-- unknown literals take the other operand's type, or the preferred type
SELECT pg_typeof(i2 + '1'), pg_typeof('1' + i8), pg_typeof(n * '2'), pg_typeof(1 + 1.5), pg_typeof(2 ^ 2), pg_typeof(2.0 ^ 2) FROM rs;
SELECT pg_typeof(- '1'::text::int), pg_typeof(abs(-2)), pg_typeof(abs('-2')), abs('-2'), pg_typeof(round(i4)), pg_typeof(round(n)) FROM rs;
-- numeric ^ (numeric_power)
SELECT 2 ^ 0.5, 1.5 ^ 3, 0.5 ^ 100, 2.0 ^ -2, 12.34 ^ 5.6, 1.000001 ^ 1000000, (-2.0) ^ 3, 0 ^ 0.0, 9.0 ^ 0.5;
SELECT 0.0 ^ -1;
SELECT (-8.0) ^ 0.5;
SELECT 'NaN'::numeric ^ 0, 1 ^ 'NaN'::numeric, 2 ^ 'Infinity'::numeric, 0.5 ^ 'Infinity'::numeric, 'Infinity'::numeric ^ -1;
-- comparisons across types
SELECT i2 < i8, i4 = 40.0, f4 = 1.5, n > 3, d < ts, ts = tz, d = '2024-02-29', t = v, c = 'ab  ', v < 'b', t > c FROM rs;
SELECT 'a'::char(3) = 'a'::char(5), 'a '::varchar = 'a', 'abc'::name = 'abc'::text, 1::oid = 1, 'pg_class'::regclass = 1259 FROM rs;
SELECT a = '{1,2,3}', a < '{1,3}', a = ARRAY[1,2,3]::int8[]::int4[], 2 = ANY(a), 5 > ALL(a), i2 = ANY(a), 'x' = ANY('{x,y}') FROM rs;
-- string operators
SELECT t || v, v || c, t || 1, 1 || t, t || NULL, pg_typeof(v || v), pg_typeof(c || c) FROM rs;
SELECT t LIKE 'a%', v ILIKE 'a%', t NOT LIKE '%c', c LIKE 'ab%', t ~ '^a', v ~* '^a', t !~ 'z', 'abc'::name ~~ 'a%' FROM rs;
SELECT a || 4, 0 || a, a || a, a || '{9}', pg_typeof(a || 4::int8) FROM rs;
-- date/time operators
SELECT d + 1, d - 1, d - '2024-01-01'::date, d + iv, ts - iv, tz + iv, iv * 2, 2 * iv, iv / 4, ts - d, -iv FROM rs;
-- errors from resolution
SELECT '1' + '1';
SELECT b + b FROM rs;
SELECT t - t FROM rs;
SELECT 1 <%%> 1;
SELECT - true;
SELECT a = ARRAY[1]::int8[] FROM rs;
SELECT f8 % 2 FROM rs;
SELECT t = 1 FROM rs;
SELECT i4 = ANY(i4) FROM rs;
-- functions: resolution, defaults, variadic, casts by function syntax
SELECT pg_typeof(length(v)), pg_typeof(length(c)), length(c), pg_typeof(lower(v)), pg_typeof(abs(f4)), pg_typeof(abs(i8)), pg_typeof(abs(n)) FROM rs;
SELECT pg_typeof(round(f4)), pg_typeof(round(2.5)), round(2.5), round(-2.5), pg_typeof(trunc(i2)), pg_typeof(sign(i4)) FROM rs;
SELECT concat(1, 'a', true, NULL, 2.5), concat_ws('-', 1, 2, 3), pg_typeof(concat(1)) FROM rs;
SELECT text(i4), pg_typeof(text(i4)), int4('5'), pg_typeof(float8(i4)) FROM rs;
SELECT upper(1);
SELECT nosuchfunction(1);
SELECT length(1, 2);
SELECT lower(b) FROM rs;
SELECT round(1, 2, 3);
SELECT pg_catalog.lower('ABC'), pg_catalog.nosuch(1);
SELECT public.lower('x');
SELECT nosuchschema.lower('x');
-- SQL-language built-ins are inlined from their bodies (round(numeric) is round($1, 0))
SELECT round(2.5::numeric), trunc(-2.7::numeric), log(1000::numeric), log10(100::numeric), lpad('x', 3), rpad('x', 3), pg_typeof(log(2.0)) FROM rs;
-- numeric math (numeric.c)
SELECT sqrt(2::numeric), sqrt(16.0), exp(1::numeric), ln(10::numeric), log(2::numeric, 10), power(2::numeric, 0.5), mod(10.5, 3), mod(i8, 7) FROM rs;
SELECT sqrt(-1.0);
SELECT ln(0::numeric);
SELECT pg_typeof(sqrt(i4)), pg_typeof(sqrt(n)), pg_typeof(exp(f4)), pg_typeof(power(i4, 2)), abs(f4), pg_typeof(abs(f4)), pg_typeof(mod(i2, i2)) FROM rs;
-- aggregates resolved from pg_aggregate
SELECT pg_typeof(sum(i2)), pg_typeof(sum(i8)), pg_typeof(sum(f4)), pg_typeof(avg(f4)), pg_typeof(avg(i8)), pg_typeof(min(v)), pg_typeof(max(c)), pg_typeof(count('x')) FROM rs;
SELECT sum(f4), avg(f4), min(v), max(c), count('x'), sum(iv), array_agg(t), string_agg(v, ',') FROM rs;
SELECT sum(t) FROM rs;
SELECT avg(b) FROM rs;
SELECT max(a) FROM rs;
SELECT string_agg(i4, ',') FROM rs;
-- set-returning functions
SELECT * FROM generate_series(1, 3);
SELECT * FROM generate_series(1::int8, 5, 2);
SELECT * FROM generate_series(1.5, 3);
SELECT pg_typeof(g), g FROM generate_series('2024-01-01'::date, '2024-01-03', '1 day') g;
SELECT pg_typeof(g), g FROM generate_series('2024-01-01'::timestamp, '2024-01-02', '12 hours') g;
SELECT * FROM unnest(ARRAY['a', 'b']);
SELECT * FROM generate_series(1, 'x');
SELECT * FROM generate_series('a'::text, 'b');
SELECT * FROM unnest(1);
-- catalog and date/time built-ins through the dispatch table
SELECT obj_description(1259, 'pg_class'), obj_description(1259), col_description(1259, 1), shobj_description(0, 'pg_database');
SELECT age('2020-01-01'::timestamp, '2019-11-15'::timestamp), date_part('year', '2024-03-01'::date), pg_typeof(date_part('day', d)), extract(month from d), pg_typeof(extract(month from d)) FROM rs;
SELECT make_interval(1, 2), make_interval(0, 0, 0, 3), make_timestamp(2024, 1, 2, 3, 4, 5.5), make_date(2024, 2, 29), isfinite(d), isfinite(iv), justify_hours('27 hours') FROM rs;
SELECT date_trunc('month', ts), date_trunc('hour', iv), to_char(ts, 'YYYY-MM-DD HH24'), ts AT TIME ZONE 'UTC', pg_typeof(timezone('UTC', tz)) FROM rs;
SELECT has_table_privilege('rs', 'select'), has_schema_privilege('public', 'usage'), pg_has_role('postgres', 'member'), pg_relation_size('rs') >= 0 IS NOT FALSE, format_type(23, NULL), quote_ident('a b'), quote_literal(42), quote_nullable(NULL::text);
SELECT array_to_string(a, '-'), array_length(a, 1), cardinality(a), array_position(a, 2), array_upper(a, 1), json_build_object('k', i4, 'b', b), json_build_array(1, 'x', NULL) FROM rs;
SELECT pg_get_viewdef(1259);
SELECT make_date(2024, 2, 30);
DROP TABLE rs;
