-- UPDATE ... FROM, DELETE ... USING, WITH before DML, SET (...) = (SELECT ...)
CREATE TABLE uf (id int PRIMARY KEY, k int, v text, n numeric DEFAULT 5);
CREATE TABLE src (k int UNIQUE, w text, id int);
CREATE TABLE nopk (a int, b text);
CREATE INDEX ON nopk (a);
INSERT INTO uf SELECT i, i * 10, 'v' || i, i FROM generate_series(1, 6) i;
INSERT INTO src VALUES (10, 'ten', 100), (20, 'twenty', 200), (30, NULL, 300), (99, 'none', 900);
INSERT INTO nopk VALUES (1, 'a'), (2, 'b'), (2, 'b'), (3, 'c'), (NULL, 'z');

UPDATE uf SET v = src.w FROM src WHERE uf.k = src.k AND src.k < 25;
SELECT * FROM uf ORDER BY id;
UPDATE uf u SET v = u.v || '/' || s.w, n = s.id + u.id FROM src AS s WHERE u.k = s.k AND s.w LIKE 't%' AND u.id = 1 RETURNING *;
UPDATE uf u SET n = DEFAULT FROM src s WHERE u.k = s.k AND s.id = 300 RETURNING u.*, s.w, s.id AS sid, u.id + s.id;
UPDATE uf SET v = 'x' FROM src WHERE false RETURNING uf.id;
UPDATE uf SET v = 'none' FROM src WHERE uf.k = src.k AND src.k = 99;
-- two tables, joins, subqueries, functions, a self join
UPDATE uf SET v = a.w || b.b FROM src a, nopk b WHERE a.k = uf.k AND b.a = uf.id AND uf.id = 1 RETURNING id, v;
UPDATE uf SET v = coalesce(j.b, 'left') FROM src s LEFT JOIN nopk j ON j.a = s.k / 10 AND j.b <> 'c' WHERE s.k = uf.k AND s.k <> 20 RETURNING uf.id, uf.v, j.a;
UPDATE uf SET n = q.total FROM (SELECT count(*) AS total, max(k) AS m FROM src) q WHERE uf.k > q.m - 60 AND uf.id = 4 RETURNING id, n, q.*;
UPDATE uf SET v = 'g' || g FROM generate_series(5, 9) g WHERE uf.id = g AND g = 5 RETURNING *;
UPDATE uf SET v = other.v FROM uf other WHERE other.id = uf.id + 1 AND uf.id = 5 RETURNING uf.id, uf.v, other.id, other.v;
UPDATE uf SET v = vals.x FROM (VALUES (1, 'one'), (2, 'two')) AS vals (i, x) WHERE uf.id = vals.i AND vals.i = 2 RETURNING id, uf.v;
-- a row that joins several times is changed once
UPDATE uf SET n = 0 FROM src WHERE uf.id = 6;
UPDATE uf SET n = n + 1 FROM nopk WHERE nopk.a = 2 AND uf.id = 6 RETURNING id, n;
-- tables without a primary key
UPDATE nopk SET b = nopk.b || uf.id FROM uf WHERE uf.id = nopk.a AND uf.id > 1;
SELECT * FROM nopk ORDER BY a, b;
UPDATE nopk SET b = 'q' FROM src WHERE src.k = nopk.a * 10 AND nopk.a = 3 RETURNING *;
UPDATE nopk t SET b = o.b FROM nopk o WHERE o.a = 3 AND t.a = 1 RETURNING t.a, t.b, o.a;
UPDATE nopk SET b = 'null' FROM src WHERE nopk.a IS NULL AND src.k = 10 RETURNING nopk.a, nopk.b;
-- subqueries that look at both
UPDATE uf SET v = (SELECT max(x.w) || uf.id || s.id FROM src x WHERE x.k < s.k) FROM src s WHERE s.k = uf.k AND EXISTS (SELECT 1 FROM nopk WHERE nopk.a = uf.id AND nopk.a * 100 = s.id) AND uf.id = 2 RETURNING uf.v, (SELECT count(*) FROM nopk WHERE a < s.k);
-- keys and constraints
UPDATE uf SET id = src.id FROM src WHERE src.k = uf.k AND uf.id = 1 RETURNING uf.id;
UPDATE uf SET id = 2 FROM src WHERE src.k = uf.k AND src.k = 30;
UPDATE uf SET id = NULL FROM src WHERE src.k = uf.k AND src.k = 30;

DELETE FROM uf USING src WHERE uf.k = src.k AND src.w = 'ten' RETURNING *;
DELETE FROM nopk USING uf, src s WHERE nopk.a = uf.id AND s.k = uf.k AND s.k = 20;
DELETE FROM nopk n USING nopk m WHERE n.a = m.a AND m.b = 'q' RETURNING n.b;
DELETE FROM uf USING src WHERE uf.id = 6 RETURNING uf.id;
DELETE FROM uf AS u USING (SELECT 4 AS four) f WHERE u.id = f.four RETURNING u.id, four;
SELECT * FROM uf ORDER BY id;
SELECT * FROM nopk ORDER BY a;

-- errors
UPDATE uf SET v = 1 FROM uf;
UPDATE uf SET v = 'x' FROM src WHERE id = 1;
UPDATE uf SET v = w FROM src WHERE k = 10;
UPDATE uf SET v = src.w WHERE true;
UPDATE uf SET v = nope.w FROM src;
UPDATE uf SET w = 'x' FROM src;
UPDATE uf u SET v = 'x' FROM src WHERE uf.id = 1;
UPDATE uf SET v = q.x FROM (SELECT uf.id AS x) q;
UPDATE uf SET v = q.x FROM (SELECT id AS x) q;
UPDATE uf SET v = 'x' FROM src JOIN nopk ON nopk.a = uf.id;
UPDATE uf SET v = 'x' FROM nosuch;
UPDATE uf SET v = 'x' FROM src, src;
UPDATE uf SET n = max(src.k) FROM src;
UPDATE uf SET v = 'x' FROM src WHERE max(src.k) = 1;
UPDATE uf SET v = 'x' FROM;
DELETE FROM uf USING uf;
DELETE FROM uf USING src WHERE id = 1;
DELETE FROM uf u USING src WHERE uf.id = src.id;
DELETE FROM uf FROM src;

-- WITH
WITH s AS (SELECT * FROM src WHERE k = 20) UPDATE uf SET v = s.w || '!' FROM s WHERE s.k = uf.k RETURNING uf.id, uf.v;
WITH s AS (SELECT 2 AS id) UPDATE uf SET n = n + 1 WHERE id IN (SELECT id FROM s) RETURNING id, n, (SELECT id FROM s);
WITH s (i) AS (VALUES (3)) DELETE FROM uf USING s WHERE uf.id = s.i RETURNING id;
WITH RECURSIVE t(x) AS (SELECT 50 UNION ALL SELECT x + 1 FROM t WHERE x < 53) INSERT INTO uf (id, k) SELECT x, x FROM t RETURNING id, k;
WITH t AS (SELECT 60 AS x) INSERT INTO uf (id, k) VALUES ((SELECT x FROM t), 1) ON CONFLICT (id) DO UPDATE SET k = (SELECT x FROM t) RETURNING id, k, (SELECT x FROM t);
WITH t AS (SELECT 60 AS x) INSERT INTO uf (id, k) VALUES ((SELECT x FROM t), 1) ON CONFLICT (id) DO UPDATE SET k = (SELECT x FROM t) RETURNING id, k, (SELECT x FROM t);
WITH t AS (SELECT 1), t AS (SELECT 2) DELETE FROM uf;
WITH a AS (SELECT 70 AS x) INSERT INTO uf (id) WITH b AS (SELECT x + 1 AS y FROM a) SELECT y FROM b RETURNING id;
WITH t AS (SELECT 1) UPDATE uf SET v = t.x FROM t;

-- SET (...) = (SELECT ...)
UPDATE uf SET (v, n) = (SELECT w, src.id FROM src WHERE src.k = 10) WHERE id = 50 RETURNING *;
UPDATE uf SET (v, n) = (SELECT w, src.id FROM src WHERE src.k = uf.k) WHERE id IN (2, 51) RETURNING id, v, n;
UPDATE uf SET (v, n) = (SELECT w, src.id FROM src) WHERE id = 50;
UPDATE uf SET (v, n) = (SELECT w FROM src) WHERE id = 50;
UPDATE uf SET (v) = (SELECT w, 1 FROM src WHERE k = 10) WHERE id = 50;
UPDATE uf SET (v, k) = (SELECT 1, 'x') WHERE id = 50;
UPDATE uf u SET (v, n) = (SELECT s.w || x.w, count(*) FROM src x WHERE x.k > s.k GROUP BY x.w ORDER BY 1 LIMIT 1) FROM src s WHERE s.k = 20 AND u.id = 52 RETURNING u.v, u.n;
INSERT INTO uf (id) VALUES (50) ON CONFLICT (id) DO UPDATE SET (v, n) = (SELECT w, excluded.id FROM src WHERE src.k = 10) RETURNING *;

UPDATE uf SET (v, n) = ROW(x.*) FROM (VALUES ('star', 9)) x (p, q) WHERE id = 50 RETURNING *;
UPDATE uf SET (v, n) = ROW(x.*) FROM (VALUES ('star', 9, 1)) x (p, q, r) WHERE id = 50;
UPDATE uf SET (v, n, k) = (x.*, 7) FROM (VALUES ('star', 9)) x (p, q) WHERE id = 50 RETURNING *;
INSERT INTO uf AS t VALUES (50, 1, 'whole', 2) ON CONFLICT (id) DO UPDATE SET (id, k, v, n) = ROW(excluded.*) RETURNING *;
UPDATE uf SET (v, n) = ROW(nope.*) WHERE id = 50;
SELECT (SELECT count(*) FROM (SELECT s.*) z) FROM src s LIMIT 1;

-- views
CREATE VIEW ufv AS SELECT v AS txt, id AS i, k * 2 AS k2 FROM uf WHERE id < 53 WITH CHECK OPTION;
UPDATE ufv SET txt = s.w || k2 FROM src s WHERE s.k * 2 = ufv.k2 AND i = 2 RETURNING *;
UPDATE ufv x SET i = 80 FROM src WHERE src.k = 10 AND x.i = 52;
UPDATE ufv SET txt = 'hidden' FROM src WHERE src.k = 10 AND i = 53;
DELETE FROM ufv USING src s WHERE s.k = 99 AND ufv.i = 51 RETURNING ufv.*, s.w;
UPDATE uf SET v = ufv.txt || '?' FROM ufv WHERE ufv.i = uf.id AND uf.id = 50 RETURNING uf.id, uf.v, ufv.k2;

-- plans
CREATE TABLE big (id int PRIMARY KEY, k int);
SET enable_mergejoin = off;
EXPLAIN (COSTS OFF) DELETE FROM nopk USING uf WHERE uf.v = nopk.b AND uf.n > 3;
EXPLAIN (COSTS OFF) UPDATE uf SET v = 'x' FROM (SELECT 1 AS one) q WHERE false;
RESET enable_mergejoin;

-- prepared
PREPARE pu(int, text) AS UPDATE uf SET v = src.w || $2 FROM src WHERE src.k = $1 AND uf.id = 50 RETURNING uf.v;
EXECUTE pu(10, '-p');
EXECUTE pu(11, '-p');
DROP TABLE uf, src, nopk, big CASCADE;
