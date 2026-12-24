-- (a JOIN b) AS x and JOIN ... USING (...) AS x (parse_clause.c)
CREATE SCHEMA ja;
SET search_path = ja;
CREATE TABLE a (i int, t text, n int);
CREATE TABLE b (i int, u text);
INSERT INTO a VALUES (1, 'one', 10), (2, 'two', 20), (3, 'three', 30);
INSERT INTO b VALUES (1, 'x'), (1, 'y'), (3, 'z'), (4, 'w');
SELECT * FROM (a JOIN b USING (i)) AS x ORDER BY i, u;
SELECT x.i, x.t, u FROM (a JOIN b USING (i)) x WHERE x.n > 5 ORDER BY 1, 3;
SELECT x.* FROM (a LEFT JOIN b USING (i)) AS x ORDER BY i, u;
SELECT * FROM (a FULL JOIN b USING (i)) AS x (id, name, num, other) ORDER BY id, other;
SELECT id, count(*) FROM (a JOIN b USING (i)) AS x (id) GROUP BY id ORDER BY id;
SELECT x FROM (a JOIN b USING (i)) AS x ORDER BY i, u;
SELECT * FROM (a CROSS JOIN b) AS x (p, q, r, s, w) WHERE p = s ORDER BY p, w;
SELECT x.t, y.u FROM (a JOIN b ON a.i = b.i) AS x JOIN b y ON y.i = x.n / 10 ORDER BY 1, 2;
SELECT * FROM ((a JOIN b USING (i)) AS x JOIN a USING (i)) AS z ORDER BY 1, 4;
SELECT a.t, x.u FROM (a JOIN b USING (i)) AS x JOIN a ON a.i = x.i + 1 ORDER BY 1, 2;
SELECT x.i, l.d FROM (a JOIN b USING (i)) AS x, LATERAL (SELECT x.n * 2 AS d) l ORDER BY 1, 2;
SELECT count(*) FROM (a NATURAL JOIN b) AS x;
-- the alias of USING
SELECT x.i, a.t, b.u FROM a JOIN b USING (i) AS x ORDER BY 1, 3;
SELECT * FROM a JOIN b USING (i) AS x WHERE a.t = 'one' ORDER BY u;
SELECT x.*, x FROM a FULL JOIN b USING (i) AS x ORDER BY 1;
SELECT x.i, y.u FROM a JOIN b USING (i) AS x JOIN b y ON y.i = x.i ORDER BY 1, 2;
SELECT ROW (x.*) FROM a JOIN b USING (i) AS x ORDER BY 1;
SELECT i FROM a JOIN b USING (i) AS x GROUP BY x.i, i ORDER BY i;
-- errors
SELECT * FROM (a JOIN b USING (i)) AS x WHERE a.t = 'one';
SELECT a.i FROM (a JOIN b USING (i)) AS x;
SELECT x.t FROM a JOIN b USING (i) AS x;
SELECT x.i FROM (a JOIN b ON a.i = b.i) AS x;
SELECT i FROM (a JOIN b ON a.i = b.i) AS x;
SELECT * FROM (a JOIN b USING (i)) AS x (p, q, r, s, t);
SELECT * FROM (a JOIN b USING (i)) AS x JOIN b AS x ON true;
SELECT * FROM a JOIN b USING (i) AS a;
SELECT * FROM a JOIN b AS y USING (i) AS y;
SELECT * FROM a JOIN b USING (i) AS x (p);
SELECT * FROM a JOIN b USING (i) x;
SELECT * FROM ((a JOIN b USING (i)) AS x);
SELECT * FROM (a) AS x;
SELECT x.zz FROM (a JOIN b USING (i)) AS x;
SELECT 1 FROM (a JOIN b USING (i)) AS x FOR UPDATE OF x;
SELECT 1 FROM (a JOIN b USING (i)) AS x FOR UPDATE OF a;
SELECT u FROM (a JOIN b USING (i)) AS x ORDER BY u FOR UPDATE;
SELECT x.t FROM (a JOIN b USING (i)) AS x GROUP BY x.i;
-- changing data
BEGIN;
UPDATE a SET t = x.u FROM (a c JOIN b USING (i)) AS x WHERE x.i = a.i AND x.u <> 'y' RETURNING a.*;
DELETE FROM b USING (a JOIN b c USING (i)) AS x WHERE x.i = b.i AND x.u = b.u AND x.u <> 'y' RETURNING b.u = x.u AS same;
ROLLBACK;
-- privileges are those on the columns behind the alias
CREATE ROLE regress_ja;
GRANT USAGE ON SCHEMA ja TO regress_ja;
GRANT SELECT (i, t) ON a TO regress_ja;
GRANT SELECT ON b TO regress_ja;
SET ROLE regress_ja;
SELECT x.t, x.u FROM (ja.a JOIN ja.b USING (i)) AS x ORDER BY 2;
SELECT x.n FROM (ja.a JOIN ja.b USING (i)) AS x;
SELECT * FROM (ja.a JOIN ja.b USING (i)) AS x;
RESET ROLE;
-- views
CREATE VIEW v1 AS SELECT x.i, x.t, u FROM (a JOIN b USING (i)) AS x WHERE n > 5;
CREATE VIEW v2 AS SELECT x.* FROM (a JOIN b ON a.i = b.i) AS x (p, q, r, s);
CREATE VIEW v3 AS SELECT x.i, a.t, b.u FROM a JOIN b USING (i) AS x;
CREATE VIEW v4 AS SELECT z.t, z.u, c.i FROM b c LEFT JOIN (a JOIN b ON a.i = b.i) z ON z.n = c.i;
CREATE VIEW v5 AS SELECT * FROM (a FULL JOIN b USING (i)) AS x;
\d+ v1
\d+ v2
\d+ v3
\d+ v4
\d+ v5
SELECT * FROM v1 ORDER BY 1, 3;
SELECT * FROM v2 ORDER BY 1, 5;
SELECT * FROM v3 ORDER BY 1, 3;
SELECT pg_get_viewdef('v4'::regclass, true);
SELECT pg_get_viewdef('v3'::regclass, true);
RESET search_path;
DROP SCHEMA ja CASCADE;
DROP ROLE regress_ja;
