-- ANALYZE: pg_stats, pg_statistic, and the sizes in pg_class
CREATE SCHEMA an; SET search_path = an;
CREATE TYPE an.mood AS ENUM ('sad', 'ok', 'happy');
CREATE TABLE a (id int, few int, skew int, t text, c char(6), v varchar(20), n numeric, ts timestamp, b boolean, m an.mood, f float8, d date, arr int[], by bytea, nul int, i2 smallint, i8 bigint, iv interval, bi bit(5), j jsonb);
INSERT INTO a SELECT i, i % 7, CASE WHEN i % 10 < 6 THEN 1 WHEN i % 10 < 8 THEN 2 ELSE i END, 'text ' || i, 'c' || i % 3, repeat('v', i % 20), i * 1.5, '2024-01-01'::timestamp + i * interval '1 hour', i % 3 = 0,
  (ARRAY['sad', 'ok', 'happy'])[i % 3 + 1]::an.mood, i / 3.0, '2024-01-01'::date + i % 30, ARRAY[i % 2, i % 3], decode(lpad(to_hex(i), 4, '0'), 'hex'), CASE WHEN i % 4 = 0 THEN i END, i % 100, -i, (i % 5) * interval '1 day', (i % 32)::bit(5), NULL
  FROM generate_series(1, 1000) i;
SELECT relpages, reltuples FROM pg_class WHERE oid = 'a'::regclass;
ANALYZE a;
SELECT relpages, reltuples FROM pg_class WHERE oid = 'a'::regclass;
SELECT attname, inherited, null_frac, avg_width, n_distinct, most_common_vals, most_common_freqs FROM pg_stats WHERE tablename = 'a' ORDER BY attnum;
SELECT attname, histogram_bounds, correlation FROM pg_stats WHERE tablename = 'a' AND attname NOT IN ('arr', 'j') ORDER BY attnum;
SELECT staattnum, stakind1, stakind2, stakind3, staop1, staop2, staop3, stacoll1, stacoll2, array_length(stanumbers1, 1) AS n1, stanumbers2, stanumbers3 FROM pg_statistic WHERE starelid = 'a'::regclass AND staattnum <> 13 ORDER BY 1;
-- some columns, unknown ones, twice
CREATE TABLE b (x int, y text);
ANALYZE b;
SELECT relpages, reltuples FROM pg_class WHERE relname = 'b';
INSERT INTO b SELECT i, NULL FROM generate_series(1, 50) i;
ANALYZE b (x);
ANALYZE b (z);
ANALYZE b (x, x);
SELECT attname, null_frac, n_distinct, histogram_bounds FROM pg_stats WHERE tablename = 'b';
ANALYZE b;
SELECT attname, null_frac, avg_width, n_distinct, correlation FROM pg_stats WHERE tablename = 'b' ORDER BY 1;
SET default_statistics_target = 5;
ANALYZE b;
SELECT attname, histogram_bounds FROM pg_stats WHERE tablename = 'b' ORDER BY 1;
RESET default_statistics_target;
-- what happens to them
ALTER TABLE b RENAME COLUMN x TO xx;
SELECT attname FROM pg_stats WHERE tablename = 'b' ORDER BY 1;
ALTER TABLE b DROP COLUMN y;
SELECT attname, n_distinct FROM pg_stats WHERE tablename = 'b' ORDER BY 1;
TRUNCATE b;
SELECT relpages, reltuples FROM pg_class WHERE relname = 'b';
SELECT count(*) FROM pg_stats WHERE tablename = 'b';
INSERT INTO b SELECT i FROM generate_series(1, 3000) i;
CREATE INDEX b_x ON b (xx);
SELECT relpages, reltuples FROM pg_class WHERE relname = 'b';
VACUUM b;
VACUUM (ANALYZE) b;
SELECT n_distinct, correlation FROM pg_stats WHERE tablename = 'b';
-- wide values, and nothing but nulls
CREATE TABLE w (t text, z int);
INSERT INTO w SELECT CASE WHEN i % 2 = 0 THEN repeat('x', 1100) || i ELSE 'short' END, NULL FROM generate_series(1, 20) i;
ANALYZE w;
SELECT attname, null_frac, avg_width, n_distinct, most_common_vals, histogram_bounds FROM pg_stats WHERE tablename = 'w' ORDER BY 1;
-- partitions and inheritance
CREATE TABLE p (k int, s text) PARTITION BY RANGE (k);
CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100);
CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (100) TO (200);
INSERT INTO p SELECT i, i % 4 FROM generate_series(0, 199) i;
ANALYZE p;
SELECT relname, relpages, reltuples FROM pg_class WHERE relname IN ('p', 'p1', 'p2') ORDER BY 1;
SELECT tablename, attname, inherited, n_distinct, most_common_vals FROM pg_stats WHERE tablename IN ('p', 'p1', 'p2') ORDER BY 1, 2, 3;
CREATE TABLE top (k int); CREATE TABLE sub (e int) INHERITS (top);
INSERT INTO top SELECT generate_series(1, 10); INSERT INTO sub SELECT i % 3, i FROM generate_series(1, 10) i;
ANALYZE top;
SELECT tablename, attname, inherited, n_distinct FROM pg_stats WHERE tablename IN ('top', 'sub') ORDER BY 1, 2, 3;
-- only for those who may read the column
CREATE ROLE an_other; GRANT USAGE ON SCHEMA an TO an_other; GRANT SELECT (xx) ON b TO an_other;
SET ROLE an_other;
SELECT tablename, attname FROM pg_stats WHERE schemaname = 'an';
ANALYZE b;
RESET ROLE;
SET client_min_messages = warning;
DROP SCHEMA an CASCADE; DROP ROLE an_other;
