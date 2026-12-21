-- Sequences (commands/sequence.c) and identity columns
DROP TABLE IF EXISTS sq_t, sq_id, sq_id2, sq_own, sq_dump CASCADE;
DROP SEQUENCE IF EXISTS s1, s2, s3, s4, s5, s_cyc, s_neg, s_small, s_ren, s_ren2, s_dump_seq CASCADE;

-- CREATE SEQUENCE and nextval/currval/lastval/setval
CREATE SEQUENCE s1;
SELECT nextval('s1'), nextval('s1'), currval('s1'), lastval();
SELECT * FROM s1;
SELECT last_value, is_called FROM s1;
SELECT setval('s1', 10);
SELECT nextval('s1');
SELECT setval('s1', 20, false);
SELECT nextval('s1'), nextval('s1');
SELECT setval('s1', 0);
SELECT setval('s1', 9223372036854775807);
CREATE SEQUENCE s1;
CREATE SEQUENCE IF NOT EXISTS s1;
SELECT currval('s2');
CREATE SEQUENCE s2 INCREMENT BY 5 START WITH 100;
SELECT currval('s2');
SELECT nextval('s2'), nextval('s2');
SELECT lastval();
SELECT nextval('nosuch');
SELECT nextval('s2'::regclass);
SELECT nextval('"s2"');
SELECT currval('public.s2');

-- options
CREATE SEQUENCE s3 AS smallint INCREMENT 3 MINVALUE 10 MAXVALUE 20 START 11 CACHE 1 NO CYCLE;
SELECT nextval('s3'), nextval('s3'), nextval('s3'), nextval('s3');
SELECT nextval('s3');
CREATE SEQUENCE s_cyc MINVALUE 1 MAXVALUE 3 CYCLE;
SELECT nextval('s_cyc') FROM generate_series(1, 7);
CREATE SEQUENCE s_neg INCREMENT -2;
SELECT nextval('s_neg'), nextval('s_neg'), nextval('s_neg');
SELECT * FROM s_neg;
CREATE SEQUENCE s_small AS smallint;
SELECT nextval('s_small');
SELECT setval('s_small', 32767);
SELECT nextval('s_small');
CREATE SEQUENCE s4 MINVALUE 10 MAXVALUE 5;
CREATE SEQUENCE s4 START 50 MAXVALUE 20;
CREATE SEQUENCE s4 START 1 MINVALUE 5;
CREATE SEQUENCE s4 INCREMENT 0;
CREATE SEQUENCE s4 CACHE 0;
CREATE SEQUENCE s4 AS text;
CREATE SEQUENCE s4 AS smallint MAXVALUE 100000;
CREATE SEQUENCE s4 AS smallint MINVALUE -100000;
CREATE SEQUENCE s4 INCREMENT 1 INCREMENT 2;
CREATE SEQUENCE s4 NO MINVALUE NO MAXVALUE NO CYCLE;
SELECT nextval('s4');
SELECT setval('s4', 5, true), currval('s4');
SELECT setval('s4', 0, true);

-- catalogs
SELECT relname, relkind FROM pg_class WHERE relname IN ('s1', 's2', 's3', 's4', 's_cyc', 's_neg', 's_small') ORDER BY 1;
SELECT c.relname, s.seqtypid::regtype, s.seqstart, s.seqincrement, s.seqmax, s.seqmin, s.seqcache, s.seqcycle
  FROM pg_sequence s JOIN pg_class c ON c.oid = s.seqrelid WHERE c.relname LIKE 's%' ORDER BY 1;
SELECT sequencename, data_type, start_value, min_value, max_value, increment_by, cycle, cache_size, last_value
  FROM pg_sequences WHERE sequencename LIKE 's%' ORDER BY 1;
SELECT sequence_name, data_type, numeric_precision, start_value, minimum_value, maximum_value, increment, cycle_option
  FROM information_schema.sequences WHERE sequence_name LIKE 's%' ORDER BY 1;
\d s3
\d s_cyc
\ds s*

-- ALTER SEQUENCE
ALTER SEQUENCE s2 INCREMENT BY 1;
SELECT nextval('s2');
ALTER SEQUENCE s2 RESTART;
SELECT nextval('s2');
ALTER SEQUENCE s2 RESTART WITH 500;
SELECT nextval('s2');
ALTER SEQUENCE s2 START WITH 7 RESTART;
SELECT nextval('s2');
ALTER SEQUENCE s2 MAXVALUE 6;
ALTER SEQUENCE s2 MAXVALUE 1000 CYCLE;
ALTER SEQUENCE s2 AS smallint;
ALTER SEQUENCE s2 AS integer MAXVALUE 10;
\d s2
ALTER SEQUENCE nosuch RESTART;
ALTER SEQUENCE IF EXISTS nosuch RESTART;
ALTER SEQUENCE s2 RENAME TO s_ren;
SELECT nextval('s_ren');
ALTER SEQUENCE s_ren RENAME TO s1;
ALTER TABLE s_ren RENAME TO s_ren2;
SELECT nextval('s_ren2');

-- serial columns are owned sequences
CREATE TABLE sq_t (id serial PRIMARY KEY, b bigserial, v text);
INSERT INTO sq_t (v) VALUES ('a'), ('b');
SELECT * FROM sq_t ORDER BY id;
SELECT currval('sq_t_id_seq'), currval('sq_t_b_seq');
SELECT setval('sq_t_id_seq', 100);
INSERT INTO sq_t (v) VALUES ('c') RETURNING id, b;
SELECT pg_get_serial_sequence('sq_t', 'id'), pg_get_serial_sequence('sq_t', 'v');
SELECT * FROM sq_t_id_seq;
ALTER SEQUENCE sq_t_id_seq INCREMENT BY 10;
INSERT INTO sq_t (v) VALUES ('d') RETURNING id;
\d sq_t
\d sq_t_id_seq
DROP SEQUENCE sq_t_id_seq;
SELECT sequencename, start_value, increment_by, last_value FROM pg_sequences WHERE sequencename LIKE 'sq_t%' ORDER BY 1;

-- OWNED BY
CREATE TABLE sq_own (a int, b int);
CREATE SEQUENCE s5 OWNED BY sq_own.a;
ALTER SEQUENCE s5 OWNED BY sq_own.nosuch;
ALTER SEQUENCE s5 OWNED BY nosuch.a;
ALTER SEQUENCE s5 OWNED BY NONE;
ALTER SEQUENCE s5 OWNED BY sq_own.b;
\d s5
ALTER TABLE sq_own DROP COLUMN b;
SELECT count(*) FROM pg_class WHERE relname = 's5';
CREATE SEQUENCE s5;
ALTER TABLE sq_own ALTER COLUMN a SET DEFAULT nextval('s5');
INSERT INTO sq_own DEFAULT VALUES;
SELECT * FROM sq_own;
DROP SEQUENCE s5;
DROP SEQUENCE s5 CASCADE;
\d sq_own

-- identity columns
CREATE TABLE sq_id (id int GENERATED ALWAYS AS IDENTITY, v text);
INSERT INTO sq_id (v) VALUES ('a'), ('b');
INSERT INTO sq_id (id, v) VALUES (10, 'c');
INSERT INTO sq_id (id, v) OVERRIDING SYSTEM VALUE VALUES (10, 'c');
INSERT INTO sq_id (id, v) VALUES (DEFAULT, 'd');
INSERT INTO sq_id (id, v) OVERRIDING USER VALUE VALUES (99, 'e');
UPDATE sq_id SET id = 5 WHERE v = 'a';
UPDATE sq_id SET id = DEFAULT WHERE v = 'a';
SELECT * FROM sq_id ORDER BY v;
\d sq_id
\d sq_id_id_seq
SELECT attname, attidentity, atthasdef FROM pg_attribute WHERE attrelid = 'sq_id'::regclass AND attnum > 0 ORDER BY attnum;
SELECT column_name, is_identity, identity_generation, identity_start, identity_increment, identity_maximum, identity_minimum, identity_cycle, column_default, is_nullable
  FROM information_schema.columns WHERE table_name = 'sq_id' ORDER BY ordinal_position;
SELECT pg_get_serial_sequence('sq_id', 'id');
CREATE TABLE sq_id2 (
  a bigint GENERATED BY DEFAULT AS IDENTITY (START WITH 100 INCREMENT BY 10),
  b smallint GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME sq_b_seq MAXVALUE 3),
  c text);
INSERT INTO sq_id2 (c) VALUES ('x');
INSERT INTO sq_id2 (a, c) VALUES (1, 'y');
INSERT INTO sq_id2 (c) VALUES ('z'), ('w');
INSERT INTO sq_id2 (c) VALUES ('overflow');
SELECT * FROM sq_id2 ORDER BY c;
\d sq_id2
CREATE TABLE sq_bad (a text GENERATED ALWAYS AS IDENTITY);
CREATE TABLE sq_bad (a int GENERATED ALWAYS AS IDENTITY DEFAULT 1);
CREATE TABLE sq_bad (a int GENERATED ALWAYS AS IDENTITY GENERATED BY DEFAULT AS IDENTITY);
CREATE TABLE sq_bad (a serial GENERATED ALWAYS AS IDENTITY);
CREATE TABLE sq_bad (a int GENERATED ALWAYS AS IDENTITY NULL);

-- ALTER TABLE ... identity
ALTER TABLE sq_id ALTER COLUMN id SET GENERATED BY DEFAULT;
INSERT INTO sq_id (id, v) VALUES (50, 'f');
ALTER TABLE sq_id ALTER COLUMN id RESTART WITH 1000;
INSERT INTO sq_id (v) VALUES ('g');
ALTER TABLE sq_id ALTER COLUMN id SET INCREMENT BY 2 SET MAXVALUE 2000;
INSERT INTO sq_id (v) VALUES ('h');
SELECT * FROM sq_id ORDER BY v;
ALTER TABLE sq_id ALTER COLUMN v ADD GENERATED ALWAYS AS IDENTITY;
ALTER TABLE sq_id ALTER COLUMN v SET GENERATED ALWAYS;
ALTER TABLE sq_id ALTER COLUMN id ADD GENERATED ALWAYS AS IDENTITY;
ALTER TABLE sq_id ALTER COLUMN id DROP IDENTITY;
ALTER TABLE sq_id ALTER COLUMN id DROP IDENTITY;
ALTER TABLE sq_id ALTER COLUMN id DROP IDENTITY IF EXISTS;
SELECT count(*) FROM pg_class WHERE relname = 'sq_id_id_seq';
ALTER TABLE sq_id ALTER COLUMN id ADD GENERATED BY DEFAULT AS IDENTITY (START 7);
INSERT INTO sq_id (v) VALUES ('i');
SELECT * FROM sq_id WHERE v = 'i';
DROP SEQUENCE sq_id_id_seq;
ALTER SEQUENCE sq_id_id_seq OWNED BY NONE;
\d sq_id

-- pg_dump style restore of a serial and an identity column
CREATE TABLE sq_dump (id integer NOT NULL, j integer NOT NULL, v text);
CREATE SEQUENCE public.s_dump_seq
    AS integer
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1;
ALTER SEQUENCE public.s_dump_seq OWNED BY public.sq_dump.id;
ALTER TABLE ONLY sq_dump ALTER COLUMN id SET DEFAULT nextval('public.s_dump_seq'::regclass);
ALTER TABLE sq_dump ALTER COLUMN j ADD GENERATED ALWAYS AS IDENTITY (
    SEQUENCE NAME public.sq_dump_j_seq
    START WITH 1
    INCREMENT BY 1
    NO MINVALUE
    NO MAXVALUE
    CACHE 1
);
SELECT pg_catalog.setval('public.s_dump_seq', 41, true);
SELECT pg_catalog.setval('public.sq_dump_j_seq', 7, false);
INSERT INTO sq_dump (v) VALUES ('r');
SELECT * FROM sq_dump;
\d sq_dump

-- sequences in transactions: nextval is not rolled back
BEGIN;
SELECT nextval('s4');
ROLLBACK;
SELECT currval('s4'), nextval('s4');

DROP TABLE sq_t, sq_id, sq_id2, sq_own, sq_dump;
SELECT relname FROM pg_class WHERE relkind = 'S' AND relname LIKE 's%' ORDER BY 1;
DROP SEQUENCE s1, s3, s_cyc;
DROP SEQUENCE s1;
DROP SEQUENCE IF EXISTS s1;
DROP TABLE s_neg;
DROP SEQUENCE s_neg, s_small, s4, s_ren2;

-- more: serial and identity columns through ALTER TABLE, option errors
DROP TABLE IF EXISTS sx, sx2, sx3 CASCADE;
DROP SEQUENCE IF EXISTS sx_id_seq, sz;
CREATE SEQUENCE sx_id_seq;
CREATE TABLE sx (id serial, v text);
\d sx
SELECT pg_get_serial_sequence('sx', 'id');
INSERT INTO sx (v) VALUES ('a'), ('b');
ALTER TABLE sx ADD COLUMN s2 serial;
ALTER TABLE sx ADD COLUMN i2 bigint GENERATED BY DEFAULT AS IDENTITY (START 500);
SELECT * FROM sx ORDER BY id;
ALTER TABLE sx RENAME COLUMN id TO ident;
ALTER TABLE sx RENAME TO sx2;
\d sx2
INSERT INTO sx2 (v) VALUES ('c') RETURNING *;
SELECT nextval('sx2');
SELECT nextval('sx2'::regclass);
ALTER TABLE sx2 DROP COLUMN i2;
SELECT relname FROM pg_class WHERE relkind = 'S' AND relname LIKE 'sx%' ORDER BY 1;
ALTER SEQUENCE sx1_id_seq AS bigint;
ALTER SEQUENCE sx_id_seq1 AS smallint RESTART WITH 7;
INSERT INTO sx2 (v) VALUES ('d') RETURNING ident;
\d sx_id_seq1
TRUNCATE sx2 RESTART IDENTITY;
INSERT INTO sx2 (v) VALUES ('e') RETURNING *;
SELECT last_value AS lv, is_called FROM sx_id_seq1 s;
SELECT s.last_value FROM sx_id_seq1 AS s(last_value);
CREATE SEQUENCE sz SEQUENCE NAME foo;
CREATE SEQUENCE sz OWNED BY sx2;
CREATE SEQUENCE sz OWNED BY sx_id_seq.last_value;
CREATE SEQUENCE sz START 1.5;
CREATE SEQUENCE sz INCREMENT 99999999999999999999;
CREATE SEQUENCE sz AS nosuchtype;
CREATE SEQUENCE sz MAXVALUE 10 START 10 INCREMENT -1;
SELECT nextval('sz'), nextval('sz');
SELECT * FROM pg_sequences WHERE sequencename = 'sz';
ALTER SEQUENCE sz NO MINVALUE;
ALTER SEQUENCE sz INCREMENT 1;
\d sz
ALTER SEQUENCE sz OWNED BY sx2.v;
SELECT pg_get_serial_sequence('sx2', 'v');
CREATE TABLE sx3 (a int GENERATED ALWAYS AS IDENTITY (OWNED BY sx2.v));
\d sx3
\d sx3_a_seq
DROP TABLE sx3;
CREATE TABLE sx3 (a int GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME sz));
CREATE TABLE sx3 (a int GENERATED ALWAYS AS IDENTITY (AS bigint));
CREATE TABLE sx3 (a int GENERATED ALWAYS AS IDENTITY (START 5 START 6));
CREATE TABLE sx3 (a int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, b text);
INSERT INTO sx3 (b) VALUES ('x') RETURNING *;
INSERT INTO sx3 (a, b) VALUES (1, 'y');
INSERT INTO sx3 (b) SELECT 'z' RETURNING *;
ALTER TABLE sx3 ALTER COLUMN a DROP NOT NULL;
ALTER TABLE sx3 ALTER COLUMN a SET DEFAULT 5;
ALTER TABLE sx3 ALTER COLUMN b ADD GENERATED ALWAYS AS IDENTITY;
ALTER TABLE sx3 ALTER COLUMN a SET GENERATED ALWAYS SET START 1 RESTART;
INSERT INTO sx3 (a, b) SELECT 9, 'w';
INSERT INTO sx3 (a, b) OVERRIDING USER VALUE SELECT 9, 'w' RETURNING *;
UPDATE sx3 SET a = DEFAULT WHERE b = 'w' RETURNING *;
COPY sx3 FROM stdin;
77	copied
\.
SELECT * FROM sx3 ORDER BY a;
DROP TABLE sx2, sx3;
SELECT relname FROM pg_class WHERE relkind = 'S' AND relname LIKE 's%' ORDER BY 1;
DROP SEQUENCE sx_id_seq;
