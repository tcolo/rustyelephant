-- Integer input (numutils.c), literals (scan.l, make_const) and int.c/int8.c functions
CREATE TABLE ints (s text);
INSERT INTO ints VALUES (' 42 '), ('+7'), ('1_000'), ('0x1F'), ('0o17'), ('0b101'), ('-0x80000000'), ('0x_1F'), ('2147483647'), ('-2147483648');
SELECT s, s::int4, s::int8, s::numeric::int4 IS NOT NULL AS n FROM ints WHERE s NOT LIKE '0%' AND s NOT LIKE '-0%' ORDER BY 2;
SELECT s, s::int4, s::int8 FROM ints ORDER BY 2;
SELECT x::int4 FROM (VALUES ('2147483648')) v(x);
SELECT x::int2 FROM (VALUES ('40000')) v(x);
SELECT x::int8 FROM (VALUES ('9223372036854775808')) v(x);
SELECT x::int8 FROM (VALUES ('-9223372036854775808')) v(x);
SELECT x::int4 FROM (VALUES ('12a')) v(x);
SELECT x::int4 FROM (VALUES ('')) v(x);
SELECT x::int4 FROM (VALUES ('1__0')) v(x);
SELECT x::int4 FROM (VALUES ('_1')) v(x);
SELECT x::int4 FROM (VALUES ('0x')) v(x);
SELECT x::int4 FROM (VALUES ('- 1')) v(x);
SELECT x::int2 FROM (VALUES ('0x8000')) v(x);
-- literals
SELECT 1_000, 0x1F, 0o17, 0b101, 1_000.000_5, 0x7FFFFFFF + 0, pg_typeof(0x80000000), pg_typeof(3000000000), 1e1_0, pg_typeof(-2147483648), -0x80000000, 0xFFFFFFFFFFFFFFFFFF, .5, 5., 1.5e3, 1e-2;
SELECT 1__0;
SELECT 1_;
SELECT 0x;
SELECT 0x_;
SELECT 0b2;
SELECT 0o_8;
SELECT 1e+;
SELECT 1e;
SELECT 12abc;
SELECT 1.5x;
SELECT 0xG;
-- arithmetic overflow and division
SELECT 2147483647 + 1;
SELECT (-2147483648)::int4 / -1;
SELECT (-2147483648)::int4 % -1, (-9223372036854775808)::int8 % -1;
SELECT -(-2147483648)::int4;
SELECT 32767::int2 * 2::int2;
SELECT 5 / 0;
SELECT 5 % 0;
SELECT abs((-2147483648)::int4);
SELECT (-9223372036854775808)::int8 / -1;
SELECT 7 / -2, -7 / 2, 7 % -2, -7 % 2;
-- bit operators and shifts
SELECT 1::int2 << 15, 1::int2 << 16, 1 << 31, 1 << 32, 1 << 33, 1::int8 << 63, -8 >> 1, -1 >> 40, 5 & 3, 5 | 3, 5 # 3, ~5, ~0::int8, ~(1::int2), 6::int2 & 3::int2, pg_typeof(6::int2 & 3), pg_typeof(1::int2 << 1);
SELECT ~5 + 1, - ~5, 1 + ~5;
-- gcd, lcm, factorial, larger/smaller
SELECT gcd(12, 18), gcd(-12, 18), gcd(0, 0), gcd(0, -7), gcd((-2147483648)::int4, -1), gcd(12::int8, 18), lcm(4, 6), lcm(-4, 6), lcm(0, 5), lcm(12::int8, 18::int8);
SELECT gcd((-2147483648)::int4, 0);
SELECT gcd((-2147483648)::int4, (-2147483648)::int4);
SELECT gcd((-9223372036854775808)::int8, 0);
SELECT lcm(2147483647, 2147483646);
SELECT lcm((-2147483648)::int4, 1);
SELECT factorial(0), factorial(1), factorial(5), factorial(25), pg_typeof(factorial(3));
SELECT factorial(-1);
SELECT int4larger(1, 2), int4smaller(1, 2), int8larger(-5, 3), int2smaller(4::int2, 2::int2);
DROP TABLE ints;
