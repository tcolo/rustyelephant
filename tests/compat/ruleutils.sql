-- ruleutils.c: column defaults as pg_get_expr() and psql print them, from
-- the expression tree parse analysis builds (parse_expr.c, parse_coerce.c)
CREATE TABLE rd1 (
  a int DEFAULT 1 + 2 * 3,
  b int DEFAULT (1 + 2) * 3,
  c int DEFAULT 1 - (2 - 3),
  d int DEFAULT (1 - 2) - 3,
  e bigint DEFAULT 5,
  f bigint DEFAULT 5000000000,
  g numeric DEFAULT 1.5,
  h numeric(10,2) DEFAULT 2,
  i numeric(10,2) DEFAULT 3.14159,
  j text DEFAULT 'abc',
  k varchar(5) DEFAULT 'ab',
  l varchar(5) DEFAULT 'abc'::text,
  m char(3) DEFAULT 'x',
  n float8 DEFAULT 1.5,
  o float4 DEFAULT 2,
  p boolean DEFAULT true,
  q boolean DEFAULT 1 < 2,
  r int DEFAULT -1,
  s int DEFAULT - (1 + 2),
  t text DEFAULT 'a' || 'b',
  u text DEFAULT 'n' || 1
);
CREATE TABLE rd2 (
  a timestamptz DEFAULT now(),
  b date DEFAULT current_date,
  c timestamptz DEFAULT current_timestamp,
  d timestamp DEFAULT localtimestamp,
  e time DEFAULT localtime,
  f name DEFAULT current_user,
  g text DEFAULT session_user,
  h date DEFAULT now(),
  i timestamp DEFAULT now(),
  j interval DEFAULT '1 day',
  k date DEFAULT '2024-01-31'::date + 1,
  l timestamptz DEFAULT now() + '1 hour'::interval,
  m text DEFAULT upper('abc'),
  n int DEFAULT length('abc'),
  o text DEFAULT substring('hello' from 2 for 3),
  p text DEFAULT trim(both 'x' from 'xax'),
  q int DEFAULT position('l' in 'hello'),
  r numeric DEFAULT extract(year from date '2024-05-01'),
  s text DEFAULT lower(upper('X'))
);
CREATE TABLE rd3 (
  a int DEFAULT CASE WHEN 1 > 2 THEN 1 ELSE 2 END,
  b text DEFAULT CASE 1 WHEN 1 THEN 'one' WHEN 2 THEN 'two' END,
  c int DEFAULT coalesce(NULL, 7),
  d int DEFAULT greatest(1, 2, 3),
  e int DEFAULT least(4, 5),
  f int DEFAULT nullif(1, 2),
  g boolean DEFAULT (1 IN (1, 2, 3)),
  h boolean DEFAULT (1 NOT IN (1, 2)),
  i boolean DEFAULT (2 BETWEEN 1 AND 3),
  j boolean DEFAULT (NOT (1 = 2)),
  k boolean DEFAULT (1 = 1 AND 2 = 2 AND 3 = 3),
  l boolean DEFAULT (1 = 1 OR 2 = 2 AND 3 = 3),
  m boolean DEFAULT ((1 = 1 OR 2 = 2) AND 3 = 3),
  n boolean DEFAULT (NULL IS NULL),
  o boolean DEFAULT (1 IS NOT NULL),
  p boolean DEFAULT (true IS NOT FALSE),
  q boolean DEFAULT 1 IS DISTINCT FROM 2,
  r boolean DEFAULT 1 IS NOT DISTINCT FROM 2,
  s boolean DEFAULT ('abc' LIKE 'a%'),
  t boolean DEFAULT ('abc' NOT ILIKE 'A%'),
  u int[] DEFAULT ARRAY[1, 2],
  v text[] DEFAULT ARRAY['a', 'b'],
  w int[] DEFAULT '{}',
  x text DEFAULT 'it''s',
  y int DEFAULT 2147483647,
  z numeric DEFAULT -1.5
);
CREATE TABLE rd4 (
  a int DEFAULT 1::int,
  b text DEFAULT 1::text,
  c bigint DEFAULT 1::bigint + 1,
  d int DEFAULT '7'::int,
  e numeric DEFAULT 1::numeric(5,1),
  f varchar(10) DEFAULT 'abc'::varchar(3),
  g text DEFAULT format('%s-%s', 1, 2),
  h text DEFAULT concat('a', 1),
  i text DEFAULT ('x' COLLATE "C"),
  j int DEFAULT abs(-5),
  k float8 DEFAULT 2 ^ 3,
  l int DEFAULT 7 % 3,
  m text DEFAULT repeat('ab', 2),
  n numeric DEFAULT round(1.234, 2),
  o int DEFAULT int4(2.5),
  p boolean DEFAULT 'abc' ~ 'b',
  q text DEFAULT CASE WHEN true THEN NULL END,
  s int DEFAULT CAST('5' AS int) * 2,
  t boolean DEFAULT ('a%' LIKE 'a#%' ESCAPE '#'),
  u boolean DEFAULT ('abc' SIMILAR TO 'a(b|c)+'),
  v timestamp DEFAULT (now() AT TIME ZONE 'UTC'),
  w text DEFAULT overlay('abc' placing 'x' from 2),
  x text DEFAULT substring('abc' for 2),
  y text DEFAULT trim(leading from '  a'),
  z text DEFAULT CASE 'a' WHEN 'a' THEN 'x' || 'y' ELSE upper('z') END
);
SELECT c.relname, a.attname, pg_get_expr(d.adbin, d.adrelid) AS plain, pg_get_expr(d.adbin, d.adrelid, true) AS pretty
FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum
WHERE c.relname LIKE 'rd_' ORDER BY 1, a.attnum;
SELECT table_name, column_name, column_default FROM information_schema.columns WHERE table_name LIKE 'rd_' ORDER BY 1, ordinal_position;
\d rd3
-- b_expr: a NOT after the default starts NOT NULL
CREATE TABLE rd5 (a int DEFAULT 1 NOT IN (1, 2));
CREATE TABLE rd5 (a boolean DEFAULT NOT true);
CREATE TABLE rd5 (a text DEFAULT 'x' NOT NULL, b int DEFAULT 1 + 1 NOT NULL, c boolean DEFAULT 1 IS DISTINCT FROM 2);
SELECT a.attname, a.attnotnull, pg_get_expr(d.adbin, d.adrelid) FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum WHERE d.adrelid = 'rd5'::regclass ORDER BY a.attnum;
DROP TABLE rd1, rd2, rd3, rd4, rd5;
