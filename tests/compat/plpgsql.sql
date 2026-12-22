-- PL/pgSQL: functions, procedures, DO
CREATE FUNCTION f1(a int, b int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE
  c int := a * 2;
  d text;
BEGIN
  c := c + b;
  IF c > 10 THEN
    d := 'big';
  ELSIF c > 5 THEN
    d := 'mid';
  ELSE
    d := 'small';
  END IF;
  RAISE NOTICE 'c is % and d is %, 100%%', c, d;
  RETURN c;
END;
$$;
SELECT f1(1, 2), f1(3, 1), f1(5, 5);
SELECT f1(NULL, 1);
CREATE TABLE t(id int PRIMARY KEY, v text, n numeric(6,2));
INSERT INTO t SELECT i, 'v' || i, i * 1.5 FROM generate_series(1, 5) i;
CREATE FUNCTION loops(m int) RETURNS SETOF text LANGUAGE plpgsql AS $$
DECLARE r record; i int; s int := 0; arr int[] := ARRAY[3,1,2]; x int;
BEGIN
  FOR i IN 1..m LOOP RETURN NEXT 'i' || i; END LOOP;
  FOR i IN REVERSE m..1 BY 2 LOOP RETURN NEXT 'r' || i; END LOOP;
  FOR r IN SELECT * FROM t WHERE id <= m ORDER BY id LOOP
    RETURN NEXT r.v || ':' || r.n;
  END LOOP;
  WHILE s < 3 LOOP s := s + 1; CONTINUE WHEN s = 2; RETURN NEXT 'w' || s; END LOOP;
  <<outer>>
  LOOP
    s := s + 1;
    FOREACH x IN ARRAY arr LOOP
      EXIT outer WHEN s * x > 11;
      RETURN NEXT 'a' || x || '-' || s;
    END LOOP;
  END LOOP;
  RETURN QUERY SELECT v FROM t WHERE id > 4;
  RETURN QUERY EXECUTE 'SELECT v || $1 FROM t WHERE id = $2' USING '!', 1;
  RETURN;
END $$;
SELECT * FROM loops(3);
CREATE FUNCTION ins(p_id int, p_v text) RETURNS t LANGUAGE plpgsql AS $$
DECLARE r t%ROWTYPE; k t.id%TYPE; cnt int;
BEGIN
  INSERT INTO t VALUES (p_id, p_v, 0) RETURNING * INTO r;
  GET DIAGNOSTICS cnt = ROW_COUNT;
  k := r.id;
  RAISE NOTICE 'inserted % %, found %, count %', k, r, FOUND, cnt;
  UPDATE t SET n = 9 WHERE id = k;
  SELECT * INTO r FROM t WHERE id = k;
  r.v := upper(r.v);
  RETURN r;
END $$;
SELECT * FROM ins(6, 'six');
SELECT ins(7, 'seven');
SELECT ins(7, 'seven');
CREATE FUNCTION trap(a int, b int) RETURNS text LANGUAGE plpgsql AS $$
DECLARE s text; m text; c text;
BEGIN
  INSERT INTO t VALUES (100, 'x', 1);
  BEGIN
    INSERT INTO t VALUES (101, 'y', 1);
    RETURN (a / b)::text;
  EXCEPTION
    WHEN division_by_zero THEN
      GET STACKED DIAGNOSTICS s = RETURNED_SQLSTATE, m = MESSAGE_TEXT, c = PG_EXCEPTION_CONTEXT;
      RAISE NOTICE 'caught % % [%]', SQLSTATE, SQLERRM, c;
      RETURN s || m;
    WHEN OTHERS THEN
      RETURN 'other ' || SQLERRM;
  END;
END $$;
SELECT trap(1, 0);
SELECT id FROM t WHERE id >= 100;
DELETE FROM t WHERE id >= 100;
SELECT trap(6, 2);
SELECT id FROM t WHERE id >= 100 ORDER BY 1;
CREATE FUNCTION err1() RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'bad thing %', 42 USING DETAIL = 'the detail', HINT = 'a hint', ERRCODE = 'unique_violation';
END $$;
SELECT err1();
\set VERBOSITY verbose
\set VERBOSITY default
CREATE FUNCTION err2(x int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE y int;
BEGIN
  y := 10 / x;
  y := nofunc(x);
  RETURN y;
END $$;
SELECT err2(0);
SELECT err2(1);
CREATE FUNCTION err3() RETURNS int LANGUAGE plpgsql AS $$
DECLARE y int;
BEGIN
  SELECT nocol INTO y FROM t;
  RETURN y;
END $$;
SELECT err3();
CREATE FUNCTION err4() RETURNS int LANGUAGE plpgsql AS $$
BEGIN
  PERFORM err3();
END $$;
SELECT err4();
CREATE FUNCTION noret() RETURNS int LANGUAGE plpgsql AS $$ BEGIN NULL; END $$;
SELECT noret();
CREATE FUNCTION amb(id int) RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN (SELECT v FROM t WHERE id = 1); END $$;
SELECT amb(1);
CREATE FUNCTION amb2(id int) RETURNS text LANGUAGE plpgsql AS $$ BEGIN RETURN (SELECT t.v FROM t WHERE t.id = amb2.id); END $$;
SELECT amb2(2);
CREATE FUNCTION amb3(id int) RETURNS text LANGUAGE plpgsql AS $$ #variable_conflict use_variable
BEGIN RETURN (SELECT v FROM t WHERE t.id = id); END $$;
SELECT amb3(3);
CREATE FUNCTION outs(a int, OUT b int, OUT c text) LANGUAGE plpgsql AS $$ BEGIN b := a + 1; c := 'c' || a; END $$;
SELECT outs(1);
SELECT * FROM outs(2);
CREATE FUNCTION tabf(n int) RETURNS TABLE(x int, y text) LANGUAGE plpgsql AS $$ BEGIN FOR x IN 1..n LOOP y := 'y' || x; RETURN NEXT; END LOOP; END $$;
SELECT * FROM tabf(2);
CREATE FUNCTION tabf2(n int) RETURNS TABLE(x int, y text) LANGUAGE plpgsql AS $$ DECLARE i int; BEGIN FOR i IN 1..n LOOP x := i; y := 'y' || x; RETURN NEXT; END LOOP; END $$;
SELECT * FROM tabf2(2);
CREATE PROCEDURE pr(a int, INOUT b int) LANGUAGE plpgsql AS $$ BEGIN b := a + b; END $$;
CALL pr(1, 2);
DO $$ DECLARE z int := 5; BEGIN CALL pr(10, z); RAISE NOTICE 'z=%', z; END $$;
DO $$ BEGIN RAISE EXCEPTION 'x'; END $$;
DO $$ BEGIN SELECT 1; END $$;
DO $$ BEGIN x := 1; END $$;
DO $$ BEGIN IF 1 THEN END $$;
DO $$
DECLARE c CURSOR (lim int) FOR SELECT * FROM t WHERE id < lim ORDER BY id; r record; rc refcursor;
BEGIN
  OPEN c(3);
  LOOP FETCH c INTO r; EXIT WHEN NOT FOUND; RAISE NOTICE '%', r; END LOOP;
  CLOSE c;
  FOR r IN c(4) LOOP RAISE NOTICE 'loop %', r.v; END LOOP;
  OPEN rc FOR EXECUTE 'SELECT count(*) FROM t WHERE id > $1' USING 2;
  FETCH rc INTO r; RAISE NOTICE '% %', rc, r.count;
END $$;
DO $$ BEGIN CREATE TABLE dyn(a int); INSERT INTO dyn VALUES (1); EXECUTE 'INSERT INTO dyn VALUES (2)'; RAISE NOTICE '%', (SELECT count(*) FROM dyn); DROP TABLE dyn; END $$;
CREATE FUNCTION cs(x int) RETURNS text LANGUAGE plpgsql AS $$ BEGIN CASE x WHEN 1, 2 THEN RETURN 'low'; WHEN 3 THEN RETURN 'three'; END CASE; END $$;
SELECT cs(1), cs(3);
SELECT cs(4);
DO $$ DECLARE a int[]; BEGIN a[2] := 5; a[3] := 6; RAISE NOTICE '% %', a, array_length(a, 1); END $$;
DO $$ DECLARE s text; BEGIN SELECT v INTO STRICT s FROM t WHERE id = 999; END $$;
DO $$ DECLARE s text; BEGIN SELECT v INTO STRICT s FROM t; END $$;
DO $$ DECLARE i int NOT NULL := 1; BEGIN i := NULL; END $$;
DO $$ DECLARE i CONSTANT int := 1; BEGIN i := 2; END $$;
DO $$ DECLARE i int := 'abc'; BEGIN NULL; END $$;
DO $$ BEGIN ASSERT 1 = 2, 'no way'; END $$;
\sf f1
-- more statements
DROP FUNCTION ins(int, text);
CREATE FUNCTION diag() RETURNS void LANGUAGE plpgsql AS $$
DECLARE a text; b text; c text; d text; e text; f text; n bigint; o oid; x text;
BEGIN
  GET CURRENT DIAGNOSTICS x = PG_CONTEXT, n = ROW_COUNT, o = PG_ROUTINE_OID;
  RAISE NOTICE '% % %', x, n, o = 'diag'::regproc;
  BEGIN
    INSERT INTO t VALUES (1, 'dup', 0);
  EXCEPTION WHEN unique_violation THEN
    GET STACKED DIAGNOSTICS a = CONSTRAINT_NAME, b = TABLE_NAME, c = SCHEMA_NAME, d = PG_EXCEPTION_DETAIL, e = PG_EXCEPTION_HINT, f = COLUMN_NAME;
    RAISE NOTICE '%/%/%/%/%/%', a, b, c, d, e, f;
  END;
  BEGIN
    RAISE SQLSTATE 'U0001' USING MESSAGE = 'own', TABLE = 'tt', COLUMN = 'cc', DATATYPE = 'dd', SCHEMA = 'ss';
  EXCEPTION WHEN SQLSTATE 'U0001' THEN
    GET STACKED DIAGNOSTICS a = TABLE_NAME, b = COLUMN_NAME, c = PG_DATATYPE_NAME, d = SCHEMA_NAME, e = MESSAGE_TEXT;
    RAISE NOTICE '%/%/%/%/%', a, b, c, d, e;
  END;
END $$;
SELECT diag();
DO $$ BEGIN GET STACKED DIAGNOSTICS x = MESSAGE_TEXT; END $$;
DO $$ DECLARE x text; BEGIN GET STACKED DIAGNOSTICS x = MESSAGE_TEXT; END $$;
DO $$ BEGIN RAISE; END $$;
DO $$ BEGIN RAISE NOTICE '% %', 1; END $$;
DO $$ BEGIN RAISE NOTICE '%', 1, 2; END $$;
DO $$ BEGIN RAISE INFO 'info'; RAISE WARNING 'warn' USING HINT = 'h'; RAISE DEBUG 'no'; RAISE LOG 'no'; END $$;
DO $$ BEGIN RAISE division_by_zero; END $$;
DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '22012'; END $$;
DO $$ BEGIN RAISE EXCEPTION division_by_zero USING ERRCODE = '22012'; END $$;
DO $$ BEGIN RAISE no_such_condition; END $$;
DO $$ BEGIN RAISE EXCEPTION 'a' USING MESSAGE = 'b'; END $$;
-- nested blocks: what fails is undone, what the handler does stays
DO $$
DECLARE n int;
BEGIN
  BEGIN
    INSERT INTO t VALUES (200, 'a', 0);
    BEGIN
      INSERT INTO t VALUES (201, 'b', 0);
      PERFORM 1 / 0;
    EXCEPTION WHEN division_by_zero THEN
      INSERT INTO t VALUES (202, 'c', 0);
      RAISE;
    END;
  EXCEPTION WHEN OTHERS THEN
    SELECT count(*) INTO n FROM t WHERE id >= 200;
    RAISE NOTICE '% rows, %', n, SQLERRM;
    INSERT INTO t VALUES (203, 'd', 0);
  END;
END $$;
SELECT id, v FROM t WHERE id >= 200;
BEGIN;
DO $$ BEGIN DELETE FROM t WHERE id >= 200; END $$;
SAVEPOINT s;
DO $$ BEGIN DELETE FROM t; PERFORM 1 / 0; END $$;
ROLLBACK TO s;
SELECT count(*) FROM t;
COMMIT;
-- definitions inside a function, and catching their errors
CREATE FUNCTION defs() RETURNS bigint LANGUAGE plpgsql AS $$
DECLARE n bigint;
BEGIN
  CREATE TABLE made (a int PRIMARY KEY, b text);
  INSERT INTO made SELECT g, 'b' || g FROM generate_series(1, 10) g;
  ALTER TABLE made ADD COLUMN c int DEFAULT 7;
  CREATE INDEX made_b ON made (b);
  SELECT sum(a + c) INTO n FROM made;
  BEGIN
    CREATE TABLE made (x int);
  EXCEPTION WHEN duplicate_table THEN
    RAISE NOTICE '%', SQLERRM;
  END;
  BEGIN
    DROP TABLE made;
    RAISE EXCEPTION 'undo';
  EXCEPTION WHEN raise_exception THEN
    RAISE NOTICE 'still % rows', (SELECT count(*) FROM made);
  END;
  EXECUTE 'CREATE TABLE made2 AS SELECT * FROM made WHERE a < 4';
  GET DIAGNOSTICS n = ROW_COUNT;
  TRUNCATE made;
  RETURN n;
END $$;
SELECT defs();
SELECT count(*) FROM made;
SELECT * FROM made2 ORDER BY a;
DROP TABLE made, made2;
-- a function that runs again after its tables changed
SELECT defs();
DROP TABLE made, made2;
-- settings
CREATE FUNCTION sets() RETURNS text LANGUAGE plpgsql AS $$
BEGIN
  SET client_min_messages = warning;
  RAISE NOTICE 'not shown';
  RESET client_min_messages;
  RAISE NOTICE 'shown';
  SET timezone = 'Asia/Tokyo';
  RETURN '2026-01-01 00:00+00'::timestamptz::text || ' ' || current_setting('timezone');
END $$;
SELECT sets();
SHOW timezone;
RESET timezone;
SET client_min_messages = nonsense;
SET client_min_messages = debug;
SHOW client_min_messages;
RESET client_min_messages;
SHOW client_min_messages;
-- cursors
CREATE FUNCTION curs() RETURNS SETOF text LANGUAGE plpgsql AS $$
DECLARE c SCROLL CURSOR FOR SELECT id, v FROM t ORDER BY id; i int; s text; r record;
BEGIN
  OPEN c;
  FETCH LAST FROM c INTO i, s; RETURN NEXT i || s;
  FETCH PRIOR FROM c INTO i, s; RETURN NEXT i || s;
  FETCH ABSOLUTE 2 FROM c INTO r; RETURN NEXT r.v;
  MOVE FORWARD 2 IN c;
  FETCH RELATIVE 0 FROM c INTO r; RETURN NEXT r.v || FOUND;
  FETCH ABSOLUTE 100 FROM c INTO r; RETURN NEXT coalesce(r.v, 'none') || FOUND;
  CLOSE c;
  FETCH c INTO r;
END $$;
SELECT * FROM curs();
CREATE FUNCTION give(refcursor) RETURNS refcursor LANGUAGE plpgsql AS $$ BEGIN OPEN $1 FOR SELECT id FROM t ORDER BY id; RETURN $1; END $$;
BEGIN;
SELECT give('cc');
FETCH 2 FROM cc;
FETCH ALL FROM cc;
COMMIT;
FETCH 1 FROM cc;
-- polymorphic and variadic arguments, defaults, names
CREATE FUNCTION poly(a anyelement, b anyelement DEFAULT NULL) RETURNS anyarray LANGUAGE plpgsql AS $$ BEGIN RETURN ARRAY[a, b]; END $$;
SELECT poly(1, 2), poly('a'::text, 'b'), poly(b => 1.5, a => 2.5), poly(3);
CREATE FUNCTION summ(VARIADIC l int[]) RETURNS int LANGUAGE plpgsql AS $$ DECLARE s int = 0; x int; BEGIN FOREACH x IN ARRAY l LOOP s = s + x; END LOOP; RETURN s; END $$;
SELECT summ(1, 2, 3), summ(VARIADIC ARRAY[4, 5]);
CREATE FUNCTION fact(n numeric) RETURNS numeric LANGUAGE plpgsql IMMUTABLE STRICT AS $$ BEGIN IF n < 2 THEN RETURN 1; END IF; RETURN n * fact(n - 1); END $$;
SELECT fact(30), fact(NULL);
CREATE FUNCTION forever(n int) RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN forever(n + 1); END $$;
\set VERBOSITY terse
SELECT forever(1);
\set VERBOSITY default
-- volatility: a function that writes sees what it wrote
CREATE FUNCTION bump() RETURNS SETOF numeric LANGUAGE plpgsql AS $$ BEGIN FOR i IN 1..3 LOOP UPDATE t SET n = n + 1 WHERE id = 1; RETURN QUERY SELECT n FROM t WHERE id = 1; END LOOP; END $$;
SELECT * FROM bump();
CREATE FUNCTION wr() RETURNS int LANGUAGE plpgsql STABLE AS $$ BEGIN UPDATE t SET n = 0; RETURN 1; END $$;
SELECT wr();
-- errors when it is created
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1 END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN; END $$;
CREATE FUNCTION bad() RETURNS void LANGUAGE plpgsql AS $$ BEGIN RETURN 1; END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ DECLARE a int; a text; BEGIN END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN EXIT; END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN SELECT FROM WHERE; END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN LOOP NULL; END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ DECLARE x nosuchtype; BEGIN END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN y := 1; END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ <<a>> BEGIN NULL; END b $$;
CREATE FUNCTION bad(a int[]) RETURNS anyelement LANGUAGE plpgsql AS $$ BEGIN END $$;
SET check_function_bodies = off;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN y := 1; END $$;
RESET check_function_bodies;
SELECT bad();
DROP FUNCTION bad();
-- types taken from tables
DO $$ DECLARE a t.v%TYPE := 'x'; b pg_catalog.pg_class%ROWTYPE; c public.t%ROWTYPE; d a%TYPE; e t.id%TYPE[]; BEGIN a := 1; e[1] := 2; SELECT * INTO c FROM t WHERE id = 2; SELECT * INTO b FROM pg_class WHERE relname = 't'; RAISE NOTICE '% % % % %', a, b.relname, c, d IS NULL, e; END $$;
DO $$ DECLARE a nosuch%ROWTYPE; BEGIN END $$;
DO $$ DECLARE a t.nosuch%TYPE; BEGIN END $$;
DO $$ DECLARE a other.t%ROWTYPE; BEGIN END $$;
-- assignment
DO $$ DECLARE i int; v varchar(3); n numeric(4,1); r record; BEGIN i := 2.5; n := 12.345; RAISE NOTICE '% %', i, n; r := (1, 'a'::text); RAISE NOTICE '% %', r, r.f2; SELECT 5, 'z' INTO i, v; RAISE NOTICE '% %', i, v; v := 'toolong'; END $$;
DO $$ DECLARE a int; BEGIN a := 1, 2; END $$;
DO $$ DECLARE a real; BEGIN a[1] := 2; END $$;
DO $$ DECLARE a int; BEGIN a := (SELECT id FROM t); END $$;
DO $$ DECLARE a int; BEGIN a := id FROM t; END $$;
DO $$ DECLARE a int[] := '{1,2,3}'; BEGIN a[5] := 9; a[-1] := 0; RAISE NOTICE '%', a; a[NULL] := 1; END $$;
DO $$ DECLARE r record; BEGIN RAISE NOTICE '%', r.x; END $$;
DO $$ DECLARE r record; BEGIN SELECT 1 AS a INTO r; RAISE NOTICE '%', r.b; END $$;
-- in the catalogs
SELECT proname, prokind, provolatile, lanname FROM pg_proc p JOIN pg_language l ON l.oid = prolang WHERE proname IN ('fact', 'pr', 'summ') ORDER BY 1;
\df fact
SELECT pg_get_functiondef('summ'::regproc);
DROP TABLE t CASCADE;
SET plpgsql.print_strict_params to true;
create function s1() returns void as $$
declare x record; p1 int := 2; p3 text := 'foo';
begin select * from pg_class where relname=p3 and relnatts=p1 into strict x; end$$ language plpgsql;
select s1();
create or replace function s1() returns void as $$
declare x record; p1 int := 2; p3 text := $a$'Valame' $a$;
begin select * from pg_class where relname=p3 and relnatts=p1 into strict x; end$$ language plpgsql;
select s1();
create or replace function s1() returns void as $$
declare x record;
begin execute 'select * from pg_class where relnatts > $1 or relname=$2' into strict x using 0, 'foo'; end$$ language plpgsql;
select s1();
create or replace function s1() returns void as $$
#print_strict_params off
declare x record;
begin execute 'select * from pg_class where relnatts > $1 or relname=$2' into strict x using 0, 'foo'; end$$ language plpgsql;
select s1();
reset plpgsql.print_strict_params;
create or replace function s1() returns void as $$
#print_strict_params on
declare x record;
begin execute 'select * from pg_class where relnatts < $1 or relname=$2' into strict x using 0, null::text; end$$ language plpgsql;
select s1();
drop function s1;
create function rttest() returns setof int as $$ begin return query execute 'select 10 into no_such_table'; end $$ language plpgsql;
select * from rttest();
create or replace function rttest() returns setof int as $$ begin return query select 10 into no_such_table; end $$ language plpgsql;
select * from rttest();
drop function rttest;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1 END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1; perform 1 END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ declare x int; BEGIN x := 1 end$$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN (1 END; $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 1 + END $$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN$$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN select 1$$;
CREATE FUNCTION bad() RETURNS int LANGUAGE plpgsql AS $$ BEGIN$$;
CREATE FUNCTION bad(a int[]) RETURNS anyelement LANGUAGE plpgsql AS $$ BEGIN END $$;
CREATE FUNCTION bad(a int) RETURNS anyelement LANGUAGE plpgsql AS $$ BEGIN END $$;
CREATE FUNCTION bad(a int) RETURNS int[] LANGUAGE plpgsql AS $$ declare x a%type[]; y nosuch; BEGIN END $$;
do $$declare r record; begin perform r.x; end$$;
do $$declare r record; begin r.x := 1; end$$;
do $$declare r record; begin select 1 as a into r; r.x := 1; end$$;
do $$declare r record; begin select 1 as a into r; perform r.x; end$$;
do $$declare r record; i int; begin select 1 as a into r; i := 1 + r.x; end$$;
do $$declare r record; i int; begin select 1 as a into r; select r.x into i; end$$;
do $$ begin if 1$$;
do $$ begin if 1 ;$$;
do $$ begin while 1 end$$;
do $$ begin while 1 ; end$$;
do $$ begin perform 1$$;
do $$ begin perform$$;
do $$ begin perform 1 + $$;
do $$ begin return$$;
do $$ declare x int := 1$$;
do $$ declare x int := 1 begin end$$;
do $$ declare x int; begin x := $$;
do $$ declare x int; begin for x in 1 end$$;
do $$ declare x int; begin for x in 1..2 end$$;
do $$ declare x int; begin for x in select 1 end$$;
do $$ begin raise notice '%', 1 end$$;
do $$ begin raise notice '%' end$$;
do $$ begin execute 'a' end$$;
do $$ begin insert into x values (1) end$$;
do $$ begin exit when true end$$;
do $$ begin case when 1 end$$;
do $$ begin assert true end$$;
do $$ declare x int[]; begin foreach x in array y end$$;
do $$ declare x int[]; begin x[1 := 2; end$$;
do $$ declare x int[]; begin x[1 $$;
do $$ declare i int; begin i := 'abc'; end$$;
do $$ declare i int := 'abc'; begin  end$$;
do $$ declare v varchar(3); begin v := 'toolong'; end$$;
do $$ declare v varchar(3) := 'toolong'; begin end$$;
do $$ declare v varchar(3); t text := 'toolong'; begin v := t; end$$;
do $$ declare v varchar(3); t text := 'toolong'; begin v := t || 'a'; end$$;
do $$ declare v varchar(3); t text := 'toolong'; begin select t into v; end$$;
do $$ declare i int; t text := 'abc'; begin i := t; end$$;
do $$ declare i int; begin i := 'abc'::text; end$$;
do $$ declare i smallint; begin i := 100000; end$$;
do $$ declare i smallint; j int = 100000; begin i := j; end$$;
do $$ declare i int[]; begin i := '{1,2'; end$$;
do $$ declare n numeric(3,1); begin n := 12345; end$$;
do $$ declare n numeric(3,1); a int = 12345; begin n := a; end$$;
do $$ declare n bool; begin n := 1; raise notice '%', n; n := 'yes'; raise notice '%', n; n := 2.5; end$$;
do $$ declare n int[]; begin n[1] := 'x'; end$$;
create function rv() returns varchar(3) language plpgsql as $$ begin return 'toolong'; end$$;
select rv(); drop function rv;
create function rv() returns int language plpgsql as $$ begin return 'x'; end$$;
select rv(); drop function rv;
create function rv() returns int language plpgsql as $$ begin return 'x'::text; end$$;
select rv(); drop function rv;
create function rv() returns int language plpgsql as $$ begin return 2.6; end$$;
select rv(); drop function rv;
-- leave nothing behind
DROP FUNCTION amb(integer);
DROP FUNCTION amb2(integer);
DROP FUNCTION amb3(integer);
DROP FUNCTION bump();
DROP FUNCTION cs(integer);
DROP FUNCTION curs();
DROP FUNCTION defs();
DROP FUNCTION diag();
DROP FUNCTION err1();
DROP FUNCTION err2(integer);
DROP FUNCTION err3();
DROP FUNCTION err4();
DROP FUNCTION f1(integer,integer);
DROP FUNCTION fact(numeric);
DROP FUNCTION forever(integer);
DROP FUNCTION give(refcursor);
DROP FUNCTION loops(integer);
DROP FUNCTION noret();
DROP FUNCTION outs(integer);
DROP FUNCTION poly(anyelement,anyelement);
DROP FUNCTION sets();
DROP FUNCTION summ(integer[]);
DROP FUNCTION tabf(integer);
DROP FUNCTION tabf2(integer);
DROP FUNCTION trap(integer,integer);
DROP FUNCTION wr();
DROP PROCEDURE pr(integer,integer);
