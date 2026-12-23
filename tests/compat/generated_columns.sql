-- GENERATED ALWAYS AS (...) STORED and VIRTUAL
CREATE SCHEMA cgen; SET search_path = cgen;
CREATE TABLE s (id int PRIMARY KEY, net numeric(8,2), rate numeric DEFAULT 0.21, gross numeric(8,2) GENERATED ALWAYS AS (net * (1 + rate)) STORED, label text GENERATED ALWAYS AS (upper('n' || id::text)) STORED UNIQUE);
CREATE TABLE v (id int PRIMARY KEY, a int, b int, total int GENERATED ALWAYS AS (a + b) VIRTUAL, kind text GENERATED ALWAYS AS (CASE WHEN a > b THEN 'more' ELSE 'less' END), five int GENERATED ALWAYS AS (5) VIRTUAL);
\d s
\d+ v
INSERT INTO s (id, net) VALUES (1, 100), (2, 50.55) RETURNING *;
INSERT INTO s VALUES (3, 10, DEFAULT, DEFAULT, DEFAULT), (4, NULL) RETURNING id, gross, label;
INSERT INTO s VALUES (5, 1, 1, 1);
INSERT INTO s (id, gross) SELECT 5, 1;
INSERT INTO s VALUES (5, 1, 1, DEFAULT, 'x');
INSERT INTO s (id, net) VALUES (6, 999999.99);
INSERT INTO v VALUES (1, 1, 2), (2, 5, 3), (3, NULL, 1) RETURNING *;
INSERT INTO v VALUES (4, 1, 2, 3);
SELECT * FROM v ORDER BY total DESC NULLS LAST;
SELECT id, total * 2 AS x, v FROM v WHERE total >= 3 ORDER BY id;
SELECT kind, count(*), sum(total), max(five) FROM v GROUP BY kind ORDER BY kind;
SELECT total, a FROM v GROUP BY a;
SELECT total, count(*) FROM v GROUP BY total HAVING total > 2 ORDER BY total;
SELECT DISTINCT kind FROM v ORDER BY kind;
SELECT DISTINCT ON (kind) kind, id FROM v ORDER BY kind, id DESC;
SELECT id, sum(total) OVER (ORDER BY id), lag(kind) OVER w FROM v WINDOW w AS (ORDER BY total) ORDER BY id;
SELECT x.id, y.total, y.kind, y.five FROM v x LEFT JOIN v y ON x.id = y.id + 1 ORDER BY 1;
SELECT x.id, y.* FROM v x FULL JOIN v y ON x.total = y.id ORDER BY 1, 2;
SELECT id, (SELECT total), (SELECT max(w.total) FROM v w WHERE w.total < v.total) FROM v ORDER BY id;
SELECT id FROM v WHERE EXISTS (SELECT 1 FROM v w WHERE w.total = v.five + 3) ORDER BY id;
SELECT id FROM v WHERE total IN (SELECT total FROM v WHERE kind = 'more');
SELECT total FROM v UNION SELECT five FROM v ORDER BY 1;
WITH c AS (SELECT total t FROM v) SELECT sum(t) FROM c;
WITH RECURSIVE r AS (SELECT id, total FROM v WHERE id = 1 UNION ALL SELECT v.id, v.total + r.total FROM v JOIN r ON v.id = r.id + 1) SELECT * FROM r;
SELECT * FROM v WHERE id = 1 FOR UPDATE;
SELECT row_to_json(v) FROM v WHERE id = 2;
EXPLAIN (COSTS OFF) SELECT total FROM v WHERE total = 3 AND b > 0 ORDER BY kind;
EXPLAIN (VERBOSE, COSTS OFF) SELECT id, total, kind FROM v;
EXPLAIN (COSTS OFF) SELECT gross FROM s WHERE label = 'N1';
SELECT gross FROM s WHERE label = 'N1';
-- UPDATE, DELETE, RETURNING, FROM
UPDATE s SET net = net * 2 WHERE id <= 2 RETURNING old.gross, new.gross;
UPDATE s SET id = 40 WHERE label = 'N4' RETURNING *;
UPDATE s SET gross = 1;
UPDATE s SET gross = DEFAULT, rate = 0 WHERE id = 3 RETURNING gross;
UPDATE s SET id = 1 WHERE id = 2;
UPDATE v SET a = a + 10 WHERE total = 3 RETURNING *, old.total, new.total, old.kind;
UPDATE v SET total = 1;
UPDATE v SET (a, total) = (1, DEFAULT) WHERE id = 1 RETURNING *;
UPDATE v SET b = o.total FROM v o WHERE o.id = 2 AND v.id = 3 RETURNING v.*, o.total;
DELETE FROM v WHERE total = 8 RETURNING id, total, kind;
DELETE FROM v USING v w WHERE v.id = w.id AND w.kind = 'less' AND w.total IS NULL RETURNING v.id;
SELECT * FROM v ORDER BY id;
INSERT INTO v VALUES (1, 7, 7) ON CONFLICT (id) DO UPDATE SET a = v.total + excluded.total WHERE v.total < excluded.total RETURNING *;
INSERT INTO v VALUES (1, 7, 7) ON CONFLICT (id) DO UPDATE SET total = 1;
INSERT INTO s (id, net) VALUES (1, 3) ON CONFLICT (label) DO UPDATE SET net = excluded.gross RETURNING *;
MERGE INTO v USING (VALUES (1, 1), (9, 9)) x(i, n) ON v.id = x.i WHEN MATCHED AND v.total > 5 THEN UPDATE SET a = v.five, b = n WHEN NOT MATCHED THEN INSERT (id, a, b) VALUES (i, n, n) RETURNING merge_action(), v.*, old.total;
MERGE INTO s USING (VALUES (1)) x(i) ON id = i WHEN MATCHED THEN UPDATE SET gross = 5;
-- COPY
CREATE TABLE cp (LIKE s INCLUDING GENERATED); INSERT INTO cp (id, net) VALUES (1, 2), (2, 3); COPY cp TO stdout; DROP TABLE cp;
COPY v TO stdout (FORMAT csv, HEADER);
COPY v (id, total) TO stdout;
COPY v FROM stdin;
20	1	2
21	5	\N
\.
COPY s (id, net) FROM stdin WHERE id > 100;
100	1
101	2
\.
COPY s FROM stdin WHERE gross > 100;
\.
SELECT * FROM v WHERE id >= 20 ORDER BY id;
SELECT * FROM s WHERE id >= 100;
-- constraints
ALTER TABLE v ADD CONSTRAINT not_big CHECK (total < 10);
ALTER TABLE v ADD CONSTRAINT not_big CHECK (total < 100), ALTER COLUMN kind SET NOT NULL;
INSERT INTO v VALUES (30, 60, 60);
INSERT INTO v VALUES (30, 60, NULL);
ALTER TABLE v ALTER COLUMN total SET NOT NULL;
DELETE FROM v WHERE total IS NULL;
ALTER TABLE v ALTER COLUMN total SET NOT NULL;
INSERT INTO v VALUES (30, 60, NULL);
ALTER TABLE v ALTER COLUMN total SET EXPRESSION AS (a * b * 20);
ALTER TABLE v ALTER COLUMN total SET EXPRESSION AS (a - b);
ALTER TABLE v ALTER COLUMN kind SET EXPRESSION AS (CASE WHEN a > b THEN 'MORE' ELSE 'LESS' END);
SELECT id, total FROM v ORDER BY id;
ALTER TABLE s ALTER COLUMN gross SET EXPRESSION AS (net + 1);
SELECT id, gross FROM s ORDER BY id;
CREATE INDEX ON v (total);
CREATE UNIQUE INDEX ON v (id, total);
ALTER TABLE v ADD UNIQUE (total);
CREATE TABLE f (a int GENERATED ALWAYS AS (1) VIRTUAL REFERENCES s);
CREATE TABLE f (x int, a int GENERATED ALWAYS AS (x + 1) STORED REFERENCES s ON DELETE SET NULL);
CREATE TABLE f (x int, a int GENERATED ALWAYS AS (x + 1) STORED REFERENCES s);
INSERT INTO f VALUES (0); INSERT INTO f VALUES (70);
UPDATE f SET x = 5; UPDATE f SET x = 2; DELETE FROM s WHERE id = 3;
CREATE TABLE fc (x int REFERENCES s ON UPDATE CASCADE, twice int GENERATED ALWAYS AS (x * 2) STORED);
INSERT INTO fc VALUES (40); UPDATE s SET id = 41 WHERE id = 40; TABLE fc;
-- ALTER TABLE
ALTER TABLE v DROP COLUMN a;
ALTER TABLE v ALTER COLUMN a TYPE bigint;
ALTER TABLE v ALTER COLUMN five TYPE numeric(5,1);
ALTER TABLE v RENAME COLUMN a TO aa;
ALTER TABLE v ALTER COLUMN five SET DEFAULT 5;
ALTER TABLE v ALTER COLUMN five DROP DEFAULT;
ALTER TABLE v ALTER COLUMN five DROP EXPRESSION;
ALTER TABLE s ALTER COLUMN gross DROP DEFAULT;
ALTER TABLE s ALTER COLUMN gross DROP EXPRESSION;
ALTER TABLE s ALTER COLUMN gross DROP EXPRESSION;
ALTER TABLE s ALTER COLUMN gross DROP EXPRESSION IF EXISTS;
ALTER TABLE s ADD COLUMN len int GENERATED ALWAYS AS (length(label)) STORED;
ALTER TABLE s ADD COLUMN len int GENERATED ALWAYS AS (id % 10) STORED NOT NULL, ADD COLUMN w text GENERATED ALWAYS AS (repeat('w', id)) CHECK (w <> 'www');
UPDATE s SET gross = 7 WHERE id = 1 RETURNING *;
\d s
\d v
ALTER TABLE v DROP COLUMN aa CASCADE;
\d v
-- what an expression can't be
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (a) STORED, c int GENERATED ALWAYS AS (b) VIRTUAL);
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (random()) STORED);
CREATE TABLE bad (a int, b timestamptz GENERATED ALWAYS AS (now()));
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (sum(a)));
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS ((SELECT 1)));
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (bad.nope) STORED);
CREATE TABLE bad (a int, b text GENERATED ALWAYS AS (bad::text) STORED);
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS ('x'::text));
CREATE TABLE bad (a int, b int GENERATED BY DEFAULT AS (a) STORED);
CREATE TABLE bad (a int, b int DEFAULT 1 GENERATED ALWAYS AS (a) STORED);
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (a) STORED DEFAULT 1);
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (a) STORED) PARTITION BY RANGE (b);
CREATE FUNCTION twice(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 * 2';
CREATE TABLE bad (a int, b int GENERATED ALWAYS AS (twice(a)) VIRTUAL);
CREATE TABLE uses (a int, b int GENERATED ALWAYS AS (twice(a)) STORED);
INSERT INTO uses VALUES (4) RETURNING *;
DROP FUNCTION twice;
-- views
CREATE VIEW vv AS SELECT id, b, five, b * 2 AS bb FROM v WHERE five > 1 WITH CHECK OPTION;
INSERT INTO vv (id, b) VALUES (50, 8) RETURNING *;
INSERT INTO vv VALUES (51, 8, 5);
UPDATE vv SET b = five WHERE id = 50 RETURNING *;
UPDATE vv SET five = 1;
SELECT * FROM vv WHERE id = 50;
-- triggers
CREATE TABLE tr (a int, st int GENERATED ALWAYS AS (a * 2) STORED, vi int GENERATED ALWAYS AS (a * 3));
CREATE FUNCTION tell() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '% % old % new %', tg_name, tg_op, old, new; IF tg_when = 'BEFORE' AND tg_op <> 'DELETE' THEN new.a := new.a + 1; new.st := 99; END IF; RETURN COALESCE(new, old); END $$;
CREATE TRIGGER b1 BEFORE INSERT OR UPDATE OR DELETE ON tr FOR EACH ROW EXECUTE FUNCTION tell();
CREATE TRIGGER b2 BEFORE INSERT OR UPDATE ON tr FOR EACH ROW EXECUTE FUNCTION tell();
CREATE TRIGGER z AFTER INSERT OR UPDATE ON tr FOR EACH ROW WHEN (new.vi > 10 AND new.st > 5) EXECUTE FUNCTION tell();
CREATE TRIGGER o BEFORE UPDATE OF vi ON tr FOR EACH ROW WHEN (old.vi > 0) EXECUTE FUNCTION tell();
CREATE TRIGGER no BEFORE INSERT ON tr FOR EACH ROW WHEN (new.st > 0) EXECUTE FUNCTION tell();
INSERT INTO tr VALUES (1), (3) RETURNING *;
UPDATE tr SET a = 0 WHERE vi = 9 RETURNING *;
DELETE FROM tr WHERE a = 5;
-- inheritance and partitions
CREATE TABLE p (a int, b int GENERATED ALWAYS AS (a * 2) STORED, c int GENERATED ALWAYS AS (a * 3) VIRTUAL) PARTITION BY RANGE (a);
CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
CREATE TABLE p2 (c int GENERATED ALWAYS AS (a * 30) VIRTUAL, a int, b int GENERATED ALWAYS AS (a * 20) STORED);
ALTER TABLE p ATTACH PARTITION p2 FOR VALUES FROM (10) TO (20);
INSERT INTO p VALUES (1), (11) RETURNING tableoid::regclass, *;
UPDATE p SET a = a + 10 WHERE a = 1 RETURNING *, tableoid::regclass;
SELECT * FROM p WHERE c = 33 ORDER BY b; SELECT * FROM p2 ORDER BY 2;
UPDATE p SET a = 2 WHERE b = 220 AND c > 0 RETURNING *;
EXPLAIN (COSTS OFF) SELECT c FROM p WHERE c > 1;
ALTER TABLE p1 ALTER COLUMN b DROP EXPRESSION;
ALTER TABLE ONLY p ALTER COLUMN b DROP EXPRESSION;
ALTER TABLE p ALTER COLUMN b DROP EXPRESSION;
INSERT INTO p VALUES (3, 1);
ALTER TABLE p ADD COLUMN d int GENERATED ALWAYS AS (b + 1) STORED;
SELECT * FROM p ORDER BY a;
CREATE TABLE par (a int, b int GENERATED ALWAYS AS (a + 1) STORED);
CREATE TABLE kid (b int GENERATED ALWAYS AS (a + 100) STORED) INHERITS (par);
CREATE TABLE kid2 (b int DEFAULT 1) INHERITS (par);
CREATE TABLE kid2 (b int GENERATED ALWAYS AS (a) VIRTUAL) INHERITS (par);
INSERT INTO kid VALUES (1); INSERT INTO par VALUES (1); UPDATE par SET a = 2; SELECT tableoid::regclass, * FROM par ORDER BY 1;
CREATE TABLE lk (LIKE par INCLUDING GENERATED); CREATE TABLE lk2 (LIKE v INCLUDING ALL);
\d lk
\d lk2
SELECT attrelid::regclass, attname, attgenerated, atthasdef, pg_get_expr(adbin, adrelid) FROM pg_attribute LEFT JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum WHERE attgenerated <> '' AND attrelid IN ('s'::regclass, 'v'::regclass, 'p'::regclass) ORDER BY attrelid, attnum;
SELECT column_name, is_generated, generation_expression, column_default FROM information_schema.columns WHERE table_schema = 'cgen' AND table_name = 's' ORDER BY ordinal_position;
SELECT * FROM information_schema.column_column_usage WHERE table_schema = 'cgen' AND table_name IN ('s', 'tr') ORDER BY 3, 4, 5;
SET client_min_messages = warning;
DROP SCHEMA cgen CASCADE;
