-- PARTITION BY: bounds, routing, catalogs, pruning
CREATE SCHEMA cpart; SET search_path = cpart;
CREATE TABLE m (id int, day date NOT NULL, v text) PARTITION BY RANGE (day);
INSERT INTO m VALUES (1, '2026-01-05');
CREATE TABLE m1 PARTITION OF m FOR VALUES FROM ('2026-01-01') TO ('2026-02-01');
CREATE TABLE m2 PARTITION OF m FOR VALUES FROM ('2026-02-01') TO ('2026-03-01');
CREATE TABLE m3 PARTITION OF m FOR VALUES FROM ('2026-02-15') TO ('2026-04-01');
CREATE TABLE m3 PARTITION OF m FOR VALUES FROM ('2026-04-15') TO ('2026-04-01');
CREATE TABLE m3 PARTITION OF m FOR VALUES IN ('2026-04-15');
CREATE TABLE m3 PARTITION OF m FOR VALUES FROM ('2026-03-01', 1) TO ('2026-04-01', 2);
CREATE TABLE m3 PARTITION OF m FOR VALUES FROM ('march') TO ('2026-04-01');
CREATE TABLE m3 PARTITION OF m FOR VALUES FROM (NULL) TO ('2026-04-01');
CREATE TABLE m0 PARTITION OF m FOR VALUES FROM (MINVALUE) TO ('2026-01-01');
INSERT INTO m VALUES (1, '2026-01-05', 'a'), (2, '2026-02-05', 'b'), (3, '1999-01-01', 'c') RETURNING tableoid::regclass, *;
INSERT INTO m VALUES (4, '2026-07-05', 'd');
INSERT INTO m1 VALUES (4, '2026-02-05', 'd');
CREATE TABLE md PARTITION OF m DEFAULT;
CREATE TABLE md2 PARTITION OF m DEFAULT;
INSERT INTO m VALUES (4, '2026-07-05', 'd');
CREATE TABLE m7 PARTITION OF m FOR VALUES FROM ('2026-07-01') TO ('2026-08-01');
SELECT tableoid::regclass, * FROM m ORDER BY id;
EXPLAIN (COSTS OFF) SELECT * FROM m WHERE day = '2026-01-05';
EXPLAIN (COSTS OFF) SELECT * FROM m WHERE day >= '2026-01-15' AND day < '2026-02-10';
EXPLAIN (COSTS OFF) SELECT * FROM m WHERE day IS NULL;
EXPLAIN (COSTS OFF) SELECT * FROM m WHERE day < '2026-01-01' AND day > '2026-02-01';
\d m
\d+ m
\d m2
\d+ md
-- lists, with NULL and expressions
CREATE TABLE l (a int, b text) PARTITION BY LIST (lower(b));
CREATE TABLE l1 PARTITION OF l FOR VALUES IN ('a', 'b');
CREATE TABLE l2 PARTITION OF l FOR VALUES IN ('c', NULL);
CREATE TABLE l3 PARTITION OF l FOR VALUES IN ('b');
CREATE TABLE l3 PARTITION OF l FOR VALUES IN (NULL);
INSERT INTO l VALUES (1, 'A'), (2, 'b'), (3, NULL), (4, 'C');
SELECT tableoid::regclass, * FROM l ORDER BY a;
INSERT INTO l VALUES (5, 'E');
EXPLAIN (COSTS OFF) SELECT * FROM l WHERE lower(b) = 'a';
EXPLAIN (COSTS OFF) SELECT * FROM l WHERE lower(b) IN ('b', 'c');
EXPLAIN (COSTS OFF) SELECT * FROM l WHERE lower(b) IS NULL;
-- hash
CREATE TABLE h (a int, b text) PARTITION BY HASH (a, b);
CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 0);
CREATE TABLE h1 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 1);
CREATE TABLE h2 PARTITION OF h FOR VALUES WITH (MODULUS 6, REMAINDER 2);
CREATE TABLE h5 PARTITION OF h FOR VALUES WITH (MODULUS 6, REMAINDER 5);
CREATE TABLE hx PARTITION OF h FOR VALUES WITH (MODULUS 4, REMAINDER 5);
CREATE TABLE hx PARTITION OF h FOR VALUES WITH (MODULUS 4, REMAINDER 1);
CREATE TABLE hx PARTITION OF h DEFAULT;
INSERT INTO h SELECT n, 't' || n FROM generate_series(1, 60) n;
SELECT tableoid::regclass, count(*), min(a), max(a) FROM h GROUP BY 1 ORDER BY 1;
EXPLAIN (COSTS OFF) SELECT * FROM h WHERE a = 7 AND b = 't7';
SELECT satisfies_hash_partition('h'::regclass, 3, 0, 7, 't7'::text), satisfies_hash_partition('h'::regclass, 3, 1, 7, 't7'::text), satisfies_hash_partition('h'::regclass, 3, 2, 7, 't7'::text);
-- several levels and several columns
CREATE TABLE deep (a int, b int, c int) PARTITION BY RANGE (a, b);
CREATE TABLE deep1 PARTITION OF deep FOR VALUES FROM (1, MINVALUE) TO (10, 5) PARTITION BY LIST (c);
CREATE TABLE deep11 PARTITION OF deep1 FOR VALUES IN (1, 2);
CREATE TABLE deep12 PARTITION OF deep1 DEFAULT;
CREATE TABLE deep2 (c int, x int, b int, a int);
ALTER TABLE deep2 DROP COLUMN x;
ALTER TABLE deep ATTACH PARTITION deep2 FOR VALUES FROM (10, 5) TO (MAXVALUE, MAXVALUE);
INSERT INTO deep VALUES (1, 1, 1), (10, 4, 3), (10, 5, 4), (99, NULL, 1);
INSERT INTO deep VALUES (1, 1, 1), (10, 4, 3), (10, 5, 4), (99, 0, 1);
SELECT tableoid::regclass, * FROM deep ORDER BY a, b;
EXPLAIN (COSTS OFF) SELECT * FROM deep WHERE a = 10;
EXPLAIN (COSTS OFF) SELECT * FROM deep WHERE a = 3 AND c = 2;
EXPLAIN (COSTS OFF) SELECT * FROM deep WHERE a > 20;
PREPARE p(int) AS SELECT * FROM deep WHERE a = $1 ORDER BY b;
EXECUTE p(10);
SELECT * FROM pg_partition_tree('deep') ORDER BY 1;
SELECT * FROM pg_partition_ancestors('deep11');
SELECT pg_partition_root('deep11');
SELECT relname, relkind, relispartition, relhassubclass, pg_get_expr(relpartbound, oid) FROM pg_class WHERE relnamespace = 'cpart'::regnamespace AND relkind IN ('r', 'p') ORDER BY 1;
SELECT partrelid::regclass, partstrat, partnatts, partdefid::regclass, partattrs, pg_get_partkeydef(partrelid) FROM pg_partitioned_table WHERE partrelid::regclass::text IN ('m', 'l', 'h', 'deep', 'deep1') ORDER BY 1;
SELECT pg_get_partition_constraintdef('deep11');
SELECT pg_get_partition_constraintdef('deep12');
SELECT pg_get_partition_constraintdef('h2') LIKE 'satisfies_hash_partition(%, 6, 2, a, b)';
-- keys that can't be
CREATE TABLE bad (a int) PARTITION BY LIST (a, a);
CREATE TABLE bad (a int) PARTITION BY RANGE (b);
CREATE TABLE bad (a int) PARTITION BY RANGE (ctid);
CREATE TABLE bad (a int) PARTITION BY RANGE ((1));
CREATE TABLE bad (a int) PARTITION BY RANGE ((a + random()));
CREATE TABLE bad (a json) PARTITION BY LIST (a);
CREATE TABLE bad (a int) PARTITION BY ROUND (a);
CREATE TABLE bad PARTITION OF m1 DEFAULT;
CREATE TABLE bad () INHERITS (m);
CREATE TABLE bad () INHERITS (m1);
DROP SCHEMA cpart CASCADE;
