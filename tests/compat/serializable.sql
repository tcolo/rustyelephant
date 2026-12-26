-- SERIALIZABLE: what one session can see of it (tests/driver/serializable_check.py
-- has the rest, and PostgreSQL's isolation tests)
SELECT true, false, 't'::bool, CASE WHEN true THEN 1 ELSE 2 END;
CREATE TABLE ser (id int PRIMARY KEY, v int, w text);
CREATE INDEX ser_v ON ser (v);
INSERT INTO ser SELECT g, g % 10, 'w' || g FROM generate_series(1, 100) g;
ANALYZE ser;
SHOW transaction_isolation;
BEGIN ISOLATION LEVEL SERIALIZABLE;
SHOW transaction_isolation;
SHOW transaction_read_only;
SHOW transaction_deferrable;
SELECT count(*) FROM ser;
SELECT relation::regclass, locktype, mode, granted, fastpath FROM pg_locks WHERE mode = 'SIReadLock' ORDER BY 1, 2;
INSERT INTO ser VALUES (101, 1, 'x');
UPDATE ser SET v = 11 WHERE id = 5;
DELETE FROM ser WHERE id = 6;
COMMIT;
SELECT count(*), sum(v) FROM ser;
-- a level can only be set first
BEGIN;
SELECT 1;
SET TRANSACTION ISOLATION LEVEL SERIALIZABLE;
ROLLBACK;
BEGIN;
SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY, DEFERRABLE;
SHOW transaction_isolation;
SHOW transaction_deferrable;
SELECT count(*) FROM ser;
INSERT INTO ser VALUES (1000, 1, 'x');
ROLLBACK;
-- READ ONLY DEFERRABLE has a safe snapshot at once when nobody writes: no locks
BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE;
SELECT sum(v) FROM ser;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
COMMIT;
BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY;
SELECT sum(v) FROM ser WHERE id < 50;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
SET TRANSACTION READ WRITE;
COMMIT;
-- the key of a row, and a key without one
BEGIN ISOLATION LEVEL SERIALIZABLE;
SET LOCAL enable_seqscan = off;
SET LOCAL enable_bitmapscan = off;
SELECT v FROM ser WHERE id = 7;
SELECT count(*) > 0 FROM pg_locks WHERE mode = 'SIReadLock';
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock' AND locktype = 'relation';
COMMIT;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
-- system tables are not tracked
BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT count(*) > 0 FROM pg_class;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
COMMIT;
-- nor are temporary tables, and tables that the transaction has made
BEGIN ISOLATION LEVEL SERIALIZABLE;
CREATE TEMP TABLE ser_tmp (a int);
INSERT INTO ser_tmp VALUES (1), (2);
SELECT count(*) FROM ser_tmp;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
COMMIT;
BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT count(*) FROM ser_tmp;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
COMMIT;
-- a materialized view
CREATE MATERIALIZED VIEW ser_mv AS SELECT v, count(*) AS n FROM ser GROUP BY v;
BEGIN ISOLATION LEVEL SERIALIZABLE;
SELECT count(*) FROM ser_mv;
SELECT count(*) FROM pg_locks WHERE mode = 'SIReadLock';
REFRESH MATERIALIZED VIEW ser_mv;
COMMIT;
-- imported snapshots
BEGIN ISOLATION LEVEL SERIALIZABLE;
SET TRANSACTION SNAPSHOT 'nonsense';
ROLLBACK;
BEGIN ISOLATION LEVEL SERIALIZABLE;
SET TRANSACTION SNAPSHOT '00000003-0000001B-1';
ROLLBACK;
BEGIN ISOLATION LEVEL READ COMMITTED;
SET TRANSACTION SNAPSHOT '00000003-0000001B-1';
ROLLBACK;
-- as a default, and for statements on their own
SET default_transaction_isolation = 'serializable';
SHOW transaction_isolation;
UPDATE ser SET v = v + 1 WHERE id = 1 RETURNING v;
SELECT count(*) FROM ser WHERE v = 2;
BEGIN;
SHOW transaction_isolation;
SELECT count(*) FROM ser;
SAVEPOINT a;
SELECT count(*) FROM ser WHERE id > 10;
INSERT INTO ser VALUES (1, 1, 'again');
ROLLBACK TO a;
INSERT INTO ser VALUES (201, 1, 'y') ON CONFLICT (id) DO UPDATE SET v = 0 RETURNING *;
INSERT INTO ser VALUES (201, 1, 'y') ON CONFLICT (id) DO UPDATE SET v = 0 WHERE ser.v > 5 RETURNING *;
COMMIT;
DO $$
BEGIN
  UPDATE ser SET v = 0 WHERE id = 201;
  COMMIT;
  RAISE NOTICE 'level %', current_setting('transaction_isolation');
  UPDATE ser SET v = 3 WHERE id = 201;
END $$;
SELECT v FROM ser WHERE id = 201;
SET default_transaction_read_only = on;
SET default_transaction_deferrable = on;
SELECT count(*) FROM ser;
SHOW transaction_deferrable;
RESET default_transaction_read_only;
RESET default_transaction_deferrable;
-- DDL
BEGIN;
SELECT count(*) FROM ser WHERE v = 1;
ALTER TABLE ser ADD COLUMN z int DEFAULT 1;
SELECT count(*), sum(z) FROM ser;
TRUNCATE ser;
SELECT count(*) FROM ser;
COMMIT;
DROP INDEX ser_v;
RESET default_transaction_isolation;
DROP MATERIALIZED VIEW ser_mv;
DROP TABLE ser, ser_tmp;
