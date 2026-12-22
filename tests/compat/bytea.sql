-- bytea: bytea.c, encode.c, the bytea functions of oracle_compat.c,
-- like.c, mbutils.c and cryptohashfuncs.c
SELECT '\x0102ff'::bytea, 'abc'::bytea, '\\'::bytea, 'a\001b\\c'::bytea, ''::bytea, '\x'::bytea;
SELECT '\x 01 02 FF'::bytea, '\xDEADbeef'::bytea;
SELECT '\x0'::bytea;
SELECT '\xzz'::bytea;
SELECT 'a\b'::bytea;
SELECT 'a\40'::bytea;
SELECT pg_typeof('\x01'::bytea), octet_length('\x0102'::bytea), length('abc'::bytea), bit_length('\x0102'::bytea);
SHOW bytea_output;
SET bytea_output = escape;
SELECT '\x0102ff5c41'::bytea, 'abc'::bytea, '\x00'::bytea, '\x7e7f80'::bytea;
SET bytea_output = 'hex';
SET bytea_output = 'binary';
RESET bytea_output;
SELECT 'abc'::bytea || '\x00ff'::bytea, '\x01'::bytea = '\x01'::bytea, '\x01'::bytea < '\x0100'::bytea, '\x02'::bytea > '\x0100'::bytea;
SELECT '\x01'::bytea <> '\x02'::bytea, '\x'::bytea < '\x00'::bytea, 'b'::bytea >= 'a'::bytea, 'a'::bytea <= 'a'::bytea;
SELECT substring('\x0102030405'::bytea from 2 for 3), substring('\x0102030405'::bytea from 3), substr('abcdef'::bytea, 0, 3), substring('abc'::bytea from 10);
SELECT substring('abc'::bytea from 2 for -1);
SELECT overlay('\x0102030405'::bytea placing '\xaabb'::bytea from 2 for 3), overlay('abcdef'::bytea placing 'XY'::bytea from 3);
SELECT overlay('abc'::bytea placing 'X'::bytea from 0);
SELECT position('\x03'::bytea in '\x01020304'::bytea), position('\x09'::bytea in '\x0102'::bytea), position(''::bytea in 'abc'::bytea);
SELECT get_byte('\x0102ff'::bytea, 2), set_byte('\x0102ff'::bytea, 0, 255), get_bit('\x01'::bytea, 0), get_bit('\x01'::bytea, 1), set_bit('\x00'::bytea, 7, 1);
SELECT get_byte('\x01'::bytea, 5);
SELECT get_bit('\x01'::bytea, 8);
SELECT set_bit('\x01'::bytea, 0, 2);
SELECT get_byte(''::bytea, 0);
SELECT bit_count('\xff0f'::bytea), reverse('\x010203'::bytea), btrim('\x0001020100'::bytea, '\x00'::bytea), ltrim('\x000102'::bytea, '\x00'::bytea), rtrim('\x010200'::bytea, '\x00'::bytea);
SELECT trim(both '\x00'::bytea from '\x00ab00'::bytea), trim(leading 'a'::bytea from 'aabaa'::bytea), trim(trailing 'a'::bytea from 'aabaa'::bytea);
SELECT 'abcde'::bytea LIKE 'a%e'::bytea, 'abc'::bytea LIKE '_b_'::bytea, 'abc'::bytea NOT LIKE 'b%'::bytea, '\x01ff02'::bytea LIKE '\x01255f02'::bytea;
SELECT 'a%c'::bytea LIKE 'a#%c'::bytea ESCAPE '#'::bytea;
SELECT encode('\x0102ff'::bytea, 'hex'), encode('hello world'::bytea, 'base64'), encode('\xfbff'::bytea, 'base64url'), encode('foobar'::bytea, 'base32hex'), encode('a\000b\\c\377'::bytea, 'escape');
SELECT encode(convert_to(repeat('x', 100), 'UTF8'), 'base64');
SELECT decode('0102FF', 'hex'), decode('aGVsbG8gd29ybGQ=', 'base64'), decode('-_8', 'base64url'), decode('CPNMUOJ1E8======', 'base32hex'), decode('a\000b\\c', 'escape');
SELECT decode('aGVsbG8', 'base64');
SELECT decode('a=GVsbG8=', 'base64');
SELECT decode('aGV*', 'base64');
SELECT decode('0', 'hex');
SELECT decode('0g', 'hex');
SELECT encode('abc'::bytea, 'rot13');
SELECT decode('a\9', 'escape');
SELECT md5('abc'::bytea), sha224('abc'::bytea), sha256('abc'::bytea);
SELECT sha384('abc'::bytea), sha512(''::bytea);
SELECT crc32('The quick brown fox jumps over the lazy dog'::bytea), crc32c('123456789'::bytea), crc32(''::bytea);
SELECT convert_from('\x68c3a96c6c6f'::bytea, 'UTF8'), convert_to('héllo', 'UTF8'), convert_to('héllo', 'LATIN1'), convert_from('\x68e96c6c6f'::bytea, 'latin1');
SELECT convert('\x68c3a96c6c6f'::bytea, 'UTF8', 'LATIN1'), length('\x68c3a96c6c6f'::bytea, 'UTF8');
SELECT convert_from('\x68ff'::bytea, 'UTF8');
SELECT convert_from('\x61c328'::bytea, 'UTF8');
SELECT convert_to('€', 'LATIN1');
SELECT convert_from('\x61'::bytea, 'nosuch');
SELECT 'abc'::text::bytea, '\x616263'::bytea::text, 'é'::bytea;
SELECT '\x0102'::bytea::int2, '\x01020304'::bytea::int4, '\xffffffff'::bytea::int4, '\x0102'::bytea::int8, 258::int2::bytea, 1::bytea, (-1)::int8::bytea;
SELECT '\x010203'::bytea::int2;
SELECT '\x010203040506070809'::bytea::int8;
SELECT NULL::bytea || 'a'::bytea, encode(NULL, 'hex'), length(NULL::bytea);
CREATE TABLE blobs (id bytea PRIMARY KEY, val bytea, n int);
INSERT INTO blobs VALUES ('\x02', 'two', 2), ('\x01', '\x00ff', 1), ('\x0100', NULL, 3), ('\x', 'empty', 0), ('b', 'b', 2);
SELECT * FROM blobs ORDER BY id;
SELECT * FROM blobs WHERE id = '\x0100';
SELECT * FROM blobs WHERE id > '\x01' ORDER BY id DESC;
SELECT n, string_agg(val, ', '::bytea ORDER BY id), min(id), max(id), count(*) FROM blobs GROUP BY n ORDER BY n;
SELECT DISTINCT val FROM blobs ORDER BY 1 NULLS FIRST;
SELECT string_agg(val, NULL) FROM blobs WHERE n = 2;
UPDATE blobs SET val = val || '!'::bytea WHERE n = 2;
SELECT id, val FROM blobs WHERE n = 2 ORDER BY id;
INSERT INTO blobs VALUES ('\x01', 'dup', 9);
SELECT ARRAY['\x01'::bytea, 'ab', NULL], ARRAY['a\\b'::bytea];
SELECT (ARRAY['\x0102'::bytea, '\x03'])[2], array_length(ARRAY['\x0102'::bytea], 1);
\d blobs
SELECT a.attname, format_type(a.atttypid, a.atttypmod), t.typname, t.typlen, t.typcategory FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid WHERE a.attrelid = 'blobs'::regclass AND a.attnum > 0 ORDER BY a.attnum;
SELECT column_name, data_type, octet_length FROM information_schema.columns WHERE table_name = 'blobs' ORDER BY ordinal_position;
COPY (SELECT * FROM blobs ORDER BY id) TO STDOUT;
SET bytea_output = escape;
COPY (SELECT * FROM blobs ORDER BY id) TO STDOUT WITH (FORMAT csv);
RESET bytea_output;
CREATE TABLE blobs2 (b bytea);
COPY blobs2 FROM STDIN;
\\x00ff
plain
a\\134b
\N
\.
SELECT b, octet_length(b) FROM blobs2 ORDER BY b NULLS LAST;
SELECT b FROM blobs2 WHERE b LIKE 'p%';
DROP TABLE blobs, blobs2;
