-- A database for the dump/restore round trip (tests/dump/run.sh)
CREATE TABLE customers (
    id serial PRIMARY KEY,
    email varchar(100) NOT NULL UNIQUE,
    name text DEFAULT 'anonymous',
    score numeric(8,2) DEFAULT 0 CHECK (score >= 0),
    signed_up date DEFAULT CURRENT_DATE,
    active boolean NOT NULL DEFAULT true
);
CREATE TABLE "Order Items" (
    order_id bigint GENERATED ALWAYS AS IDENTITY (START 1000 INCREMENT 10),
    line int NOT NULL,
    customer_id int REFERENCES customers ON DELETE CASCADE,
    "Qty" smallint CONSTRAINT qty_positive CHECK ("Qty" > 0),
    price double precision,
    tags text[],
    note char(5),
    flags bit(4) DEFAULT B'0000',
    placed timestamp with time zone,
    took interval,
    PRIMARY KEY (order_id, line)
);
CREATE TABLE audit (
    at timestamp DEFAULT '2024-01-01 00:00:00',
    who text CONSTRAINT who_nn NOT NULL,
    what text,
    n real,
    big bigint DEFAULT (2 * 21)
);
CREATE INDEX audit_who ON audit (who);
CREATE UNIQUE INDEX audit_at_who ON audit (at, who);
CREATE SEQUENCE ticket_seq START 500 INCREMENT 5 MAXVALUE 100000 CYCLE;
CREATE TABLE tickets (
    t int DEFAULT nextval('ticket_seq'),
    ref int,
    CONSTRAINT tickets_ref_fk FOREIGN KEY (ref) REFERENCES customers (id) DEFERRABLE INITIALLY DEFERRED
);
CREATE TABLE gone (a int, b text, c int);
ALTER TABLE gone DROP COLUMN b;
ALTER TABLE gone ADD COLUMN d bigserial;
COMMENT ON TABLE customers IS 'people who buy things';
COMMENT ON COLUMN customers.email IS 'unique, it''s the login';
COMMENT ON COLUMN "Order Items"."Qty" IS 'how many';
COMMENT ON INDEX audit_who IS 'lookups by who';
COMMENT ON CONSTRAINT qty_positive ON "Order Items" IS 'no empty lines';
COMMENT ON SEQUENCE ticket_seq IS 'ticket numbers';
INSERT INTO customers (email, name, score) VALUES ('a@x.org', 'Ann', 12.5), ('b@x.org', NULL, 0), ('c@x.org', 'Tab	and ''quote''', 3);
INSERT INTO "Order Items" (line, customer_id, "Qty", price, tags, note, flags, placed, took)
VALUES (1, 1, 2, 9.99, '{a,b}', 'xy', B'1010', '2024-05-01 10:00:00+02', '1 day 2 hours'),
       (2, 1, 1, NULL, '{}', NULL, DEFAULT, NULL, NULL),
       (1, 2, 5, 1e10, '{"with space",NULL}', 'abcde', B'1111', '1999-12-31 23:59:59.5+00', '-3 mons');
INSERT INTO audit (who, what, n) VALUES ('ann', E'line1\nline2', 1.5), ('bob', 'back\\slash', NULL);
INSERT INTO tickets (ref) VALUES (1), (NULL), (3);
INSERT INTO gone (a, c) VALUES (1, 2), (3, 4);
SELECT setval('customers_id_seq', 10);
CREATE VIEW big_spenders AS SELECT c.id, c.email, sum(o.price * o."Qty") AS spent FROM customers c JOIN "Order Items" o ON o.customer_id = c.id GROUP BY c.id, c.email HAVING sum(o.price) > 1;
CREATE VIEW spender_names (who) AS SELECT email FROM big_spenders WHERE spent > 0 ORDER BY email;
CREATE VIEW scored AS SELECT name, score FROM customers WHERE score > 1 WITH LOCAL CHECK OPTION;
COMMENT ON VIEW scored IS 'scored customers';
COMMENT ON COLUMN scored.score IS 'the score';
CREATE TABLE blobs (id int PRIMARY KEY, data bytea, tag bytea DEFAULT '\x00ff'::bytea);
INSERT INTO blobs VALUES (1, '\x0001ff5c0a0d09', DEFAULT), (2, '', '\x'), (3, NULL, 'a\\b'), (4, decode('aGVsbG8gd29ybGQ=', 'base64'), DEFAULT);
CREATE TABLE docs (id int PRIMARY KEY, body jsonb NOT NULL DEFAULT '{"v": 1, "tags": []}'::jsonb, raw json, many jsonb[], CHECK (jsonb_typeof(body) = 'object'));
INSERT INTO docs VALUES (1, DEFAULT, '{"b" : 1,  "a":[1, 2]}', ARRAY['{"x": "a,b \"q\""}'::jsonb, 'null', NULL]), (2, '{"é": "x\ny\\z", "n": 1.50}', NULL, '{}');
CREATE INDEX docs_body ON docs (body);
CREATE VIEW doc_tags AS SELECT d.id, d.body ->> 'v' AS v, t.value AS tag FROM docs d, jsonb_array_elements(d.body -> 'tags') t WHERE d.body ? 'tags';
CREATE VIEW doc_json AS SELECT to_jsonb(d) AS j, d.body['v'] AS v FROM docs d;
CREATE VIEW inbox WITH (check_option = cascaded) AS SELECT t AS id, ref AS about FROM tickets;
ALTER VIEW inbox ALTER COLUMN about SET DEFAULT 2;
COMMENT ON VIEW inbox IS 'ends in a table''s name';
COMMENT ON COLUMN inbox.about IS 'a default of its own';
INSERT INTO inbox DEFAULT VALUES;
CREATE FUNCTION full_name(first text, last text DEFAULT 'Doe'::text) RETURNS text LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $$ SELECT first || ' ' || last $$;
COMMENT ON FUNCTION full_name(text, text) IS 'a person''s name';
CREATE FUNCTION doubled(n integer) RETURNS integer LANGUAGE sql IMMUTABLE RETURN n * 2;
CREATE FUNCTION spenders(min_score numeric) RETURNS TABLE(id integer, email text) LANGUAGE sql STABLE ROWS 50 SET work_mem TO '8MB' AS $_$ SELECT c.id, c.email FROM customers c WHERE c.score >= $1 $_$;
CREATE FUNCTION all_customers() RETURNS SETOF customers LANGUAGE sql BEGIN ATOMIC SELECT * FROM customers; END;
CREATE FUNCTION "Odd ""name"""(VARIADIC "a b" integer[], OUT total bigint, OUT n integer) LANGUAGE sql SECURITY DEFINER COST 5 AS $$ SELECT sum(x), count(*)::int FROM unnest("a b") x $$;
CREATE PROCEDURE note_it(IN who text, INOUT what text DEFAULT NULL::text) LANGUAGE sql AS $$ INSERT INTO audit (who, what) VALUES (who, what) RETURNING what $$;
CREATE FUNCTION tripled(n integer) RETURNS integer LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
  r integer := n;  -- it's a "comment"
BEGIN
  FOR i IN 1..2 LOOP
    r := r + n;
  END LOOP;
  RETURN r;
END $$;
CREATE PROCEDURE log_twice(who text) LANGUAGE plpgsql AS $_$ BEGIN CALL note_it(who, $$a$$); CALL note_it(who, 'b'); END $_$;
CREATE TABLE uses_functions (id int PRIMARY KEY DEFAULT doubled(21), name text DEFAULT full_name('Ann'), CONSTRAINT even CHECK (doubled(id) > 0));
INSERT INTO uses_functions DEFAULT VALUES;
CREATE VIEW named AS SELECT full_name(c.email, c.name) AS who, doubled(c.id) AS twice, s.email AS spender FROM customers c JOIN spenders(1) s ON c.id = s.id;
CREATE TABLE changes (n int PRIMARY KEY GENERATED ALWAYS AS IDENTITY, what text, who text);
CREATE FUNCTION note_change() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO changes (what, who) VALUES (TG_NAME || ' ' || TG_OP, coalesce(TG_ARGV[0], '-'));
  RETURN coalesce(NEW, OLD);
END $$;
CREATE FUNCTION count_changes() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO changes (what) SELECT 'rows ' || count(*) FROM fresh; RETURN NULL; END $$;
CREATE TABLE watched (id int PRIMARY KEY, name text, "Odd Column" int);
CREATE TRIGGER a_row BEFORE INSERT OR DELETE OR UPDATE OF name, "Odd Column" ON watched FOR EACH ROW EXECUTE FUNCTION note_change('it''s', '\back', '');
CREATE TRIGGER "B when" AFTER UPDATE ON watched FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.* AND NEW."Odd Column" > 1 AND OLD.name || 'x' <> 'yx') EXECUTE FUNCTION note_change();
CREATE TRIGGER c_tables AFTER INSERT ON watched REFERENCING NEW TABLE AS fresh FOR EACH STATEMENT EXECUTE FUNCTION count_changes();
CREATE TRIGGER d_truncate BEFORE TRUNCATE ON watched EXECUTE FUNCTION note_change();
CREATE CONSTRAINT TRIGGER e_later AFTER INSERT ON watched DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION note_change('later');
CREATE CONSTRAINT TRIGGER f_from AFTER INSERT OR UPDATE ON watched FROM changes NOT DEFERRABLE FOR EACH ROW WHEN (NEW.id > 0) EXECUTE FUNCTION note_change();
CREATE TRIGGER g_off BEFORE UPDATE ON watched FOR EACH ROW EXECUTE FUNCTION note_change();
CREATE TRIGGER h_replica BEFORE UPDATE ON watched FOR EACH ROW EXECUTE FUNCTION note_change();
CREATE TRIGGER i_always BEFORE UPDATE ON watched FOR EACH ROW EXECUTE FUNCTION note_change();
CREATE TRIGGER z_same BEFORE UPDATE ON watched FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger();
ALTER TABLE watched DISABLE TRIGGER g_off;
ALTER TABLE watched ENABLE REPLICA TRIGGER h_replica;
ALTER TABLE watched ENABLE ALWAYS TRIGGER i_always;
COMMENT ON TRIGGER a_row ON watched IS 'the first one''s comment';
INSERT INTO watched VALUES (1, 'x', 1), (2, 'y', 2);
UPDATE watched SET "Odd Column" = 5;
CREATE VIEW watched_names AS SELECT id, upper(name) AS name FROM watched;
CREATE FUNCTION rename_watched() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE watched SET name = lower(NEW.name) WHERE id = OLD.id; RETURN NEW; END $$;
CREATE TRIGGER instead INSTEAD OF UPDATE ON watched_names FOR EACH ROW EXECUTE FUNCTION rename_watched();
UPDATE watched_names SET name = 'ZED' WHERE id = 2;
CREATE VIEW locked_customers AS SELECT c.id, c.email FROM customers c JOIN tickets t ON t.ref = c.id WHERE c.id > 0 ORDER BY c.id FOR UPDATE OF c SKIP LOCKED FOR KEY SHARE OF t;
CREATE SCHEMA sales;
CREATE SCHEMA "Odd Schema" ;
COMMENT ON SCHEMA sales IS 'what was sold';
SET search_path = sales, public;
CREATE TABLE customers (id serial PRIMARY KEY, main int REFERENCES public.customers ON DELETE SET NULL, name text NOT NULL CHECK (name <> ''));
CREATE TABLE orders (n int GENERATED ALWAYS AS IDENTITY, c int NOT NULL REFERENCES customers, note text DEFAULT 'none', UNIQUE (c, note));
CREATE INDEX ON orders (note);
CREATE SEQUENCE numbers START 100;
ALTER TABLE orders ADD COLUMN num bigint DEFAULT nextval('numbers');
CREATE FUNCTION label(c int) RETURNS text LANGUAGE sql STABLE AS $$ SELECT name || '!' FROM sales.customers WHERE id = c $$;
CREATE FUNCTION first_order(i int) RETURNS SETOF orders LANGUAGE sql BEGIN ATOMIC SELECT * FROM orders o WHERE o.c = i ORDER BY o.n; END;
CREATE FUNCTION touched() RETURNS trigger LANGUAGE plpgsql SET search_path = sales AS $$ BEGIN NEW.note := coalesce(NEW.note, 'x') || (SELECT count(*) FROM orders); RETURN NEW; END $$;
CREATE TRIGGER touch BEFORE INSERT ON orders FOR EACH ROW EXECUTE FUNCTION touched();
INSERT INTO customers (name) VALUES ('Ada'), ('Bob');
INSERT INTO orders (c) VALUES (1), (2), (1);
CREATE VIEW both_kinds AS SELECT c.name, p.email, label(c.id) AS l FROM customers c LEFT JOIN public.customers p ON p.id = c.main WHERE c.id IN (SELECT c.id FROM customers c);
COMMENT ON TABLE orders IS 'sales orders';
RESET search_path;
CREATE TABLE "Odd Schema"."T x" ("A b" int PRIMARY KEY, b text DEFAULT sales.label(1));
CREATE VIEW "Odd Schema".v AS SELECT "T x"."A b", o.note FROM "Odd Schema"."T x" JOIN sales.orders o ON o.n = "T x"."A b";
INSERT INTO "Odd Schema"."T x" VALUES (1);
CREATE VIEW over_there AS SELECT * FROM sales.both_kinds;
CREATE TYPE mood AS ENUM ('sad', 'it''s ok', 'happy');
ALTER TYPE mood ADD VALUE 'so-so' BEFORE 'happy';
CREATE TYPE nobody AS ENUM ();
COMMENT ON TYPE mood IS 'how one feels';
CREATE DOMAIN percent AS numeric(5,2) DEFAULT 50 CONSTRAINT within CHECK (VALUE >= 0 AND VALUE <= 100) NOT NULL;
CREATE DOMAIN half AS percent CHECK (VALUE <= 50);
CREATE DOMAIN word AS varchar(8) CONSTRAINT filled CHECK (VALUE <> '');
ALTER DOMAIN word ADD CONSTRAINT lower CHECK (VALUE = lower(VALUE)) NOT VALID;
COMMENT ON DOMAIN percent IS 'a share';
COMMENT ON CONSTRAINT within ON DOMAIN percent IS 'of the whole';
CREATE TYPE address AS (street text, "House No" int, moods mood[]);
COMMENT ON COLUMN address.street IS 'its name';
CREATE DOMAIN home AS address CHECK ((VALUE).street <> '');
CREATE TABLE sales.people (id int PRIMARY KEY, m mood DEFAULT 'happy' NOT NULL, share half, w word, lives address, homes address[], h home, CHECK (m <> 'sad' OR (lives).street IS NOT NULL));
INSERT INTO sales.people VALUES (1, 'sad', 12.5, 'one', ('Main "St", 1', 5, '{sad,"it''s ok"}'), ARRAY[('a', NULL, NULL), ('b,c', 2, '{}')]::address[], ('x', 1, NULL)), (2, DEFAULT, DEFAULT, NULL, NULL, NULL, NULL);
CREATE INDEX ON sales.people (m);
CREATE TABLE whole_rows (p sales.people, l sales.people[]);
INSERT INTO whole_rows SELECT p, ARRAY[p, NULL] FROM sales.people p;
CREATE VIEW streets AS SELECT p.id, (p.lives).street, (p.homes)[1] AS first_home, p, p.m > 'sad' AS better, ROW(1, 'a')::"Odd Schema"."T x" AS r FROM sales.people p WHERE p.m = ANY (ARRAY['sad'::mood, 'happy'::mood]);
CREATE FUNCTION move(a address, no int DEFAULT 1) RETURNS address LANGUAGE sql IMMUTABLE AS $$ SELECT (a.street, no, a.moods)::address $$;
CREATE FUNCTION moods_of(VARIADIC l mood[]) RETURNS SETOF mood LANGUAGE plpgsql AS $$ DECLARE m mood; BEGIN FOREACH m IN ARRAY l LOOP RETURN NEXT m; END LOOP; END $$;
CREATE FUNCTION person_name(p sales.people) RETURNS text LANGUAGE sql RETURN (p.lives).street || p.id;
-- owners and privileges (tests/dump/run.sh makes the roles)
CREATE SCHEMA owned AUTHORIZATION regress_dump_a;
SET ROLE regress_dump_a;
CREATE TABLE owned.t (a serial PRIMARY KEY, b text, "C c" int);
CREATE VIEW owned.v AS SELECT a, b FROM owned.t;
CREATE VIEW owned.invoker WITH (security_invoker = true) AS SELECT a FROM owned.t;
CREATE SEQUENCE owned.s;
CREATE FUNCTION owned.f(int) RETURNS int LANGUAGE sql SECURITY DEFINER AS $$ SELECT $1 $$;
CREATE PROCEDURE owned.p() LANGUAGE sql AS $$ SELECT 1 $$;
CREATE TYPE owned.y AS ENUM ('a');
CREATE DOMAIN owned.d AS int;
CREATE TYPE owned.c AS (a int);
RESET ROLE;
CREATE TABLE owned.other (a int);
GRANT ALL ON owned.t TO regress_dump_b;
GRANT SELECT, INSERT ON owned.t TO "regress Dump c" WITH GRANT OPTION;
GRANT UPDATE (b, "C c"), REFERENCES (b) ON owned.t TO PUBLIC;
SET ROLE "regress Dump c";
GRANT SELECT ON owned.t TO regress_dump_b;
RESET ROLE;
GRANT SELECT ON owned.v TO PUBLIC;
REVOKE UPDATE ON owned.v FROM regress_dump_a;
GRANT USAGE ON SEQUENCE owned.s TO regress_dump_b;
REVOKE ALL ON FUNCTION owned.f(int) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION owned.f(int) TO regress_dump_b;
REVOKE ALL ON PROCEDURE owned.p() FROM PUBLIC, regress_dump_a;
GRANT USAGE ON TYPE owned.y TO regress_dump_b;
REVOKE USAGE ON DOMAIN owned.d FROM PUBLIC;
GRANT USAGE, CREATE ON SCHEMA owned TO regress_dump_b;
REVOKE USAGE ON SCHEMA public FROM PUBLIC;
GRANT CREATE ON SCHEMA public TO regress_dump_b;
ALTER DEFAULT PRIVILEGES FOR ROLE regress_dump_a IN SCHEMA owned GRANT SELECT ON TABLES TO regress_dump_b;
ALTER DEFAULT PRIVILEGES FOR ROLE regress_dump_a REVOKE EXECUTE ON FUNCTIONS FROM PUBLIC;
ALTER DEFAULT PRIVILEGES FOR ROLE regress_dump_b GRANT ALL ON SEQUENCES TO "regress Dump c" WITH GRANT OPTION;
CREATE TABLE owned.late (a int);
-- inheritance
CREATE SCHEMA family;
CREATE TABLE family.base (id int NOT NULL, note text DEFAULT 'none' NOT NULL, amount numeric(8,2), CONSTRAINT positive CHECK (amount > 0), CONSTRAINT mine CHECK (id <> 13) NO INHERIT);
CREATE TABLE family.other (id int, tag text);
CREATE TABLE family.child (extra int CHECK (extra < 100)) INHERITS (family.base);
CREATE TABLE family.both (note text DEFAULT 'own' NOT NULL, z int) INHERITS (family.base, family.other);
CREATE TABLE family.grandchild () INHERITS (family.child);
CREATE TABLE family.joined (id int NOT NULL, note text NOT NULL, amount numeric(8,2), CONSTRAINT positive CHECK (amount > 0));
ALTER TABLE family.joined INHERIT family.base;
ALTER TABLE family.child ALTER COLUMN note SET DEFAULT 'child';
ALTER TABLE family.child ADD CONSTRAINT loose CHECK (extra > 0) NOT VALID;
ALTER TABLE family.other ADD CONSTRAINT told CHECK (tag <> '') NOT ENFORCED;
CREATE INDEX ON family.child (extra);
INSERT INTO family.base VALUES (1, 'b', 1.5);
INSERT INTO family.child VALUES (2, DEFAULT, 2.5, 7);
INSERT INTO family.both (id, z, tag) VALUES (3, 1, 't');
INSERT INTO family.grandchild VALUES (4, 'g', NULL, 8);
INSERT INTO family.joined VALUES (5, 'j', 9);
CREATE VIEW family.all_of AS SELECT id, note FROM family.base;
CREATE VIEW family.only_it AS SELECT b.id, b.note FROM ONLY family.base b;
COMMENT ON CONSTRAINT positive ON family.base IS 'more than nothing';
-- partitions
CREATE TABLE family.sales (id bigint GENERATED BY DEFAULT AS IDENTITY, sold date NOT NULL, region text, amount int DEFAULT 1, PRIMARY KEY (id, sold, region), CONSTRAINT not_less CHECK (amount >= 0)) PARTITION BY RANGE (sold);
CREATE TABLE family.sales_old PARTITION OF family.sales FOR VALUES FROM (MINVALUE) TO ('2026-01-01');
CREATE TABLE family.sales_26 PARTITION OF family.sales (amount DEFAULT 26, CONSTRAINT short CHECK (length(region) < 20)) FOR VALUES FROM ('2026-01-01') TO ('2027-01-01') PARTITION BY LIST (region);
CREATE TABLE family.sales_26_north PARTITION OF family.sales_26 FOR VALUES IN ('north', 'it''s');
CREATE TABLE family.sales_26_rest PARTITION OF family.sales_26 DEFAULT;
CREATE TABLE family.sales_late (amount int, region text NOT NULL, dropped int, id bigint NOT NULL, sold date NOT NULL);
ALTER TABLE family.sales_late DROP COLUMN dropped, ADD CONSTRAINT not_less CHECK (amount >= 0);
ALTER TABLE family.sales ATTACH PARTITION family.sales_late FOR VALUES FROM ('2027-01-01') TO (MAXVALUE);
CREATE INDEX sales_by_region ON family.sales (region, amount);
CREATE UNIQUE INDEX ON family.sales (region, sold, id);
CREATE INDEX lonely ON ONLY family.sales (amount);
CREATE INDEX sales_late_own ON family.sales_late (region);
COMMENT ON TABLE family.sales_26 IS 'a partitioned partition';
COMMENT ON INDEX family.sales_by_region IS 'partitioned too';
INSERT INTO family.sales (sold, region, amount) SELECT '2025-11-01'::date + n * 40, (ARRAY['north', 'south', 'it''s'])[n % 3 + 1], n FROM generate_series(1, 15) n;
CREATE TABLE family.hashed (a int, b text) PARTITION BY HASH (a, b);
CREATE TABLE family.hashed_0 PARTITION OF family.hashed FOR VALUES WITH (MODULUS 2, REMAINDER 0);
CREATE TABLE family.hashed_1 PARTITION OF family.hashed FOR VALUES WITH (MODULUS 4, REMAINDER 1);
CREATE TABLE family.hashed_3 PARTITION OF family.hashed FOR VALUES WITH (MODULUS 4, REMAINDER 3);
INSERT INTO family.hashed SELECT n, 'v' || n FROM generate_series(1, 30) n;
CREATE TABLE family.by_expr (a int, b text) PARTITION BY RANGE (lower(b), ((a + 1)));
CREATE TABLE family.by_expr_1 PARTITION OF family.by_expr FOR VALUES FROM ('a', MINVALUE) TO ('m', 10);
INSERT INTO family.by_expr VALUES (1, 'Bee');
CREATE TABLE family.lines (sale bigint, sold date, region text, line int, FOREIGN KEY (sale, sold, region) REFERENCES family.sales ON DELETE CASCADE) PARTITION BY LIST (line);
CREATE TABLE family.lines_1 PARTITION OF family.lines FOR VALUES IN (1, 2);
CREATE TABLE family.lines_d PARTITION OF family.lines DEFAULT;
ALTER TABLE family.lines_d ADD CONSTRAINT own_key FOREIGN KEY (line) REFERENCES sales.people;
INSERT INTO family.lines SELECT id, sold, region, id FROM family.sales WHERE id < 3;
CREATE FUNCTION family.touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
CREATE TRIGGER touched BEFORE INSERT ON family.sales FOR EACH ROW EXECUTE FUNCTION family.touch();
CREATE TRIGGER own_touch AFTER UPDATE ON family.sales_late FOR EACH ROW EXECUTE FUNCTION family.touch();
GRANT SELECT ON family.sales TO regress_dump_b;
CREATE TABLE family.xx_copied (LIKE family.sales INCLUDING ALL);
CREATE TABLE family.empty_parent (a int) PARTITION BY LIST (a);
CREATE FUNCTION family.zz_key(int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 % 10 $$;
CREATE TABLE family.aa_by_function (a int) PARTITION BY LIST (family.zz_key(a));
CREATE TABLE family.aa_part PARTITION OF family.aa_by_function FOR VALUES IN (1, 2, 3);
INSERT INTO family.aa_by_function VALUES (1), (12), (23);
-- generated columns
CREATE SCHEMA gen;
CREATE FUNCTION gen.zz_twice(int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 * 2 $$;
CREATE TABLE gen.aa (a int NOT NULL, "B b" int GENERATED ALWAYS AS (gen.zz_twice(a)) STORED, v int GENERATED ALWAYS AS (a + 1) VIRTUAL CONSTRAINT v_small CHECK (v < 1000), t text GENERATED ALWAYS AS (CASE WHEN a > 1 THEN 'x' || a::text ELSE NULL::text END) STORED, n numeric(6,2) GENERATED ALWAYS AS (a / 3.0) NOT NULL, plain int DEFAULT 3);
INSERT INTO gen.aa (a) VALUES (1), (2), (3);
CREATE INDEX ON gen.aa ("B b");
CREATE TABLE gen.kid (a int, "B b" int GENERATED ALWAYS AS (a * 7) STORED) INHERITS (gen.aa);
INSERT INTO gen.kid (a) VALUES (9);
CREATE TABLE gen.part (a int, s int GENERATED ALWAYS AS (a * 2) STORED, v int GENERATED ALWAYS AS (a * 3) VIRTUAL) PARTITION BY LIST (a);
CREATE TABLE gen.part_1 PARTITION OF gen.part FOR VALUES IN (1);
CREATE TABLE gen.part_2 (v int GENERATED ALWAYS AS (a * 30) VIRTUAL, s int GENERATED ALWAYS AS (a * 20) STORED, a int);
ALTER TABLE gen.part ATTACH PARTITION gen.part_2 FOR VALUES IN (2);
INSERT INTO gen.part VALUES (1), (2);
CREATE VIEW gen.seen AS SELECT a, "B b", v FROM gen.aa WHERE v > 1;
-- indexes on expressions, partial ones, and options of their columns
CREATE SCHEMA idx;
CREATE TYPE idx.state AS ENUM ('open', 'done');
CREATE FUNCTION idx.zz_key(text) RETURNS text LANGUAGE sql IMMUTABLE AS $$ SELECT lower($1) $$;
CREATE TABLE idx.aa (id int PRIMARY KEY, "K k" text, s idx.state, at timestamptz, n int);
INSERT INTO idx.aa SELECT i, 'Row' || i, CASE WHEN i % 2 = 0 THEN 'open' ELSE 'done' END::idx.state, '2024-01-01 00:00:00+00'::timestamptz + i * interval '1 day', i % 5 FROM generate_series(1, 40) i;
CREATE UNIQUE INDEX aa_lower ON idx.aa (idx.zz_key("K k"));
CREATE INDEX ON idx.aa ((n + id) DESC, lower("K k") text_pattern_ops, "K k" COLLATE "C" NULLS FIRST);
CREATE UNIQUE INDEX aa_open ON idx.aa (id) WHERE s = 'open' AND n > 0;
CREATE INDEX aa_new ON idx.aa (at DESC NULLS LAST) WHERE at > '2024-01-10 12:00:00+03';
COMMENT ON INDEX idx.aa_open IS 'a partial one';
CREATE TABLE idx.part (id int, k text) PARTITION BY RANGE (id);
CREATE TABLE idx.part_1 PARTITION OF idx.part FOR VALUES FROM (0) TO (10);
CREATE TABLE idx.part_2 (k text, id int);
CREATE INDEX part_2_mine ON idx.part_2 (upper(k)) WHERE id > 3;
CREATE INDEX part_upper ON idx.part (upper(k)) WHERE id > 3;
ALTER TABLE idx.part ATTACH PARTITION idx.part_2 FOR VALUES FROM (10) TO (20);
CREATE UNIQUE INDEX part_uniq ON idx.part (id, (k || '!'));
INSERT INTO idx.part SELECT i, 'p' || i FROM generate_series(0, 19) i;
-- LATERAL, sets in expressions, and rows compared with subqueries in views
CREATE SCHEMA lat;
CREATE TABLE lat.t (a int, b int[], c text);
INSERT INTO lat.t VALUES (1, '{1,2}', 'x'), (2, '{3}', 'y'), (3, NULL, NULL);
CREATE VIEW lat.v1 AS SELECT t.a, x.u, n.k FROM lat.t CROSS JOIN LATERAL (SELECT unnest(t.b) + 1 AS u) x LEFT JOIN LATERAL (SELECT count(*) AS k FROM lat.t t2 WHERE t2.a <= x.u) n ON n.k > 1;
CREATE VIEW lat.v2 AS SELECT a, generate_series(1, a) * 2 AS g, upper(c) || unnest(b) AS s FROM lat.t;
CREATE VIEW lat.v3 AS SELECT a, (a, c) IN (SELECT a, c FROM lat.t) AS i, a > ALL (SELECT a FROM lat.t) AS g, (a, c) = (SELECT a, c FROM lat.t WHERE a = 1) AS e, (a, 1) < ANY (SELECT a, 2 FROM lat.t) AS l, (a, c) NOT IN (SELECT 1, 'x'::text) AS n FROM lat.t;
-- grouping sets, columns that depend on a key, and aliases for joins in views
CREATE VIEW lat.v4 AS SELECT a, c, count(*) AS n, grouping(a, c) AS g FROM lat.t GROUP BY GROUPING SETS (ROLLUP (a, c), CUBE ((a, c), a), ()) HAVING grouping(a) = 0;
CREATE TABLE lat.keyed (id int PRIMARY KEY, name text);
INSERT INTO lat.keyed VALUES (1, 'one'), (2, 'two');
CREATE VIEW lat.v5 AS SELECT id, name, count(*) AS n FROM lat.keyed GROUP BY id;
CREATE VIEW lat.v6 AS SELECT x.id, x.name, x.b FROM (lat.keyed JOIN lat.t ON id = a) AS x;
CREATE VIEW lat.v7 AS SELECT x.a, t.c FROM lat.t JOIN lat.t t2 USING (a) AS x;
-- row-level security, and views with security_barrier
CREATE SCHEMA rls;
CREATE TABLE rls.people (name name PRIMARY KEY, lvl int);
CREATE FUNCTION rls.allowed(int) RETURNS boolean LANGUAGE sql STABLE AS $$ SELECT $1 > 0 $$;
CREATE TABLE rls.doc (id int PRIMARY KEY, "Owner" name, lvl int);
INSERT INTO rls.doc VALUES (1, 'postgres', 1), (2, 'regress_dump_a', 2);
CREATE POLICY by_level ON rls.doc USING (lvl <= (SELECT p.lvl FROM rls.people p WHERE p.name = CURRENT_USER AND p.lvl > doc.id)) WITH CHECK (rls.allowed(lvl));
CREATE POLICY "Mine only" ON rls.doc AS RESTRICTIVE FOR UPDATE TO "regress Dump c" USING ("Owner" = CURRENT_USER);
CREATE POLICY new_ones ON rls.doc FOR INSERT TO regress_dump_b WITH CHECK (id IN (SELECT lvl FROM rls.people));
COMMENT ON POLICY by_level ON rls.doc IS 'up to one''s own level';
ALTER TABLE rls.doc ENABLE ROW LEVEL SECURITY;
ALTER TABLE rls.doc FORCE ROW LEVEL SECURITY;
CREATE TABLE rls.forced (a int);
ALTER TABLE rls.forced FORCE ROW LEVEL SECURITY;
CREATE VIEW rls.behind WITH (security_barrier = true, security_invoker = true) AS SELECT id FROM rls.doc WHERE lvl = 1 WITH LOCAL CHECK OPTION;
-- extended statistics
CREATE SCHEMA stx;
CREATE TABLE stx.t (a int, b int, "C c" text, d date);
INSERT INTO stx.t SELECT g % 10, g % 5, 'x' || g % 3, date '2020-01-01' + g % 4 FROM generate_series(1, 100) g;
CREATE STATISTICS stx.every ON a, b, "C c" FROM stx.t;
CREATE STATISTICS stx."Two kinds" (mcv, ndistinct) ON "C c", a FROM stx.t;
CREATE STATISTICS rls.elsewhere (dependencies) ON (a + b), lower("C c"), d FROM stx.t;
CREATE STATISTICS stx.one ON (a % 3) FROM stx.t;
ALTER STATISTICS stx.every SET STATISTICS 50;
ALTER STATISTICS stx.one OWNER TO regress_dump_a;
COMMENT ON STATISTICS stx."Two kinds" IS 'what goes together';
-- materialized views, with and without data
CREATE SCHEMA mat;
CREATE TABLE mat.src (id int PRIMARY KEY, kind text, n numeric);
INSERT INTO mat.src SELECT g, 'k' || g % 3, g * 1.5 FROM generate_series(1, 20) g;
CREATE MATERIALIZED VIEW mat.totals AS SELECT kind, sum(n) AS "Sum of n" FROM mat.src GROUP BY kind;
CREATE UNIQUE INDEX totals_kind ON mat.totals (kind);
CREATE INDEX totals_expr ON mat.totals (("Sum of n" * 2)) WHERE kind > 'k0';
CREATE MATERIALIZED VIEW mat.above (k, s) WITH (fillfactor = 80) AS SELECT * FROM mat.totals WHERE "Sum of n" > 1;
CREATE MATERIALIZED VIEW mat.empty AS SELECT id FROM mat.src WITH NO DATA;
CREATE MATERIALIZED VIEW mat."List" AS VALUES (1, 'a'::text), (2, 'b'::text);
CREATE VIEW mat.over AS SELECT t.kind, a.s FROM mat.totals t JOIN mat.above a ON a.k = t.kind;
CREATE MATERIALIZED VIEW mat.a_first AS SELECT count(*) AS n FROM mat.over;
COMMENT ON MATERIALIZED VIEW mat.totals IS 'by kind';
COMMENT ON COLUMN mat.totals.kind IS 'the kind';
ALTER MATERIALIZED VIEW mat.above OWNER TO regress_dump_a;
GRANT SELECT ON mat.src, mat.totals TO regress_dump_a;
GRANT USAGE ON SCHEMA mat TO regress_dump_a;
GRANT SELECT, MAINTAIN ON mat.totals TO regress_dump_b;
CREATE STATISTICS mat.stat ON kind, "Sum of n" FROM mat.totals;
REFRESH MATERIALIZED VIEW mat.above;

-- what reads a table follows when its columns change
CREATE SCHEMA follow;
CREATE TABLE follow.t (i int, j int);
CREATE TABLE follow.u (i int, m int);
INSERT INTO follow.t VALUES (1, 2), (3, 4);
INSERT INTO follow.u VALUES (1, 5), (4, 6);
CREATE VIEW follow.v1 AS SELECT i, j, m FROM follow.t NATURAL JOIN follow.u ORDER BY i;
CREATE VIEW follow.v2 AS SELECT jo.i, jo.m FROM (follow.t LEFT JOIN follow.u USING (i)) jo WHERE EXISTS (SELECT 1 FROM follow.t WHERE t.j = jo.j);
CREATE FUNCTION follow.f() RETURNS SETOF int LANGUAGE sql BEGIN ATOMIC SELECT m FROM follow.t JOIN follow.u USING (i); END;
ALTER TABLE follow.t RENAME COLUMN i TO "Id";
ALTER TABLE follow.u ADD COLUMN j int DEFAULT 9;
ALTER TABLE follow.u RENAME COLUMN m TO n;

-- WITH in views, and names of WITH queries that tables have too
CREATE SCHEMA withs;
CREATE TABLE withs.t (a int, b text);
INSERT INTO withs.t VALUES (1, 'x'), (2, 'y');
CREATE VIEW withs.v1 AS WITH t AS (SELECT a + 10 AS a FROM withs.t) SELECT t.a, (SELECT count(*) FROM withs.t) AS n FROM t;
CREATE VIEW withs.v2 AS WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 4), m AS MATERIALIZED (SELECT i FROM n) SELECT i FROM m;
CREATE RECURSIVE VIEW withs."Count" (n) AS VALUES (1) UNION ALL SELECT n + 1 FROM "Count" WHERE n < 3;
CREATE VIEW withs.v3 AS SELECT a, (SELECT b FROM withs.t t2 WHERE t2.a = t.a UNION SELECT t.b) AS b FROM withs.t;
CREATE MATERIALIZED VIEW withs.m AS WITH q AS (SELECT sum(a) AS s FROM withs.t) SELECT s FROM q;
CREATE FUNCTION withs.f(x int) RETURNS SETOF int LANGUAGE sql BEGIN ATOMIC WITH q AS (SELECT a FROM withs.t WHERE a > x) SELECT a FROM q; END;
CREATE VIEW withs.v4 AS WITH RECURSIVE r AS (SELECT a, a AS b FROM withs.t UNION ALL SELECT r.b, r.b % 3 + 1 FROM r) SEARCH BREADTH FIRST BY a, b SET s CYCLE a, b SET c TO 1 DEFAULT 0 USING p SELECT a, b, c FROM r;
CREATE VIEW withs.v5 AS WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 5) CYCLE n SET "is c" USING "Path" SELECT n, "is c" FROM r;

-- WITHIN GROUP
create aggregate dump_pdisc(float8 order by anyelement) (stype = internal, sfunc = ordered_set_transition, finalfunc = percentile_disc_final, finalfunc_extra = true, finalfunc_modify = read_write);
create table dump_wg (g int, x int, i interval, t text);
insert into dump_wg select k % 3, k * 5 % 7, make_interval(hours => k), chr(97 + k % 4) from generate_series(1, 20) k;
create view dump_wg_v as select g, percentile_cont(0.5) within group (order by x) as med, percentile_cont(array[0.1, 0.9]::float8[]) within group (order by i desc) as ends, mode() within group (order by t nulls first) as m, rank(3, 'b') within group (order by x, t desc) filter (where x > 1) as r, dump_pdisc(0.4) within group (order by t) as p from dump_wg group by g;
create view dump_levels as select g, (select max((select w.t from dump_wg w where w.x = o.x order by 1 limit 1))) as m, (select sum(w.x + max(o.x)) from dump_wg w) as s from dump_wg o group by g;

-- rules
CREATE TABLE ruled (a integer PRIMARY KEY, b text DEFAULT 'none', c integer);
CREATE TABLE rule_log (at integer, what text, id serial);
CREATE VIEW ruled_view AS SELECT a, b FROM ruled;
CREATE RULE log_insert AS ON INSERT TO ruled DO ALSO INSERT INTO rule_log (at, what) VALUES (new.a, 'insert'), (new.c, DEFAULT);
CREATE RULE log_update AS ON UPDATE TO ruled WHERE old.b IS DISTINCT FROM new.b DO (UPDATE rule_log SET what = new.b WHERE at = old.a; DELETE FROM rule_log USING ruled r WHERE r.a = rule_log.at AND r.c = old.c);
CREATE RULE "Keep" AS ON DELETE TO ruled WHERE old.a IN (1, 2, old.c) DO INSTEAD NOTHING;
CREATE RULE view_insert AS ON INSERT TO ruled_view DO INSTEAD INSERT INTO ruled (a, b) SELECT new.a, max(what) || new.b FROM rule_log GROUP BY id HAVING id > new.a RETURNING ruled.a, ruled.b;
CREATE RULE view_delete AS ON DELETE TO ruled_view DO INSTEAD NOTHING;
CREATE RULE told AS ON DELETE TO rule_log DO ALSO NOTIFY rule_log, 'it''s gone';
ALTER TABLE ruled DISABLE RULE log_insert;
ALTER TABLE ruled ENABLE ALWAYS RULE log_update;
COMMENT ON RULE "Keep" ON ruled IS 'some stay';
