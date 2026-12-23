-- Indexes on expressions, and partial ones (indexcmds.c, execIndexing.c,
-- predtest.c, plancat.c infer_arbiter_indexes())
CREATE SCHEMA ie;
SET search_path = ie;
CREATE TABLE p (id int PRIMARY KEY, name text, mail varchar(40), a int, b int, active boolean, made date, at timestamptz, doc jsonb);
INSERT INTO p SELECT i, 'Name' || i, 'M' || (i % 7) || '@x.org', i % 10, i * 2, i % 3 = 0, date '2020-01-01' + i, timestamptz '2020-01-01 00:00:00+00' + i * interval '1 hour', jsonb_build_object('k', i % 5) FROM generate_series(1, 60) i;
INSERT INTO p (id) VALUES (100), (101);

-- definitions
CREATE INDEX ON p (lower(name));
CREATE INDEX ON p ((a + b));
CREATE INDEX ON p ((a + b), lower(name), (a), id DESC, b NULLS FIRST, a DESC NULLS LAST);
CREATE INDEX ON p ((name || mail));
CREATE INDEX ON p (lower(p.name), upper(p.name), lower(mail));
CREATE INDEX ON p ((a::text));
CREATE INDEX ON p (coalesce(name, mail));
CREATE INDEX ON p ((CASE WHEN active THEN 1 ELSE 0 END));
CREATE INDEX ON p ((doc ->> 'k'));
CREATE INDEX ON p (((doc ->> 'k')::int));
CREATE INDEX ON p ((name IS NULL));
CREATE INDEX part1 ON p (a) WHERE active;
CREATE INDEX part2 ON p (a) WHERE a > 5 AND name IS NOT NULL;
CREATE INDEX part3 ON p (lower(name)) WHERE b < 20 OR active;
CREATE INDEX part4 ON p (id) WHERE made > '2020-02-01';
CREATE INDEX part5 ON p (id) WHERE a IN (1, 2, 3);
CREATE INDEX part6 ON p (id) WHERE at >= '2020-01-02 12:00:00+02';
CREATE INDEX part7 ON p (b) WHERE (NOT active);
CREATE UNIQUE INDEX uniq1 ON p (lower(name));
CREATE UNIQUE INDEX uniq2 ON p (b) WHERE active;
SELECT indexname, indexdef FROM pg_indexes WHERE schemaname = 'ie' ORDER BY 1;
SELECT c.relname, i.indkey, i.indoption, i.indnatts, i.indisunique, pg_get_expr(i.indexprs, i.indrelid) AS exprs, pg_get_expr(i.indpred, i.indrelid) AS pred, pg_get_expr(i.indpred, i.indrelid, true) AS pretty
  FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE c.relnamespace = 'ie'::regnamespace ORDER BY 1;
SELECT c.relname, a.attnum, a.attname, a.atttypid::regtype, pg_get_indexdef(c.oid, a.attnum, true) AS def, pg_get_indexdef(c.oid, a.attnum, false) AS plain
  FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid WHERE c.relkind = 'i' AND c.relnamespace = 'ie'::regnamespace ORDER BY 1, 2;
\d p
\d part3
\d p_lower_upper_lower1_idx

-- errors
CREATE INDEX ON p ((nope + 1));
CREATE INDEX ON p (nope);
CREATE INDEX ON p (lower(a));
CREATE INDEX ON p (a) WHERE nope;
CREATE INDEX ON p (a) WHERE a;
CREATE INDEX ON p (a) WHERE a + 1;
CREATE INDEX ON p (random());
CREATE INDEX ON p ((a + random()));
CREATE INDEX ON p ((at::text));
CREATE INDEX ON p (date_trunc('day', at));
CREATE INDEX ON p (a) WHERE made < now();
CREATE INDEX ON p (a) WHERE random() > 0.5;
CREATE INDEX ON p ((SELECT 1));
CREATE INDEX ON p (((SELECT 1) + a));
CREATE INDEX ON p (a) WHERE a IN (SELECT 1);
CREATE INDEX ON p (sum(a));
CREATE INDEX ON p ((count(*) + 1));
CREATE INDEX ON p (a) WHERE sum(a) > 1;
CREATE INDEX ON p ((row_number() OVER ()));
CREATE INDEX ON p (generate_series(1, a));
CREATE INDEX ON p (a) WHERE generate_series(1, a) > 1;
CREATE INDEX ON p (a + b);
CREATE INDEX ON p (ctid);
CREATE INDEX ON p ((ctid IS NULL));
CREATE INDEX ON p (a) WHERE tableoid > 5;
CREATE INDEX ON p ((ROW(a, b)));
CREATE INDEX ON p ((other.a + 1));
CREATE INDEX ON p ((a / 0));
CREATE UNIQUE INDEX ON p ((a * 0));
CREATE UNIQUE INDEX ON p (lower(mail), (a > 3)) WHERE id IN (1, 8, 22);
CREATE UNIQUE INDEX ON p ((a + b), (b - a), a) WHERE a < 3;
DROP INDEX p_expr_expr1_a_idx;

-- which rows are in the index, and unique ones
INSERT INTO p (id, name) VALUES (200, 'NAME5');
INSERT INTO p (id, name, b, active) VALUES (201, 'x201', 6, true);
INSERT INTO p (id, name, b, active) VALUES (201, 'x201', 6, false);
UPDATE p SET active = true WHERE id = 201;
UPDATE p SET name = 'nAmE7' WHERE id = 201;
UPDATE p SET b = 7, active = true WHERE id = 201;
UPDATE p SET active = NULL WHERE id = 3;
INSERT INTO p (id, name, b, active) VALUES (202, 'x202', 6, true);
UPDATE p SET active = true WHERE id = 3;
DELETE FROM p WHERE id = 202;
UPDATE p SET active = true WHERE id = 3;
UPDATE p SET b = b + 1000 WHERE active AND id < 20;
SELECT id, name, a, b FROM p WHERE active AND a = 3 ORDER BY id;
SELECT id FROM p WHERE lower(name) = 'name12';
SELECT id FROM p WHERE 'name12' = lower(name);
SELECT id FROM p WHERE lower(name) IN ('name1', 'name2', 'x201', NULL) ORDER BY id;
SELECT id FROM p WHERE lower(name) > 'name5' AND lower(name) < 'name54' ORDER BY id;
SELECT id FROM p WHERE a + b = 33 ORDER BY id;
SELECT id FROM p WHERE a + b = 33::bigint AND lower(name) = 'name15' ORDER BY id;
SELECT id FROM p WHERE (doc ->> 'k')::int = 3 AND id < 20 ORDER BY id;
SELECT id FROM p WHERE name IS NULL ORDER BY id;
SELECT id FROM p WHERE active AND a = 1 ORDER BY id;
SELECT count(*) FROM p WHERE active;
SELECT count(*) FROM p WHERE NOT active;
SELECT count(*) FROM p WHERE a > 5 AND name IS NOT NULL;
SELECT count(*) FROM p WHERE a > 7 AND name LIKE 'N%';
SELECT count(*) FROM p WHERE a >= 6 AND lower(name) > 'a';
SELECT count(*) FROM p WHERE made > '2020-02-05' AND id > 10;
SELECT count(*) FROM p WHERE at > '2020-01-03 00:00:00+00' AND id > 10;
SELECT count(*) FROM p WHERE a = 2 AND id BETWEEN 10 AND 40;
SELECT p1.id, p2.id FROM p p1 JOIN p p2 ON lower(p1.name) = p2.name WHERE p1.id < 3;
SELECT p1.id, p2.id FROM (VALUES (1, 'name4'), (2, 'none')) p1 (id, n) LEFT JOIN p p2 ON lower(p2.name) = p1.n ORDER BY 1;
SELECT p1.id, p2.id FROM (VALUES (1, 32), (2, 42)) p1 (id, n) LEFT JOIN p p2 ON p2.b = p1.n AND p2.active ORDER BY 1;
UPDATE p SET name = 'changed' WHERE lower(name) = 'name20' RETURNING id, name;
DELETE FROM p WHERE lower(name) = 'changed' RETURNING id;
SELECT id FROM p WHERE lower(name) IN ('changed', 'name20');

-- ON CONFLICT
CREATE TABLE c (id int, k text, v int, live boolean DEFAULT true);
CREATE UNIQUE INDEX c_lower ON c (lower(k));
CREATE UNIQUE INDEX c_live ON c (id) WHERE live;
INSERT INTO c VALUES (1, 'One', 1);
INSERT INTO c VALUES (2, 'ONE', 2) ON CONFLICT DO NOTHING;
INSERT INTO c VALUES (2, 'ONE', 2) ON CONFLICT (lower(k)) DO UPDATE SET v = c.v + excluded.v RETURNING *;
INSERT INTO c VALUES (2, 'ONE', 2) ON CONFLICT (lower(k)) DO NOTHING RETURNING *;
INSERT INTO c VALUES (2, 'ONE', 2) ON CONFLICT (k) DO NOTHING;
INSERT INTO c VALUES (2, 'ONE', 2) ON CONFLICT (upper(k)) DO NOTHING;
INSERT INTO c VALUES (2, 'ONE', 2) ON CONFLICT (lower(k), id) DO NOTHING;
INSERT INTO c VALUES (1, 'two', 2) ON CONFLICT (id) DO NOTHING;
INSERT INTO c VALUES (1, 'two', 2) ON CONFLICT (id) WHERE live DO UPDATE SET k = excluded.k RETURNING *;
INSERT INTO c VALUES (1, 'three', 2) ON CONFLICT (id) WHERE live AND v > 1 DO NOTHING RETURNING *;
INSERT INTO c VALUES (1, 'three', 2) ON CONFLICT (id) WHERE v > 1 DO NOTHING;
INSERT INTO c VALUES (1, 'three', 2) ON CONFLICT (id) WHERE v DO NOTHING;
INSERT INTO c VALUES (1, 'three', 3, false) ON CONFLICT (id) WHERE live DO UPDATE SET v = 0 RETURNING *;
INSERT INTO c VALUES (1, 'three', 3, false) ON CONFLICT (id) WHERE live DO UPDATE SET v = 0 RETURNING *;
INSERT INTO c VALUES (5, 'five', 5), (5, 'FIVE', 6) ON CONFLICT (lower(k)) DO UPDATE SET v = 0;
INSERT INTO c VALUES (5, 'five', 5), (5, 'FIVE', 6) ON CONFLICT (lower(k)) DO NOTHING RETURNING *;
MERGE INTO c USING (VALUES ('FIVE', 50), ('six', 60)) s (k, v) ON lower(c.k) = lower(s.k) WHEN MATCHED THEN UPDATE SET v = s.v WHEN NOT MATCHED THEN INSERT VALUES (6, s.k, s.v);
SELECT * FROM c ORDER BY lower(k);
CREATE UNIQUE INDEX c_all ON c (id, live);
INSERT INTO c VALUES (6, 'seven', 1) ON CONFLICT (id, live) DO NOTHING;
SELECT count(*) FROM c;
CREATE TABLE fk (id int REFERENCES c (id));

-- ALTER TABLE
CREATE TABLE t (a int, b int, c text, d int);
CREATE INDEX t1 ON t ((a + b));
CREATE INDEX t2 ON t (c) WHERE d > 0;
CREATE INDEX t3 ON t (lower(c), d) WHERE a IS NOT NULL;
CREATE UNIQUE INDEX t4 ON t ((a * 2));
INSERT INTO t SELECT i, i, 'C' || i, i % 3 FROM generate_series(1, 9) i;
ALTER TABLE t RENAME a TO "A b";
ALTER TABLE t RENAME TO tt;
\d tt
ALTER TABLE tt ALTER "A b" TYPE bigint;
ALTER TABLE tt ALTER d TYPE text;
ALTER TABLE tt ALTER c TYPE varchar(20);
\d tt
INSERT INTO tt VALUES (3, 1, 'x', 1);
ALTER TABLE tt ALTER "A b" TYPE int USING 1;
SELECT c FROM tt WHERE "A b" + b = 8;
ALTER TABLE tt ADD PRIMARY KEY (c);
SELECT c FROM tt WHERE lower(c) = 'c5' AND "A b" > 1;
ALTER TABLE tt DROP COLUMN b;
SELECT indexname FROM pg_indexes WHERE tablename = 'tt' ORDER BY 1;
ALTER TABLE tt DROP COLUMN d;
SELECT indexname FROM pg_indexes WHERE tablename = 'tt' ORDER BY 1;
SELECT c FROM tt WHERE "A b" * 2 = 8;
ALTER INDEX t4 RENAME TO t5;
\d t5
CREATE TABLE lk (LIKE p INCLUDING INDEXES);
\d lk
TRUNCATE tt;
INSERT INTO tt VALUES (3, 'x');
INSERT INTO tt VALUES (3, 'y');

-- functions and types that they use
CREATE FUNCTION twice(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT $1 * 2';
CREATE FUNCTION odd(int) RETURNS boolean LANGUAGE plpgsql IMMUTABLE STRICT AS 'BEGIN RETURN $1 % 2 = 1; END';
CREATE FUNCTION vol(int) RETURNS int LANGUAGE plpgsql AS 'BEGIN RETURN $1; END';
CREATE FUNCTION bad(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN IF $1 = 13 THEN RAISE EXCEPTION ''no %'', $1; END IF; RETURN $1; END';
CREATE TABLE f (id int, v int);
INSERT INTO f SELECT i, i % 7 FROM generate_series(1, 12) i;
CREATE INDEX f1 ON f (twice(id));
CREATE INDEX f2 ON f (v) WHERE odd(id);
CREATE INDEX f3 ON f (vol(id));
CREATE INDEX f3 ON f (id) WHERE vol(id) = 1;
CREATE UNIQUE INDEX f3 ON f (bad(id));
SELECT id FROM f WHERE twice(id) = 8;
SELECT id FROM f WHERE odd(id) AND v = 2;
INSERT INTO f VALUES (13, 1);
INSERT INTO f VALUES (12, 1);
UPDATE f SET id = 13 WHERE id = 1;
\d f
DROP FUNCTION twice(int);
DROP FUNCTION odd(int);
ALTER FUNCTION odd(int) RENAME TO uneven;
\d f2
SELECT id FROM f WHERE uneven(id) AND v = 2;
DROP FUNCTION twice(int) CASCADE;
DROP FUNCTION uneven(int) CASCADE;
\d f
CREATE TYPE mood AS ENUM ('sad', 'happy');
CREATE TABLE m (id int, x text, y mood);
CREATE INDEX m1 ON m (id) WHERE y = 'happy';
CREATE INDEX m2 ON m ((y IS NULL), (y > 'sad'));
INSERT INTO m VALUES (1, 'a', 'happy'), (2, 'b', 'sad');
SELECT id FROM m WHERE y = 'happy' AND id > 0;
SELECT id FROM m WHERE y > 'sad';
\d m

ALTER TABLE m ADD CHECK (y = 'happy' OR y IN ('sad', 'happy')), ALTER y SET DEFAULT 'happy';
ALTER TYPE mood RENAME VALUE 'happy' TO 'it''s fine';
\d m
INSERT INTO m VALUES (3, 'c'), (4, 'd', 'sad');
SELECT id FROM m WHERE y = 'it''s fine' AND id > 0 ORDER BY id;
DROP TYPE mood;
DROP TYPE mood CASCADE;
\d m

-- partitions
CREATE TABLE r (id int, k text, v int) PARTITION BY RANGE (id);
CREATE TABLE r1 PARTITION OF r FOR VALUES FROM (0) TO (10);
CREATE TABLE r2 (v int, k text, id int);
CREATE INDEX r2_own ON r2 (lower(k)) WHERE v > 0;
CREATE INDEX ri ON r (lower(k)) WHERE v > 0;
CREATE INDEX rj ON r ((id + v));
ALTER TABLE r ATTACH PARTITION r2 FOR VALUES FROM (10) TO (20);
CREATE UNIQUE INDEX ON r (lower(k));
CREATE UNIQUE INDEX ru ON r (id, lower(k));
INSERT INTO r SELECT i, 'K' || i, i - 5 FROM generate_series(0, 19) i;
\d r
\d r1
\d r2
SELECT id FROM r WHERE lower(k) = 'k12' AND v > 1;
SELECT id FROM r WHERE id + v = 11;
INSERT INTO r VALUES (12, 'k12', 1) ON CONFLICT (id, lower(k)) DO UPDATE SET v = 100 RETURNING *;
INSERT INTO r VALUES (12, 'k12', 1);
UPDATE r SET id = 3 WHERE lower(k) = 'k12' AND v > 1 RETURNING *;
SELECT id FROM r WHERE lower(k) = 'k12' AND v > 1;
CREATE INDEX rx ON ONLY r ((v * 2));
CREATE INDEX rx1 ON r1 ((v * 2));
CREATE INDEX rx2 ON r2 ((v * 3));
ALTER INDEX rx ATTACH PARTITION rx1;
ALTER INDEX rx ATTACH PARTITION rx2;
SELECT indexrelid::regclass, indisvalid FROM pg_index WHERE indexrelid = 'rx'::regclass;

-- plans
CREATE TABLE q (id int, a int, k text, live boolean);
INSERT INTO q SELECT i, i % 100, 'K' || i, i % 50 = 0 FROM generate_series(1, 5000) i;
CREATE UNIQUE INDEX q1 ON q (lower(k));
CREATE INDEX q2 ON q ((id + a));
CREATE INDEX q3 ON q (a) WHERE live;
CREATE UNIQUE INDEX q4 ON q (id) WHERE a > 90;
ANALYZE q;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE lower(k) = 'k77';
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE id + a = 77;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE live AND a = 50;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE a = 50 AND id = 3;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE a > 90 AND id = 3;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE a > 95 AND id = 3;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE a = 95 AND id = 3;
EXPLAIN (COSTS OFF) SELECT * FROM q WHERE a > 80 AND id = 3;
EXPLAIN (COSTS OFF) INSERT INTO q VALUES (1) ON CONFLICT (lower(k)) DO NOTHING;
EXPLAIN (COSTS OFF) INSERT INTO q VALUES (1) ON CONFLICT (id) WHERE a > 95 DO NOTHING;
SELECT id FROM q WHERE a > 95 AND id = 97;
SELECT count(*) FROM q WHERE live;

-- operator classes and collations of the columns
CREATE TABLE o (id int, k text, v varchar(10), ch char(4));
CREATE UNIQUE INDEX o1 ON o (k text_pattern_ops);
CREATE INDEX o2 ON o (v varchar_pattern_ops DESC, ch bpchar_pattern_ops, id int4_ops);
CREATE UNIQUE INDEX o3 ON o (id, k COLLATE "C", v COLLATE "default");
CREATE UNIQUE INDEX o4 ON o (id, lower(k) COLLATE "C" text_pattern_ops);
CREATE INDEX o5 ON o ((k COLLATE "C"));
CREATE INDEX ON o (id COLLATE "C");
CREATE INDEX ON o (id text_pattern_ops);
CREATE INDEX ON o (ch text_pattern_ops);
CREATE INDEX ON o (k bpchar_pattern_ops);
CREATE INDEX ON o (k nope_ops);
CREATE INDEX IF NOT EXISTS ON o (k);
\d o
SELECT indexrelid::regclass::text, indcollation, (SELECT array_agg(opcname) FROM pg_opclass WHERE oid = ANY (indclass::oid[]) AND opcname LIKE '%pattern%') IS NOT NULL AS pattern FROM pg_index WHERE indrelid = 'o'::regclass AND indexrelid::regclass::text NOT IN ('o1', 'o2', 'o4') ORDER BY 1;
INSERT INTO o VALUES (1, 'a', 'b', 'c');
INSERT INTO o VALUES (1, 'a', 'b', 'c') ON CONFLICT (k) DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'a', 'b', 'c') ON CONFLICT (k text_pattern_ops) DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'a', 'b', 'c') ON CONFLICT (k text_ops) DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'a', 'b', 'c') ON CONFLICT (id, k COLLATE "C", v) DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'a', 'b', 'c') ON CONFLICT (id, k, v COLLATE "C") DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'A', 'b', 'c') ON CONFLICT (id, lower(k)) DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'A', 'b', 'c') ON CONFLICT (id, lower(k) text_pattern_ops) DO NOTHING RETURNING id;
INSERT INTO o VALUES (1, 'A', 'b', 'c') ON CONFLICT (id, lower(k) text_ops) DO NOTHING RETURNING id;
SELECT id FROM o WHERE k = 'a' AND v = 'b' AND ch = 'c';
SELECT id FROM o WHERE k LIKE 'a%';

-- a session with other settings sees the same index
CREATE TABLE z (d date, ts timestamptz);
SET timezone = 'America/New_York';
CREATE INDEX z1 ON z (d) WHERE ts > '2020-03-04 05:06:07';
CREATE INDEX z2 ON z (ts) WHERE d > '2020-03-04';
INSERT INTO z VALUES ('2020-03-05', '2020-03-04 05:06:08'), ('2020-03-04', '2020-03-04 05:06:07');
RESET timezone;
\d z
SELECT count(*) FROM z WHERE ts > '2020-03-04 05:06:07-05' AND d > '2020-01-01';
INSERT INTO z VALUES ('2020-03-05', '2020-03-04 05:06:06-05'), ('2020-03-04', '2020-03-04 05:06:09-05');
SELECT count(*) FROM z WHERE ts > '2020-03-04 05:06:07-05' AND d > '2020-01-01';
DELETE FROM z;
SELECT count(*) FROM z WHERE ts > '2020-03-04 05:06:07-05' AND d > '2020-01-01';

RESET search_path;
DROP SCHEMA ie CASCADE;
