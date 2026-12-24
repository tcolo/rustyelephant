-- GROUPING SETS, ROLLUP, CUBE and GROUPING() (parse_agg.c, nodeAgg.c)
CREATE SCHEMA gs;
SET search_path = gs;
CREATE TABLE s (region text, item text, y int, amount numeric);
INSERT INTO s VALUES ('n', 'a', 1, 10), ('n', 'b', 1, 20), ('n', 'a', 2, 30), ('s', 'a', 1, 40), ('s', NULL, 2, 50), (NULL, 'b', 2, 60);
CREATE TABLE none (a int, b int);
SELECT region, item, sum(amount), count(*) FROM s GROUP BY ROLLUP (region, item) ORDER BY 1, 2, 3;
SELECT region, item, sum(amount), grouping(region, item) AS g FROM s GROUP BY CUBE (region, item) ORDER BY g, 1, 2;
SELECT region, item, y, sum(amount), grouping(y, region) AS g FROM s GROUP BY GROUPING SETS ((region, item), y, ()) ORDER BY g, 1, 2, 3;
SELECT region, y, sum(amount) FROM s GROUP BY region, ROLLUP (y) ORDER BY 1, 2;
SELECT region, y, count(*) FROM s GROUP BY ROLLUP (region), ROLLUP (y) ORDER BY 1, 2, 3;
SELECT region, y, count(*) FROM s GROUP BY DISTINCT ROLLUP (region, y), ROLLUP (region) ORDER BY 1, 2, 3;
SELECT region, y, count(*) FROM s GROUP BY ALL ROLLUP (region, y), ROLLUP (region) ORDER BY 1, 2, 3;
SELECT region, item, y, count(*) FROM s GROUP BY ROLLUP ((region, item), y) ORDER BY 1, 2, 3, 4;
SELECT region, item, y, count(*) FROM s GROUP BY CUBE ((region, item), y) ORDER BY 1, 2, 3, 4;
SELECT region, y, count(*) FROM s GROUP BY GROUPING SETS (ROLLUP (region, y), CUBE (y), (region), GROUPING SETS (y, ())) ORDER BY 1, 2, 3;
SELECT region, count(*) FROM s GROUP BY (region), () ORDER BY 1;
SELECT count(*) FROM s GROUP BY ();
SELECT count(*), sum(amount) FROM s GROUP BY GROUPING SETS ((), ());
SELECT region, y FROM s GROUP BY (region, y) ORDER BY 1, 2;
SELECT region, y FROM s GROUP BY GROUPING SETS ((region, y)) ORDER BY 1, 2;
SELECT region, region FROM s GROUP BY GROUPING SETS (region, region) ORDER BY 1;
-- by number, by name, by expression
SELECT upper(region) AS r, y + 1 AS n, sum(amount) FROM s GROUP BY ROLLUP (1, n) ORDER BY 1, 2, 3;
SELECT upper(region) || '!' AS r, y + 1, y, grouping(upper(region), y + 1, y) FROM s GROUP BY GROUPING SETS (upper(region), y + 1, y) ORDER BY 4, 1, 2, 3;
SELECT coalesce(region, CASE WHEN grouping(region) = 1 THEN 'all' ELSE 'none' END) AS r, sum(amount) FROM s GROUP BY ROLLUP (region) ORDER BY 2, 1;
SELECT 'x' AS c, count(*) FROM s GROUP BY ROLLUP (c) ORDER BY 1;
SELECT ROW (region, y), count(*) FROM s GROUP BY ROLLUP (ROW (region, y)) ORDER BY 1;
-- empty input
SELECT a, b, count(*), sum(a) FROM none GROUP BY GROUPING SETS ((a, b), a, (), ());
SELECT a, count(*) FROM none GROUP BY ROLLUP (a);
SELECT a, count(*) FROM none GROUP BY GROUPING SETS (a, b);
SELECT count(*) FROM none GROUP BY ();
SELECT grouping(a), count(*) FROM none GROUP BY CUBE (a, b) HAVING count(*) = 0;
-- HAVING, FILTER, DISTINCT, ordered aggregates, windows, sets
SELECT region, y, sum(amount) FROM s GROUP BY ROLLUP (region, y) HAVING grouping(y) = 1 AND sum(amount) > 60 ORDER BY 1;
SELECT region, y, sum(amount) FROM s GROUP BY ROLLUP (region, y) HAVING region = 'n' ORDER BY 1, 2;
SELECT region, y, sum(amount) FROM s GROUP BY ROLLUP (region, y) HAVING region IS NULL ORDER BY 1, 2, 3;
SELECT region, count(DISTINCT y), array_agg(DISTINCT item ORDER BY item DESC), sum(amount) FILTER (WHERE y = 1), string_agg(item, ',' ORDER BY amount DESC) FROM s GROUP BY ROLLUP (region) ORDER BY 4, 1;
SELECT region, y, sum(sum(amount)) OVER (PARTITION BY grouping(region, y) ORDER BY region, y) AS w, rank() OVER (ORDER BY sum(amount) DESC) FROM s GROUP BY ROLLUP (region, y) ORDER BY w, 1, 2;
SELECT DISTINCT grouping(region, y) FROM s GROUP BY CUBE (region, y) ORDER BY 1;
SELECT y, generate_series(1, 2) AS g, count(*) FROM s GROUP BY ROLLUP (y, g) ORDER BY 1, 2;
SELECT y, count(*), generate_series(1, 2) FROM s GROUP BY ROLLUP (y) ORDER BY 1, 3;
SELECT region FROM s GROUP BY ROLLUP (region) ORDER BY grouping(region), region LIMIT 2;
SELECT grouping(region) FROM s GROUP BY region ORDER BY 1;
-- subqueries, joins, CTEs, conditions from outside
SELECT * FROM (SELECT region, y, sum(amount) AS a FROM s GROUP BY CUBE (region, y)) q WHERE region = 'n' ORDER BY y, a;
SELECT * FROM (SELECT region, y, sum(amount) AS a FROM s GROUP BY CUBE (region, y)) q WHERE y IS NULL ORDER BY region, a;
SELECT y, (SELECT grouping(s.y) + count(*) FROM none) AS o FROM s GROUP BY ROLLUP (y) ORDER BY 1;
SELECT y, (SELECT max(t.amount) FROM s t WHERE t.y = s.y) FROM s GROUP BY ROLLUP (y) ORDER BY 1;
SELECT a.region, b.item, count(*) FROM s a JOIN s b USING (y) GROUP BY ROLLUP (a.region, b.item) HAVING count(*) > 2 ORDER BY 1, 2, 3;
SELECT y, count(*) FROM s a JOIN s b USING (y) GROUP BY ROLLUP (y) ORDER BY 1;
WITH w AS (SELECT region, sum(amount) AS a FROM s GROUP BY ROLLUP (region)) SELECT count(*), max(a) FROM w;
SELECT x.* FROM (VALUES (1), (2)) v (n), LATERAL (SELECT v.n, region, count(*) FROM s WHERE y = v.n GROUP BY ROLLUP (region)) x ORDER BY 1, 2, 3;
SELECT region, y FROM s GROUP BY ROLLUP (region, y) UNION SELECT 'z', 0 ORDER BY 1, 2;
CREATE TABLE made AS SELECT region, y, sum(amount) AS total, grouping(region, y) AS lvl FROM s GROUP BY ROLLUP (region, y);
SELECT * FROM made ORDER BY lvl, region, y;
PREPARE p (int) AS SELECT region, count(*) FROM s WHERE y >= $1 GROUP BY ROLLUP (region) ORDER BY 1, 2;
EXECUTE p (2);
DEALLOCATE p;
-- the words are names elsewhere
CREATE FUNCTION rollup(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 * 2';
SELECT rollup(3), 1 AS cube, 2 AS sets;
SELECT sets, rollup FROM (SELECT 1 AS sets, 2 AS rollup) x GROUP BY sets, rollup;
SELECT y FROM s GROUP BY "rollup"(y), y ORDER BY y;
-- grouping by a subquery
SELECT (SELECT max(t.amount) FROM s t WHERE t.y = s.y) AS m, count(*) FROM s GROUP BY m ORDER BY 1;
SELECT (SELECT max(t.amount) FROM s t WHERE t.y = s.y) + 1 AS m, grouping((SELECT max(t.amount) FROM s t WHERE t.y = s.y)) FROM s GROUP BY ROLLUP ((SELECT max(t.amount) FROM s t WHERE t.y = s.y)) ORDER BY 1;
SELECT region, (SELECT count(*) FROM s t WHERE t.region = s.region) AS n FROM s GROUP BY region, (SELECT 1) ORDER BY 1;
-- columns that depend on a grouped primary key
CREATE TABLE pk (id int PRIMARY KEY, name text, v int);
CREATE TABLE pk2 (a int, b int, c text, PRIMARY KEY (b, a));
INSERT INTO pk VALUES (1, 'one', 5), (2, NULL, 6);
INSERT INTO pk2 VALUES (1, 1, 'x'), (1, 2, 'y');
SELECT id, name, upper(name) || v AS u, count(*) FROM pk GROUP BY id ORDER BY 1;
SELECT p.id, p.name, count(q.id) FROM pk p LEFT JOIN pk q ON q.v > p.v GROUP BY p.id HAVING p.v < 10 ORDER BY p.v DESC;
SELECT p.*, count(*) FROM pk p GROUP BY p.id ORDER BY 1;
SELECT b, a, c FROM pk2 GROUP BY a, b ORDER BY 1;
SELECT id, name, count(*) FROM pk GROUP BY GROUPING SETS ((id), (id, v)) ORDER BY 1, 2;
SELECT x.id, x.name FROM (pk JOIN pk2 ON id = a) AS x GROUP BY x.id;
SELECT id, (SELECT pk.name || pk2.c FROM pk2 WHERE pk2.b = pk.id) FROM pk GROUP BY id ORDER BY 1;
SELECT id, any_value(name), name, sum(v) OVER (ORDER BY id) FROM pk GROUP BY id ORDER BY 1;
SELECT a, c FROM pk2 GROUP BY a;
SELECT id, name FROM pk GROUP BY ROLLUP (id);
SELECT p.id, q.name FROM pk p, pk q GROUP BY p.id;
SELECT id, (SELECT pk.name) FROM pk GROUP BY v, id + 0;
SELECT name FROM (SELECT * FROM pk) s GROUP BY id;
EXPLAIN (COSTS OFF, VERBOSE) SELECT id, name FROM pk GROUP BY id;
CREATE VIEW v4 AS SELECT id, name FROM pk GROUP BY id;
\d+ v4
SELECT * FROM v4 ORDER BY 1;
CREATE VIEW v5 AS SELECT * FROM v4;
ALTER TABLE pk DROP CONSTRAINT pk_pkey;
SELECT deptype, refobjid = (SELECT oid FROM pg_constraint WHERE conname = 'pk_pkey') AS key FROM pg_depend WHERE classid = 'pg_rewrite'::regclass AND refclassid = 'pg_constraint'::regclass AND objid = (SELECT oid FROM pg_rewrite WHERE ev_class = 'v4'::regclass);
BEGIN;
ALTER TABLE pk DROP CONSTRAINT pk_pkey CASCADE;
SELECT count(*) FROM pg_views WHERE schemaname = 'gs' AND viewname IN ('v4', 'v5');
ROLLBACK;
SELECT y, (SELECT grouping(s.y) FROM none), (SELECT sum(s.amount) FROM pk LIMIT 1), (SELECT count(*) + sum(s.y) FROM none) FROM s GROUP BY ROLLUP (y) ORDER BY 1;
-- errors
SELECT region, item FROM s GROUP BY ROLLUP (region);
SELECT grouping(item) FROM s GROUP BY ROLLUP (region);
SELECT grouping(region) FROM s;
SELECT region FROM s WHERE grouping(region) = 1 GROUP BY region;
SELECT region FROM s GROUP BY ROLLUP (region, grouping(region));
SELECT sum(grouping(region)) FROM s GROUP BY region;
SELECT count(*) FROM s a JOIN s b ON grouping(a.y) = 1;
SELECT count(*) FROM s GROUP BY CUBE (y, y, y, y, y, y, y, y, y, y, y, y, y);
SELECT count(*) FROM s GROUP BY CUBE (y, region, item, amount, y + 1, y + 2, y + 3), CUBE (y, region, item, amount, y + 1, y + 2, y + 3);
SELECT count(*) FROM s GROUP BY ROLLUP ();
SELECT count(*) FROM s GROUP BY ROLLUP (5);
SELECT count(*) FROM s GROUP BY GROUPING SETS ();
SELECT grouping() FROM s;
SELECT region FROM s GROUP BY ROLLUP (region) FOR UPDATE;
-- views
CREATE VIEW v1 AS SELECT region, item, y, sum(amount) AS a, grouping(region, item) AS g FROM s GROUP BY GROUPING SETS (ROLLUP (region, item), CUBE ((item, y), region), y, (region, y), ()) HAVING grouping(region) = 0 OR count(*) > 1;
CREATE VIEW v2 AS SELECT upper(region) AS u, y + 1 AS n, count(*) FROM s GROUP BY DISTINCT y, ROLLUP (upper(region), y + 1), CUBE (1);
CREATE VIEW v3 AS SELECT count(*) FROM s GROUP BY ();
\d+ v1
\d+ v2
\d+ v3
SELECT count(*), sum(a), sum(g) FROM v1;
SELECT count(*) FROM v2;
DELETE FROM v1;
-- plans
EXPLAIN (COSTS OFF) SELECT region, item, sum(amount) FROM s GROUP BY ROLLUP (region, item);
EXPLAIN (COSTS OFF) SELECT region, item, sum(amount) FROM s GROUP BY GROUPING SETS (region, item);
EXPLAIN (COSTS OFF, FORMAT json) SELECT region, sum(amount) FROM s GROUP BY ROLLUP (region);
EXPLAIN (COSTS OFF, VERBOSE) SELECT region, grouping(region) FROM s GROUP BY ROLLUP (region) HAVING grouping(region) = 1;
RESET search_path;
DROP SCHEMA gs CASCADE;
