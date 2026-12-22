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
