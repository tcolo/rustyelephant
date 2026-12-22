-- rows are read only as far as needed; subqueries as hash tables; checks
-- of WITH RECURSIVE
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t) SELECT * FROM t LIMIT 5;
WITH RECURSIVE t(n) AS (SELECT 1 UNION SELECT n+1 FROM t) SELECT * FROM t LIMIT 3 OFFSET 2;
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t) SELECT n * 2 AS d FROM t WHERE n % 3 = 0 LIMIT 3;
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t) SELECT EXISTS (SELECT 1 FROM t WHERE n > 10);
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t) SELECT (SELECT n FROM t LIMIT 1), (SELECT n FROM t);
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t) SELECT count(*) FROM (SELECT a.n, b FROM t a, generate_series(1, 2) b LIMIT 3) s;
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t WHERE n < 4) SELECT a.n, (SELECT sum(b.n) FROM t b WHERE b.n <= a.n) FROM t a;
WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t WHERE n < 3) SELECT a.n, b.n FROM t a, t b ORDER BY 1, 2;
SELECT * FROM (SELECT 1/(3-g) AS x FROM generate_series(1, 5) g) s LIMIT 2;
SELECT * FROM (SELECT 1/(3-g) AS x FROM generate_series(1, 5) g) s LIMIT 0;
SELECT 1/(3-g) FROM generate_series(1, 5) g LIMIT 3;
SELECT 1 LIMIT -1;
SELECT 1 OFFSET -1;
SELECT 1 LIMIT NULL OFFSET NULL;
SELECT x FROM (VALUES (1), (2)) v(x) UNION ALL SELECT 1/(g-1) FROM generate_series(1, 2) g LIMIT 2;

CREATE TABLE st_a (id int, x int, y text);
CREATE TABLE st_b (id int, a int, b int);
INSERT INTO st_a SELECT g, g % 7, 'r' || g FROM generate_series(1, 40) g;
INSERT INTO st_a VALUES (41, NULL, 'null');
INSERT INTO st_b SELECT g, g % 5, g % 3 FROM generate_series(1, 30) g;
INSERT INTO st_b VALUES (31, NULL, 1), (32, 6, NULL);
SELECT id FROM st_a WHERE EXISTS (SELECT 1 FROM st_b WHERE st_b.a = st_a.x) ORDER BY id;
SELECT id FROM st_a WHERE NOT EXISTS (SELECT 1 FROM st_b WHERE st_b.a = st_a.x) ORDER BY id;
SELECT count(*) FROM st_a WHERE EXISTS (SELECT 1 FROM st_b WHERE st_b.a = st_a.x AND st_a.id % 3 = st_b.b AND st_b.id > 10);
SELECT count(*) FROM st_a WHERE EXISTS (SELECT * FROM st_b WHERE a = x AND st_b.id > st_a.id);
SELECT count(*) FROM st_a WHERE EXISTS (SELECT 1 FROM st_b WHERE a = 1) OR x = 3;
SELECT count(*) FROM st_a WHERE EXISTS (SELECT 1 FROM st_b WHERE x = 3);
SELECT count(*) FROM st_a WHERE EXISTS (SELECT 1 FROM st_b WHERE a = x AND NOT EXISTS (SELECT 1 FROM st_b c WHERE c.a = st_a.id));
SELECT count(*) FROM st_a WHERE x IN (SELECT a FROM st_b), count(*) FROM st_a;
SELECT count(*) FROM st_a WHERE x IN (SELECT a FROM st_b);
SELECT count(*) FROM st_a WHERE x NOT IN (SELECT a FROM st_b);
SELECT count(*) FROM st_a WHERE x NOT IN (SELECT a FROM st_b WHERE a IS NOT NULL);
SELECT count(*) FROM st_a WHERE x NOT IN (SELECT a FROM st_b WHERE false);
SELECT id, x IN (SELECT a FROM st_b), x IN (SELECT a FROM st_b WHERE a > 0) FROM st_a WHERE id > 34 ORDER BY id;
SELECT id, (SELECT x IN (SELECT a FROM st_b WHERE st_b.id = st_a.id)) FROM st_a WHERE id < 4 ORDER BY id;

-- quals that do not depend on a row
SELECT count(*) FROM st_a WHERE (SELECT false);
SELECT count(*) FROM st_a WHERE (SELECT true) AND id < 5;
SELECT x, count(*) FROM st_a GROUP BY x HAVING (SELECT false);
SELECT count(*) FROM st_a HAVING (SELECT false);
UPDATE st_a SET y = 'none' WHERE (SELECT false);
UPDATE st_a SET y = 'upd' WHERE (SELECT true) AND id = 1 RETURNING *;
UPDATE st_a SET y = 'upd' WHERE EXISTS (SELECT 1 FROM st_b WHERE st_b.a = st_a.x AND st_b.id = 4) AND id < 12 RETURNING id;
DELETE FROM st_a WHERE EXISTS (SELECT 1 FROM st_b WHERE st_b.id = 1000);
DELETE FROM st_a WHERE NOT EXISTS (SELECT 1 FROM st_b WHERE st_b.a = st_a.x) AND id > 35 RETURNING id;

-- subqueries in VALUES rows, analyzed one after another
INSERT INTO st_b VALUES (100, (SELECT 1), (SELECT i FROM (VALUES (2)) f(i))), (101, (SELECT 3), (SELECT i FROM (VALUES (4)) f(i))), ((SELECT 102), (SELECT 5), (SELECT 6)) RETURNING *;

-- joins on several alternatives, and on expressions with subqueries
CREATE INDEX st_b_a ON st_b (a int4_ops);
CREATE INDEX st_b_bad ON st_b (a text_ops);
CREATE INDEX st_b_bad ON st_b (a no_ops);
CREATE UNIQUE INDEX st_a_id ON st_a USING btree (id int4_ops, y text_ops DESC);
SELECT count(*), sum(st_b.id) FROM st_a, st_b WHERE st_b.a = st_a.x OR st_b.a = st_a.id;
SELECT count(*), sum(st_b.id) FROM st_a LEFT JOIN st_b ON (st_b.a = st_a.x AND st_b.b = 1) OR st_b.a = st_a.id;
SELECT count(*) FROM st_a JOIN st_b ON st_a.id = CASE WHEN st_b.id < ALL (SELECT 20) THEN st_b.id END;
SELECT count(*) FROM st_a RIGHT JOIN st_b ON st_a.id = st_b.id WHERE st_a.id IS NULL;
SELECT count(*) FROM (SELECT * FROM st_a WHERE false) e FULL JOIN st_b ON e.id = st_b.id;
DROP TABLE st_a, st_b;

-- numerics of many digits
SELECT (7 * 10::numeric ^ 2000) / (10::numeric ^ 1999);
SELECT div(10::numeric ^ 60 - 1, 10::numeric ^ 25 + 7), mod(10::numeric ^ 60 - 1, 10::numeric ^ 25 + 7);
SELECT 123456789012345678901234567890.123456789 / 98765432109876543210.987654321;
SELECT (10::numeric ^ 100 + 1) / 3, round(1 / (10::numeric ^ 40 + 1), 60);

-- where a recursive reference may be
WITH RECURSIVE x(n) AS (SELECT 1 INTERSECT SELECT n+1 FROM x) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT n FROM x) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT n FROM x UNION ALL SELECT 1) SELECT * FROM x;
WITH RECURSIVE x(n) AS (WITH x1 AS (SELECT 1 AS n) SELECT 0 UNION SELECT * FROM x1) SELECT * FROM x ORDER BY 1;
WITH RECURSIVE x(n) AS (WITH x1 AS (SELECT 1 FROM x) SELECT 0 UNION SELECT * FROM x1) SELECT * FROM x;
WITH RECURSIVE x(n) AS ((WITH x1 AS (SELECT 1 FROM x) SELECT * FROM x1) UNION SELECT 0) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT 0 UNION SELECT 1 ORDER BY (SELECT n FROM x)) SELECT * FROM x;
WITH RECURSIVE y AS (SELECT 1 AS a), x(n) AS (SELECT a FROM y UNION ALL SELECT x.n+1 FROM y LEFT JOIN x ON x.n = y.a WHERE n < 10) SELECT * FROM x;
WITH RECURSIVE y AS (SELECT 1 AS a), x(n) AS (SELECT a FROM y UNION ALL SELECT x.n+1 FROM x RIGHT JOIN y ON x.n = y.a WHERE n < 10) SELECT * FROM x;
WITH RECURSIVE y AS (SELECT 1 AS a), x(n) AS (SELECT a FROM y UNION ALL SELECT x.n+1 FROM x FULL JOIN y ON x.n = y.a WHERE n < 10) SELECT * FROM x;
WITH RECURSIVE y AS (SELECT 1 AS a), x(n) AS (SELECT a FROM y UNION ALL SELECT x.n+1 FROM x LEFT JOIN y ON x.n = y.a WHERE n < 3) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM x WHERE n IN (SELECT * FROM x)) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT count(*) FROM x) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM x ORDER BY 1) SELECT * FROM x;
WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM x LIMIT 10 OFFSET 1) SELECT * FROM x;
WITH RECURSIVE x(id) AS (VALUES (1) UNION ALL SELECT (SELECT * FROM x) FROM x WHERE id < 5) SELECT * FROM x;
WITH RECURSIVE x(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM y WHERE id < 5), y(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM x WHERE id < 5) SELECT * FROM x;
WITH RECURSIVE y(id) AS (SELECT id FROM x), x(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM x WHERE id < 3) SELECT * FROM y;
WITH RECURSIVE foo(i) AS (VALUES (1) UNION ALL (SELECT i+1 FROM foo WHERE i < 10 UNION ALL SELECT i+1 FROM foo WHERE i < 5)) SELECT * FROM foo;
WITH RECURSIVE foo(i) AS (VALUES (1) UNION ALL (SELECT i+1 FROM foo WHERE i < 10 EXCEPT SELECT i+1 FROM foo WHERE i < 5)) SELECT * FROM foo;
WITH RECURSIVE foo(i) AS (VALUES (1) UNION ALL (SELECT i+1 FROM foo WHERE i < 10 INTERSECT SELECT i+1 FROM foo WHERE i < 5)) SELECT * FROM foo;
WITH RECURSIVE x(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM x WHERE n < 3), z AS (WITH x AS (SELECT 'inner' AS n) SELECT n FROM x) SELECT x.n, z.n FROM x, z;
