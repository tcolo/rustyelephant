-- INSERT, UPDATE and DELETE through views
CREATE TABLE uv_t (a int PRIMARY KEY, b text DEFAULT 'Unspecified', c int, j jsonb);
INSERT INTO uv_t SELECT i, 'Row ' || i, i % 3, jsonb_build_object('n', i) FROM generate_series(-2, 5) i;

-- why views are not updatable
CREATE VIEW ro1 AS SELECT DISTINCT a, b FROM uv_t;
CREATE VIEW ro2 AS SELECT a, b FROM uv_t GROUP BY a, b;
CREATE VIEW ro3 AS SELECT 1 AS x FROM uv_t HAVING max(a) > 0;
CREATE VIEW ro4 AS SELECT count(*) AS n FROM uv_t;
CREATE VIEW ro5 AS SELECT a, rank() OVER () FROM uv_t;
CREATE VIEW ro6 AS SELECT a, b FROM uv_t UNION SELECT -a, b FROM uv_t;
CREATE VIEW ro7 AS WITH t AS (SELECT a, b FROM uv_t) SELECT * FROM t;
CREATE VIEW ro8 AS SELECT a, b FROM uv_t ORDER BY a OFFSET 1;
CREATE VIEW ro9 AS SELECT a, b FROM uv_t ORDER BY a LIMIT 1;
CREATE VIEW ro10 AS SELECT 1 AS a;
CREATE VIEW ro11 AS SELECT b1.a, b2.b FROM uv_t b1, uv_t b2;
CREATE VIEW ro12 AS SELECT * FROM generate_series(1, 10) AS g(a);
CREATE VIEW ro13 AS SELECT a, b FROM (SELECT * FROM uv_t) AS t;
CREATE VIEW ro14 AS SELECT a + 1 AS x, upper(b) AS y FROM uv_t;
CREATE VIEW ro15 AS SELECT generate_series(1, a) AS g FROM uv_t;
CREATE VIEW ro16 AS VALUES (1), (2);
CREATE VIEW ro17 AS SELECT * FROM ro1;
INSERT INTO ro1 VALUES (9, 'x');
UPDATE ro2 SET b = 'x';
DELETE FROM ro3;
DELETE FROM ro4;
DELETE FROM ro5;
DELETE FROM ro6;
DELETE FROM ro7;
DELETE FROM ro8;
DELETE FROM ro9;
DELETE FROM ro10;
DELETE FROM ro11;
DELETE FROM ro12;
DELETE FROM ro13;
INSERT INTO ro14 VALUES (1, 'x');
UPDATE ro14 SET x = 1;
DELETE FROM ro15;
DELETE FROM ro16;
DELETE FROM ro17;
UPDATE ro17 SET a = 1;

-- a simple view
CREATE VIEW rw1 AS SELECT a, b FROM uv_t WHERE a > 0;
INSERT INTO rw1 VALUES (6, 'Row 6');
INSERT INTO rw1 (a) VALUES (7);
INSERT INTO rw1 VALUES (8, DEFAULT), (9, 'nine'), (-9, 'not seen');
INSERT INTO rw1 (b, a) SELECT 'sel', 20 + g FROM generate_series(1, 2) g RETURNING *;
INSERT INTO rw1 VALUES (6, 'again');
INSERT INTO rw1 (b) VALUES ('no key');
INSERT INTO rw1 (nope) VALUES (1);
INSERT INTO rw1 VALUES (1, 2, 3);
INSERT INTO rw1 VALUES ('x', 'y');
UPDATE rw1 SET a = 30 WHERE a = 21;
UPDATE rw1 SET b = 'upd ' || b WHERE a IN (1, -1) RETURNING a, b, rw1.b AS again;
UPDATE rw1 v SET b = v.b || '!' WHERE v.a = 2 RETURNING v.*;
UPDATE rw1 SET b = DEFAULT WHERE a = 3 RETURNING *;
UPDATE rw1 SET nope = 1;
UPDATE rw1 SET c = 1;
DELETE FROM rw1 WHERE b LIKE 'sel%' RETURNING *;
DELETE FROM rw1 WHERE a = -2;
SELECT * FROM uv_t ORDER BY a;

-- some columns are computed, renamed, reordered, or whole rows
CREATE VIEW rw2 (txt, twice, id, sub, whole, tab) AS SELECT b, a * 2, a, (SELECT count(*) FROM uv_t i WHERE i.a < o.a), o, o.tableoid::regclass FROM uv_t o ORDER BY c, a;
INSERT INTO rw2 (id, txt) VALUES (40, 'forty') RETURNING id, twice, sub;
INSERT INTO rw2 (id, twice) VALUES (41, 1);
INSERT INTO rw2 (id, whole) VALUES (41, NULL);
INSERT INTO rw2 VALUES ('z', DEFAULT, 42);
INSERT INTO rw2 VALUES ('z', DEFAULT, 42), ('z', DEFAULT, 43);
INSERT INTO rw2 (id, txt) VALUES (42, DEFAULT) RETURNING txt, twice, id;
UPDATE rw2 SET twice = 1;
UPDATE rw2 SET id = twice + 1 WHERE twice = 80 RETURNING *;
UPDATE rw2 SET txt = twice || '/' || sub || '/' || (SELECT max(i.twice) FROM rw2 i WHERE i.id < rw2.id) WHERE sub = 3 RETURNING txt, id;
UPDATE rw2 r SET txt = 'corr' WHERE EXISTS (SELECT 1 FROM uv_t x WHERE x.a = r.twice AND x.a > r.id);
DELETE FROM rw2 WHERE twice > 80 AND (SELECT r2.id FROM rw2 r2 WHERE r2.id = rw2.id) = rw2.id RETURNING id;
SELECT id, txt, twice FROM rw2 ORDER BY id;
CREATE VIEW rw2b AS SELECT a, a AS a2, b FROM uv_t;
INSERT INTO rw2b VALUES (50, 51, 'x');
INSERT INTO rw2b VALUES (50, DEFAULT, 'x') RETURNING *;
INSERT INTO rw2b VALUES (51, DEFAULT, 'x'), (52, DEFAULT, 'x');
DELETE FROM rw2b WHERE a2 = 50;
UPDATE rw2b SET a = 1, a2 = 2;
UPDATE rw2b SET a2 = 50, b = 'one' WHERE a = 5 RETURNING *;
UPDATE rw2b SET a = 5 WHERE a2 = 50;
CREATE VIEW rw2c AS SELECT a, j FROM uv_t;
UPDATE rw2c SET j['k'] = '1', j['n'] = to_jsonb(a) WHERE a = 1 RETURNING *;

-- views on views, and check options
CREATE VIEW l1 AS SELECT a, b, c FROM uv_t WHERE a > 0;
CREATE VIEW l2 AS SELECT a AS aa, b AS bb FROM l1 WHERE a < 10 WITH CHECK OPTION;
CREATE VIEW l3 AS SELECT bb, aa, aa + 1 AS nxt FROM l2 WHERE aa <> 5;
CREATE VIEW l4 AS SELECT a, b FROM l1 WHERE a < 100 WITH LOCAL CHECK OPTION;
INSERT INTO l2 VALUES (-5, 'below');
INSERT INTO l2 VALUES (15, 'above');
INSERT INTO l3 VALUES ('through', 5);
INSERT INTO l3 VALUES ('through', -5);
UPDATE l2 SET aa = aa + 1 WHERE aa = 9;
UPDATE l2 SET aa = NULL WHERE aa = 1;
UPDATE l3 SET bb = 'l3 ' || nxt WHERE aa < 3 RETURNING *;
UPDATE l3 SET nxt = 1;
INSERT INTO l4 VALUES (-50, 'local does not look below');
INSERT INTO l4 VALUES (500, 'too large');
UPDATE l4 SET a = 500 WHERE a = 1;
DELETE FROM l3 WHERE aa IN (4, 5, -50) RETURNING aa;
SELECT a, b FROM uv_t ORDER BY a;
CREATE VIEW nock AS SELECT a + 1 AS x FROM uv_t WITH CHECK OPTION;
CREATE VIEW nock AS SELECT DISTINCT a FROM uv_t WITH LOCAL CHECK OPTION;
CREATE VIEW opt AS SELECT a FROM uv_t WHERE a > 0;
CREATE OR REPLACE VIEW opt WITH (check_option = local) AS SELECT a FROM uv_t WHERE a > 0;
INSERT INTO opt VALUES (-70);
ALTER VIEW opt RESET (check_option);
INSERT INTO opt VALUES (-70);
ALTER VIEW opt SET (check_option = cascaded);
INSERT INTO opt VALUES (-71);
ALTER VIEW opt SET (check_option = nope);
ALTER VIEW opt SET (nope = 1);
ALTER VIEW ro1 SET (check_option = local);
CREATE VIEW subck AS SELECT a, c FROM uv_t WHERE c IN (SELECT i.c FROM uv_t i WHERE i.a = 2) WITH CHECK OPTION;
INSERT INTO subck VALUES (60, 2);
INSERT INTO subck VALUES (61, 7);
SELECT * FROM subck ORDER BY a;

-- defaults of view columns
CREATE VIEW dv AS SELECT a, b, c, a * 2 AS d FROM uv_t;
ALTER VIEW dv ALTER COLUMN b SET DEFAULT 'View default';
ALTER VIEW dv ALTER c SET DEFAULT 1 + 1;
ALTER VIEW dv ALTER nope SET DEFAULT 1;
ALTER VIEW dv ALTER c SET DEFAULT 'x';
INSERT INTO dv (a) VALUES (80) RETURNING *;
INSERT INTO dv VALUES (81, DEFAULT, 9), (82, 'given', DEFAULT) RETURNING *;
UPDATE dv SET b = DEFAULT, c = 0 WHERE a = 82 RETURNING *;
CREATE VIEW dv2 AS SELECT * FROM dv;
INSERT INTO dv2 (a) VALUES (83) RETURNING *;
ALTER VIEW dv2 ALTER b SET DEFAULT 'outer';
INSERT INTO dv2 (a, c) VALUES (84, 4) RETURNING *;
INSERT INTO dv2 DEFAULT VALUES;
\d+ dv
SELECT column_name, column_default, is_updatable FROM information_schema.columns WHERE table_name = 'dv' ORDER BY ordinal_position;
ALTER VIEW dv ALTER d SET DEFAULT 1;
INSERT INTO dv (a) VALUES (85);
ALTER VIEW dv ALTER d DROP DEFAULT;
INSERT INTO dv (a) VALUES (85) RETURNING *;

-- identity, constraints and foreign keys of the table
CREATE TABLE uv_i (id int GENERATED ALWAYS AS IDENTITY, v int CHECK (v > 0), r int REFERENCES uv_t (a) ON DELETE CASCADE, UNIQUE (v));
CREATE VIEW iv AS SELECT v AS val, r AS ref, id AS num FROM uv_i WITH CHECK OPTION;
INSERT INTO iv VALUES (1, 2) RETURNING *;
INSERT INTO iv VALUES (2, 2, 7);
INSERT INTO iv OVERRIDING SYSTEM VALUE VALUES (2, 2, 7) RETURNING *;
INSERT INTO iv VALUES (3, 2, DEFAULT) RETURNING *;
INSERT INTO iv VALUES (0, 2);
INSERT INTO iv VALUES (1, 2);
INSERT INTO iv VALUES (4, 12345);
UPDATE iv SET num = 3;
UPDATE iv SET val = 1 WHERE val = 2;
DELETE FROM rw1 WHERE a = 2 RETURNING a;
SELECT * FROM iv;

-- RETURNING does not see the statement's own changes, of tables too
INSERT INTO uv_t (a) VALUES (100), (101) RETURNING a, (SELECT max(a) FROM uv_t);
UPDATE uv_t SET a = 102 WHERE a = 101 RETURNING a, (SELECT max(a) FROM uv_t);
INSERT INTO uv_t (a) VALUES (100) RETURNING 1 / (a - 100);
INSERT INTO uv_t (a) VALUES (103) RETURNING 1 / (a - 103);
DELETE FROM uv_t WHERE a >= 100 RETURNING a, (SELECT count(*) FROM uv_t WHERE a >= 100);

-- the catalogs
SELECT c.relname, pg_relation_is_updatable(c.oid, false) FROM pg_class c WHERE relkind IN ('r', 'v') AND relnamespace = 'public'::regnamespace AND relname ~ '^(uv_|ro|rw|l[1-4]|dv|iv|opt|subck)' ORDER BY 1;
SELECT table_name, is_updatable, is_insertable_into, check_option FROM information_schema.views WHERE table_schema = 'public' AND table_name ~ '^(uv_|ro|rw|l[1-4]|dv|iv|opt|subck)' ORDER BY 1;
SELECT table_name, is_insertable_into FROM information_schema.tables WHERE table_schema = 'public' AND table_name ~ '^(uv_|ro|rw|l[1-4]|dv|iv|opt|subck)' ORDER BY 1;
SELECT table_name, column_name, is_updatable FROM information_schema.columns WHERE table_name IN ('rw2', 'l3', 'ro14') ORDER BY 1, ordinal_position;
SELECT pg_column_is_updatable('l3'::regclass, 1::smallint, false), pg_column_is_updatable('l3'::regclass, 3::smallint, false), pg_column_is_updatable('l3'::regclass, 0::smallint, false);

-- plans
SET enable_seqscan = off;
SET enable_bitmapscan = off;
CREATE VIEW pl AS SELECT b AS bb, a AS aa, c + 1 AS c1 FROM uv_t WHERE b <> 'hidden';
CREATE VIEW pl2 AS SELECT * FROM pl WHERE bb > 'a';
EXPLAIN (COSTS OFF) UPDATE pl SET bb = 'x' WHERE aa = 3;
EXPLAIN (COSTS OFF) UPDATE pl2 p SET bb = 'x' WHERE p.aa = 3;
EXPLAIN (COSTS OFF) DELETE FROM pl2 WHERE aa = 3 AND bb = 'q';
EXPLAIN (COSTS OFF) INSERT INTO pl2 (aa) VALUES (1);
EXPLAIN (COSTS OFF) UPDATE ro1 SET b = 1;
RESET enable_seqscan;
RESET enable_bitmapscan;

-- prepared
PREPARE pv(int, text) AS UPDATE l2 SET bb = $2 WHERE aa = $1 RETURNING *;
EXECUTE pv(1, 'prepared');
EXECUTE pv(100, 'none');
DEALLOCATE pv;

-- what views cannot do
TRUNCATE rw1;
CREATE INDEX ON rw1 (a);
COPY rw1 FROM stdin;
1	select a row of data
\.
COPY rw1 (nope) FROM stdin;
\.
COPY rw1 TO stdout;

-- definitions that end in a table, with what is stored besides the query
CREATE VIEW kept AS SELECT a, b FROM uv_t;
COMMENT ON VIEW kept IS 'it''s COMMENTS (kept) AS SELECT';
COMMENT ON COLUMN kept.a IS 'the key';
ALTER VIEW kept ALTER b SET DEFAULT 'x COMMENTS (TABLE ''y'') AS';
ALTER VIEW kept SET (check_option = local);
SELECT count(*) > 0 FROM kept;
SELECT obj_description('kept'::regclass), col_description('kept'::regclass, 1);
CREATE VIEW kept2 AS SELECT t.a, t, t.a::numeric(10, 2) AS n, t.b::varchar(5) AS v, t.b::char(3) AS ch, array[t.a] AS arr, t.a::bit(4) AS bits, t.b::"char" AS c1, now()::timestamp(3) AS ts, t.b::name AS nm FROM uv_t t;
INSERT INTO kept (a) VALUES (90) RETURNING *;
SELECT a, t, n, v, ch, arr, bits, c1, nm FROM kept2 WHERE a = 90;
\d+ kept
DROP TABLE uv_i CASCADE;
DROP TABLE uv_t CASCADE;
DROP VIEW ro10, ro12, ro16;
