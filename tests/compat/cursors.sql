-- error cursors (parser_errposition) after parsing
CREATE TABLE cur (a int, b text, c varchar(3));
SELECT nosuch FROM cur;
SELECT cur.nosuch FROM cur;
SELECT a FROM nosuch_table;
SELECT a + 'x' FROM cur;
SELECT 'x' || a, a + b FROM cur;
SELECT a FROM cur WHERE b;
SELECT a FROM cur WHERE a AND true;
SELECT NOT b FROM cur;
SELECT b IS TRUE FROM cur;
SELECT 'zz'::int, 1;
SELECT CAST('zz' AS int);
SELECT int4 'zz';
SELECT timestamp 'not a time';
SELECT 1 IN (1, 'a');
SELECT 1 IN (1, 'a'::text);
SELECT ARRAY[1, 'x'::text];
SELECT CASE WHEN a > 0 THEN b ELSE 1 END FROM cur;
SELECT CASE a WHEN 'q' THEN 1 END FROM cur;
SELECT nosuchfunc(1, 2);
SELECT length(1, 2, 3);
SELECT abs('x');
SELECT a FROM cur GROUP BY b;
SELECT max(min(a)) FROM cur;
SELECT (SELECT a, b FROM cur);
SELECT ARRAY(SELECT a, b FROM cur);
SELECT 1, 2 UNION SELECT 1;
SELECT 1 EXCEPT SELECT 'q';
SELECT 1 INTERSECT SELECT true;
SELECT * FROM generate_series(1, 'q');
SELECT * FROM nosuch_srf(1);
INSERT INTO cur (a) VALUES ('q');
INSERT INTO cur (a) VALUES (true);
INSERT INTO cur (c) VALUES ('toolong');
UPDATE cur SET a = 'q';
UPDATE cur SET a = now();
SELECT a::nosuchtype FROM cur;
SELECT 1 = ANY (2);
SELECT (a)[1] FROM cur;
SELECT
  a,
  nosuch
FROM cur;
DROP TABLE cur;
