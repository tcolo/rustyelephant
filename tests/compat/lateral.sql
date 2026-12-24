-- LATERAL subqueries and functions in FROM (parse_clause.c, parse_relation.c,
-- nodeNestloop.c)
CREATE SCHEMA la;
SET search_path = la;
CREATE TABLE c (id int PRIMARY KEY, name text, lim int);
CREATE TABLE o (id int PRIMARY KEY, cust int, amount numeric, tags text[]);
CREATE INDEX ON o (cust);
INSERT INTO c VALUES (1, 'ann', 2), (2, 'bob', 1), (3, 'cy', 0), (4, 'dee', NULL);
INSERT INTO o SELECT i, i % 3 + 1, i * 10, ARRAY['t' || i, 'u' || i % 2] FROM generate_series(1, 9) i;

SELECT c.name, x.* FROM c, LATERAL (SELECT o.id, o.amount FROM o WHERE o.cust = c.id ORDER BY o.amount DESC LIMIT 2) x ORDER BY 1, 2;
SELECT c.name, x.* FROM c CROSS JOIN LATERAL (SELECT o.id, o.amount FROM o WHERE o.cust = c.id ORDER BY o.amount DESC LIMIT c.lim) x ORDER BY 1, 2;
SELECT c.name, x.* FROM c LEFT JOIN LATERAL (SELECT o.id, o.amount FROM o WHERE o.cust = c.id ORDER BY o.amount DESC LIMIT 1) x ON true ORDER BY 1, 2;
SELECT c.name, x.* FROM c LEFT JOIN LATERAL (SELECT o.id, o.amount FROM o WHERE o.cust = c.id) x ON x.amount > 60 ORDER BY 1, 2;
SELECT c.name, x.n FROM c JOIN LATERAL (SELECT count(*) AS n FROM o WHERE o.cust = c.id) x ON x.n > 0 ORDER BY 1;
SELECT c.name, x.total, y.share FROM c, LATERAL (SELECT sum(amount) AS total FROM o WHERE cust = c.id) x, LATERAL (SELECT round(x.total / c.id, 2) AS share) y ORDER BY 1;
SELECT c.name, x.id, t.tag FROM c, LATERAL (SELECT * FROM o WHERE cust = c.id AND id < 5) x, unnest(x.tags) t(tag) ORDER BY 1, 2, 3;
SELECT c.name, x.id, t.* FROM c JOIN LATERAL (SELECT * FROM o WHERE cust = c.id AND id < 5) x ON true LEFT JOIN LATERAL unnest(x.tags) WITH ORDINALITY t(tag, n) ON t.n = c.id ORDER BY 1, 2, 3;
SELECT * FROM c, LATERAL (SELECT c.id + 1 AS up, c.*) x ORDER BY 1;
SELECT * FROM c, LATERAL (VALUES (c.id, 'a'), (c.lim, 'b')) v(n, w) ORDER BY 1, w;
SELECT c.id, x.* FROM c, LATERAL (SELECT o.id FROM o WHERE o.cust = c.id UNION ALL SELECT -c.id) x ORDER BY 1, 2;
SELECT c.id, x.* FROM c, LATERAL (SELECT o.id AS a, p.id AS b FROM o JOIN o p ON p.id = o.id + c.id WHERE o.cust = c.id) x ORDER BY 1, 2;
SELECT c.id, y.* FROM c, LATERAL (SELECT z.* FROM (SELECT o.id, c.name FROM o WHERE o.cust = c.id AND o.id > 5) z) y ORDER BY 1, 2;
SELECT c.id, y.* FROM c, LATERAL (SELECT o.id, z.s FROM o, LATERAL (SELECT o.id * 100 + c.id AS s) z WHERE o.cust = c.id AND o.id > 5) y ORDER BY 1, 2;
SELECT c.id, y.a, y.s FROM c, LATERAL (SELECT o.id FROM o WHERE o.cust = c.id) x(a) CROSS JOIN LATERAL (SELECT x.a, x.a + c.id AS s) y WHERE x.a > 6 ORDER BY 1, 2;
-- inside a join
SELECT c.id, o.id, x.s FROM c JOIN (o CROSS JOIN LATERAL (SELECT o.id * 2 AS s) x) ON o.cust = c.id WHERE x.s > 10 ORDER BY 2;
SELECT c.id, x.a, y.b FROM c, (LATERAL (SELECT c.id * 10 AS a) x CROSS JOIN LATERAL (SELECT x.a + c.id AS b) y) ORDER BY 1;
SELECT c.id, o.id, x.b FROM c, (o JOIN LATERAL (SELECT c.id + o.id AS b) x ON x.b > 11) ORDER BY 1, 2;
SELECT c.id, g, x.b FROM c, (generate_series(1, c.id) g JOIN LATERAL (SELECT c.id * g AS b) x ON x.b > 2) ORDER BY 1, 2;
SELECT c.id, g, h FROM c CROSS JOIN generate_series(1, c.id) g CROSS JOIN LATERAL generate_series(g, c.id) h WHERE c.id < 4 ORDER BY 1, 2, 3;
SELECT c.id, g, h FROM c, (o JOIN generate_series(o.id, o.id + c.id) g ON true) CROSS JOIN LATERAL (SELECT max(g) + c.id AS h) x WHERE o.id = 9 ORDER BY 1, 2;
SELECT * FROM c LEFT JOIN LATERAL generate_series(1, c.lim) g ON g > 1 ORDER BY 1;
SELECT c.id, x.a, y.b FROM ((c CROSS JOIN LATERAL (SELECT c.id * 10 AS a) x) LEFT JOIN LATERAL (SELECT x.a + 1 AS b WHERE x.a > 20) y ON true) ORDER BY 1;
SELECT * FROM (((SELECT 1 AS a) x CROSS JOIN LATERAL (SELECT x.a + 1 AS b) y) CROSS JOIN ((VALUES (3)) UNION SELECT 4) z (c)) ORDER BY c;
SELECT * FROM ((SELECT 1 AS a) UNION ALL (SELECT 2)) x ORDER BY a;
SELECT * FROM (((SELECT 1 AS a))) x, ((c)) WHERE c.id = x.a;
SELECT * FROM ((SELECT 1 AS a) x JOIN);
-- where the names are found
SELECT (SELECT x.s FROM (SELECT 5 AS id) i, LATERAL (SELECT i.id + c.id AS s) x) FROM c ORDER BY 1;
SELECT (SELECT sum(g) FROM (SELECT 2 AS id) i, generate_series(1, id) g) FROM c ORDER BY 1;
SELECT id, (SELECT x.id FROM (SELECT c.id * 2 AS id) x) FROM c WHERE EXISTS (SELECT FROM o, LATERAL (SELECT o.id WHERE o.cust = c.id AND o.id = 7) x) ORDER BY 1;
WITH w AS (SELECT id, name FROM c WHERE id < 3) SELECT * FROM w, LATERAL (SELECT count(*) FROM w w2 WHERE w2.id <= w.id) x ORDER BY 1;
SELECT * FROM c, LATERAL (WITH w AS (SELECT c.id * 3 AS t) SELECT t, name FROM w) x ORDER BY 1;
SELECT c.id, r.* FROM c, LATERAL (WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM t WHERE n < c.id) SELECT sum(n) FROM t) r ORDER BY 1;
SELECT c.id, x.* FROM c, LATERAL (SELECT o.id, rank() OVER (ORDER BY o.amount * c.id DESC) FROM o WHERE cust = c.id) x WHERE c.id < 3 ORDER BY 1, 2;
SELECT x.k, count(*) FROM c, LATERAL (SELECT o.cust * c.id AS k FROM o) x GROUP BY x.k HAVING count(*) > 3 ORDER BY 1;
-- errors
SELECT * FROM c, (SELECT * FROM o WHERE o.cust = c.id) x;
SELECT * FROM c, (SELECT * FROM o WHERE o.cust = name) x;
SELECT * FROM c, (SELECT lim) x;
SELECT * FROM c RIGHT JOIN LATERAL (SELECT * FROM o WHERE o.cust = c.id) x ON true;
SELECT * FROM c FULL JOIN LATERAL (SELECT * FROM o WHERE o.cust = c.id) x ON true;
SELECT * FROM c RIGHT JOIN generate_series(1, c.id) x ON true;
SELECT * FROM LATERAL (SELECT c.id) x, c;
SELECT * FROM c, LATERAL (SELECT nope) x;
SELECT * FROM c, LATERAL (SELECT c.nope) x;
SELECT * FROM c, LATERAL o;
SELECT * FROM c, LATERAL (c JOIN o ON true);
SELECT * FROM c, LATERAL (SELECT sum(c.id)) x;
SELECT 1 FROM c, LATERAL (SELECT max(o.id) AS m FROM o WHERE o.cust = c.id GROUP BY c.name HAVING c.id > 0) x;
DELETE FROM c USING LATERAL (SELECT * FROM o WHERE o.cust = c.id) x;
UPDATE c SET name = x.m FROM (SELECT c.id::text AS m) x;
-- changing data
BEGIN;
UPDATE c SET name = x.m FROM o, LATERAL (SELECT 'max ' || o.amount AS m, o.cust) x WHERE x.cust = c.id AND o.id = 7 RETURNING c.*;
INSERT INTO c SELECT c.id + 10, x.n FROM c, LATERAL (SELECT count(*)::text AS n FROM o WHERE o.cust = c.id) x;
DELETE FROM o USING c, LATERAL (SELECT c.id * 2 AS d) x WHERE o.id = x.d AND x.d = 4 RETURNING o.id, x.d;
SELECT * FROM c ORDER BY id;
ROLLBACK;
SELECT c.id FROM c, LATERAL (SELECT * FROM o WHERE o.cust = c.id) x WHERE x.id = 4 FOR UPDATE OF c;
-- views
CREATE VIEW v1 AS SELECT c.name, x.id, x.amount FROM c CROSS JOIN LATERAL (SELECT o.id, o.amount FROM o WHERE o.cust = c.id ORDER BY o.amount DESC LIMIT 1) x;
CREATE VIEW v2 AS SELECT c.name, x.n, g.g FROM c LEFT JOIN LATERAL (SELECT count(*) AS n FROM o WHERE o.cust = c.id) x ON true, LATERAL generate_series(1::bigint, x.n) g(g);
\d+ v1
\d+ v2
SELECT * FROM v1 ORDER BY 1;
SELECT count(*) FROM v2;
SELECT c.id, v.* FROM c, LATERAL (SELECT * FROM v1 WHERE v1.name = c.name) v ORDER BY 1;
CREATE FUNCTION top(int) RETURNS SETOF o LANGUAGE sql STABLE AS 'SELECT * FROM o WHERE cust = $1 ORDER BY id DESC LIMIT 1';
SELECT c.id, t.id, t.tags FROM c, top(c.id) t ORDER BY 1;
SELECT c.id, t.id FROM c LEFT JOIN top(c.id) t ON t.id > 7 ORDER BY 1;
SELECT c.id, y.id FROM c, LATERAL (SELECT t.id FROM top(c.id) t) y ORDER BY 1;
-- virtual columns, partitions
CREATE TABLE g (a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL);
INSERT INTO g VALUES (1), (2);
SELECT g.a, x.* FROM g, LATERAL (SELECT g.b + 1 AS c, h.b FROM g h WHERE h.a < g.b) x ORDER BY 1, 3;
SELECT g.a, h FROM g, generate_series(g.a, g.b) h ORDER BY 1, 2;
SELECT g.a, x.*, y.* FROM g LEFT JOIN LATERAL (SELECT i.b AS ib FROM g i WHERE i.a > g.a) x ON true, LATERAL (SELECT x.ib, g.b AS gb) y ORDER BY 1;
CREATE TABLE pt (k int, v text) PARTITION BY LIST (k);
CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1);
CREATE TABLE pt2 PARTITION OF pt FOR VALUES IN (2, 3);
INSERT INTO pt VALUES (1, 'a'), (2, 'b'), (3, 'c');
SELECT c.id, x.* FROM c LEFT JOIN LATERAL (SELECT tableoid::regclass, * FROM pt WHERE pt.k = c.id LIMIT 1) x ON true ORDER BY 1;
SELECT pt.k, x.* FROM pt, LATERAL (SELECT o.id FROM o WHERE o.cust = pt.k ORDER BY id LIMIT 1) x ORDER BY 1;
-- plans
EXPLAIN (COSTS OFF) SELECT * FROM c, LATERAL (SELECT * FROM o WHERE o.id = c.lim LIMIT 1) x WHERE c.id = 1;
EXPLAIN (COSTS OFF) SELECT * FROM c, LATERAL (SELECT sum(amount) FROM o WHERE o.id = c.id) x WHERE c.id = 1;
RESET search_path;
DROP SCHEMA la CASCADE;
