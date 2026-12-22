-- json and jsonb: jsonapi.c, json.c, jsonb.c, jsonb_util.c, jsonb_op.c and
-- jsonfuncs.c
SELECT '{"b":1.50, "a" : [1, null,"x\ny"], "b":2, "ccc":{}}'::json, '{"b":1.50, "a" : [1, null,"x\ny"], "b":2, "ccc":{}}'::jsonb;
SELECT ' 1 '::json, ' "a\u00e9\ud83d\ude04" '::jsonb, 'true'::jsonb, '[]'::jsonb, '1e3'::jsonb, '-0.10'::jsonb, '{}'::jsonb, '"\/\b\f\u0001"'::jsonb;
SELECT pg_typeof('1'::json), pg_typeof('1'::jsonb);
SELECT ''::json;
SELECT '{"a":1'::json;
SELECT '[1,]'::jsonb;
SELECT '{"a" 1}'::json;
SELECT '{"a":1,}'::json;
SELECT '{1:2}'::json;
SELECT '{"a":1 "b"}'::json;
SELECT '[1 2]'::json;
SELECT '01'::json;
SELECT '1.'::json;
SELECT '"\v"'::json;
SELECT '"abc'::json;
SELECT '"\u00g1"'::json;
SELECT '"\u0000"'::json;
SELECT '"\u0000"'::jsonb;
SELECT '"\ud83d"'::jsonb;
SELECT '"\ude04"'::jsonb;
SELECT '1 2'::json;
SELECT 'nulls'::json;
SELECT '{"a":true,
"b":[1,2,
x]}'::json;
SELECT '{"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa":"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "cc":oops, "dd":1}'::json;
SELECT E'"a\nb"'::json;
-- operators
SELECT '{"a":{"b":[1,2,{"c":"x"}]},"n":null}'::json -> 'a', '{"a":{"b":[1,2,{"c":"x"}]},"n":null}'::json ->> 'a', '{"a" : {"b" :1}}'::json -> 'a', '{"n":null}'::json -> 'n', '{"n":null}'::json ->> 'n', '{"n":null}'::json -> 'zz';
SELECT '{"a":{"b":[1,2,{"c":"x"}]},"n":null}'::jsonb -> 'a', '{"a":"x\ty"}'::jsonb ->> 'a', '{"n":null}'::jsonb -> 'n', '{"n":null}'::jsonb ->> 'n', '{"n":null}'::jsonb -> 'zz';
SELECT '[1,"b",null,[4]]'::json -> 1, '[1,"b",null,[4]]'::json ->> 1, '[1,"b",null,[4]]'::json -> -1, '[1,"b",null,[4]]'::json -> 9, '{"a":1}'::json -> 0;
SELECT '[1,"b",null,[4]]'::jsonb -> 1, '[1,"b",null,[4]]'::jsonb ->> 1, '[1,"b",null,[4]]'::jsonb -> -1, '[1,"b",null,[4]]'::jsonb -> 9, '{"a":1}'::jsonb -> 0, '"s"'::jsonb -> 0, '"s"'::jsonb -> 'a';
SELECT '{"a":{"b":[1,2,{"c":"x"}]}}'::json #> '{a,b,2,c}', '{"a":{"b":[1,2,{"c":"x"}]}}'::json #>> '{a,b,2,c}', '{"a":{"b":[1,2]}}'::json #> '{a,b,-1}', '{"a":1}'::json #> '{}', '{"a":1}'::json #> '{a,b}';
SELECT '{"a":{"b":[1,2,{"c":"x"}]}}'::jsonb #> '{a,b,2,c}', '{"a":{"b":[1,2,{"c":"x"}]}}'::jsonb #>> '{a,b,2,c}', '{"a":{"b":[1,2]}}'::jsonb #> '{a,b,-1}', '{"a":1}'::jsonb #> '{}', '{"a":1}'::jsonb #>> '{}', '"q"'::jsonb #>> '{}', '{"a":1}'::jsonb #> '{a,b}', '{"a":1}'::jsonb #> ARRAY['a',NULL];
SELECT json_extract_path('{"a":{"b":2}}', 'a', 'b'), json_extract_path_text('{"a":{"b":"t"}}', 'a', 'b'), jsonb_extract_path('{"a":[5,6]}', 'a', '1'), jsonb_extract_path_text('{"a":["z"]}', VARIADIC ARRAY['a','0']);
SELECT '{"a":1,"b":[1,2,{"x":5}]}'::jsonb @> '{"b":[{"x":5}]}', '{"a":1}'::jsonb @> '{"a":1,"b":2}', '[1,2,3]'::jsonb @> '[3,1,1]', '[1,2]'::jsonb @> '2', '2'::jsonb @> '[2]', '{"a":{}}'::jsonb @> '{"a":[]}', '{"a":1}'::jsonb <@ '{"a":1,"b":2}', '[]'::jsonb @> '{}', '"a"'::jsonb @> '"a"', '{"a":1.0}'::jsonb @> '{"a":1.00}';
SELECT '{"a":1,"b":2}'::jsonb ? 'a', '["a","b"]'::jsonb ? 'b', '"a"'::jsonb ? 'a', '[1]'::jsonb ? '1', '{"a":1}'::jsonb ?| ARRAY['x','a'], '{"a":1}'::jsonb ?& ARRAY['x','a'], '{"a":1}'::jsonb ?& '{}', '{"a":1}'::jsonb ?| ARRAY[NULL,'a'];
SELECT '{"a":1,"b":2}'::jsonb || '{"b":3,"c":4}', '[1]'::jsonb || '[2,3]', '[1]'::jsonb || '{"a":1}', '{"a":1}'::jsonb || '[1]', '1'::jsonb || '2', '{}'::jsonb || '[]', '"a"'::jsonb || '{"x":1}', '[]'::jsonb || '1';
SELECT '{"a":1,"b":2}'::jsonb - 'a', '["a","b","a"]'::jsonb - 'a', '[1,2,3]'::jsonb - 1, '[1,2,3]'::jsonb - -1, '[1,2,3]'::jsonb - 7, '{"a":1,"b":2,"c":3}'::jsonb - ARRAY['a','c'], '{"a":{"b":1,"c":2}}'::jsonb #- '{a,b}', '[1,[2,3]]'::jsonb #- '{1,0}';
SELECT '{"a":1}'::jsonb - 1;
SELECT '1'::jsonb - 'a';
SELECT '1'::jsonb - 1;
SELECT '1'::jsonb #- '{a}';
SELECT '[1]'::jsonb #- '{a}';
-- comparison
SELECT '1'::jsonb = '1.0', '1'::jsonb < '2', '{"a":1}'::jsonb > '[1]', '[]'::jsonb < 'null', '"b"'::jsonb >= '"a"', 'true'::jsonb <> 'false', '{"a":1,"b":2}'::jsonb = '{"b":2,"a":1}', jsonb_cmp('[1,2]', '[1,3]');
SELECT j FROM (VALUES ('[]'::jsonb),('null'),('"b"'),('"a"'),('10'),('9.5'),('true'),('false'),('[1]'),('[1,2]'),('["a"]'),('{}'),('{"a":1}'),('{"b":1}'),('{"a":2}'),('{"a":1,"b":1}'),(NULL)) v(j) ORDER BY j;
SELECT j, count(*) FROM (VALUES ('1'::jsonb),('1.0'),('{"a":1,"b":2}'),('{"b":2,"a":1}'),('"x"')) v(j) GROUP BY j ORDER BY j;
SELECT DISTINCT j FROM (VALUES ('1'::jsonb),('1.0'),('[1]')) v(j) ORDER BY j;
-- functions
SELECT json_typeof('null'), json_typeof('[1]'), json_typeof('{}'), json_typeof('"a"'), json_typeof('1.5'), json_typeof('true'), jsonb_typeof('null'), jsonb_typeof('[1]'), jsonb_typeof('{}'), jsonb_typeof('"a"'), jsonb_typeof('1.5'), jsonb_typeof('true');
SELECT json_array_length('[1,[2,3],4]'), jsonb_array_length('[]');
SELECT json_array_length('{}');
SELECT json_array_length('1');
SELECT jsonb_array_length('{}');
SELECT jsonb_array_length('1');
SELECT json_strip_nulls('{"a":1, "b":null, "c":[1, null,{"d":null, "e\n":"x"}]}'), jsonb_strip_nulls('{"a":1,"b":null,"c":[1,null,{"d":null}]}'), json_strip_nulls('[1,null,{"a":null}]', true), jsonb_strip_nulls('[1,null,{"a":null}]', true);
SELECT jsonb_pretty('{"a":1,"b":[1,2,{"c":{}}],"d":[]}');
SELECT jsonb_pretty('3'), jsonb_pretty('{}');
SELECT jsonb_set('{"a":1,"b":[1,2]}', '{a}', '5'), jsonb_set('{"a":1}', '{z}', '5'), jsonb_set('{"a":1}', '{z}', '5', false), jsonb_set('{"b":[1,2]}', '{b,0}', '"x"'), jsonb_set('{"b":[1,2]}', '{b,-1}', '"x"'), jsonb_set('{"b":[1,2]}', '{b,9}', '"x"'), jsonb_set('{"b":[1,2]}', '{b,-9}', '"x"'), jsonb_set('{"a":1}', '{x,y}', '1'), jsonb_set('[]', '{0}', '1'), jsonb_set('{"a":1}', '{}', '1');
SELECT jsonb_set('1', '{a}', '2');
SELECT jsonb_set('[1]', '{a}', '2');
SELECT jsonb_set('{"a":1}', ARRAY[NULL], '2');
SELECT jsonb_insert('{"a":[0,1,2]}', '{a,1}', '"n"'), jsonb_insert('{"a":[0,1,2]}', '{a,1}', '"n"', true), jsonb_insert('{"a":1}', '{b}', '2'), jsonb_insert('{"a":[0,1]}', '{a,-1}', '"n"', true), jsonb_insert('{"a":[]}', '{a,5}', '1');
SELECT jsonb_insert('{"a":1}', '{a}', '2');
SELECT jsonb_set_lax('{"a":1,"b":2}', '{b}', NULL), jsonb_set_lax('{"a":1,"b":2}', '{b}', NULL, true, 'delete_key'), jsonb_set_lax('{"a":1,"b":2}', '{b}', NULL, true, 'return_target'), jsonb_set_lax('{"a":1}', '{b}', '3');
SELECT jsonb_set_lax('{"a":1}', '{b}', NULL, true, 'raise_exception');
SELECT jsonb_set_lax('{"a":1}', '{b}', NULL, true, 'nope');
SELECT json_object('{a,1,b,"x y",c,NULL}'), json_object('{a,b}', '{1,2}'), jsonb_object('{a,1,b,NULL}'), jsonb_object('{b,a}', '{1,2}'), json_object('{}');
SELECT json_object('{a,b,c}');
SELECT json_object('{a,b}', '{1}');
SELECT jsonb_object('{NULL,b}');
-- to_json and constructors
SELECT to_json(1), to_json(1.50), to_json('a"b'::text), to_json(true), to_json(NULL::int), to_json(ARRAY[1,2,NULL]), to_json('NaN'::float8), to_json('Infinity'::numeric), to_json(1e20::float8), to_json('{"a": 1}'::json), to_json('{"a":1}'::jsonb), to_json('ab '::char(5)), to_json(10::oid);
SELECT to_jsonb(1), to_jsonb(1.50), to_jsonb('a"b'::text), to_jsonb(false), to_jsonb(ARRAY['x',NULL]), to_jsonb('NaN'::float8), to_jsonb(1e20::float8), to_jsonb('{"b":1, "a":2}'::json), to_jsonb(interval '1 day'), to_jsonb('\x01'::bytea);
SET TimeZone = 'Europe/Madrid';
SELECT to_json(date '2024-01-02'), to_json(timestamp '2024-01-02 03:04:05.6'), to_json(timestamptz '2024-01-02 03:04:05+00'), to_json(time '01:02:03'), to_json('infinity'::timestamp), to_jsonb(timestamptz '2024-07-02 03:04:05+00'), to_json(date '0044-03-15 BC'), to_json(timestamptz '0044-03-15 12:00:00+00 BC');
RESET TimeZone;
SELECT to_json(ROW(1,'a',NULL)), to_jsonb(ROW(1,ROW(2,'x'))), row_to_json(ROW(1,ARRAY[1,2])), row_to_json(ROW(1,ARRAY[1,2]), true), array_to_json(ARRAY[1,2,3], true), array_to_json(ARRAY['a','b']);
SELECT json_build_object('a', 1, 'b', ARRAY[1,2], 3, NULL, 'd', json_build_array(1,'x',NULL,true)), json_build_object(), json_build_array(), json_build_array(date '2024-01-02', 1.5);
SELECT jsonb_build_object('b', 1, 'a', ARRAY[1,2], 3, NULL, 'd', jsonb_build_array(1,'x',NULL,true)), jsonb_build_object(), jsonb_build_array(), jsonb_build_object('k', 1, 'k', 2);
SELECT json_build_array(VARIADIC ARRAY['a','b',NULL]), jsonb_build_object(VARIADIC ARRAY['a','1','b','2']);
SELECT json_build_object('a');
SELECT jsonb_build_object('a', 1, 'b');
SELECT json_build_object(NULL, 1);
SELECT jsonb_build_object('a', 1, NULL, 2);
SELECT json_build_object(ARRAY[1], 1);
SELECT jsonb_build_object('{"a":1}'::jsonb, 1);
SELECT to_json('unknown');
-- casts
SELECT '1.6'::jsonb::int, '1.5'::jsonb::numeric, '7'::jsonb::int8, '7'::jsonb::int2, 'true'::jsonb::bool, '1.25'::jsonb::float8, 'null'::jsonb::int, '{"a": 1}'::jsonb::text, '{"b":1, "a": 2}'::json::jsonb, '{"b":1,"a":2}'::jsonb::json, '{"x":1}'::text::jsonb;
SELECT '"1"'::jsonb::int;
SELECT '[1]'::jsonb::int;
SELECT '{}'::jsonb::bool;
SELECT '1'::jsonb::bool;
SELECT 'true'::jsonb::numeric;
SELECT '99999999999'::jsonb::int;
SELECT 1::jsonb;
-- subscripting
SELECT ('{"a":[1,{"b":2}]}'::jsonb)['a'], ('{"a":[1,{"b":2}]}'::jsonb)['a'][1]['b'], ('[1,2]'::jsonb)[-1], ('{"a":1}'::jsonb)['z'], ('{"a":1}'::jsonb)['a']['b'];
SELECT ('{"a":1}'::json)['a'];
-- set-returning functions
SELECT * FROM json_array_elements('[1, {"a" : 2},"x",null]');
SELECT * FROM jsonb_array_elements_text('[1,{"a":2},"x",null]');
SELECT value, ordinality FROM jsonb_array_elements('[3,4]') WITH ORDINALITY;
SELECT e, e->>'a' AS a FROM jsonb_array_elements('[{"a":1},{"a":2}]') e;
SELECT e FROM json_array_elements('[1,2]') AS t(e);
SELECT * FROM json_each('{"b":[1, 2],"a":null,"b":"x"}');
SELECT * FROM json_each_text('{"b":[1, 2],"a":null,"c":"x\ty"}');
SELECT * FROM jsonb_each('{"b":[1, 2],"a":null,"b":"x"}');
SELECT key, value FROM jsonb_each_text('{"b":[1, 2],"a":null}') ORDER BY 1;
SELECT k, v FROM jsonb_each('{"a":1}') AS t(k, v);
SELECT * FROM json_object_keys('{"b":1,"a":2,"b":3}');
SELECT jsonb_object_keys('{"bb":1,"a":2}'), json_array_elements('[1,2,3]');
SELECT jsonb_each('{"a":1,"b":"x y"}');
SELECT * FROM json_array_elements('{}');
SELECT * FROM json_array_elements_text('1');
SELECT * FROM jsonb_array_elements('{}');
SELECT * FROM jsonb_array_elements('1');
SELECT * FROM json_each('[1]');
SELECT * FROM json_each_text('1');
SELECT * FROM jsonb_each('[1]');
SELECT json_object_keys('[1]');
SELECT json_object_keys('1');
SELECT jsonb_object_keys('[1]');
SELECT jsonb_object_keys('1');
SELECT * FROM json_to_record('{"a":1,"b":"foo","c":[1,2],"d":{"x": 1}}') AS x(a int, b text, c int[], d jsonb, e date);
SELECT * FROM jsonb_to_record('{"a":1.5,"b":true,"c":["p","q"],"d":"2024-01-02"}') AS x(a numeric(5,2), b bool, c text[], d date);
SELECT x.a + 1 AS a1, b FROM jsonb_to_recordset('[{"a":1,"b":"x"},{"b":"y","a":2},{}]') AS x(a int, b text);
SELECT * FROM json_to_recordset('[{"a":1,"b":{"c": 3}}]') AS (a int, b json);
SELECT * FROM json_to_record('{"a":1}');
SELECT * FROM json_to_record('{"a":"x"}') AS t(a int);
SELECT * FROM json_to_record('{"a":{"b":1}}') AS t(a int[]);
SELECT * FROM jsonb_to_record('[1]') AS t(a int);
SELECT * FROM jsonb_to_recordset('{"a":1}') AS t(a int);
SELECT * FROM json_to_recordset('{"a":1}') AS t(a int);
SELECT * FROM json_to_recordset('[1]') AS t(a int);
SELECT * FROM json_each('{}') AS t(a int, b text);
SELECT * FROM generate_series(1,2) AS t(a int);
SELECT * FROM json_to_record(NULL) AS t(a int, b text);
-- tables, aggregates, whole rows
CREATE TABLE jt (id int PRIMARY KEY, name text, doc jsonb, raw json, tags text[], at timestamp);
INSERT INTO jt VALUES (1, 'ann', '{"age": 30, "langs": ["en","es"]}', '{"k" : 1}', '{a,b}', '2024-01-02 03:04:05'), (2, 'bob', '{"age": 25}', '[1, 2]', NULL, NULL), (3, NULL, NULL, NULL, '{}', '2024-05-06');
CREATE TABLE jc (id int, jt_id int, v text);
INSERT INTO jc VALUES (10, 1, 'x'), (11, 1, 'y'), (12, 2, NULL);
SELECT * FROM jt ORDER BY id;
SELECT id, doc->>'age' AS age, (doc->>'age')::int + 1 AS next, doc->'langs'->>0 AS lang FROM jt WHERE doc ? 'age' ORDER BY (doc->>'age')::int;
SELECT id FROM jt WHERE doc @> '{"langs":["es"]}';
UPDATE jt SET doc = jsonb_set(doc, '{age}', to_jsonb((doc->>'age')::int + 1)) || '{"seen":true}' WHERE id = 1;
SELECT doc FROM jt WHERE id = 1;
SELECT to_json(jt) FROM jt ORDER BY id;
SELECT row_to_json(jt, true) FROM jt WHERE id = 2;
SELECT to_jsonb(t) FROM (SELECT id, name AS who FROM jt) t ORDER BY 1;
SELECT row_to_json(t) FROM (SELECT id, (SELECT json_agg(jc) FROM jc WHERE jc.jt_id = jt.id) AS kids FROM jt ORDER BY id) t;
SELECT json_agg(id ORDER BY id DESC), json_agg(name ORDER BY id), jsonb_agg(name ORDER BY id), json_agg(jt.tags ORDER BY id), json_agg(doc ORDER BY id) FROM jt;
SELECT json_agg(t ORDER BY id) FROM (SELECT id, name FROM jt) t;
SELECT jsonb_agg(t ORDER BY id) FROM (SELECT id, name FROM jt) t;
SELECT json_agg_strict(name ORDER BY id), jsonb_agg_strict(name ORDER BY id) FROM jt;
SELECT json_object_agg(id, name ORDER BY id), jsonb_object_agg(id, name), jsonb_object_agg_strict(id, name), json_object_agg_strict(id, name ORDER BY id) FROM jt;
SELECT json_object_agg_unique(jt_id, v) FROM jc;
SELECT jsonb_object_agg_unique(jt_id, v) FROM jc;
SELECT json_object_agg(v, id) FROM jc;
SELECT jsonb_object_agg(v, id) FROM jc;
SELECT json_agg(id), jsonb_agg(id), json_object_agg(id, v), jsonb_object_agg(id, v) FROM jc WHERE false;
SELECT json_agg(DISTINCT jt_id * 9) FROM jc;
SELECT id, jsonb_agg(id) OVER (ORDER BY id) FROM jt ORDER BY id;
SELECT jt.id, json_agg(jc) FROM jt LEFT JOIN jc ON jc.jt_id = jt.id GROUP BY jt.id ORDER BY 1;
SELECT jt.id, json_agg(jc.v) FILTER (WHERE jc.id IS NOT NULL) FROM jt LEFT JOIN jc ON jc.jt_id = jt.id GROUP BY jt.id ORDER BY 1;
SELECT json_build_object('id', id, 'kids', (SELECT jsonb_agg(jsonb_build_object('v', v) ORDER BY jc.id) FROM jc WHERE jt_id = jt.id)) FROM jt ORDER BY id;
SELECT id, k, v FROM jt, jsonb_each(doc) AS e(k, v) ORDER BY id, k;
SELECT id, l FROM jt, jsonb_array_elements_text(doc->'langs') AS l ORDER BY 1, 2;
SELECT id, x.* FROM jt, jsonb_to_record(doc) AS x(age int, seen bool) ORDER BY id;
SELECT id, l FROM jt LEFT JOIN LATERAL jsonb_array_elements_text(doc->'langs') l ON true ORDER BY 1, 2;
SELECT * FROM json_populate_record(NULL::jc, '{"id":5,"v":"z"}');
SELECT * FROM jsonb_populate_recordset(NULL::jc, '[{"id":5,"v":"z"},{"jt_id":6}]');
INSERT INTO jc SELECT * FROM jsonb_populate_recordset(NULL::jc, '[{"id":20,"jt_id":2,"v":"new"}]');
SELECT * FROM jc ORDER BY id;
SELECT p.* FROM jc, json_populate_record(jc, '{"v":"over"}') p ORDER BY id;
SELECT DISTINCT raw FROM jt;
SELECT raw FROM jt ORDER BY raw;
SELECT raw = raw FROM jt;
SELECT count(*) FROM jt GROUP BY raw;
SELECT raw FROM jt UNION SELECT raw FROM jt;
SELECT json_agg(raw ORDER BY raw) FROM jt;
SELECT count(DISTINCT raw) FROM jt;
SELECT count(DISTINCT doc) FROM jt;
SELECT jt.id, e.value FROM jt CROSS JOIN LATERAL jsonb_each(jt.doc) e ORDER BY 1, 2;
SELECT jt.id, k FROM jt JOIN jsonb_object_keys(jt.doc) k ON k <> 'age' ORDER BY 1, 2;
SELECT jt.id, g FROM jt LEFT JOIN LATERAL generate_series(1, jt.id) g ON g > 1 ORDER BY 1, 2;
SELECT id, l.n, l.ord FROM jt LEFT JOIN unnest(jt.tags) WITH ORDINALITY AS l(n, ord) ON true ORDER BY 1, 3;
CREATE UNIQUE INDEX jt_doc ON jt (doc);
SELECT id FROM jt WHERE doc = '{"age":25}';
INSERT INTO jt (id, doc) VALUES (4, '{"age":25.0}');
CREATE TABLE jk (k jsonb PRIMARY KEY, d jsonb DEFAULT '{"a": 1}', CHECK (jsonb_typeof(d) = 'object'));
INSERT INTO jk VALUES ('"b"'), ('2'), ('1'), ('{"z":1}');
INSERT INTO jk VALUES ('3', '[1]');
INSERT INTO jk VALUES ('1.0');
SELECT * FROM jk WHERE k > '1' ORDER BY k;
\d jk
\d jt
COPY (SELECT id, doc, raw FROM jt ORDER BY id) TO STDOUT;
COPY (SELECT id, doc, raw FROM jt ORDER BY id) TO STDOUT WITH (FORMAT csv);
COPY jc FROM STDIN;
30	1	{"a":1}
\.
SELECT v::jsonb->'a' FROM jc WHERE id = 30;
CREATE VIEW jv AS SELECT jt.id, jt.doc->>'age' AS age, jt.doc['langs'][0] AS l0, json_build_object('id', jt.id, 'n', jt.name) AS o, jt.doc @> '{"age": 25}' AS is25 FROM jt;
CREATE VIEW jv2 AS SELECT e.key, e.value, a.value AS av FROM jsonb_each('{"a":1}') e, json_array_elements('[1]') a;
CREATE VIEW jv3 AS SELECT json_agg(t) AS a, jsonb_object_agg(t.id, t.v ORDER BY t.id) AS b FROM jc t;
SELECT pg_get_viewdef('jv'), pg_get_viewdef('jv2');
SELECT id, age, l0 FROM jv ORDER BY id;
SELECT column_name, data_type, udt_name FROM information_schema.columns WHERE table_name = 'jt' ORDER BY ordinal_position;
SELECT ARRAY['{"a":1}'::jsonb, '2'], ARRAY['{"a": "b c"}'::json];
DROP VIEW jv, jv2, jv3;
DROP TABLE jt, jc, jk;
-- whole rows, joins, literals, deparsing
CREATE TABLE a (id int, d jsonb, j json);
INSERT INTO a VALUES (1,'{"x":[1,2,3],"y":{"z":"q"}}','{"x":1}'),(2,'[]','[]');
SELECT a.*, to_json(a.*) FROM a ORDER BY id;
SELECT to_json(a), count(*) FROM a GROUP BY id, d;
SELECT (SELECT to_jsonb(a)) FROM a ORDER BY id;
SELECT id FROM a WHERE d->'y'->>'z' = 'q' AND d#>>'{x,0}' = '1' AND NOT d ? 'w';
SELECT id FROM a WHERE d IN ('[]', '1');
SELECT CASE WHEN d IS NULL THEN 'n' ELSE jsonb_typeof(d) END FROM a ORDER BY id;
SELECT coalesce(d->'nope', '"dflt"') FROM a ORDER BY id;
SELECT max(d) FROM a;
SELECT a.id, b.id FROM a JOIN a b ON a.d = b.d ORDER BY 1;
SELECT x->>'n' AS n, sum((x->>'v')::numeric) FROM jsonb_array_elements('[{"n":"p","v":1.5},{"n":"q","v":2},{"n":"p","v":3}]') x GROUP BY x->>'n' ORDER BY 1;
SELECT x->>'n', count(*) FROM jsonb_array_elements('[{"n":"p"},{"n":"q"}]') AS t(x) GROUP BY 1 ORDER BY 1;
SELECT to_json(e) FROM json_each('{"a":1}') e;
SELECT to_json(g) FROM generate_series(1,2) g;
SELECT row_to_json(g) FROM generate_series(1,2) WITH ORDINALITY g;
SELECT row_to_json(x) FROM (VALUES (1,'a'),(2,'b')) x(id, nm);
WITH c AS (SELECT 1 AS p, 'z' AS q) SELECT row_to_json(c), jsonb_build_object('c', c) FROM c;
SELECT jsonb_agg(to_jsonb(x) - 'q') FROM (SELECT 1 AS p, 2 AS q) x;
SELECT array_to_json(array_agg(x)) FROM (SELECT 1 AS p) x;
SELECT array_agg(j->'x') FROM a;
SELECT to_json(ARRAY[ROW(1,2)]);
SELECT row_to_json(ROW('2024-01-01'::date, 1.0, 'x'::varchar(3)));
SELECT json_build_object(1.5, 2, true, 3, date '2024-01-02', 4);
SELECT jsonb_build_object('a', NULL::text) -> 'a' IS NULL, jsonb_build_object('a', NULL::text) ->> 'a' IS NULL;
SELECT '{"a":1}'::jsonb -> NULL, NULL::jsonb || '1', NULL::jsonb @> '1', to_jsonb(NULL::text), jsonb_pretty(NULL);
SELECT json_agg(x) FROM generate_series(1,3) x;
SELECT json_agg(x) FROM unnest(ARRAY['{"a":1}'::jsonb, '2']) x;
SELECT string_agg(d::text, ';' ORDER BY id) FROM a;
SELECT '123456789012345678901234567890.123'::jsonb, '1E400'::jsonb > '1', '-0'::jsonb, '0.0'::jsonb = '0', '1e-7'::jsonb;
SELECT '1e131072'::jsonb;
SELECT '[[1,[2,[3]]]]'::jsonb #> '{0,1,1,0}', '[1]'::jsonb #> '{x}', '[1]'::json #> '{ 0}', '[1]'::jsonb #> '{+0}';
SELECT '{"a":{"b":{"c":1}}}'::jsonb @> '{"a":{"b":{}}}', '[[1,2]]'::jsonb @> '[[2]]', '[[1,2]]'::jsonb @> '[2]', '{"a":null}'::jsonb @> '{"a":null}', '{}'::jsonb @> '{"a":null}';
SELECT '{"a":1}' -> 'a';
SELECT '{"a":1}'::json || '{}'::json;
SELECT '{"a":1}'::json = '{}'::json;
SELECT '{"a":1}'::jsonb -> 1.5;
SELECT jsonb '{"a":1}', json '[1]';
SELECT d, d || '{"n":1}' FROM a WHERE id = 1;
INSERT INTO a VALUES (3, 'oops', NULL);
INSERT INTO a (id, d) VALUES (4, jsonb_build_object('t', now() IS NOT NULL)) RETURNING d;
SELECT * FROM json_to_record('{"a":1,"A":2}') AS t("A" int, a smallint);
SELECT * FROM json_to_record('{"a":70000}') AS t(a smallint);
SELECT * FROM json_to_recordset('[{"a":"x"},{"a":null},{"a":true},{"a":1.50}]') AS t(a text);
SELECT * FROM json_to_record('{"a":"[1]","b":"s","c":[],"d":["a",null,"b c"]}') AS t(a jsonb, b jsonb, c int[], d text[]);
SELECT * FROM json_to_record('{"a":"{1,2}"}') AS t(a int[]);
SELECT json_to_record('{"a":1}');
SELECT jsonb_populate_record(NULL::a, '{"id":9,"d":{"q":1}}');
SELECT row_to_json(x) FROM jsonb_populate_record(NULL::a, '{"id":9,"d":{"q":1}}') x;
SELECT jsonb_object_agg(k, v) FROM (VALUES ('b',1),('a',2),('b',3)) t(k,v);
SELECT json_agg(json_build_array(x, x*2)) FROM generate_series(1,2) x;
DROP TABLE a;
CREATE TABLE w (w int, x text);
INSERT INTO w VALUES (1,'a');
SELECT to_json(w), to_json(w.*), count(w.*) FROM w GROUP BY w.w;
SELECT to_json(w.*) FROM w;
SELECT to_json(zz.*) FROM w;
SELECT (w.*) IS NULL FROM w;
CREATE VIEW vw AS SELECT to_json(q) AS a, json_agg(e) AS b FROM w q, LATERAL json_array_elements('[1]') e, generate_series(1, q.w) g GROUP BY q.*;
CREATE VIEW vw2 AS SELECT to_json(q) AS a, e AS b, e.value, g FROM w q CROSS JOIN LATERAL jsonb_each(to_jsonb(q)) f LEFT JOIN json_array_elements('[1]') e ON true, generate_series(1, q.w) g;
SELECT pg_get_viewdef('vw2'), pg_get_viewdef('vw2', true);
SELECT * FROM vw2;
SELECT bytea '\x01', jsonb '{"a":[1]}' -> 'a';
DROP TABLE w CASCADE;
-- subscripting and subscript assignment (after PostgreSQL's jsonb.sql)
CREATE TABLE sj (id int, j jsonb);
INSERT INTO sj VALUES (1,'{}'),(2,'{"key":"value"}'),(3,NULL);
insert into test_jsonb_subscript values
(1, '{}'), -- empty jsonb
(2, '{"key": "value"}'); -- jsonb with data

-- update empty jsonb
update test_jsonb_subscript set test_json['a'] = '1' where id = 1;
select * from test_jsonb_subscript;

-- update jsonb with some data
update test_jsonb_subscript set test_json['a'] = '1' where id = 2;
select * from test_jsonb_subscript;

-- replace jsonb
update test_jsonb_subscript set test_json['a'] = '"test"';
select * from test_jsonb_subscript;

-- replace by object
update test_jsonb_subscript set test_json['a'] = '{"b": 1}'::jsonb;
select * from test_jsonb_subscript;

-- replace by array
update test_jsonb_subscript set test_json['a'] = '[1, 2, 3]'::jsonb;
select * from test_jsonb_subscript;

-- use jsonb subscription in where clause
select * from test_jsonb_subscript where test_json['key'] = '"value"';
select * from test_jsonb_subscript where test_json['key_doesnt_exists'] = '"value"';
select * from test_jsonb_subscript where test_json['key'] = '"wrong_value"';

-- NULL
update test_jsonb_subscript set test_json[NULL] = '1';
update test_jsonb_subscript set test_json['another_key'] = NULL;
select * from test_jsonb_subscript;

-- NULL as jsonb source
insert into test_jsonb_subscript values (3, NULL);
update test_jsonb_subscript set test_json['a'] = '1' where id = 3;
select * from test_jsonb_subscript;

update test_jsonb_subscript set test_json = NULL where id = 3;
update test_jsonb_subscript set test_json[0] = '1';
select * from test_jsonb_subscript;

-- Fill the gaps logic
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '[0]');

update test_jsonb_subscript set test_json[5] = '1';
select * from test_jsonb_subscript;

update test_jsonb_subscript set test_json[-4] = '1';
select * from test_jsonb_subscript;

update test_jsonb_subscript set test_json[-8] = '1';
select * from test_jsonb_subscript;

-- keep consistent values position
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '[]');

update test_jsonb_subscript set test_json[5] = '1';
select * from test_jsonb_subscript;

-- create the whole path
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{}');
update test_jsonb_subscript set test_json['a'][0]['b'][0]['c'] = '1';
select * from test_jsonb_subscript;

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{}');
update test_jsonb_subscript set test_json['a'][2]['b'][2]['c'][2] = '1';
select * from test_jsonb_subscript;

-- create the whole path with already existing keys
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{"b": 1}');
update test_jsonb_subscript set test_json['a'][0] = '2';
select * from test_jsonb_subscript;

-- the start jsonb is an object, first subscript is treated as a key
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{}');
update test_jsonb_subscript set test_json[0]['a'] = '1';
select * from test_jsonb_subscript;

-- the start jsonb is an array
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '[]');
update test_jsonb_subscript set test_json[0]['a'] = '1';
update test_jsonb_subscript set test_json[2]['b'] = '2';
select * from test_jsonb_subscript;

-- overwriting an existing path
delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{}');
update test_jsonb_subscript set test_json['a']['b'][1] = '1';
update test_jsonb_subscript set test_json['a']['b'][10] = '1';
select * from test_jsonb_subscript;

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '[]');
update test_jsonb_subscript set test_json[0][0][0] = '1';
update test_jsonb_subscript set test_json[0][0][1] = '1';
select * from test_jsonb_subscript;

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{}');
update test_jsonb_subscript set test_json['a']['b'][10] = '1';
update test_jsonb_subscript set test_json['a'][10][10] = '1';
select * from test_jsonb_subscript;

-- an empty sub element

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{"a": {}}');
update test_jsonb_subscript set test_json['a']['b']['c'][2] = '1';
select * from test_jsonb_subscript;

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{"a": []}');
update test_jsonb_subscript set test_json['a'][1]['c'][2] = '1';
select * from test_jsonb_subscript;

-- trying replace assuming a composite object, but it's an element or a value

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, '{"a": 1}');
update test_jsonb_subscript set test_json['a']['b'] = '1';
update test_jsonb_subscript set test_json['a']['b']['c'] = '1';
update test_jsonb_subscript set test_json['a'][0] = '1';
update test_jsonb_subscript set test_json['a'][0]['c'] = '1';
update test_jsonb_subscript set test_json['a'][0][0] = '1';

-- trying replace assuming a composite object, but it's a raw scalar

delete from test_jsonb_subscript;
insert into test_jsonb_subscript values (1, 'null');
update test_jsonb_subscript set test_json[0] = '1';
update test_jsonb_subscript set test_json[0][0] = '1';

-- try some things with short-header and toasted subscript values

drop table test_jsonb_subscript;
create temp table test_jsonb_subscript (
       id text,
       test_json jsonb
);

insert into test_jsonb_subscript values('foo', '{"foo": "bar"}');
drop table if exists test_jsonb_subscript;
UPDATE sj SET j['a'] = '1', j['b'][2] = 'true' WHERE id = 1 RETURNING j;
UPDATE sj SET j['a'] = '1', j = '{}' WHERE id = 1;
UPDATE sj SET j['a'] = '{bad';
SELECT * FROM jsonb_to_recordset('[{"a":1}]') AS x(a int) WHERE x.a = 1;
SELECT * FROM json_populate_record(ROW(1,2), '{"a":5}') AS x(a int, b int);
SELECT * FROM json_populate_record(ROW(1,2), '{"f1":5}');
DROP TABLE sj;
