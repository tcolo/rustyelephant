-- INHERITS: columns, constraints, reading and changing a family of tables
CREATE SCHEMA cinh; SET search_path = cinh;
CREATE TABLE city (name text NOT NULL, people int DEFAULT 1 CHECK (people > 0), CONSTRAINT own CHECK (name <> 'x') NO INHERIT);
CREATE TABLE capital (state char(2)) INHERITS (city);
CREATE TABLE port (sea text, people int DEFAULT 5) INHERITS (city);
CREATE TABLE both_of (extra int) INHERITS (capital, port);
INSERT INTO city VALUES ('a', 10), ('b', DEFAULT);
INSERT INTO capital VALUES ('c', 20, 'CC');
INSERT INTO port (name, sea) VALUES ('p', 'north');
INSERT INTO both_of VALUES ('z', 30, 'ZZ', 'south', 1);
SELECT tableoid::regclass, * FROM city ORDER BY name;
SELECT * FROM ONLY city ORDER BY name;
SELECT * FROM city* ORDER BY name;
SELECT c.name, c FROM city c WHERE people >= 10 ORDER BY 1;
SELECT count(*), sum(people) FROM port;
UPDATE city SET people = people + 1 WHERE name <> 'a' RETURNING tableoid::regclass, name, people;
UPDATE ONLY city SET people = 100;
SELECT tableoid::regclass, name, people FROM city ORDER BY name;
UPDATE city SET people = 0 WHERE name = 'z';
INSERT INTO capital VALUES ('x', 0, 'AA');
INSERT INTO city VALUES ('x');
INSERT INTO capital VALUES ('x', 1, 'AA');
INSERT INTO capital (state) VALUES ('AA');
DELETE FROM city WHERE name IN ('x', 'p') RETURNING *;
DELETE FROM ONLY city WHERE name = 'c';
SELECT x.name, y.tableoid::regclass FROM city x JOIN city y USING (name) ORDER BY 1;
SELECT inhrelid::regclass, inhparent::regclass, inhseqno, inhdetachpending FROM pg_inherits WHERE inhrelid IN ('capital'::regclass, 'port'::regclass, 'both_of'::regclass) ORDER BY 1, 3;
SELECT attrelid::regclass, attname, attislocal, attinhcount FROM pg_attribute WHERE attrelid IN ('capital'::regclass, 'port'::regclass, 'both_of'::regclass) AND attnum > 0 ORDER BY attrelid, attnum;
SELECT conrelid::regclass, conname, conislocal, coninhcount, connoinherit FROM pg_constraint WHERE connamespace = 'cinh'::regnamespace ORDER BY conrelid, conname;
\d city
\d+ both_of
\d+ capital
-- not allowed
CREATE TABLE bad (people text) INHERITS (city);
CREATE TABLE bad () INHERITS (city, city);
CREATE TABLE bad () INHERITS (nothing);
CREATE TEMP TABLE t_child () INHERITS (city);
CREATE TABLE bad () INHERITS (t_child);
DROP TABLE t_child;
CREATE TABLE other (people int CHECK (people > 3), CONSTRAINT city_people_check CHECK (people > 7));
CREATE TABLE bad () INHERITS (city, other);
DROP TABLE city;
DROP TABLE other;
-- ALTER TABLE goes down
ALTER TABLE city ADD COLUMN age int DEFAULT 7;
SELECT * FROM both_of;
ALTER TABLE ONLY city ADD COLUMN no int;
ALTER TABLE city RENAME COLUMN age TO years;
ALTER TABLE ONLY city RENAME COLUMN years TO age;
ALTER TABLE capital RENAME COLUMN years TO age;
ALTER TABLE capital DROP COLUMN years;
ALTER TABLE capital ALTER COLUMN years TYPE bigint;
ALTER TABLE city ALTER COLUMN years TYPE numeric(6,1);
SELECT tableoid::regclass, name, years FROM city ORDER BY name;
ALTER TABLE city ALTER COLUMN years SET DEFAULT 8;
INSERT INTO both_of (name) VALUES ('new');
SELECT * FROM both_of WHERE name = 'new';
ALTER TABLE city ADD CONSTRAINT young CHECK (years < 5);
ALTER TABLE city ADD CONSTRAINT young CHECK (years < 50);
ALTER TABLE ONLY city ADD CONSTRAINT alone CHECK (years < 60);
ALTER TABLE ONLY city ADD CONSTRAINT alone CHECK (years < 60) NO INHERIT;
ALTER TABLE capital DROP CONSTRAINT young;
ALTER TABLE ONLY city DROP CONSTRAINT young;
ALTER TABLE capital DROP CONSTRAINT young;
ALTER TABLE city ALTER COLUMN years SET NOT NULL;
ALTER TABLE capital ALTER COLUMN years DROP NOT NULL;
ALTER TABLE city ALTER COLUMN years DROP NOT NULL;
ALTER TABLE city DROP COLUMN years;
\d both_of
-- INHERIT and NO INHERIT
ALTER TABLE both_of NO INHERIT port;
\d both_of
ALTER TABLE both_of NO INHERIT port;
ALTER TABLE both_of INHERIT port;
ALTER TABLE both_of INHERIT port;
ALTER TABLE city INHERIT both_of;
CREATE TABLE late (name text, people int);
ALTER TABLE late INHERIT city;
ALTER TABLE late ALTER name SET NOT NULL;
ALTER TABLE late INHERIT city;
ALTER TABLE late ADD CONSTRAINT city_people_check CHECK (people > 1);
ALTER TABLE late INHERIT city;
ALTER TABLE late DROP CONSTRAINT city_people_check, ADD CONSTRAINT city_people_check CHECK (people > 0);
ALTER TABLE late INHERIT city;
INSERT INTO late VALUES ('late', 3);
SELECT tableoid::regclass, name FROM city ORDER BY name;
-- a view of only one, and of all
CREATE VIEW one AS SELECT name FROM ONLY city;
CREATE VIEW every AS SELECT c.name FROM city c;
SELECT pg_get_viewdef('one'), pg_get_viewdef('every');
SELECT * FROM one ORDER BY 1;
UPDATE every SET name = 'renamed' WHERE name = 'late' RETURNING *;
UPDATE one SET name = 'renamed2' WHERE name = 'renamed';
TRUNCATE ONLY city;
SELECT tableoid::regclass, name FROM city ORDER BY name;
TRUNCATE city;
SELECT count(*) FROM city;
EXPLAIN (COSTS OFF) SELECT * FROM city WHERE people = 3;
EXPLAIN (COSTS OFF) UPDATE city SET people = 1;
EXPLAIN (COSTS OFF) DELETE FROM city WHERE name = 'a';
-- statement and row triggers
CREATE FUNCTION say() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE '% % %', tg_name, tg_table_name, tg_level; RETURN COALESCE(new, old); END $$;
CREATE TRIGGER s AFTER UPDATE ON city EXECUTE FUNCTION say();
CREATE TRIGGER r AFTER UPDATE ON city FOR EACH ROW EXECUTE FUNCTION say();
CREATE TRIGGER s2 AFTER UPDATE ON port EXECUTE FUNCTION say();
INSERT INTO city VALUES ('a', 1);
INSERT INTO port VALUES ('b', 1);
UPDATE city SET people = 2;
DROP TABLE port CASCADE;
DROP TABLE capital;
SELECT name FROM city;
DROP SCHEMA cinh CASCADE;
