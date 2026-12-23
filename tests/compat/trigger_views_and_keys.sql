-- INSTEAD OF triggers
CREATE TABLE city(id serial PRIMARY KEY, name text NOT NULL, pop int);
CREATE TABLE country(code text PRIMARY KEY, title text);
INSERT INTO country VALUES ('es', 'Spain'), ('at', 'Austria');
CREATE VIEW v AS SELECT c.id, c.name, c.pop, o.title AS country FROM city c JOIN country o ON o.code = left(c.name, 2);
INSERT INTO v(name) VALUES ('es x');
CREATE FUNCTION vf() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  RAISE NOTICE '% % % old % new %', TG_NAME, TG_OP, TG_WHEN, OLD, NEW;
  IF TG_OP = 'INSERT' THEN
    IF NEW.pop < 0 THEN RETURN NULL; END IF;
    INSERT INTO city(name, pop) VALUES (NEW.name, NEW.pop) RETURNING id INTO NEW.id;
    RETURN NEW;
  ELSIF TG_OP = 'UPDATE' THEN
    UPDATE city SET name = NEW.name, pop = NEW.pop WHERE id = OLD.id;
    IF NOT FOUND THEN RETURN NULL; END IF;
    RETURN NEW;
  END IF;
  DELETE FROM city WHERE id = OLD.id;
  RETURN OLD;
END $$;
CREATE TRIGGER vt INSTEAD OF INSERT OR UPDATE OR DELETE ON v FOR EACH ROW EXECUTE FUNCTION vf();
CREATE FUNCTION st() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '% %', TG_NAME, TG_WHEN; RETURN NULL; END $$;
CREATE TRIGGER vb BEFORE INSERT OR UPDATE OR DELETE ON v EXECUTE FUNCTION st();
CREATE TRIGGER va AFTER INSERT OR UPDATE OR DELETE ON v EXECUTE FUNCTION st();
INSERT INTO v(name, pop) VALUES ('es a', 1), ('es b', -1), ('at c', 3) RETURNING *;
UPDATE v SET pop = pop + 10 WHERE country = 'Spain' RETURNING id, pop;
UPDATE v SET pop = v.pop + x.a FROM (VALUES (1), (2)) x(a) WHERE v.id = x.a RETURNING *;
UPDATE v SET pop = 0 WHERE false;
DELETE FROM v WHERE id = 1 RETURNING name;
DELETE FROM v USING country o WHERE o.title = v.country;
SELECT * FROM v ORDER BY id; SELECT * FROM city ORDER BY id;
ALTER VIEW v ALTER COLUMN pop SET DEFAULT 77;
INSERT INTO v(name) VALUES ('es d') RETURNING *;
INSERT INTO v(name) VALUES ('es d') ON CONFLICT DO NOTHING;
COPY v(name, pop) FROM STDIN;
es copied	5
\.
CREATE VIEW vv AS SELECT id, name AS nm FROM v WHERE pop > 1;
INSERT INTO vv(nm) VALUES ('at vv') RETURNING *;
UPDATE vv SET nm = nm || '!' RETURNING *;
SELECT table_name, is_updatable, is_insertable_into, is_trigger_updatable, is_trigger_deletable, is_trigger_insertable_into FROM information_schema.views WHERE table_name IN ('v', 'vv') ORDER BY 1;
SELECT pg_relation_is_updatable('v'::regclass, false), pg_relation_is_updatable('v'::regclass, true), pg_relation_is_updatable('vv'::regclass, true);
\d v
CREATE OR REPLACE VIEW v AS SELECT c.id, c.name, c.pop, o.title AS country FROM city c JOIN country o ON o.code = left(c.name, 2) WHERE c.pop > 0;
DELETE FROM v WHERE id = 2;
DROP VIEW v; DROP VIEW v CASCADE; SELECT count(*) FROM pg_trigger WHERE tgname IN ('vt', 'va', 'vb');
DROP TABLE city, country;
-- foreign key actions fire the triggers of the other table
CREATE TABLE p(id int PRIMARY KEY);
CREATE TABLE k(id int PRIMARY KEY, p int DEFAULT 1 REFERENCES p ON DELETE CASCADE ON UPDATE CASCADE);
CREATE TABLE g(k int REFERENCES k ON DELETE SET NULL);
CREATE FUNCTION say() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '% % % % old % new %', TG_TABLE_NAME, TG_WHEN, TG_OP, TG_LEVEL, OLD, NEW; IF TG_ARGV[0] = 'skip' AND OLD::text = '(12,102)' THEN RETURN NULL; END IF; RETURN coalesce(NEW, OLD); END $$;
CREATE FUNCTION bothlevels(tab text) RETURNS void LANGUAGE plpgsql AS $$ DECLARE w text; l text; BEGIN
  FOREACH w IN ARRAY ARRAY['BEFORE', 'AFTER'] LOOP FOREACH l IN ARRAY ARRAY['ROW', 'STATEMENT'] LOOP
  EXECUTE format('CREATE TRIGGER %I %s INSERT OR UPDATE OR DELETE ON %I FOR EACH %s EXECUTE FUNCTION say()', w || l, w, tab, l); END LOOP; END LOOP; END $$;
SELECT bothlevels('p'), bothlevels('k'), bothlevels('g');
INSERT INTO p VALUES (1), (2), (3);
INSERT INTO k VALUES (10, 1), (11, 1), (12, 2);
INSERT INTO g VALUES (10), (12);
UPDATE p SET id = id + 100 WHERE id < 3;
DELETE FROM p WHERE id = 101;
DELETE FROM p WHERE id = 3;
SELECT * FROM k ORDER BY id; SELECT * FROM g ORDER BY k;
CREATE TRIGGER keep BEFORE DELETE ON k FOR EACH ROW EXECUTE FUNCTION say('skip');
DELETE FROM p; SELECT * FROM k ORDER BY id;
DROP TABLE p, k, g;
-- constraint triggers
CREATE TABLE d(id int, v text);
CREATE CONSTRAINT TRIGGER c1 AFTER INSERT OR UPDATE ON d DEFERRABLE INITIALLY DEFERRED FOR EACH ROW WHEN (NEW.v IS NOT NULL) EXECUTE FUNCTION say();
CREATE CONSTRAINT TRIGGER c2 AFTER INSERT ON d FROM d NOT DEFERRABLE FOR EACH ROW EXECUTE FUNCTION say();
\d d
SELECT tgname, tgconstraint <> 0, tgdeferrable, tginitdeferred FROM pg_trigger WHERE tgrelid = 'd'::regclass ORDER BY 1;
INSERT INTO d VALUES (1, 'a'), (2, NULL);
BEGIN;
INSERT INTO d VALUES (3, 'b');
UPDATE d SET v = 'c' WHERE id = 3;
SELECT 'before commit';
COMMIT;
BEGIN; INSERT INTO d VALUES (4, 'd'); SET CONSTRAINTS c1 IMMEDIATE; INSERT INTO d VALUES (5, 'e'); SET CONSTRAINTS ALL DEFERRED; INSERT INTO d VALUES (6, 'f'); COMMIT;
BEGIN; INSERT INTO d VALUES (7, 'g'); ROLLBACK;
BEGIN; INSERT INTO d VALUES (8, 'h'); SAVEPOINT s; INSERT INTO d VALUES (9, 'i'); ROLLBACK TO s; COMMIT;
SET CONSTRAINTS c2 DEFERRED;
CREATE FUNCTION refuse() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF (SELECT count(*) FROM d) > 5 THEN RAISE EXCEPTION 'too many: %', (SELECT count(*) FROM d); END IF; RETURN NULL; END $$;
CREATE CONSTRAINT TRIGGER lim AFTER INSERT ON d DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION refuse();
INSERT INTO d VALUES (20, NULL);
BEGIN; INSERT INTO d VALUES (20, NULL); DELETE FROM d WHERE id < 3; COMMIT;
BEGIN; INSERT INTO d VALUES (21, NULL), (22, NULL); COMMIT;
SELECT id FROM d ORDER BY id;
-- a deferred trigger that writes to a table with one
CREATE FUNCTION more() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.id < 33 THEN INSERT INTO d VALUES (NEW.id + 1, NULL); END IF; RAISE NOTICE 'more %', NEW.id; RETURN NULL; END $$;
DROP TRIGGER lim ON d;
CREATE CONSTRAINT TRIGGER more AFTER INSERT ON d DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION more();
INSERT INTO d VALUES (31, NULL);
DROP TABLE d;
-- WITH, COPY, functions, prepared statements, partial failure
CREATE TABLE a(id int PRIMARY KEY, v text); CREATE TABLE audit(id int, what text);
CREATE FUNCTION aud() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit VALUES (coalesce(NEW.id, OLD.id), lower(TG_OP)); IF NEW.v = 'fail' THEN RAISE EXCEPTION 'refused %', NEW.id; END IF; RETURN NULL; END $$;
CREATE TRIGGER aud AFTER INSERT OR UPDATE OR DELETE ON a FOR EACH ROW EXECUTE FUNCTION aud();
WITH x AS (INSERT INTO a VALUES (1, 'a'), (2, 'b') RETURNING id), y AS (INSERT INTO audit SELECT id, 'with' FROM x RETURNING *) SELECT *, (SELECT count(*) FROM audit) FROM y;
SELECT * FROM audit;
INSERT INTO a VALUES (3, 'c'), (4, 'fail');
SELECT count(*) FROM audit;
CREATE FUNCTION addmany(n int) RETURNS bigint LANGUAGE plpgsql AS $$ BEGIN FOR i IN 10..n LOOP BEGIN INSERT INTO a VALUES (i, CASE WHEN i % 2 = 0 THEN 'fail' END); EXCEPTION WHEN raise_exception THEN RAISE NOTICE '%', SQLERRM; END; END LOOP; RETURN (SELECT count(*) FROM audit); END $$;
SELECT addmany(13);
CREATE FUNCTION sqlins(int) RETURNS bigint LANGUAGE sql AS 'insert into a values ($1); select count(*) from audit';
SELECT sqlins(30);
PREPARE q AS UPDATE a SET v = $1 WHERE id = $2 RETURNING *;
EXECUTE q('new', 1); EXECUTE q('fail', 1);
COPY a FROM STDIN;
40	copied
41	fail
\.
SET session_replication_role = replica; INSERT INTO a VALUES (50, 'fail'); RESET session_replication_role;
SELECT * FROM a ORDER BY id; SELECT what, count(*) FROM audit GROUP BY 1 ORDER BY 1;
BEGIN; ALTER TABLE a DISABLE TRIGGER aud; DELETE FROM a; ROLLBACK; DELETE FROM a WHERE id = 1; SELECT count(*) FROM audit WHERE what = 'delete';
EXPLAIN (COSTS OFF) UPDATE a SET v = 'x' WHERE id = 1;
DROP TABLE a, audit; DROP FUNCTION vf, st, say, bothlevels, refuse, more, aud, addmany, sqlins;
