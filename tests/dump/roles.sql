-- the roles of schema.sql, dumped with pg_dumpall --roles-only
CREATE ROLE regress_dump_a CREATEDB CREATEROLE;
CREATE ROLE regress_dump_b LOGIN PASSWORD 'secret' NOINHERIT CONNECTION LIMIT 3 VALID UNTIL '2040-01-01 00:00+00';
CREATE ROLE "regress Dump c" SUPERUSER REPLICATION BYPASSRLS;
COMMENT ON ROLE regress_dump_a IS 'the owner''s';
GRANT regress_dump_a TO regress_dump_b WITH ADMIN OPTION;
GRANT regress_dump_b TO "regress Dump c" WITH INHERIT FALSE, SET FALSE;
SET ROLE regress_dump_b;
SET ROLE regress_dump_a;
RESET ROLE;
GRANT pg_monitor TO regress_dump_a;
ALTER ROLE regress_dump_b SET search_path = owned, public;
ALTER ROLE regress_dump_b SET statement_timeout = '1min';
