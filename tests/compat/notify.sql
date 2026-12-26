-- LISTEN, NOTIFY and UNLISTEN. What the clients get is in
-- tests/driver/notify_check.py: psql shows it with the sender's process id
\set SHOW_CONTEXT never
NOTIFY n1;
NOTIFY n1, 'text';
NOTIFY "Mixed Case", '';
NOTIFY n1, E'a\tb';
NOTIFY;
NOTIFY n1, text;
NOTIFY n1 'text';
NOTIFY a.b;
LISTEN;
LISTEN *;
UNLISTEN;
UNLISTEN *;
UNLISTEN never_listened;
SELECT pg_notify('n1', 'a'), pg_notify('n1', NULL), pg_notify('n1', '') IS NULL;
SELECT pg_notify('', 'a');
\echo :LAST_ERROR_SQLSTATE
SELECT pg_notify(NULL, 'a');
SELECT pg_notify(repeat('c', 63), 'a');
SELECT pg_notify(repeat('c', 64), 'a');
SELECT pg_notify(repeat('é', 32), 'a');
SELECT pg_notify('n1', repeat('p', 7999));
SELECT pg_notify('n1', repeat('p', 8000));
SELECT pg_typeof(pg_notify('n1', 'a'));

-- which channels
LISTEN l1;
LISTEN l1;
SELECT pg_listening_channels();
SELECT * FROM pg_listening_channels() AS c ORDER BY c;
LISTEN "L 2";
SELECT count(*) FROM pg_listening_channels();
UNLISTEN l1;
SELECT pg_listening_channels();
LISTEN a_name_that_is_much_longer_than_the_sixty_three_bytes_that_a_name_can_have;
SELECT c FROM pg_listening_channels() AS c ORDER BY c;
UNLISTEN *;
SELECT pg_listening_channels();
SELECT pg_notification_queue_usage();

-- they do their work at the commit
BEGIN;
LISTEN b1;
SELECT pg_listening_channels();
COMMIT;
SELECT pg_listening_channels();
BEGIN;
UNLISTEN b1;
LISTEN b2;
SELECT pg_listening_channels();
ROLLBACK;
SELECT pg_listening_channels();
BEGIN;
SAVEPOINT s;
LISTEN b3;
ROLLBACK TO s;
LISTEN b4;
SAVEPOINT s2;
UNLISTEN *;
LISTEN b5;
RELEASE s2;
SELECT pg_listening_channels();
COMMIT;
SELECT pg_listening_channels();
BEGIN;
LISTEN b6;
UNLISTEN b6;
LISTEN b7;
UNLISTEN *;
LISTEN b8;
COMMIT;
SELECT pg_listening_channels();
BEGIN;
LISTEN b9;
SELECT 1 / 0;
LISTEN b10;
COMMIT;
SELECT pg_listening_channels();
DISCARD ALL;
SELECT pg_listening_channels();

-- a read-only transaction may; the isolation level can still be changed
BEGIN READ ONLY;
NOTIFY n1;
LISTEN r1;
UNLISTEN r1;
SELECT pg_notify('n1', 'a');
COMMIT;
BEGIN;
NOTIFY n1;
LISTEN r1;
SET TRANSACTION ISOLATION LEVEL SERIALIZABLE;
SHOW transaction_isolation;
ROLLBACK;

-- in functions
CREATE FUNCTION nf_sql(text) RETURNS void LANGUAGE sql AS $$ NOTIFY n1; LISTEN f1; SELECT pg_notify('n1', $1) $$;
SELECT nf_sql('x');
SELECT pg_listening_channels();
CREATE FUNCTION nf_pl(c text) RETURNS text LANGUAGE plpgsql AS $$
BEGIN
  NOTIFY n1, 'from PL';
  LISTEN f2;
  UNLISTEN f1;
  PERFORM pg_notify('n1', c);
  EXECUTE 'LISTEN ' || quote_ident(c);
  BEGIN
    LISTEN f3;
    RAISE division_by_zero;
  EXCEPTION WHEN division_by_zero THEN
    NULL;
  END;
  RETURN 'done';
END $$;
SELECT nf_pl('Some Channel');
SELECT c FROM pg_listening_channels() AS c ORDER BY c;
CREATE FUNCTION nf_stable() RETURNS void STABLE LANGUAGE plpgsql AS $$ BEGIN NOTIFY n1; END $$;
SELECT nf_stable();
CREATE FUNCTION nf_atomic() RETURNS void LANGUAGE sql BEGIN ATOMIC NOTIFY n1; END;
CREATE PROCEDURE np() LANGUAGE plpgsql AS $$
BEGIN
  LISTEN p1;
END $$;
UNLISTEN *;
CALL np();
SELECT pg_listening_channels();
UNLISTEN *;
DO $$ BEGIN NOTIFY n1; END $$;
PREPARE np1 AS NOTIFY n1;
PREPARE np1 AS LISTEN n1;
PREPARE np1 AS (SELECT 1);
DEALLOCATE np1;
PREPARE np2 AS SELECT pg_notify('n1', $1);
EXECUTE np2('x');
DEALLOCATE np2;

-- as the action of a rule
CREATE TABLE nt (a int);
CREATE RULE nr AS ON INSERT TO nt DO ALSO NOTIFY n1, 'inserted';
CREATE RULE nr2 AS ON DELETE TO nt DO INSTEAD (NOTIFY n1; NOTIFY "N 2"; DELETE FROM nt WHERE a = old.a + 1);
INSERT INTO nt VALUES (1), (2) RETURNING a;
INSERT INTO nt SELECT 3;
DELETE FROM nt WHERE a = 1;
SELECT * FROM nt ORDER BY a;
EXPLAIN (COSTS OFF) INSERT INTO nt VALUES (1);
EXPLAIN (COSTS OFF) DELETE FROM nt WHERE a = 1;
EXPLAIN (COSTS OFF, FORMAT json) INSERT INTO nt VALUES (1);
EXPLAIN (COSTS OFF, FORMAT xml) DELETE FROM nt WHERE a = 1;
EXPLAIN (COSTS OFF, FORMAT yaml) INSERT INTO nt VALUES (1);

-- in a security-restricted operation
CREATE FUNCTION nf_l() RETURNS int LANGUAGE plpgsql AS $$ BEGIN LISTEN m1; RETURN 1; END $$;
CREATE FUNCTION nf_u() RETURNS int LANGUAGE plpgsql AS $$ BEGIN UNLISTEN m1; RETURN 1; END $$;
CREATE FUNCTION nf_n() RETURNS int LANGUAGE plpgsql AS $$ BEGIN NOTIFY m1; RETURN 1; END $$;
CREATE MATERIALIZED VIEW nm AS SELECT nf_l();
CREATE MATERIALIZED VIEW nm AS SELECT nf_u();
CREATE MATERIALIZED VIEW nm AS SELECT nf_n();

DROP MATERIALIZED VIEW nm;
DROP TABLE nt;
DROP FUNCTION nf_sql(text), nf_pl(text), nf_stable(), nf_l(), nf_u(), nf_n();
DROP PROCEDURE np();
