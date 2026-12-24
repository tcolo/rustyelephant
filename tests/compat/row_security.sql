-- Row-level security: policies, whom they hold for, and what they do to
-- SELECT, INSERT, UPDATE, DELETE, MERGE, ON CONFLICT and COPY; views with
-- security_barrier; custom settings
\set VERBOSITY terse
CREATE ROLE rs_owner;
CREATE ROLE rs_ann;
CREATE ROLE rs_bob;
CREATE ROLE rs_team;
CREATE ROLE rs_admin BYPASSRLS;
GRANT rs_team TO rs_bob;
CREATE SCHEMA rs;
GRANT ALL ON SCHEMA rs TO PUBLIC;
SET search_path = rs;
CREATE FUNCTION peek(text) RETURNS bool COST 0.0000001 LANGUAGE plpgsql AS $$BEGIN RAISE NOTICE 'peek => %', $1; RETURN true; END$$;

SET SESSION AUTHORIZATION rs_owner;
CREATE TABLE people(name name PRIMARY KEY, lvl int);
INSERT INTO people VALUES ('rs_ann', 1), ('rs_bob', 2), ('rs_admin', 0);
GRANT SELECT ON people TO PUBLIC;
CREATE TABLE doc(id int PRIMARY KEY, owner name DEFAULT current_user, lvl int NOT NULL, title text UNIQUE, len int GENERATED ALWAYS AS (length(title)) VIRTUAL, twice int GENERATED ALWAYS AS (lvl * 2) STORED, CHECK (lvl >= 0));
INSERT INTO doc VALUES (1, 'rs_ann', 1, 'one'), (2, 'rs_ann', 2, 'two'), (3, 'rs_bob', 1, 'three'), (4, 'rs_bob', 2, 'four'), (5, 'rs_owner', 3, 'five');
GRANT ALL ON doc TO PUBLIC;
-- the commands and their errors
CREATE POLICY by_level ON doc AS nothing USING (true);
CREATE POLICY by_level ON doc FOR SELECT WITH CHECK (true);
CREATE POLICY by_level ON doc FOR INSERT USING (true);
CREATE POLICY by_level ON doc USING (lvl);
CREATE POLICY by_level ON doc USING (sum(lvl) > 1);
CREATE POLICY by_level ON doc USING (row_number() OVER () > 1);
CREATE POLICY by_level ON doc USING (generate_series(1, 2) > 1);
CREATE POLICY by_level ON doc USING (lvl = $1);
CREATE POLICY by_level ON doc TO rs_nobody USING (true);
CREATE POLICY by_level ON pg_class USING (true);
CREATE POLICY by_level ON doc TO PUBLIC, rs_ann USING (lvl <= (SELECT p.lvl FROM people p WHERE p.name = current_user));
CREATE POLICY by_level ON doc USING (true);
ALTER POLICY by_levl ON doc USING (true);
ALTER POLICY by_level ON doc RENAME TO by_level;
DROP POLICY by_levl ON doc;
DROP POLICY IF EXISTS by_levl ON doc;
DROP POLICY IF EXISTS by_levl ON dox;
CREATE POLICY not_four ON doc AS RESTRICTIVE FOR SELECT TO rs_team USING (id <> 4);
COMMENT ON POLICY not_four ON doc IS 'four is a secret';
SELECT polname, polcmd, polpermissive, polroles::regrole[], pg_get_expr(polqual, polrelid), obj_description(oid, 'pg_policy') FROM pg_policy WHERE polrelid = 'doc'::regclass ORDER BY 1;
-- nothing happens until it is enabled, and never to the owner
SELECT count(*) FROM doc;
SET SESSION AUTHORIZATION rs_ann;
SELECT count(*) FROM doc;
SET SESSION AUTHORIZATION rs_owner;
ALTER TABLE doc ENABLE ROW LEVEL SECURITY;
SELECT count(*), row_security_active('doc') FROM doc;
SELECT * FROM pg_policies WHERE schemaname = 'rs' ORDER BY policyname;
\d doc
\dp doc
-- what others see
SET SESSION AUTHORIZATION rs_ann;
SELECT row_security_active('doc');
SELECT * FROM doc ORDER BY id;
SELECT id, title FROM doc WHERE peek(title) ORDER BY id;
EXPLAIN (COSTS OFF) SELECT * FROM doc WHERE peek(title);
EXPLAIN (COSTS OFF) SELECT * FROM doc WHERE id = 1 AND title LIKE 'o%';
SELECT d.id, p.name FROM doc d JOIN people p ON p.name = d.owner WHERE peek(d.title) ORDER BY 1;
SET SESSION AUTHORIZATION rs_bob;
SELECT * FROM doc ORDER BY id;
EXPLAIN (COSTS OFF) SELECT * FROM doc WHERE peek(title);
SET SESSION AUTHORIZATION rs_admin;
SELECT count(*), row_security_active('doc'::regclass) FROM doc;
SET SESSION AUTHORIZATION rs_ann;
SET row_security = off;
SELECT * FROM doc;
UPDATE doc SET lvl = 1;
INSERT INTO doc VALUES (6, 'rs_ann', 1, 'six');
SET SESSION AUTHORIZATION rs_admin;
SELECT count(*) FROM doc;
RESET row_security;
SET row_security = maybe;
-- policies by command
SET SESSION AUTHORIZATION rs_owner;
DROP POLICY by_level ON doc;
DROP POLICY not_four ON doc;
CREATE POLICY r ON doc FOR SELECT USING (lvl <= 2);
CREATE POLICY a ON doc FOR INSERT WITH CHECK (owner = current_user);
CREATE POLICY w ON doc FOR UPDATE USING (owner = current_user) WITH CHECK (lvl < 5);
CREATE POLICY d ON doc FOR DELETE USING (owner = current_user AND lvl > 1);
CREATE POLICY short ON doc AS RESTRICTIVE FOR INSERT WITH CHECK (len < 10);
SET SESSION AUTHORIZATION rs_ann;
INSERT INTO doc VALUES (6, 'rs_ann', 1, 'six');
INSERT INTO doc VALUES (7, 'rs_bob', 1, 'seven');
INSERT INTO doc VALUES (7, 'rs_ann', 1, 'seven is long enough');
INSERT INTO doc VALUES (7, 'rs_ann', 4, 'seven') RETURNING *;
INSERT INTO doc VALUES (7, 'rs_ann', 4, 'seven');
\set VERBOSITY default
INSERT INTO doc VALUES (8, 'rs_bob', NULL, 'eight');
INSERT INTO doc VALUES (8, 'rs_ann', NULL, 'eight');
INSERT INTO doc VALUES (8, 'rs_ann', -1, 'eight');
INSERT INTO doc VALUES (5, 'rs_ann', 1, 'five');
\set VERBOSITY terse
UPDATE doc SET title = title || '!' RETURNING *;
UPDATE doc SET title = title || '?' WHERE id = 3;
UPDATE doc SET lvl = 3 WHERE id = 1;
UPDATE doc SET lvl = 3;
UPDATE doc SET lvl = 6;
UPDATE doc SET owner = 'rs_bob' WHERE id = 6;
UPDATE doc d SET title = p.name FROM people p WHERE p.name = d.owner AND peek(d.title) AND d.id = 1 RETURNING d.*;
EXPLAIN (COSTS OFF) UPDATE doc SET title = 'x' WHERE peek(title);
EXPLAIN (COSTS OFF) DELETE FROM doc WHERE peek(title);
DELETE FROM doc WHERE id IN (1, 3) RETURNING id;
DELETE FROM doc WHERE id = 2 RETURNING id;
DELETE FROM doc;
SET SESSION AUTHORIZATION rs_owner;
SELECT * FROM doc ORDER BY id;
-- locks need the right to update
INSERT INTO doc VALUES (2, 'rs_ann', 2, 'two');
SET SESSION AUTHORIZATION rs_ann;
SELECT id FROM doc ORDER BY id;
SELECT id FROM doc ORDER BY id FOR UPDATE;
SELECT id FROM doc ORDER BY id FOR SHARE;
-- ON CONFLICT
INSERT INTO doc VALUES (2, 'rs_ann', 2, 'zwei') ON CONFLICT (id) DO UPDATE SET title = excluded.title RETURNING *;
INSERT INTO doc VALUES (3, 'rs_ann', 2, 'drei') ON CONFLICT (id) DO UPDATE SET title = excluded.title;
INSERT INTO doc VALUES (3, 'rs_ann', 2, 'drei') ON CONFLICT (id) DO UPDATE SET title = excluded.title WHERE peek(doc.title);
INSERT INTO doc VALUES (5, 'rs_ann', 2, 'funf') ON CONFLICT (id) DO UPDATE SET title = excluded.title;
INSERT INTO doc VALUES (2, 'rs_ann', 2, 'zwo') ON CONFLICT (id) DO UPDATE SET lvl = 4;
INSERT INTO doc VALUES (2, 'rs_ann', 2, 'zwo') ON CONFLICT (id) DO UPDATE SET lvl = 6;
INSERT INTO doc VALUES (2, 'rs_bob', 2, 'zwo') ON CONFLICT (id) DO NOTHING;
INSERT INTO doc VALUES (3, 'rs_ann', 2, 'x') ON CONFLICT (id) DO NOTHING;
INSERT INTO doc VALUES (3, 'rs_ann', 2, 'x') ON CONFLICT (id) DO SELECT RETURNING *;
INSERT INTO doc VALUES (3, 'rs_ann', 2, 'x') ON CONFLICT (id) DO SELECT FOR UPDATE RETURNING *;
INSERT INTO doc VALUES (5, 'rs_ann', 2, 'x') ON CONFLICT (id) DO SELECT RETURNING *;
-- MERGE
MERGE INTO doc USING (VALUES (2)) s(i) ON id = i WHEN MATCHED THEN UPDATE SET title = 'two';
MERGE INTO doc USING (VALUES (3)) s(i) ON id = i WHEN MATCHED THEN UPDATE SET title = 'two';
MERGE INTO doc USING (VALUES (3)) s(i) ON id = i WHEN MATCHED THEN DELETE;
MERGE INTO doc USING (VALUES (2)) s(i) ON id = i WHEN MATCHED THEN UPDATE SET lvl = 9;
MERGE INTO doc USING (VALUES (9)) s(i) ON id = i WHEN NOT MATCHED THEN INSERT VALUES (i, 'rs_bob', 1, 'nine');
MERGE INTO doc USING (VALUES (9)) s(i) ON id = i WHEN NOT MATCHED THEN INSERT VALUES (i, 'rs_ann', 3, 'nine') RETURNING doc.*;
MERGE INTO doc USING (VALUES (9)) s(i) ON id = i WHEN NOT MATCHED THEN INSERT VALUES (i, 'rs_ann', 3, 'nine');
MERGE INTO doc USING (VALUES (9)) s(i) ON id = i WHEN MATCHED THEN DELETE WHEN NOT MATCHED THEN DO NOTHING RETURNING id;
MERGE INTO doc USING (VALUES (2)) s(i) ON id = i WHEN MATCHED THEN DELETE RETURNING id;
-- COPY
COPY doc (id, title) TO STDOUT;
COPY doc TO STDOUT;
COPY doc FROM STDIN;
\.
SET row_security = off;
COPY doc TO STDOUT;
RESET row_security;
-- without a policy that allows it
SET SESSION AUTHORIZATION rs_owner;
DROP POLICY r ON doc; DROP POLICY a ON doc; DROP POLICY w ON doc; DROP POLICY d ON doc;
SET SESSION AUTHORIZATION rs_ann;
SELECT * FROM doc;
EXPLAIN (COSTS OFF) SELECT * FROM doc;
INSERT INTO doc VALUES (10, 'rs_ann', 1, 'ten');
UPDATE doc SET lvl = 1; DELETE FROM doc;
-- the owner too
SET SESSION AUTHORIZATION rs_owner;
ALTER TABLE doc FORCE ROW LEVEL SECURITY;
SELECT * FROM doc;
SET row_security = off;
\set VERBOSITY default
SELECT * FROM doc;
\set VERBOSITY terse
RESET row_security;
\d doc
ALTER TABLE doc NO FORCE ROW LEVEL SECURITY;
-- views read as their owners, unless security_invoker says otherwise
CREATE POLICY own ON doc USING (owner = current_user);
SET SESSION AUTHORIZATION rs_owner;
CREATE VIEW all_docs AS SELECT id, owner, lvl FROM doc;
CREATE VIEW my_docs WITH (security_invoker) AS SELECT id, owner, lvl FROM doc;
GRANT ALL ON all_docs, my_docs TO PUBLIC;
SET SESSION AUTHORIZATION rs_bob;
SELECT * FROM all_docs ORDER BY id;
SELECT * FROM my_docs ORDER BY id;
UPDATE my_docs SET lvl = 2 WHERE id = 3 RETURNING *;
UPDATE my_docs SET owner = 'rs_ann' WHERE id = 3;
UPDATE all_docs SET lvl = 1 WHERE id = 3 RETURNING *;
INSERT INTO my_docs VALUES (11, 'rs_ann', 1);
INSERT INTO my_docs VALUES (11, 'rs_bob', 1);
CREATE VIEW bobs_docs AS SELECT id, owner, lvl FROM doc;
GRANT ALL ON bobs_docs TO PUBLIC;
SET SESSION AUTHORIZATION rs_owner;
SELECT count(*) FROM bobs_docs;
DELETE FROM bobs_docs WHERE id = 11 RETURNING *;
-- functions
CREATE FUNCTION count_docs() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM rs.doc';
CREATE FUNCTION count_all() RETURNS bigint LANGUAGE sql SECURITY DEFINER AS 'SELECT count(*) FROM rs.doc';
CREATE FUNCTION count_loop() RETURNS bigint LANGUAGE plpgsql AS $$DECLARE n bigint; BEGIN SELECT count(*) INTO n FROM rs.doc; RETURN n; END$$;
SELECT count_docs() = count_all(), count_docs() = count_loop();
SET SESSION AUTHORIZATION rs_bob;
SELECT count_docs(), count_loop(), count_docs() < count_all();
PREPARE q AS SELECT count(*) FROM doc;
EXECUTE q;
SET SESSION AUTHORIZATION rs_ann;
EXECUTE q;
-- recursion
SET SESSION AUTHORIZATION rs_owner;
CREATE TABLE self(a int); GRANT ALL ON self TO PUBLIC;
CREATE POLICY p ON self USING (a = (SELECT max(a) FROM self));
ALTER TABLE self ENABLE ROW LEVEL SECURITY;
SET SESSION AUTHORIZATION rs_ann;
SELECT * FROM self;
-- a barrier: the view's condition comes first
SET SESSION AUTHORIZATION rs_owner;
CREATE TABLE plain(a int, b text); INSERT INTO plain VALUES (1, 'one'), (2, 'two'), (3, 'three');
CREATE VIEW low WITH (security_barrier) AS SELECT * FROM plain WHERE a % 2 = 1;
CREATE VIEW low2 AS SELECT * FROM plain WHERE a % 2 = 1;
GRANT ALL ON low, low2 TO PUBLIC;
SELECT * FROM low WHERE peek(b) ORDER BY a;
SELECT * FROM low2 WHERE peek(b) ORDER BY a;
EXPLAIN (COSTS OFF) SELECT * FROM low WHERE peek(b) AND a = 1;
EXPLAIN (COSTS OFF) SELECT * FROM low2 WHERE peek(b) AND a = 1;
UPDATE low SET b = upper(b) WHERE peek(b);
EXPLAIN (COSTS OFF) UPDATE low SET b = upper(b) WHERE peek(b);
DELETE FROM low WHERE peek(b) AND a = 1;
SELECT * FROM plain ORDER BY a;
SELECT relname, reloptions FROM pg_class WHERE relname IN ('low', 'low2', 'my_docs') ORDER BY 1;
ALTER VIEW low SET (security_barrier = false);
ALTER VIEW low2 SET (security_barrier);
ALTER VIEW low2 SET (security_barrier = perhaps);
SELECT relname, reloptions FROM pg_class WHERE relname IN ('low', 'low2') ORDER BY 1;
-- partitions: only the policies of the table that the query names
CREATE TABLE part(a int, who name) PARTITION BY LIST (a);
CREATE TABLE part1 PARTITION OF part FOR VALUES IN (1);
CREATE TABLE part2 PARTITION OF part FOR VALUES IN (2);
INSERT INTO part VALUES (1, 'rs_ann'), (2, 'rs_ann'), (1, 'rs_bob'), (2, 'rs_bob');
GRANT ALL ON part, part1, part2 TO PUBLIC;
CREATE POLICY mine ON part USING (who = current_user);
ALTER TABLE part ENABLE ROW LEVEL SECURITY;
SET SESSION AUTHORIZATION rs_ann;
SELECT tableoid::regclass, * FROM part ORDER BY 1, 2, 3;
SELECT * FROM part1 ORDER BY 1, 2;
INSERT INTO part VALUES (1, 'rs_bob');
UPDATE part SET a = 3 - a RETURNING tableoid::regclass, *;
UPDATE part SET who = 'rs_bob';
INSERT INTO part1 VALUES (1, 'rs_bob');
DELETE FROM part;
SET SESSION AUTHORIZATION rs_owner;
SELECT * FROM part ORDER BY 1, 2;
-- settings of the application's own
CREATE TABLE tenant(id int, t text); INSERT INTO tenant VALUES (1, 'x'), (2, 'y'), (3, 'x');
GRANT ALL ON tenant TO PUBLIC;
CREATE POLICY t ON tenant USING (t = current_setting('app.tenant', true));
ALTER TABLE tenant ENABLE ROW LEVEL SECURITY;
SET SESSION AUTHORIZATION rs_ann;
SELECT * FROM tenant;
SELECT set_config('app.tenant', 'x', false);
SELECT * FROM tenant ORDER BY id;
BEGIN;
SET LOCAL app.tenant = 'y';
SELECT * FROM tenant ORDER BY id;
COMMIT;
SELECT count(*) FROM tenant;
BEGIN;
SELECT set_config('app.other', 'z', true), current_setting('app.other');
ROLLBACK;
SELECT current_setting('app.other') = '';
RESET app.tenant;
SHOW app.tenant;
-- what depends on what
SET SESSION AUTHORIZATION rs_owner;
CREATE TABLE used(a int, b int);
CREATE FUNCTION fine(int) RETURNS bool LANGUAGE sql AS 'SELECT $1 > 0';
CREATE TABLE user1(x int, y int);
CREATE POLICY p1 ON user1 TO rs_bob, rs_ann USING (x IN (SELECT a FROM used)) WITH CHECK (fine(y));
CREATE POLICY p2 ON user1 TO rs_bob USING (user1.x > (SELECT max(b) FROM used WHERE a < user1.y));
\set VERBOSITY default
DROP TABLE used;
DROP FUNCTION fine(int);
ALTER TABLE user1 DROP COLUMN x;
ALTER TABLE user1 ALTER COLUMN x TYPE bigint;
RESET SESSION AUTHORIZATION;
DROP ROLE rs_bob;
\set VERBOSITY terse
ALTER TABLE user1 RENAME TO user2;
ALTER TABLE user2 RENAME COLUMN x TO xx;
SELECT policyname, roles, qual, with_check FROM pg_policies WHERE tablename = 'user2' ORDER BY 1;
ALTER FUNCTION fine(int) RENAME TO good;
ALTER TABLE used RENAME TO used2;
SELECT policyname, qual, with_check FROM pg_policies WHERE tablename = 'user2' ORDER BY 1;
SELECT deptype, count(*) FROM pg_shdepend WHERE classid = 'pg_policy'::regclass GROUP BY 1;
DROP OWNED BY rs_bob;
SELECT policyname, roles FROM pg_policies WHERE tablename = 'user2' ORDER BY 1;
DROP TABLE used2 CASCADE;
SELECT count(*) FROM pg_policies WHERE tablename = 'user2';
-- only the owner
SET SESSION AUTHORIZATION rs_ann;
CREATE POLICY z ON doc USING (true);
ALTER POLICY own ON doc USING (true);
DROP POLICY own ON doc;
ALTER TABLE doc DISABLE ROW LEVEL SECURITY;
RESET SESSION AUTHORIZATION;
SET client_min_messages = warning;
DROP SCHEMA rs CASCADE;
SELECT count(*) FROM pg_policy;
DROP ROLE rs_owner, rs_ann, rs_bob, rs_team, rs_admin;
