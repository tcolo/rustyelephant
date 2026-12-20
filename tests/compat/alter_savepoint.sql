-- ALTER TABLE, ALTER INDEX and savepoints
CREATE TABLE al (id serial PRIMARY KEY, name text, qty int);
INSERT INTO al (name, qty) VALUES ('a', 1), ('b', 2), ('c', NULL);
ALTER TABLE al ADD COLUMN price numeric(8,2) DEFAULT 9.99;
ALTER TABLE al ADD COLUMN note varchar(20);
ALTER TABLE al ADD COLUMN created date DEFAULT '2024-01-01' NOT NULL;
SELECT * FROM al ORDER BY id;
\d al
ALTER TABLE al ADD COLUMN name text;
ALTER TABLE al ADD COLUMN IF NOT EXISTS name text;
ALTER TABLE al ADD COLUMN must int NOT NULL;
ALTER TABLE al ADD COLUMN seq2 serial;
SELECT id, seq2 FROM al ORDER BY id;
ALTER TABLE al DROP COLUMN seq2;
-- types
ALTER TABLE al ALTER COLUMN qty TYPE bigint;
ALTER TABLE al ALTER qty SET DATA TYPE numeric(10,1);
SELECT id, qty, pg_typeof(qty) FROM al ORDER BY id;
ALTER TABLE al ALTER COLUMN name TYPE int;
ALTER TABLE al ALTER COLUMN name TYPE varchar(1);
ALTER TABLE al ALTER COLUMN note TYPE varchar(2);
INSERT INTO al (name, note) VALUES ('dd', 'xyz');
ALTER TABLE al ALTER COLUMN name TYPE text;
ALTER TABLE al ALTER COLUMN qty TYPE int USING coalesce(qty, 0)::int * 10;
SELECT id, name, qty FROM al ORDER BY id;
ALTER TABLE al ALTER COLUMN name TYPE int USING length(name);
ALTER TABLE al ALTER COLUMN created TYPE int;
ALTER TABLE al ALTER COLUMN price TYPE text;
ALTER TABLE al ALTER COLUMN qty TYPE text USING 'x';
ALTER TABLE al ALTER COLUMN qty TYPE int USING qty::int;
-- defaults and not null
ALTER TABLE al ALTER COLUMN note SET DEFAULT 'n/a';
ALTER TABLE al ALTER COLUMN price DROP DEFAULT;
INSERT INTO al (name) VALUES (9);
SELECT id, name, price, note FROM al ORDER BY id;
ALTER TABLE al ALTER COLUMN note SET DEFAULT 1 + 1;
ALTER TABLE al ALTER COLUMN price SET DEFAULT 'abc';
ALTER TABLE al ALTER COLUMN qty SET NOT NULL;
UPDATE al SET qty = 0 WHERE qty IS NULL;
ALTER TABLE al ALTER COLUMN qty SET NOT NULL;
INSERT INTO al (name, qty) VALUES (1, NULL);
ALTER TABLE al ALTER COLUMN qty DROP NOT NULL;
ALTER TABLE al ALTER COLUMN id DROP NOT NULL;
ALTER TABLE al ALTER COLUMN nope SET NOT NULL;
\d al
-- drop column
ALTER TABLE al DROP COLUMN note;
ALTER TABLE al DROP COLUMN note;
ALTER TABLE al DROP COLUMN IF EXISTS note;
ALTER TABLE al DROP name, DROP COLUMN created;
SELECT * FROM al ORDER BY id;
INSERT INTO al (qty) VALUES (5) RETURNING *;
-- constraints
ALTER TABLE al ADD CONSTRAINT al_qty_uq UNIQUE (qty);
UPDATE al SET qty = id * 100;
ALTER TABLE al ADD CONSTRAINT al_qty_uq UNIQUE (qty);
INSERT INTO al (qty) VALUES (100);
ALTER TABLE al ADD UNIQUE (price, qty);
ALTER TABLE al ADD PRIMARY KEY (qty);
\d al
ALTER TABLE al DROP CONSTRAINT al_qty_uq;
ALTER TABLE al DROP CONSTRAINT al_qty_uq;
ALTER TABLE al DROP CONSTRAINT IF EXISTS al_qty_uq;
ALTER TABLE al DROP CONSTRAINT al_pkey;
\d al
INSERT INTO al (id, qty) VALUES (1, 1);
SELECT id, qty FROM al ORDER BY id, qty;
ALTER TABLE al ADD PRIMARY KEY (id);
DELETE FROM al WHERE qty = 1;
ALTER TABLE al ADD CONSTRAINT al_pk PRIMARY KEY (id, qty);
\d al
SELECT * FROM al WHERE id = 2 AND qty = 200;
-- renames
CREATE INDEX al_price ON al (price);
ALTER TABLE al RENAME COLUMN price TO cost;
ALTER TABLE al RENAME qty TO amount;
ALTER TABLE al RENAME COLUMN nope TO x;
ALTER TABLE al RENAME COLUMN cost TO amount;
ALTER TABLE al RENAME CONSTRAINT al_pk TO al_primary;
ALTER TABLE al RENAME CONSTRAINT nope TO x;
ALTER INDEX al_price RENAME TO al_cost_idx;
ALTER INDEX al_primary RENAME TO al_pk2;
ALTER INDEX nope RENAME TO x;
ALTER INDEX IF EXISTS nope RENAME TO x;
ALTER TABLE al RENAME TO al2;
\d al2
SELECT * FROM al2 WHERE amount = 300;
ALTER TABLE al RENAME TO al3;
ALTER TABLE IF EXISTS al ADD COLUMN z int;
CREATE TABLE other (x int);
ALTER TABLE al2 RENAME TO other;
ALTER TABLE al2 ADD CONSTRAINT other UNIQUE (cost);
DROP TABLE other;
-- table without a primary key
CREATE TABLE nk (a int, b text);
INSERT INTO nk VALUES (1, 'x'), (2, 'y'), (2, 'z');
ALTER TABLE nk ADD COLUMN c int DEFAULT 7;
ALTER TABLE nk ADD PRIMARY KEY (a);
DELETE FROM nk WHERE b = 'z';
ALTER TABLE nk ADD PRIMARY KEY (a);
ALTER TABLE nk ALTER COLUMN a TYPE bigint;
SELECT * FROM nk ORDER BY a;
\d nk
DROP TABLE nk;
-- information_schema and catalogs after ALTER
SELECT column_name, data_type, column_default, is_nullable FROM information_schema.columns WHERE table_name = 'al2' ORDER BY ordinal_position;
SELECT conname, contype, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'al2'::regclass ORDER BY 1;
-- NOT NULL constraints are named catalog objects (PostgreSQL 18+)
CREATE TABLE nn (id int PRIMARY KEY, a text NOT NULL, b int, c int CONSTRAINT c_must NOT NULL);
SELECT conname, contype, pg_get_constraintdef(oid), conkey, connoinherit, conislocal, convalidated, conenforced FROM pg_constraint WHERE conrelid = 'nn'::regclass ORDER BY 1;
ALTER TABLE nn RENAME COLUMN a TO aa;
ALTER TABLE nn ALTER COLUMN b SET NOT NULL;
ALTER TABLE nn ADD CONSTRAINT my_nn NOT NULL b;
ALTER TABLE nn ADD CONSTRAINT my_nn NOT NULL aa;
ALTER TABLE nn DROP CONSTRAINT nn_aa_not_null;
ALTER TABLE nn DROP CONSTRAINT nn_a_not_null;
ALTER TABLE nn DROP CONSTRAINT nn_id_not_null;
ALTER TABLE nn RENAME TO nn2;
SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'nn2'::regclass AND contype = 'n' ORDER BY 1;
INSERT INTO nn2 VALUES (1, NULL, 2, 3);
ALTER TABLE nn2 ADD CONSTRAINT aa_nn NOT NULL aa;
ALTER TABLE nn2 ADD CONSTRAINT aa_nn NOT NULL aa;
UPDATE nn2 SET aa = 'x';
ALTER TABLE nn2 ADD CONSTRAINT aa_nn NOT NULL aa;
ALTER TABLE nn2 ALTER COLUMN c DROP NOT NULL;
SELECT conname FROM pg_constraint WHERE conrelid = 'nn2'::regclass AND contype = 'n' ORDER BY 1;
SELECT constraint_name, constraint_type FROM information_schema.table_constraints WHERE table_name = 'nn2' ORDER BY 1;
\d nn2
DROP TABLE nn2;
-- savepoints
BEGIN;
INSERT INTO al2 (amount) VALUES (1000);
SAVEPOINT s1;
INSERT INTO al2 (amount) VALUES (2000);
SAVEPOINT s2;
ALTER TABLE al2 ADD COLUMN extra int DEFAULT 1;
SELECT count(*), sum(extra) FROM al2;
ROLLBACK TO s2;
SELECT count(*) FROM al2 WHERE amount >= 1000;
SELECT extra FROM al2;
ROLLBACK TO s2;
INSERT INTO al2 (amount) VALUES (1000);
SELECT 1;
ROLLBACK TO SAVEPOINT s1;
SELECT amount FROM al2 WHERE amount >= 1000 ORDER BY 1;
RELEASE s1;
ROLLBACK TO s1;
ROLLBACK;
SELECT amount FROM al2 WHERE amount >= 1000;
SAVEPOINT nope;
RELEASE nope;
ROLLBACK TO nope;
BEGIN;
SAVEPOINT a;
SAVEPOINT b;
RELEASE a;
ROLLBACK TO b;
COMMIT;
BEGIN;
SAVEPOINT a;
SELECT 1/0;
SAVEPOINT b;
RELEASE a;
ROLLBACK TO a;
SAVEPOINT a;
SELECT 2;
COMMIT;
DROP TABLE al2;
