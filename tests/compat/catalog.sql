-- system catalogs, information_schema, psql describe commands
CREATE TABLE tst_a (id serial PRIMARY KEY, code varchar(10) NOT NULL UNIQUE DEFAULT 'x', qty int DEFAULT -1, price numeric(10,2) DEFAULT 1.50, flag boolean DEFAULT true, created timestamptz DEFAULT now(), d date DEFAULT current_date, big bigint DEFAULT 5, note text DEFAULT 'n/a', sum2 int DEFAULT 1+2, ch char(3), t2 time(3));
CREATE TABLE tst_b (a int NOT NULL, b text, c int, PRIMARY KEY (a, c));
CREATE INDEX tst_b_b ON tst_b (b);
CREATE UNIQUE INDEX tst_b_bc ON tst_b (b, c);
\d tst_a
\d tst_b
\d tst_a_pkey
\d tst_b_bc
\d tst_a_id_seq
\dt tst*
\di tst*
\ds tst*
\d tst_nope
\dn
\du
SELECT relname, relkind, relnatts, relhasindex, relpersistence FROM pg_class WHERE relname LIKE 'tst%' ORDER BY 1;
SELECT attname, format_type(atttypid, atttypmod), attnotnull, atthasdef, attnum FROM pg_attribute WHERE attrelid = 'tst_a'::regclass AND attnum > 0 ORDER BY attnum;
SELECT a.attname, pg_get_expr(d.adbin, d.adrelid), pg_get_expr(d.adbin, d.adrelid, true) FROM pg_attrdef d JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum WHERE d.adrelid = 'tst_a'::regclass ORDER BY 1;
SELECT conname, contype, pg_get_constraintdef(oid), conkey FROM pg_constraint WHERE conrelid IN ('tst_a'::regclass, 'tst_b'::regclass) ORDER BY 1;
SELECT c.relname, i.indisunique, i.indisprimary, i.indkey, i.indnatts, pg_get_indexdef(i.indexrelid), pg_get_indexdef(i.indexrelid, 1, true) FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid WHERE i.indrelid = 'tst_b'::regclass ORDER BY 1;
SELECT a.attname FROM pg_index i JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) WHERE i.indexrelid = 'tst_b_bc'::regclass ORDER BY a.attnum;
SELECT schemaname, tablename, indexname, indexdef FROM pg_indexes WHERE tablename LIKE 'tst%' ORDER BY indexname;
SELECT schemaname, tablename, tableowner, hasindexes FROM pg_tables WHERE schemaname = 'public' AND tablename LIKE 'tst%' ORDER BY 2;
SELECT pg_get_serial_sequence('tst_a', 'id'), pg_get_serial_sequence('tst_a', 'qty');
SELECT pg_table_is_visible('tst_a'::regclass), pg_table_is_visible('pg_class'::regclass), has_table_privilege('tst_a', 'SELECT');
SELECT to_regclass('tst_a'), to_regclass('tst_nope'), to_regtype('text'), to_regtype('nope');
SELECT 'tst_a'::regclass = 'tst_a'::regclass::oid, 'tst_a'::regclass::text, 'public.tst_b'::regclass;
SELECT 'tst_nope'::text::regclass;
-- information_schema
SELECT table_catalog, table_schema, table_name, table_type, is_insertable_into FROM information_schema.tables WHERE table_name LIKE 'tst%' ORDER BY table_name;
SELECT column_name, ordinal_position, column_default, is_nullable, data_type, character_maximum_length, numeric_precision, numeric_precision_radix, numeric_scale, datetime_precision, udt_name FROM information_schema.columns WHERE table_name = 'tst_a' ORDER BY ordinal_position;
SELECT constraint_name, table_name, constraint_type, is_deferrable FROM information_schema.table_constraints WHERE table_name LIKE 'tst%' AND constraint_type <> 'CHECK' ORDER BY 1;
SELECT constraint_name, table_name, column_name, ordinal_position FROM information_schema.key_column_usage WHERE table_name LIKE 'tst%' ORDER BY 1, 4;
-- temporary-table schemas (pg_temp_N) depend on the reference server's history
SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT LIKE 'pg\_%temp\_%' ORDER BY 1;
SELECT sequence_name, data_type, start_value, increment FROM information_schema.sequences WHERE sequence_name LIKE 'tst%';
-- catalog contents that do not depend on objects
SELECT nspname FROM pg_namespace WHERE nspname NOT LIKE 'pg\_%temp\_%' ORDER BY 1;
SELECT typname, typlen, typbyval, typcategory, typdelim, typarray::regtype, typelem FROM pg_type WHERE oid IN (16, 18, 19, 20, 21, 23, 25, 26, 700, 701, 1042, 1043, 1082, 1114, 1184, 1186, 1700, 1007, 1009) ORDER BY oid;
SELECT oid, typname FROM pg_type WHERE typname IN ('int4', '_int4', 'text', '_text', 'regclass') ORDER BY oid;
SELECT amname, amtype FROM pg_am WHERE amname = 'btree';
SELECT collname, collprovider FROM pg_collation WHERE collname IN ('default', 'C', 'POSIX') ORDER BY 1;
SELECT current_schemas(true), current_schemas(false), current_schema();
SELECT rolname, rolsuper, rolcanlogin FROM pg_roles WHERE rolname = current_user;
SELECT count(*) FROM pg_policy;
SELECT count(*) FROM pg_inherits;
-- reg* types and format_type
SELECT 'pg_class'::regclass, 'pg_class'::regclass::oid, 'pg_catalog.pg_type'::regclass::oid, 'information_schema.tables'::regclass;
SELECT 'integer'::regtype, 'int4'::regtype::oid, 'timestamptz'::regtype, 'varchar'::regtype, 'character varying(10)'::regtype, 1043::regtype, 'text[]'::regtype, '_int4'::regtype, '"char"'::regtype, 'double precision'::regtype;
SELECT 'nosuchtype'::text::regtype;
SELECT 'public'::regnamespace, 'pg_catalog'::regnamespace::oid, 11::regnamespace, 0::regclass, 0::regtype;
SELECT format_type(1700, 655366), format_type(1043, 24), format_type(1042, 7), format_type(1042, -1), format_type(1042, NULL), format_type(1184, 3), format_type(23, NULL), format_type(1009, -1), format_type(0, NULL), format_type(NULL, NULL);
SELECT pg_typeof('pg_class'::regclass), pg_typeof(1::oid), pg_typeof('a'::name), pg_typeof('a'::"char"), pg_typeof(ARRAY[1,2]), pg_typeof('{a}'::text[]);
SELECT 1::oid = 1, 4294967295::oid, '-1'::oid, 'a'::name || 'b', 'abc'::"char";
-- arrays
SELECT ARRAY[1,2,3], ARRAY['a','b c', NULL, ''], ARRAY[1.5, 2], (ARRAY[1,2,3])[2], (ARRAY[1,2,3])[5], ARRAY[]::int[], '{}'::text[];
SELECT '{1,2,NULL}'::int[], '{"a b","c,d","","x\"y",NULL,"NULL"}'::text[], '[0:2]={7,8,9}'::int[], ('[0:2]={7,8,9}'::int[])[0];
SELECT array_to_string(ARRAY[1,NULL,3], ','), array_to_string(ARRAY[1,NULL,3], ',', '*'), array_upper(ARRAY[1,2], 1), array_lower(ARRAY[1,2], 1), array_length(ARRAY[1,2,3], 1), array_upper('{}'::int[], 1), cardinality(ARRAY['x','y']);
SELECT 3 = ANY(ARRAY[1,2,3]), 4 = ANY(ARRAY[1,2,3]), 3 <> ALL('{1,2}'), 1 < ALL(ARRAY[2,3]), NULL::int = ANY(ARRAY[1]), 2 = ANY(ARRAY[1,NULL]), 1 = ANY(ARRAY[1,NULL]), 1 = ANY('{}'::int[]), 'b' = ANY('{a,b}');
SELECT ARRAY[1] || ARRAY[2,3], ARRAY[1,2] || 3, 0 || ARRAY[1], ARRAY['a'] || 'b'::text, array_cat(ARRAY[1], ARRAY[2]), array_append(ARRAY[1], 2), array_prepend(0, ARRAY[1]), array_position(ARRAY['a','b'], 'b');
SELECT ARRAY[1,2] = ARRAY[1,2], ARRAY[1,2] < ARRAY[1,3], ARRAY[1] = '{1}';
SELECT array(SELECT g * 2 FROM generate_series(1, 4) g), array(SELECT relname FROM pg_class WHERE relname LIKE 'tst_a%' ORDER BY 1);
SELECT ARRAY[];
SELECT ARRAY[1, 'a'];
SELECT 1 = ANY(1);
SELECT (1)[1];
-- set-returning functions in FROM
SELECT * FROM generate_series(1, 5);
SELECT x * 2 AS doubled FROM generate_series(1, 10, 3) AS g(x);
SELECT * FROM generate_series(5, 1, -2) s;
SELECT * FROM generate_series(1::bigint, 3::bigint);
SELECT * FROM generate_series(1.5, 3.5, 0.5);
SELECT * FROM generate_series('2024-01-01'::timestamp, '2024-01-02', '6 hours');
SELECT * FROM generate_series(1, 0);
SELECT * FROM generate_series(1, 5, 0);
SELECT * FROM unnest(ARRAY['a','b','c']) WITH ORDINALITY AS u(v, n);
SELECT u, count(*) FROM unnest(ARRAY[1,1,2]) u GROUP BY u ORDER BY u;
SELECT * FROM generate_subscripts(ARRAY['x','y','z'], 1);
SELECT g.i, t.b FROM generate_series(1, 2) g(i) CROSS JOIN (VALUES ('p'), ('q')) t(b) ORDER BY 1, 2;
SELECT (SELECT string_agg(v, '-') FROM unnest(ARRAY['a','b']) v);
-- regular expressions, COLLATE, OPERATOR()
SELECT 'abc' ~ 'b', 'abc' ~* 'B', 'abc' !~ '^a', 'abc' !~* '^A', 'pg_toast' ~ '^pg_', 'customers' ~ '^(customers)$', NULL ~ 'a';
SELECT 'abc' OPERATOR(pg_catalog.~) '^a', 'b' < 'a' COLLATE "C", 'x' COLLATE pg_catalog.default = 'x';
SELECT relname FROM pg_class WHERE relname OPERATOR(pg_catalog.~) '^(tst_a)$' COLLATE pg_catalog.default;
SELECT 1 COLLATE "C";
SELECT 'a' COLLATE "nope";
SELECT 1 ~ 'a';
DROP TABLE tst_a;
DROP TABLE tst_b;
SELECT count(*) FROM pg_class WHERE relname LIKE 'tst%';
\dt tst*
