-- rows compared with subqueries, and op ANY / op ALL (parse_expr.c
-- transformSubLink(), nodeSubplan.c)
CREATE SCHEMA rs;
SET search_path = rs;
CREATE TABLE t (a int, b text, c bigint);
CREATE TABLE u (x int, y text, z numeric);
INSERT INTO t VALUES (1, 'p', 10), (2, 'q', 20), (3, 'r', 30), (NULL, 's', 40), (5, NULL, 50);
INSERT INTO u VALUES (1, 'p', 10), (2, 'x', 20), (3, NULL, 30), (NULL, 's', 40), (7, 'w', NULL);
SELECT a, b, (a, b) IN (SELECT x, y FROM u) AS i, (a, b) NOT IN (SELECT x, y FROM u) AS n FROM t ORDER BY c;
SELECT a, b, (a, b) IN (SELECT x, y FROM u WHERE x IS NOT NULL AND y IS NOT NULL) AS i FROM t ORDER BY c;
SELECT a, b, (a, b) IN (SELECT x, y FROM u WHERE false) AS i, (a, b) NOT IN (SELECT x, y FROM u WHERE false) AS n FROM t ORDER BY c;
SELECT a, b, (a, b) IN (SELECT x, y FROM u WHERE z >= c) AS i FROM t ORDER BY c;
SELECT * FROM t WHERE (a, b) IN (SELECT x, y FROM u) ORDER BY c;
SELECT * FROM t WHERE (a, c) IN (SELECT x, z FROM u) ORDER BY c;
SELECT * FROM t WHERE (c, a) NOT IN (SELECT z, x FROM u WHERE z IS NOT NULL AND x IS NOT NULL) ORDER BY c;
SELECT * FROM t WHERE ROW (a, b, c) IN (SELECT x, y, z FROM u) ORDER BY c;
SELECT * FROM t WHERE (a, b) = ANY (SELECT x, y FROM u) ORDER BY c;
SELECT a, (a, c) = ALL (SELECT x, z FROM u WHERE x = 1) AS e, (a, c) <> ALL (SELECT x, z FROM u) AS n, (a, c) <> ANY (SELECT x, z FROM u) AS s FROM t ORDER BY c;
SELECT a, (a, c) < ANY (SELECT x, z FROM u) AS l, (a, c) >= ALL (SELECT x, z FROM u WHERE z < 30) AS g, (a, c) > ALL (SELECT x, z FROM u) AS h FROM t ORDER BY c;
SELECT a, (a, b) < ALL (SELECT x, y FROM u WHERE false) AS e, (a, b) < ANY (SELECT x, y FROM u WHERE false) AS f FROM t ORDER BY c;
-- one column
SELECT a, a > ANY (SELECT x FROM u) AS g, a > ALL (SELECT x FROM u) AS h, a <= ALL (SELECT x FROM u WHERE x > 2) AS l, a <> ALL (SELECT x FROM u) AS n FROM t ORDER BY c;
SELECT a, a = ALL (SELECT x FROM u WHERE x = 2) AS e, a <> ANY (SELECT x FROM u) AS s, a = ANY (SELECT z FROM u) AS q FROM t ORDER BY c;
SELECT b, b LIKE ANY (SELECT y || '%' FROM u) AS k, b ~ ALL (SELECT '[a-r]' FROM u) AS r, b NOT ILIKE ALL (SELECT y FROM u WHERE y > 'q') AS m, b || 'x' = ANY (SELECT 'px') AS e FROM t ORDER BY c;
SELECT a FROM t WHERE a > ALL (SELECT x FROM u WHERE x < t.a) ORDER BY a;
SELECT a FROM t WHERE a = ANY (SELECT x FROM u WHERE u.z = t.c) ORDER BY a;
SELECT 1 = ANY (SELECT 1.0), 1 = ALL (SELECT 1 UNION ALL SELECT 2), 'a' = ANY (SELECT 'a'), NULL = ANY (SELECT 1), NULL = ANY (SELECT 1 WHERE false);
SELECT 5 IN (SELECT a FROM t), 6 IN (SELECT a FROM t), 6 IN (SELECT a FROM t WHERE a IS NOT NULL), 6 NOT IN (SELECT a FROM t);
SELECT '2024-01-05'::date > ALL (SELECT '2024-01-01'::timestamp), ARRAY[1, 2] = ANY (SELECT ARRAY[1, 2]), ARRAY[1, 3] < ALL (SELECT ARRAY[2]);
-- the only row
SELECT a, (a, b) = (SELECT x, y FROM u WHERE x = 1) AS e, (a, b) <> (SELECT x, y FROM u WHERE x = 1) AS n, (a, b) < (SELECT x, y FROM u WHERE x = 2) AS l FROM t ORDER BY c;
SELECT a, (a, b) = (SELECT x, y FROM u WHERE x = t.a) AS e, ROW (a, c) >= (SELECT x, z FROM u WHERE z = t.c) AS g FROM t ORDER BY c;
SELECT (1, 2) = (SELECT 1, 2), (1, 2) = (SELECT 1, 2 WHERE false), (1, NULL) = (SELECT 2, 3), (1, NULL) = (SELECT 1, 3), (1, 2) > (SELECT 1, 1);
SELECT ROW (1) = (SELECT 1), ROW (1) < (SELECT 2), (1, 'a') = (SELECT 1, 'a');
SELECT (1, 2) = (SELECT x, x FROM u);
SELECT * FROM t WHERE (a, b) = (SELECT x, y FROM u ORDER BY x LIMIT 1);
SELECT (SELECT max(c) FROM t) = (SELECT max(z) FROM u), (SELECT 1) + (SELECT 2);
-- aggregates, joins, updates
SELECT count(*) FILTER (WHERE (a, b) IN (SELECT x, y FROM u)) AS n, bool_or((a, c) = ANY (SELECT x, z FROM u)) AS o FROM t;
SELECT b FROM t GROUP BY b HAVING (count(*), b) IN (SELECT 1, y FROM u) ORDER BY 1;
SELECT max(a) >= ALL (SELECT x FROM u WHERE x < 6), (min(a), max(c)) = (SELECT 1, 50) FROM t;
SELECT t.a, u.x FROM t JOIN u ON (t.a, u.z) IN (SELECT x, z FROM u) ORDER BY 1, 2;
SELECT t.a, u.x FROM t LEFT JOIN u ON u.x = t.a AND (u.x, t.b) NOT IN (SELECT 1, 'p') ORDER BY t.c;
BEGIN;
UPDATE t SET c = 0 WHERE (a, b) IN (SELECT x, y FROM u) RETURNING *;
DELETE FROM t WHERE a < ALL (SELECT x FROM u WHERE x > 1) RETURNING a;
DELETE FROM t WHERE (a, b) = (SELECT 3, 'r'::text) RETURNING a;
ROLLBACK;
PREPARE p (int, text) AS SELECT a FROM t WHERE (a, $2) IN (SELECT x, y FROM u WHERE x >= $1);
EXECUTE p (1, 'p');
DEALLOCATE p;
CREATE FUNCTION f(i int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN IF (i, 'p') IN (SELECT x, y FROM u) THEN RETURN true; END IF; RETURN i > ALL (SELECT x FROM u); END $$;
SELECT f(1), f(2), f(9);
-- errors
SELECT (1, 2) IN (SELECT 1);
SELECT 1 IN (SELECT 1, 2);
SELECT (1, 2) = (SELECT 1);
SELECT (1, 2) = (SELECT 1, 2, 3);
SELECT (1, 2) > ALL (SELECT 1);
SELECT 1 = ALL (SELECT 1, 2);
SELECT 1 = (SELECT 1, 2);
SELECT (1, 2) IN (SELECT 1, now());
SELECT 1 IN (SELECT 'a'::text);
SELECT 1 > ANY (SELECT 'a'::text);
SELECT (1, 2) + (SELECT 1, 2);
SELECT 1 + ANY (SELECT 1);
SELECT ('a', 'b') ~ (SELECT 'a', 'b');
SELECT ('a', 'b') ~ ALL (SELECT 'a', 'b');
SELECT ('x', 1) IN (SELECT 1, 1);
-- views
CREATE VIEW v AS SELECT a,
  (a, b) IN (SELECT x, y FROM u) AS i, (a, c) NOT IN (SELECT x, z FROM u) AS n, a IN (SELECT z FROM u) AS o,
  a > ANY (SELECT x FROM u) AS g, a <= ALL (SELECT x FROM u) AS l, a = ALL (SELECT x FROM u) AS e,
  (a, b) <> ALL (SELECT x, y FROM u) AS s, (a, c) < ANY (SELECT x, z FROM u) AS k,
  (a, b) = (SELECT x, y FROM u WHERE x = 1) AS r, (a, a + 1) >= (SELECT x, x FROM u WHERE x = 1) AS q, b ~~ ANY (SELECT y FROM u) AS w
FROM t;
\d+ v
SELECT * FROM v ORDER BY 1;
SELECT pg_get_viewdef('v'::regclass);
-- plans
EXPLAIN (COSTS OFF) SELECT (a, b) IN (SELECT x, y FROM u) FROM t;
EXPLAIN (COSTS OFF) SELECT (a, b) IN (SELECT x, y FROM u WHERE z = c) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a > ANY (SELECT x FROM u) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT a > ALL (SELECT x FROM u) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT (a, b) < ALL (SELECT x, y FROM u WHERE u.z = t.c) FROM t;
EXPLAIN (COSTS OFF, VERBOSE) SELECT (a, b) = (SELECT x, y FROM u WHERE x = 1), (a, b) < (SELECT x, y FROM u WHERE x = t.a) FROM t;
RESET search_path;
DROP SCHEMA rs CASCADE;
