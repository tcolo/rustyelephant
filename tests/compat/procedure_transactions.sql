-- COMMIT and ROLLBACK in procedures and DO blocks
-- (what PostgreSQL's own plpgsql_transaction test does not show)
CREATE TABLE pt (a int, b text);
CREATE TABLE pu (a int PRIMARY KEY);

-- constants and expressions between transactions, labels, exits
DO $$
<<outer>>
DECLARE n int := 0;
BEGIN
  LOOP
    n := n + 1;
    INSERT INTO pt VALUES (n, 'loop');
    IF n % 2 = 0 THEN ROLLBACK; ELSE COMMIT; END IF;
    EXIT outer WHEN n = 5;
  END LOOP;
END $$;
SELECT * FROM pt ORDER BY a;
TRUNCATE pt;

-- an error takes back what came after the last COMMIT
CREATE PROCEDURE fails() LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO pt VALUES (1, 'kept');
  COMMIT;
  INSERT INTO pt VALUES (2, 'lost');
  PERFORM 1/0;
END $$;
CALL fails();
SELECT * FROM pt;
DO $$ BEGIN CALL fails(); EXCEPTION WHEN division_by_zero THEN RAISE NOTICE 'never'; END $$;
SELECT * FROM pt;
TRUNCATE pt;

-- the settings: SET stays, SET LOCAL does not, ROLLBACK takes both back
SET work_mem = '1MB';
DO $$
BEGIN
  SET work_mem = '2MB';
  SET LOCAL statement_timeout = '10min';
  RAISE NOTICE '% %', current_setting('work_mem'), current_setting('statement_timeout');
  COMMIT;
  RAISE NOTICE '% %', current_setting('work_mem'), current_setting('statement_timeout');
  SET work_mem = '3MB';
  ROLLBACK;
  RAISE NOTICE '% %', current_setting('work_mem'), current_setting('statement_timeout');
  PERFORM set_config('work_mem', '4MB', false), set_config('my.var', 'x', true);
  COMMIT;
  RAISE NOTICE '% [%]', current_setting('work_mem'), current_setting('my.var');
  SET work_mem = '5MB';
END $$;
SHOW work_mem;
DO $$ BEGIN SET work_mem = '6MB'; COMMIT; SET work_mem = '7MB'; PERFORM 1/0; END $$;
SHOW work_mem;
RESET work_mem;
SET TimeZone = 'UTC';
DO $$ BEGIN
  SET LOCAL TimeZone = 'Asia/Tokyo';
  RAISE NOTICE '%', timestamptz '2020-01-01 00:00Z';
  COMMIT;
  RAISE NOTICE '%', timestamptz '2020-01-01 00:00Z';
END $$;
RESET TimeZone;

-- roles
CREATE ROLE pt_role;
GRANT INSERT ON pt TO pt_role;
DO $$ BEGIN
  SET ROLE pt_role;
  INSERT INTO pt VALUES (1, current_user);
  COMMIT;
  INSERT INTO pt VALUES (2, current_user);
  RESET ROLE;
  COMMIT;
  INSERT INTO pt VALUES (3, 'reset');
  SET LOCAL ROLE pt_role;
  INSERT INTO pt VALUES (4, current_user);
  COMMIT;
  RAISE NOTICE 'role %', current_setting('role');
END $$;
SELECT * FROM pt ORDER BY a;
SELECT current_user = session_user;
TRUNCATE pt;

-- the characteristics
DO $$ BEGIN
  COMMIT;
  SET TRANSACTION READ ONLY;
  RAISE NOTICE '%', current_setting('transaction_read_only');
  COMMIT AND CHAIN;
  RAISE NOTICE '%', current_setting('transaction_read_only');
  COMMIT;
  RAISE NOTICE '%', current_setting('transaction_read_only');
  INSERT INTO pt VALUES (1);
  COMMIT;
  SET TRANSACTION READ ONLY;
  INSERT INTO pt VALUES (2);
END $$;
DO $$ BEGIN
  COMMIT;
  SET transaction_isolation = 'serializable';
  PERFORM 1;
  RAISE NOTICE '%', current_setting('transaction_isolation');
  ROLLBACK AND NO CHAIN;
  RAISE NOTICE '%', current_setting('transaction_isolation');
  SET LOCAL transaction_isolation = 'repeatable read';
  COMMIT AND CHAIN;
  RAISE NOTICE '%', current_setting('transaction_isolation');
  PERFORM count(*) FROM pt;
  SET TRANSACTION ISOLATION LEVEL READ COMMITTED;
END $$;
DO $$ BEGIN
  SET default_transaction_isolation = 'repeatable read';
  COMMIT;
  RAISE NOTICE '%', current_setting('transaction_isolation');
END $$;
RESET default_transaction_isolation;
DO $$ BEGIN SET TRANSACTION READ ONLY; INSERT INTO pt VALUES (3); END $$;
DO $$ BEGIN SET TRANSACTION DEFERRABLE; END $$;
SELECT count(*) FROM pt;
TRUNCATE pt;

-- where it is not allowed
BEGIN;
CALL fails();
ROLLBACK;
BEGIN; SAVEPOINT s; DO $$ BEGIN ROLLBACK; END $$; ROLLBACK;
SELECT 1 AS one \; DO $$ BEGIN COMMIT; END $$;
CREATE FUNCTION pf() RETURNS int LANGUAGE plpgsql AS $$ BEGIN CALL fails(); RETURN 1; END $$;
DO $$ BEGIN PERFORM pf(); END $$;
DO $$ DECLARE x int; BEGIN x := pf(); END $$;
DO $$ BEGIN EXECUTE 'CALL fails()'; END $$;
CREATE FUNCTION ptrig() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN COMMIT; RETURN new; END $$;
CREATE TRIGGER t BEFORE INSERT ON pu FOR EACH ROW EXECUTE FUNCTION ptrig();
DO $$ BEGIN INSERT INTO pu VALUES (1); END $$;
DROP TRIGGER t ON pu;
CREATE PROCEDURE psql() LANGUAGE sql AS $$ CALL fails() $$;
CALL psql();
CREATE PROCEDURE pdef() LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN CALL fails(); END $$;
DO $$ BEGIN CALL pdef(); END $$;
DO $$ BEGIN RELEASE SAVEPOINT x; END $$;
DO $$ BEGIN START TRANSACTION; END $$;
DO $$ BEGIN
  BEGIN
    BEGIN
      NULL;
    EXCEPTION WHEN OTHERS THEN NULL;
    END;
    CALL fails();
  EXCEPTION WHEN invalid_transaction_termination THEN
    RAISE NOTICE 'caught: %', SQLERRM;
  END;
  COMMIT;
  INSERT INTO pt VALUES (7, 'after');
  COMMIT;
END $$;
SELECT * FROM pt;
TRUNCATE pt;

-- things that end with the transaction
CREATE TEMP TABLE tkeep (a int);
CREATE TEMP TABLE tclear (a int) ON COMMIT DELETE ROWS;
DO $$
DECLARE n int;
BEGIN
  CREATE TEMP TABLE tdrop (a int) ON COMMIT DROP;
  INSERT INTO tkeep VALUES (1);
  INSERT INTO tclear VALUES (1);
  INSERT INTO tdrop VALUES (1);
  COMMIT;
  SELECT count(*) INTO n FROM tkeep; RAISE NOTICE 'tkeep %', n;
  SELECT count(*) INTO n FROM tclear; RAISE NOTICE 'tclear %', n;
  RAISE NOTICE 'tdrop %', to_regclass('tdrop');
  INSERT INTO tkeep VALUES (2);
  ROLLBACK;
  SELECT count(*) INTO n FROM tkeep; RAISE NOTICE 'tkeep %', n;
END $$;
DO $$ BEGIN
  PERFORM pg_advisory_xact_lock(5), pg_advisory_lock(6);
  COMMIT;
  RAISE NOTICE 'locks %', (SELECT count(*) FROM pg_locks WHERE locktype = 'advisory');
  PERFORM pg_advisory_unlock(6);
END $$;

-- objects made and undone
DO $$
BEGIN
  CREATE TABLE made (a int);
  ROLLBACK;
  RAISE NOTICE 'made: %', to_regclass('made');
  CREATE TABLE made (a int, b text DEFAULT 'd');
  COMMIT;
  INSERT INTO made (a) VALUES (1);
  ALTER TABLE made ADD COLUMN c int DEFAULT 3;
  RAISE NOTICE 'row: %', (SELECT m FROM made m);
  ROLLBACK;
  RAISE NOTICE 'rows: %', (SELECT count(*) FROM made);
  INSERT INTO made (a) VALUES (2);
  RAISE NOTICE 'row: %', (SELECT m FROM made m);
END $$;
\d made
DROP TABLE made;

-- cursors
DO $$
DECLARE c CURSOR FOR SELECT g FROM generate_series(1, 5) g; x int;
BEGIN
  OPEN c;
  FETCH c INTO x;
  RAISE NOTICE '%', x;
  COMMIT;
  FETCH c INTO x;
END $$;
DO $$
DECLARE c CURSOR (m int) FOR SELECT g FROM generate_series(1, m) g; n int;
BEGIN
  FOR r IN c(3) LOOP
    INSERT INTO pt VALUES (r.g);
    IF r.g = 2 THEN ROLLBACK; ELSE COMMIT; END IF;
    SELECT count(*) INTO n FROM pg_cursors;
    RAISE NOTICE '% cursors', n;
  END LOOP;
  FOR r IN EXECUTE 'SELECT $1 + g AS g FROM generate_series(1, 2) g' USING 10 LOOP
    INSERT INTO pt VALUES (r.g);
    COMMIT;
  END LOOP;
END $$;
SELECT count(*) FROM pg_cursors;
SELECT * FROM pt ORDER BY a;
DO $$ DECLARE r record; BEGIN FOR r IN EXECUTE 'DELETE FROM pt RETURNING a' LOOP COMMIT; END LOOP; END $$;
DO $$ DECLARE r record; BEGIN FOR r IN WITH d AS (DELETE FROM pt RETURNING a) SELECT * FROM d LOOP COMMIT; END LOOP; END $$;
DO $$ DECLARE r record; BEGIN FOR r IN DELETE FROM pt RETURNING a LOOP NULL; END LOOP; COMMIT; END $$;
SELECT count(*) FROM pt;
DO $$
DECLARE r record;
BEGIN
  FOR r IN SELECT 60 / (65 - g) AS q, g FROM generate_series(1, 70) g LOOP
    INSERT INTO pt VALUES (r.g);
  END LOOP;
END $$;
DO $$
DECLARE r record; n int := 0;
BEGIN
  FOR r IN SELECT 60 / (65 - g) AS q, g FROM generate_series(1, 70) g LOOP
    n := n + 1;
    EXIT WHEN r.g = 60;
  END LOOP;
  RAISE NOTICE 'left after %', n;
  COMMIT;
END $$;
SELECT count(*) FROM pt;
BEGIN;
DECLARE held CURSOR WITH HOLD FOR SELECT 1;
COMMIT;
DO $$ BEGIN COMMIT; ROLLBACK; END $$;
FETCH held;
CLOSE held;

-- calls in calls, with results
CREATE PROCEDURE inner_p(INOUT x int, y int DEFAULT 1) LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO pt VALUES (x, 'inner');
  COMMIT;
  x := x + y;
END $$;
CREATE PROCEDURE outer_p(n int, OUT total int, OUT note text) LANGUAGE plpgsql AS $$
DECLARE v int := 100;
BEGIN
  FOR i IN 1..n LOOP
    CALL inner_p(v, i);
    INSERT INTO pt VALUES (v, 'outer');
    ROLLBACK;
  END LOOP;
  total := v;
  note := 'done';
END $$;
CALL outer_p(3, NULL, NULL);
SELECT * FROM pt ORDER BY a, b;
TRUNCATE pt;

-- DO in a DO block, a procedure and a function
CREATE PROCEDURE do_p() LANGUAGE plpgsql AS $$ BEGIN DO 'BEGIN INSERT INTO pt VALUES (1); COMMIT; INSERT INTO pt VALUES (2); ROLLBACK; END'; END $$;
CALL do_p();
DO $$ BEGIN DO 'BEGIN CALL do_p(); END'; END $$;
CREATE FUNCTION do_f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN DO 'BEGIN INSERT INTO pt VALUES (3); END'; END $$;
SELECT do_f();
DO $$ BEGIN DO 'BEGIN PERFORM 1/0; END'; EXCEPTION WHEN division_by_zero THEN RAISE NOTICE 'caught'; END $$;
SELECT * FROM pt ORDER BY a;
DROP PROCEDURE do_p;
DROP FUNCTION do_f;
TRUNCATE pt;

-- a loop runs until the row that cannot be had
DO $$
DECLARE r record; c CURSOR FOR SELECT 1 / (g - 3) AS q FROM generate_series(1, 5) g;
BEGIN
  BEGIN
    FOR r IN SELECT 1 / (g - 3) AS q FROM generate_series(1, 5) g LOOP RAISE NOTICE '%', r.q; END LOOP;
  EXCEPTION WHEN division_by_zero THEN RAISE NOTICE 'caught';
  END;
  FOR r IN c LOOP RAISE NOTICE '%', r.q; END LOOP;
END $$;
CREATE FUNCTION ahead(n int) RETURNS void LANGUAGE plpgsql AS $$
DECLARE r record; k int := 0;
BEGIN
  FOR r IN SELECT 1 / (g - n) AS q FROM generate_series(1, 200) g LOOP k := k + 1; END LOOP;
EXCEPTION WHEN division_by_zero THEN RAISE NOTICE '% rows', k;
END $$;
SELECT ahead(3), ahead(10), ahead(11), ahead(12), ahead(60), ahead(61), ahead(150);
DROP FUNCTION ahead;

-- deferred checks and triggers run at each COMMIT
CREATE TABLE pc (a int REFERENCES pu DEFERRABLE INITIALLY DEFERRED);
CREATE FUNCTION say() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'deferred %', new.a; RETURN new; END $$;
CREATE CONSTRAINT TRIGGER s AFTER INSERT ON pu DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION say();
DO $$ BEGIN
  INSERT INTO pc VALUES (1);
  INSERT INTO pu VALUES (1);
  RAISE NOTICE 'before the first';
  COMMIT;
  RAISE NOTICE 'after the first';
  INSERT INTO pu VALUES (2);
  ROLLBACK;
  INSERT INTO pc VALUES (3);
  COMMIT;
  RAISE NOTICE 'never';
END $$;
SELECT * FROM pc;
DO $$ BEGIN INSERT INTO pu VALUES (4); COMMIT; INSERT INTO pu VALUES (5); END $$;

-- identifiers and times
DO $$
DECLARE x1 xid8; x2 xid8; t1 timestamptz; s1 timestamptz;
BEGIN
  x1 := pg_current_xact_id(); t1 := now(); s1 := statement_timestamp();
  PERFORM pg_sleep(0.002);
  COMMIT;
  x2 := pg_current_xact_id();
  RAISE NOTICE '% % % %', x2 > x1, now() > t1, statement_timestamp() = s1, pg_xact_status(x1);
  ROLLBACK;
  RAISE NOTICE '% %', pg_current_xact_id() > x2, pg_xact_status(x2);
END $$;

-- values that live over transactions
DO $$
DECLARE r record; a int[] := '{1,2}'; j jsonb; t text;
BEGIN
  SELECT 1 AS x, repeat('y', 5000) AS y INTO r;
  j := '{"a": 1}';
  COMMIT;
  a := a || 3;
  j := j || '{"b": 2}';
  ROLLBACK;
  RAISE NOTICE '% % % %', r.x, length(r.y), a, j;
END $$;

DROP TABLE pc, pu, pt;
DROP PROCEDURE fails, psql, pdef, inner_p, outer_p;
DROP FUNCTION pf, ptrig, say;
DROP ROLE pt_role;
