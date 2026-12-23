CREATE TABLE a(i int PRIMARY KEY); CREATE TABLE b(i int); CREATE VIEW v AS SELECT a.i FROM a JOIN b USING (i); CREATE VIEW vv AS SELECT * FROM v WHERE i IN (SELECT i FROM b); CREATE SEQUENCE s; CREATE INDEX bi ON b(i);
-- LOCK TABLE
LOCK a; LOCK TABLE a IN SHARE MODE;
BEGIN; LOCK a; LOCK TABLE ONLY a, b * IN ACCESS SHARE MODE; LOCK TABLE ONLY (b) IN ROW SHARE MODE NOWAIT; LOCK b IN ROW EXCLUSIVE MODE; LOCK b IN SHARE UPDATE EXCLUSIVE MODE; LOCK b IN SHARE MODE; LOCK b IN SHARE ROW EXCLUSIVE MODE; LOCK b IN EXCLUSIVE MODE; LOCK b IN ACCESS EXCLUSIVE MODE;
SELECT relation::regclass, mode, granted, locktype, objid FROM pg_locks WHERE relation IN ('a'::regclass, 'b'::regclass) ORDER BY 1, 2; COMMIT;
BEGIN; LOCK vv IN SHARE MODE; SELECT relation::regclass::text, mode FROM pg_locks WHERE locktype = 'relation' AND relation > 16000 ORDER BY 1, 2; ROLLBACK; SELECT count(*) FROM pg_locks WHERE relation > 16000;
BEGIN; LOCK s; ROLLBACK; BEGIN; LOCK bi; ROLLBACK; BEGIN; LOCK nosuch; ROLLBACK; BEGIN; LOCK a IN FOO MODE; ROLLBACK; BEGIN; LOCK a IN SHARE EXCLUSIVE MODE; ROLLBACK; BEGIN; LOCK a IN SHARE; ROLLBACK; BEGIN READ ONLY; LOCK a IN ACCESS EXCLUSIVE MODE; ROLLBACK; BEGIN; LOCK pg_class IN ACCESS SHARE MODE; ROLLBACK;
-- the locks statements take
CREATE FUNCTION locks() RETURNS TABLE(r text, m text) LANGUAGE sql AS $$ SELECT relation::regclass::text, mode FROM pg_locks WHERE locktype = 'relation' AND relation IN ('a'::regclass, 'b'::regclass, 'v'::regclass) AND pid = pg_backend_pid() ORDER BY 1, 2 $$;
BEGIN; SELECT * FROM a; SELECT * FROM locks(); INSERT INTO b VALUES (1); SELECT * FROM locks(); ROLLBACK;
BEGIN; SELECT * FROM v; SELECT * FROM locks(); ROLLBACK; BEGIN; SELECT * FROM a, b FOR UPDATE OF a; SELECT * FROM locks(); ROLLBACK;
BEGIN; UPDATE a SET i = 2 WHERE i IN (SELECT i FROM b); SELECT * FROM locks(); ROLLBACK; BEGIN; DELETE FROM a WHERE false; SELECT * FROM locks(); ROLLBACK;
BEGIN; CREATE INDEX ON b(i); SELECT * FROM locks(); ROLLBACK; BEGIN; TRUNCATE b; SELECT * FROM locks() WHERE m <> 'ShareLock'; ROLLBACK; BEGIN; ALTER TABLE a ADD COLUMN z int; SELECT * FROM locks() WHERE m = 'AccessExclusiveLock'; ROLLBACK;
BEGIN; LOCK a IN SHARE MODE; SAVEPOINT x; LOCK a; LOCK b; SELECT * FROM locks(); ROLLBACK TO x; SELECT * FROM locks(); COMMIT; SELECT * FROM locks();
BEGIN; EXPLAIN (COSTS OFF) SELECT * FROM a; SELECT * FROM locks(); ROLLBACK; BEGIN; WITH x AS (INSERT INTO b VALUES (3) RETURNING i), a AS (SELECT 1) SELECT * FROM x, a; SELECT * FROM locks(); ROLLBACK;
DO $$ BEGIN LOCK TABLE a IN SHARE MODE; PERFORM 1; RAISE NOTICE '%', (SELECT array_agg(m) FROM locks()); END $$;
-- advisory locks
SELECT pg_advisory_lock(1); SELECT pg_advisory_lock(1), pg_try_advisory_lock(1), pg_advisory_lock_shared(1, 2), pg_try_advisory_lock_shared(-5), pg_advisory_lock(-1, 7);
CREATE VIEW al AS SELECT classid, objid, objsubid, mode, granted FROM pg_locks WHERE locktype = 'advisory' ORDER BY 1, 2, 3, 4; SELECT * FROM al;
SELECT pg_advisory_unlock(1); SELECT pg_advisory_unlock(1), pg_advisory_unlock(1); SELECT pg_advisory_unlock(1); SELECT pg_advisory_unlock_shared(1, 2), pg_advisory_unlock(1, 2); SELECT * FROM al; SELECT pg_advisory_unlock_all(); SELECT * FROM al;
BEGIN; SELECT pg_advisory_xact_lock(10), pg_try_advisory_xact_lock_shared(11, 1), pg_advisory_lock(12); SELECT * FROM al; SELECT pg_advisory_unlock(10); ROLLBACK; SELECT * FROM al; SELECT pg_advisory_unlock_all();
BEGIN; SELECT pg_advisory_xact_lock(1); SAVEPOINT x; SELECT pg_advisory_xact_lock(2), pg_advisory_lock(3); ROLLBACK TO x; SELECT * FROM al; COMMIT; SELECT pg_advisory_unlock(3); SELECT * FROM al;
SELECT pg_advisory_lock(NULL), pg_try_advisory_lock(NULL, 1); SELECT pg_advisory_lock('x'); INSERT INTO b SELECT generate_series(1, 3); SELECT count(pg_advisory_lock(i)) FROM b; SELECT * FROM al; SELECT i, pg_advisory_unlock(i) FROM b ORDER BY i; SELECT pg_advisory_lock(5); DISCARD ALL; SELECT * FROM al;
SELECT pg_blocking_pids(pg_backend_pid());
-- timeouts and SET LOCAL
SHOW lock_timeout; SHOW statement_timeout; SHOW deadlock_timeout; SET lock_timeout = 1500; SHOW lock_timeout; SET lock_timeout = '2min'; SHOW lock_timeout; SET lock_timeout TO '90s'; SHOW lock_timeout; SET lock_timeout = '1.5s'; SHOW lock_timeout; SET lock_timeout = 'abc'; SET lock_timeout = '5 parsec'; SET lock_timeout = -1; SET deadlock_timeout = 0; SET lock_timeout = '2h'; SHOW lock_timeout; SELECT current_setting('lock_timeout'); RESET lock_timeout; SHOW lock_timeout;
SET LOCAL lock_timeout = '1s'; SHOW lock_timeout; BEGIN; SET LOCAL lock_timeout = '1s'; SHOW lock_timeout; COMMIT; SHOW lock_timeout; BEGIN; SET lock_timeout = '3s'; SET LOCAL lock_timeout = '1s'; SHOW lock_timeout; COMMIT; SHOW lock_timeout; BEGIN; SET lock_timeout = '5s'; ROLLBACK; SHOW lock_timeout;
BEGIN; SET LOCAL lock_timeout = '1s'; SAVEPOINT x; SET LOCAL lock_timeout = '2s'; SET statement_timeout = '7s'; ROLLBACK TO x; SHOW lock_timeout; SHOW statement_timeout; SET lock_timeout = '4s'; COMMIT; SHOW lock_timeout; BEGIN; SET LOCAL timezone = 'UTC'; SHOW timezone; SELECT '2026-01-01 00:00+00'::timestamptz; COMMIT; SHOW timezone; SELECT '2026-01-01 00:00+00'::timestamptz;
BEGIN; SELECT set_config('lock_timeout', '9s', true); SHOW lock_timeout; COMMIT; SHOW lock_timeout; SELECT set_config('lock_timeout', '8s', false); SHOW lock_timeout; SELECT set_config('lock_timeout', '7s', true); SHOW lock_timeout; BEGIN; SET lock_timeout = '6s'; SELECT 1/0; COMMIT; SHOW lock_timeout; BEGIN; SET LOCAL lock_timeout TO DEFAULT; SHOW lock_timeout; RESET lock_timeout; COMMIT; SHOW lock_timeout;
SET statement_timeout = 100; SELECT pg_sleep(3); SELECT 1; SELECT count(*) FROM generate_series(1, 100000000) x WHERE x < 0; RESET statement_timeout; SELECT pg_sleep(0.15);
BEGIN; SET LOCAL statement_timeout = '50ms'; SELECT pg_sleep(1); ROLLBACK; SHOW statement_timeout; SET timezone = 'Europe/Madrid';
DROP FUNCTION locks; DROP VIEW al, vv, v; DROP TABLE a, b; DROP SEQUENCE s;
