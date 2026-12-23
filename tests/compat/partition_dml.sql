-- changing rows of partitioned tables: rows move, RETURNING, triggers, keys
CREATE SCHEMA cpd; SET search_path = cpd;
CREATE TABLE p (k int, part text DEFAULT 'a', v int CHECK (v < 100), PRIMARY KEY (k, part)) PARTITION BY LIST (part);
CREATE TABLE pa PARTITION OF p FOR VALUES IN ('a');
CREATE TABLE pb (v int CHECK (v < 100), gone int, part text NOT NULL, k int NOT NULL);
ALTER TABLE pb DROP COLUMN gone;
ALTER TABLE p ATTACH PARTITION pb FOR VALUES IN ('b');
ALTER TABLE pb RENAME CONSTRAINT pb_v_check TO p_v_check;
ALTER TABLE pb ADD CONSTRAINT p_v_check CHECK (v < 100);
ALTER TABLE p ATTACH PARTITION pb FOR VALUES IN ('b');
INSERT INTO p VALUES (1, 'a', 1), (2, 'b', 2), (3, DEFAULT, 3) RETURNING *, tableoid::regclass;
INSERT INTO p VALUES (1, 'a', 1);
INSERT INTO p VALUES (2, 'b', 2);
INSERT INTO p VALUES (9, 'b', 200);
INSERT INTO pb VALUES (200, 'b', 9);
INSERT INTO p VALUES (9, 'z', 1);
INSERT INTO pb VALUES (1, 'a', 9);
UPDATE p SET part = 'b' WHERE k = 1 RETURNING tableoid::regclass, *;
UPDATE p SET part = 'c' WHERE k = 1;
UPDATE pa SET part = 'b' WHERE k = 3;
UPDATE p SET v = v + 10 WHERE part = 'b' AND k = 2 RETURNING old.v, new.v, tableoid::regclass, k;
SELECT tableoid::regclass, * FROM p ORDER BY k;
INSERT INTO p VALUES (1, 'b', 50) ON CONFLICT (k, part) DO UPDATE SET v = excluded.v RETURNING *;
INSERT INTO p VALUES (1, 'b', 51) ON CONFLICT DO NOTHING;
INSERT INTO p VALUES (1, 'b', 52) ON CONFLICT (k, part) DO UPDATE SET part = 'a';
INSERT INTO p VALUES (3, 'a', 53) ON CONFLICT ON CONSTRAINT p_pkey DO UPDATE SET v = p.v + 1 RETURNING v;
MERGE INTO p USING (VALUES (1, 'b'), (7, 'a')) s(k, part) ON p.k = s.k AND p.part = s.part WHEN MATCHED THEN UPDATE SET part = 'a', v = 0 WHEN NOT MATCHED THEN INSERT VALUES (s.k, s.part, 70) RETURNING merge_action(), p.*;
SELECT tableoid::regclass, * FROM p ORDER BY k;
UPDATE p SET v = s.x FROM (VALUES (1, 11), (2, 22)) s(k, x) WHERE p.k = s.k RETURNING p.k, p.v;
DELETE FROM p USING pa WHERE p.k = pa.k AND pa.k = 7 RETURNING p.*;
WITH moved AS (UPDATE p SET part = 'b' WHERE k = 1 RETURNING *) SELECT * FROM moved;
COPY p FROM stdin;
20	a	5
21	b	6
\.
COPY p FROM stdin;
22	a	5
23	z	6
\.
COPY (SELECT * FROM p ORDER BY k) TO stdout;
SELECT * FROM p WHERE k = 2 FOR UPDATE;
-- triggers: on the parent, for the rows of its partitions
CREATE FUNCTION tell() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '% % % % % % %', tg_name, tg_when, tg_op, tg_level, tg_table_name, old, new; IF tg_op = 'DELETE' THEN RETURN old; END IF; RETURN new; END $$;
CREATE TRIGGER b BEFORE INSERT OR UPDATE OR DELETE ON p FOR EACH ROW EXECUTE FUNCTION tell();
CREATE TRIGGER a AFTER INSERT OR UPDATE OR DELETE ON p FOR EACH ROW EXECUTE FUNCTION tell();
CREATE TRIGGER s AFTER INSERT OR UPDATE OR DELETE ON p EXECUTE FUNCTION tell();
CREATE TRIGGER s AFTER INSERT ON pa EXECUTE FUNCTION tell();
CREATE TRIGGER a AFTER INSERT ON pa FOR EACH ROW EXECUTE FUNCTION tell();
INSERT INTO p VALUES (30, 'a', 1);
UPDATE p SET v = 2 WHERE k = 30;
UPDATE p SET part = 'b' WHERE k = 30;
DELETE FROM p WHERE k = 30;
DROP TRIGGER a ON pa;
ALTER TABLE pa DISABLE TRIGGER b;
INSERT INTO p VALUES (31, 'a', 1);
SELECT tgrelid::regclass, tgname, tgenabled, tgparentid <> 0 AS from_parent FROM pg_trigger WHERE tgrelid::regclass::text IN ('p', 'pa', 'pb') AND NOT tgisinternal ORDER BY 1, 2;
CREATE FUNCTION turn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN new.part := 'b'; RETURN new; END $$;
CREATE TRIGGER c BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION turn();
INSERT INTO p VALUES (32, 'a', 1);
DROP TRIGGER a ON p; DROP TRIGGER b ON p; DROP TRIGGER c ON p; DROP TRIGGER s ON p;
CREATE FUNCTION sums() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'old % new %', (SELECT array_agg(k ORDER BY k) FROM o), (SELECT array_agg(v ORDER BY k) FROM n); RETURN NULL; END $$;
CREATE TRIGGER t AFTER UPDATE ON p REFERENCING OLD TABLE AS o NEW TABLE AS n EXECUTE FUNCTION sums();
UPDATE p SET v = v + 1;
CREATE TRIGGER t2 AFTER UPDATE ON p REFERENCING OLD TABLE AS o FOR EACH ROW EXECUTE FUNCTION sums();
-- foreign keys from and to partitioned tables
CREATE TABLE f (id int, k int, part text, FOREIGN KEY (k, part) REFERENCES p ON UPDATE CASCADE ON DELETE CASCADE) PARTITION BY RANGE (id);
CREATE TABLE f1 PARTITION OF f FOR VALUES FROM (0) TO (10);
CREATE TABLE f2 PARTITION OF f FOR VALUES FROM (10) TO (20);
INSERT INTO f VALUES (1, 1, 'b'), (11, 2, 'b'), (12, 3, 'a');
INSERT INTO f VALUES (1, 100, 'b');
INSERT INTO f2 VALUES (13, 100, 'b');
UPDATE p SET part = 'a' WHERE k = 1;
SELECT tableoid::regclass, * FROM f ORDER BY id;
DELETE FROM p WHERE k = 2;
SELECT tableoid::regclass, * FROM f ORDER BY id;
DELETE FROM f;
ALTER TABLE p DETACH PARTITION pa;
DROP TABLE pa;
DROP TABLE p;
DROP TABLE f;
-- identity columns
CREATE TABLE g (id int GENERATED ALWAYS AS IDENTITY, a int) PARTITION BY RANGE (a);
CREATE TABLE g1 PARTITION OF g FOR VALUES FROM (0) TO (10);
CREATE TABLE g2 PARTITION OF g FOR VALUES FROM (10) TO (20);
INSERT INTO g (a) VALUES (1), (11) RETURNING *;
INSERT INTO g2 (a) VALUES (12) RETURNING *;
UPDATE g SET a = a + 10 WHERE a = 1 RETURNING *, tableoid::regclass;
\d g2
TRUNCATE g RESTART IDENTITY;
INSERT INTO g (a) VALUES (1) RETURNING *;
EXPLAIN (COSTS OFF) UPDATE g SET a = 3 WHERE a < 10;
EXPLAIN (COSTS OFF) INSERT INTO g (a) VALUES (1);
SET client_min_messages = warning;
DROP SCHEMA cpd CASCADE;
