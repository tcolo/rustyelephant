\set VERBOSITY terse
-- numeric
SELECT 1.5 + 1, 10 / 4.0, 1e20, 1.5e-7, 0.1 + 0.2, 1.50 * 2, 1 / 3.0, 2 / 3.0, 10000 / 3.0;
SELECT 7.5 % 2, -7.5 % 2, 1.0 / 0;
SELECT round(2.5), round(-2.5), round(3.14159, 2), round(1234.5, -2), trunc(-1.79), trunc(1.79, 1), floor(-1.5), ceil(1.2), abs(-3.30), sign(-2.5);
SELECT round(2.5::float8), round(3.5::float8), round(-0.5::float8), floor(1.5::float8);
SELECT 2.5::int, -2.5::int, 3.49::int8, '1.25'::numeric(5,1), 123.456::numeric(6,2), 99.995::numeric(4,2);
SELECT 12345.6::numeric(5,2);
SELECT 'NaN'::numeric, 'Infinity'::numeric, '-inf'::numeric, 'NaN'::numeric = 'NaN'::numeric, 'NaN'::numeric > 1;
SELECT 0.1::float8::numeric, 1.0e10::float8::numeric, (1/3.0)::float8, 3::numeric / 4, 1::numeric;
SELECT 99999999999999999999 + 1, -99999999999999999999 * 99999999999999999999;
SELECT 123456789012345678901234567890.123 * 2;
SELECT avg(x), sum(x), min(x), max(x) FROM (VALUES (1), (2), (4)) v(x);
SELECT avg(x), sum(x) FROM (VALUES (1.5), (2.25), (NULL)) v(x);
SELECT sum(x), avg(x) FROM (VALUES (9223372036854775807::int8), (1::int8)) v(x);
SELECT pg_typeof(1.5), pg_typeof(1 + 1.5), pg_typeof(1.5 + 1::float8), pg_typeof(sum(1)), pg_typeof(avg(1)), pg_typeof(99999999999999999999);
SELECT 1.5 = 1.50, 1.5 < 2, 2 > 1.99, 1 = 1.0;
SELECT '1.5abc'::numeric;
-- table with numeric column
CREATE TABLE acct (id int PRIMARY KEY, bal numeric(10,2), rate numeric);
INSERT INTO acct VALUES (1, 100, 0.05), (2, 250.555, 0.035), (3, NULL, 1);
INSERT INTO acct VALUES (4, 123456789.123, 0);
SELECT id, bal, rate, bal * rate AS interest FROM acct ORDER BY id;
SELECT sum(bal), avg(bal), max(rate) FROM acct;
UPDATE acct SET bal = bal * 1.1 WHERE id = 1 RETURNING bal;
SELECT id FROM acct WHERE bal > 200 ORDER BY bal DESC;
DROP TABLE acct;
-- NULL handling in aggregates, ordering, grouping
CREATE TABLE n (a int, b text);
INSERT INTO n VALUES (1, 'x'), (NULL, 'y'), (2, NULL), (NULL, NULL), (1, 'z');
SELECT a, count(*), count(b) FROM n GROUP BY a ORDER BY a;
SELECT a, b FROM n ORDER BY a DESC, b;
SELECT DISTINCT a FROM n ORDER BY a NULLS FIRST;
SELECT a FROM n WHERE a NOT IN (1, NULL);
SELECT count(*) FROM n WHERE a IN (SELECT a FROM n);
SELECT count(*) FROM n WHERE a NOT IN (SELECT a FROM n WHERE a IS NOT NULL);
SELECT coalesce(b, 'none') AS b2, count(*) FROM n GROUP BY b2 ORDER BY b2;
SELECT bool_and(a > 0), bool_or(a > 1), string_agg(b, '|') FROM n;
SELECT a + 1 AS a1 FROM n GROUP BY a + 1 ORDER BY 1;
SELECT a, count(*) FILTER (WHERE true) FROM n GROUP BY a ORDER BY a;
SELECT max(a) FROM n HAVING max(a) > 1;
SELECT max(a) FROM n HAVING max(a) > 10;
SELECT count(*) AS c FROM n GROUP BY a ORDER BY count(*) DESC, a NULLS LAST;
SELECT a FROM n GROUP BY a HAVING a IS NOT NULL ORDER BY a;
SELECT sum(a) FILTER FROM n;
SELECT count(*) FROM n WHERE count(*) > 1;
SELECT sum(sum(a)) FROM n;
-- correlated subqueries, scalar subquery errors
SELECT b, (SELECT max(i.a) FROM n i WHERE i.b < o.b) FROM n o WHERE b IS NOT NULL ORDER BY b;
SELECT (SELECT a FROM n);
SELECT (SELECT 1, 2);
SELECT a FROM n o WHERE NOT EXISTS (SELECT 1 FROM n i WHERE i.a > o.a) AND a IS NOT NULL;
-- joins with NULLs and USING
CREATE TABLE m (a int, c text);
INSERT INTO m VALUES (1, 'one'), (2, 'two'), (3, 'three');
SELECT * FROM n JOIN m USING (a) ORDER BY a, b;
SELECT n.a, m.a, c FROM n LEFT JOIN m ON n.a = m.a ORDER BY n.a NULLS LAST, b;
SELECT count(*) FROM n FULL JOIN m ON n.a = m.a;
SELECT a FROM n, m;
SELECT * FROM n JOIN m ON true WHERE m.a = 3 ORDER BY n.a, n.b;
DROP TABLE n, m;
-- strings and casts
SELECT 'abc' || NULL, NULL || 'abc', length(''), '' IS NULL, ' x '::char(5) = ' x', 'a'::char(3) || 'b';
SELECT 'ab'::varchar(5) = 'ab   '::char(5), upper(NULL), substr('hello', -1, 3);
SELECT 'x'::varchar(2)::varchar(1), 'xyz'::char(2), 'true'::bool AND 'f'::bool, 'yes'::bool, 'maybe'::bool;
SELECT 1::bool, 0::bool, true::int, 300::int2 * 200::int2;
SELECT 32767::int2 + 1::int2, (-2147483648)::int4 / -1;
SELECT 5 / 2 * 2.0, 2 ^ 0.5, 4 ^ -1, (-8) ^ (1.0/3);
SELECT E'tab\there', 'line1
' 'line2', $$dollar$$;
-- transactions and errors
CREATE TABLE tx (id int PRIMARY KEY);
BEGIN;
INSERT INTO tx VALUES (1);
INSERT INTO tx VALUES (1);
INSERT INTO tx VALUES (2);
ROLLBACK;
SELECT count(*) FROM tx;
BEGIN;
INSERT INTO tx VALUES (1), (2);
COMMIT;
BEGIN;
DELETE FROM tx;
SELECT count(*) FROM tx;
ROLLBACK;
SELECT count(*) FROM tx;
COMMIT;
ROLLBACK;
BEGIN;
BEGIN;
COMMIT;
INSERT INTO tx VALUES (3), (3);
INSERT INTO tx VALUES (NULL);
SELECT id FROM tx ORDER BY id;
UPDATE tx SET id = id + 10;
SELECT id FROM tx ORDER BY id;
DROP TABLE tx;
-- misc
SELECT;
SELECT 1 AS "Mixed Case", 2 AS "select";
SELECT x FROM (SELECT 1 AS x) AS sub;
SELECT * FROM (SELECT 1) AS s;
SELECT 1 FROM (SELECT 1);
SELECT current_user, current_database(), current_schema();
SELECT 'a' < 'B', 'Z' < 'a';
