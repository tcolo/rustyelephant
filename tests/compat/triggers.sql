CREATE TABLE t(id int PRIMARY KEY, v text, n int DEFAULT 5);
CREATE TABLE log(seq serial, msg text);
CREATE FUNCTION show() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE '% % % % on % (%): old % new % args % %', TG_NAME, TG_WHEN, TG_OP, TG_LEVEL, TG_TABLE_NAME, TG_RELID::regclass, OLD, NEW, TG_NARGS, TG_ARGV;
  IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER t_bi BEFORE INSERT OR UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION show('a', 2, 3.5, b);
CREATE TRIGGER t_ai AFTER INSERT OR UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION show();
CREATE TRIGGER t_bs BEFORE INSERT OR UPDATE OR DELETE OR TRUNCATE ON t EXECUTE FUNCTION show();
CREATE TRIGGER t_as AFTER INSERT OR UPDATE OR DELETE OR TRUNCATE ON t FOR EACH STATEMENT EXECUTE PROCEDURE show();
INSERT INTO t VALUES (1, 'one'), (2, 'two', 9);
UPDATE t SET n = n + 1;
UPDATE t SET n = 0 WHERE false;
DELETE FROM t WHERE id = 1 RETURNING *;
TRUNCATE t;
\d t
SELECT tgname, pg_get_triggerdef(oid), pg_get_triggerdef(oid, true) FROM pg_trigger WHERE tgrelid = 't'::regclass AND NOT tgisinternal ORDER BY 1;
SELECT tgname, tgtype, tgenabled, tgnargs, tgargs, tgattr, tgfoid::regproc FROM pg_trigger WHERE tgrelid = 't'::regclass ORDER BY 1;
DROP TRIGGER t_bi ON t; DROP TRIGGER t_ai ON t; DROP TRIGGER t_bs ON t; DROP TRIGGER t_as ON t;
DROP TRIGGER t_as ON t;
DROP TRIGGER IF EXISTS t_as ON t;
DROP TRIGGER IF EXISTS t_as ON nosuch;
DROP TRIGGER t_as ON nosuch;
-- changing and skipping rows
CREATE FUNCTION edit() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  IF TG_OP = 'DELETE' THEN
    IF OLD.id = 3 THEN RETURN NULL; END IF;
    RETURN OLD;
  END IF;
  IF NEW.v = 'skip' THEN RETURN NULL; END IF;
  NEW.v := upper(NEW.v); NEW.n := coalesce(NEW.n, 0) + (SELECT count(*) FROM t);
  RETURN NEW;
END $$;
CREATE TRIGGER e BEFORE INSERT OR UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION edit();
INSERT INTO t VALUES (1, 'a', 0), (2, 'skip', 0), (3, 'c', 0), (4, 'd', NULL) RETURNING *, (SELECT count(*) FROM t);
UPDATE t SET v = CASE id WHEN 1 THEN 'skip' ELSE v || 'x' END RETURNING *;
DELETE FROM t RETURNING *;
SELECT * FROM t;
INSERT INTO t VALUES (3, 'q', 1) ON CONFLICT (id) DO UPDATE SET v = excluded.v || 'u' RETURNING *;
INSERT INTO t VALUES (3, 'q', 1) ON CONFLICT (id) DO UPDATE SET v = 'skip' RETURNING *;
MERGE INTO t USING (VALUES (3, 'm'), (5, 'new'), (6, 'skip')) s(i, x) ON t.id = s.i WHEN MATCHED THEN UPDATE SET v = x WHEN NOT MATCHED THEN INSERT VALUES (i, x) RETURNING merge_action(), t.*;
COPY t FROM STDIN;
10	ten	1
11	skip	1
12	twelve	1
\.
SELECT * FROM t ORDER BY id;
DROP TRIGGER e ON t; TRUNCATE t;
-- constraints see the row as changed
CREATE TABLE c(a int NOT NULL CHECK (a > 0), b int);
CREATE FUNCTION fixa() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := NEW.b; RETURN NEW; END $$;
CREATE TRIGGER fixa BEFORE INSERT OR UPDATE ON c FOR EACH ROW EXECUTE FUNCTION fixa();
INSERT INTO c VALUES (NULL, 1), (-1, 2);
INSERT INTO c VALUES (1, NULL);
INSERT INTO c VALUES (1, -1);
UPDATE c SET b = 0;
SELECT * FROM c;
DROP TABLE c;
-- WHEN and UPDATE OF
CREATE TRIGGER w1 AFTER UPDATE OF n, v ON t FOR EACH ROW WHEN (OLD.n IS DISTINCT FROM NEW.n) EXECUTE FUNCTION show('n');
CREATE TRIGGER w2 AFTER UPDATE ON t FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION show('any');
CREATE TRIGGER w3 BEFORE INSERT ON t FOR EACH ROW WHEN (NEW.id > 1 AND NEW.v LIKE 'a%') EXECUTE FUNCTION show('new');
CREATE TRIGGER w4 AFTER UPDATE OF id ON t WHEN (1 = 1) EXECUTE FUNCTION show('stmt');
INSERT INTO t VALUES (1, 'aa'), (2, 'ab'), (3, 'bb');
UPDATE t SET n = 7 WHERE id < 3;
UPDATE t SET n = 7;
UPDATE t SET v = v WHERE id = 1;
UPDATE t SET v = v || 'z' WHERE id = 1;
UPDATE t SET id = id WHERE id = 1;
\d t
SELECT trigger_name, event_manipulation, action_order, action_condition, action_statement, action_orientation, action_timing FROM information_schema.triggers ORDER BY 1, 2;
SELECT trigger_name, event_object_column FROM information_schema.triggered_update_columns ORDER BY 1, 2;
ALTER TABLE t RENAME COLUMN n TO num;
SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname LIKE 'w_' ORDER BY tgname;
UPDATE t SET num = 8 WHERE id = 1;
ALTER TABLE t DROP COLUMN num;
ALTER TABLE t ALTER COLUMN num TYPE bigint;
ALTER TABLE t DROP COLUMN num CASCADE;
ALTER TABLE t RENAME TO t2;
UPDATE t2 SET v = 'renamed' WHERE id = 1;
ALTER TRIGGER w2 ON t2 RENAME TO w3;
ALTER TRIGGER w2 ON t2 RENAME TO w9;
ALTER TRIGGER nosuch ON t2 RENAME TO w10;
COMMENT ON TRIGGER w9 ON t2 IS 'a comment';
SELECT obj_description(oid, 'pg_trigger') FROM pg_trigger WHERE tgname = 'w9';
ALTER TABLE t2 DISABLE TRIGGER w9;
UPDATE t2 SET v = 'quiet' WHERE id = 1;
\d t2
ALTER TABLE t2 ENABLE TRIGGER ALL;
ALTER TABLE t2 DISABLE TRIGGER USER;
ALTER TABLE t2 ENABLE TRIGGER nosuch;
ALTER TABLE t2 ENABLE REPLICA TRIGGER w9;
ALTER TABLE t2 ENABLE ALWAYS TRIGGER w4;
\d t2
DROP FUNCTION show();
DROP FUNCTION show() CASCADE;
\d t2
DROP TABLE t2, log; DROP FUNCTION edit, fixa;
