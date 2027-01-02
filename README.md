# rustyelephant

A port of PostgreSQL to Rust. It began as a reimplementation that followed
PostgreSQL's architecture and documented behavior; it is now being ported
module by module from the **PostgreSQL 19.0 source code** (see
[PORTING.md](PORTING.md) for the method and status). The built-in catalogs
(pg_type, pg_proc, pg_operator, pg_cast, pg_aggregate) are generated from
PostgreSQL 19.0's catalog data; type coercion, operator and function
resolution are ported from `parse_coerce.c`, `parse_oper.c`, `parse_func.c`
and `namespace.c`, and numeric `^` from `numeric.c`. The storage engine follows OrioleDB's design rather than
porting the heap; code is ported from OrioleDB too, under the PostgreSQL License
(see [License](#license)). Nothing comes from pgrust.

**Compatibility target: PostgreSQL 19.0.** The server reports version 19.0,
and every compatibility test diffs its output against a real PostgreSQL 19.0
server (catalog layouts, psql's `\d` output, error messages and driver
behavior).

- **Milestone 1:** a server that `psql` and ordinary drivers connect to over the
  PostgreSQL v3 wire protocol. It has PostgreSQL's SQL grammar, type rules, error
  codes and output formatting.
- **Milestone 2:** persistent, transactional storage modeled on
  [OrioleDB](https://github.com/orioledb/orioledb), PostgreSQL's alternative
  storage engine, in place of the heap.
- **Since then:** index-aware planning, secondary indexes, date/time types,
  system catalogs (psql's `\d`, drivers, ORMs), ALTER TABLE and savepoints.

```
cargo run --release -p rustyelephant-server -- -p 5432 -D ./data
psql -h 127.0.0.1 -p 5432 -U postgres
```

Options: `-D DATADIR` (default `./data`), `--in-memory`, `--checkpoint-timeout SECS`
(default 60), `--max-pages N` (the in-memory page budget), `-U NAME` (the name of
the first superuser, `postgres` unless given) and `-d NAME` (the name of the
database). `-c NAME=VALUE` sets a parameter for the whole server, such as
`-c autovacuum_naptime=10s` or `-c work_mem=64MB`; there is no `postgresql.conf`.
Until there is a `pg_hba.conf` in the data directory, clients are
trusted to be the role they say they are (see [Logging in](#logging-in)).
Ctrl-C and `kill` (SIGINT and SIGTERM) shut the server down as PostgreSQL's fast
shutdown does: open sessions are ended and their transactions undone, then a
checkpoint and the statistics counters are written. Sessions that have not ended
after 10 seconds are not waited for. A `kill -9` is safe too, but for the
counters: the WAL is replayed on startup.

## Storage engine (OrioleDB design)

| OrioleDB concept | rustyelephant (`rustyelephant-core::storage`) |
|---|---|
| Index-organized tables | Each table is a B+-tree keyed by its primary key, or by a hidden ctid when it has none. Leaf tuples are the rows (`btree.rs`). |
| Dual pointers | A downlink points to an in-memory page or to a storage block. Pages load on demand, and clean, fully frozen pages are evicted back to storage pointers. There is no buffer mapping table. |
| Undo-log MVCC | The newest version stays in the page. Older versions form a chain of undo records that readers follow to the version their snapshot sees. Transaction ids (oxid) are 64-bit, and snapshots use commit sequence numbers (CSN). Undo is trimmed once no snapshot needs it, and then the rows that were deleted leave their pages. |
| Page merging | A page that is less than 40% full goes into the one beside it when the two fill at most 80%, and so on upward; an empty page goes in any case. The sessions that end a transaction do this, in short steps, for the rows that no snapshot can see any more. They know which these are, so nothing is searched, and there is no VACUUM. At a checkpoint, once more than half of a file is free, up to 4096 blocks from its end move to free blocks before them, and the file is cut off. `VACUUM FULL` does both for a table at once and fills its pages to 90%, while others go on reading and writing. |
| Large transactions | What a transaction has changed need not fit in memory. Past a limit that follows from `--max-pages`, the oldest undo records go to temporary files, and so do pages with changes that no checkpoint has written yet, as they are; the operations for the WAL do so past 16 MB. None of it is needed after a crash. A checkpoint does not read such a page again as long as the transactions that changed it still run. The record of a large commit is written in parts of 32 MB, which count only with the commit record behind them. |
| Row locks | The writer of the newest version holds the row. A conflicting writer rolls its statement back, waits for that transaction, then runs it again with a new snapshot (read committed) or fails with 40001 (repeatable read). `SELECT ... FOR UPDATE` and its relatives are kept in memory, by row, until the transaction ends. A waits-for graph detects deadlocks (40P01). |
| Row-level WAL | Each commit writes its row changes as one group with a checksum and syncs before acknowledging. A torn tail is detected and ignored (`wal.rs`). The file is written ahead with zeros, 256 kB at a time, so that a commit does not wait for the file system to make it longer. |
| Copy-on-write checkpoints | Changed pages, and the parents that point to them, go to blocks that the current image doesn't use. Per-tree map files hold the root and used blocks, and an atomically replaced `control` file makes the new image current. A crash at any point leaves a consistent image plus WAL. Files of tables whose drop recovery redoes stay until the next checkpoint, since the current image still names them, so a second crash during recovery's aftermath loads the same image again. Others go on working meanwhile: most pages are written first, for 1 ms at a time, and synced in portions; then, for a few ms in which nobody else has the storage, those that have changed since, and commits go to another file of the log; then the rest is synced and `control` replaced. Until that is done, a crash finds the old image and reads both files of the log. |
| Secondary indexes | Each index is its own tree. An entry is the indexed values followed by the primary key, with no payload, and entries are versioned like rows. A lookup finds entries, then fetches rows by primary key. Every UNIQUE constraint gets an index, and uniqueness is checked against the newest entries: a live one is a violation, and one written by a running transaction means waiting for it. |
| TOAST | Each table with large values has a second tree for them. A row of more than 2 kB has its largest values compressed (PostgreSQL's pglz); if that is not enough, they move to the TOAST tree in chunks of 2 kB, keyed by primary key, column, version and number of the chunk. Chunks go through the undo log and the WAL like rows, before their row, so rollback, snapshots and recovery need nothing else. An update that leaves a large value alone does not touch its chunks. Scans read only the large values of the columns that a query needs. `STORAGE`, `COMPRESSION pglz` and `toast_tuple_target` work as in PostgreSQL (`toast.rs`, `pglz.rs`). |
| System trees | Table and index definitions live in a catalog tree, so CREATE, DROP and TRUNCATE TABLE and CREATE and DROP INDEX are transactional. |

**Reads run side by side:** several sessions walk the trees at the same time
under a shared lock. Only a write, a commit, a step of a checkpoint and a read that has to
load a page from disk have the storage alone, each for one step of its work; so
do the reads of a serializable transaction, which have to be noted. With 3
million rows on two cores, two sessions with the same query take as long as one
(before: 1.1 to 2.5 times as long). A session that writes beside two busy readers
gets less of the processors than before (630 updates a second instead of 817).
A statement that changes many rows takes that lock for up to 64 writes at a
time, rows and index entries, and no longer than about 1 ms.

**Small statements:** `WHERE column = constant`, where the column has a unique
index to itself and the table is not small, goes to that index without a look at
other plans (`planner::by_unique`). A build with debug assertions makes the full
plan as well, and stops if the two differ.

Data directory layout: `control`, `trees/<oid>.data` (8 KB blocks with CRC-32C),
`trees/<oid>.<checkpoint>.map` and `wal/<checkpoint>.wal`.

**Not ported from OrioleDB yet:**
- lock-free page reads (one engine-wide reader-writer lock for now: reads share it, see below)
- page chunks and high keys
- an undo log that outlives the server (checkpoint images hold committed versions only, so recovery is plain redo and needs none; what does not fit in memory is in temporary files)
- compression of pages
- parallel WAL apply

## Layout

| Crate / module | PostgreSQL counterpart |
|---|---|
| `rustyelephant-core::scan` | `src/backend/parser/scan.l` and the UESCAPE part of `parser.c` |
| `rustyelephant-core::parser`, `ast` | `gram.y`, `nodes/parsenodes.h` |
| `rustyelephant-core::analyze` | `parser/analyze.c`, `parse_expr.c`, `parse_coerce.c`, `parse_agg.c`, `parse_target.c` (plus a minimal planner) |
| `rustyelephant-core::optimizer` | moving conditions down, pulling subqueries up, matching conditions with indexes (`prepjointree.c`, `clauses.c`, `indxpath.c`) |
| `rustyelephant-core::planner` | the choice of scans, join order and join methods by cost: `initsplan.c`, `equivclass.c`, `joinrels.c`, `joinpath.c`, `pathkeys.c`, `pathnode.c` |
| `rustyelephant-core::costsize`, `selfuncs`, `explain_cost` | `optimizer/path/costsize.c`, `clausesel.c`, `utils/adt/selfuncs.c`, `like_support.c` (row estimates and costs) |
| `rustyelephant-core::explain` | `commands/explain.c`, `explain_state.c`, `explain_format.c` |
| `rustyelephant-core::plan` | `nodes/primnodes.h`, `nodes/plannodes.h` |
| `rustyelephant-core::exec` | `executor/nodeAgg.c`, `nodeNestloop.c`, `nodeSort.c`, `execExprInterp.c` … |
| `rustyelephant-core::types`, `numeric`, `funcs` | `utils/adt/*` (int, float, varlena, bool, numeric.c) |
| `rustyelephant-core::pgtype`, `typecmds`, `domains`, `adt::rowtypes` | `utils/cache/typcache.c`, `commands/typecmds.c`, `catalog/pg_enum.c`, `utils/adt/enum.c`, `domains.c`, `rowtypes.c` |
| `rustyelephant-core::acl`, `roles`, `aclcat`, `scram` | `catalog/aclchk.c`, `utils/adt/acl.c`, `commands/user.c`, `catalog/pg_shdepend.c`, `common/scram-common.c`, `libpq/auth-scram.c`, `libpq/crypt.c` |
| `rustyelephant-core::inherit`, `partition`, `partprune`, `partmerge`, `partwise`, `family`, `like` | the inheritance and partition parts of `commands/tablecmds.c` and `indexcmds.c`, `partitioning/partbounds.c`, `utils/cache/partcache.c`, `partitioning/partprune.c`, `executor/execPartition.c`, LIKE in `parser/parse_utilcmd.c` |
| `rustyelephant-core::generated` | generated columns: `catalog/heap.c` cookDefault, `nodeModifyTable.c` ExecComputeStoredGenerated, `prepjointree.c` expand_virtual_generated_columns |
| `rustyelephant-core::indexing`, `predtest` | expression and partial indexes: `commands/indexcmds.c` ComputeIndexAttrs and CheckPredicate, `catalog/index.c` FormIndexDatum; `optimizer/util/predtest.c` |
| `rustyelephant-core::tsearch`, `adt::tsvector`, `tsquery`, `tsrank`, `rustyelephant-snowball` | full-text search: `src/backend/tsearch`, `utils/adt/ts*.c`, `commands/tsearchcmds.c`; the stemmers, generated by the [Snowball](https://github.com/snowballstem/snowball) compiler (BSD-3-Clause) |
| `rustyelephant-core::pgcat` | built-in catalog contents generated from PostgreSQL 19.0's `src/include/catalog/*.dat` (`tools/gen_catalog.py`), and ports of the code that consults them: `pgcat::parse_coerce` ← `parser/parse_coerce.c`, `pgcat::parse_oper` ← `parser/parse_oper.c`, `pgcat::parse_func` ← `parser/parse_func.c`, `pgcat::namespace` ← `catalog/namespace.c` |
| `rustyelephant-core::catalog` | system catalog metadata (stored in the catalog tree) |
| `rustyelephant-core::statext`, `statext_sel` | `CREATE STATISTICS` (`commands/statscmds.c`, `statistics/*.c`), and the estimates made with it |
| `rustyelephant-core::matview` | `CREATE` and `REFRESH MATERIALIZED VIEW` (`commands/matview.c`, that part of `createas.c`) |
| `rustyelephant-core::autovacuum` | the ANALYZE part of `postmaster/autovacuum.c` |
| `rustyelephant-core::sysfuncs`, `stats`, `guc` | the functions under the system views: `pgstatfuncs.c`, `portalmem.c`, `prepare.c`; the counters of `utils/activity/pgstat*.c`; the parameters of `utils/misc/guc.c` and `guc_funcs.c` |
| `rustyelephant-core::syscat` | `pg_catalog` / `information_schema` relations, `utils/adt/regproc.c`, `format_type.c`, `arrayfuncs.c` |
| `rustyelephant-core::nodes`, `parse_expr`, `ruleutils` | `nodes/primnodes.h`, `parser/parse_expr.c` and the node builders of `parse_coerce.c`, `utils/adt/ruleutils.c` |
| `rustyelephant-core::storage` | OrioleDB `src/btree`, `src/transam` (undo, CSN), `src/recovery` (WAL), `src/checkpoint` |
| `rustyelephant-core::engine` | `tcop/postgres.c`, `tcop/utility.c`, `nodeModifyTable.c`, `access/transam/xact.c` |
| `rustyelephant-core::dest` | which results can be streamed, and to whom: `tcop/dest.c`, `access/common/printtup.c` |
| `rustyelephant-server` | `libpq` backend protocol (`hba.rs`: `libpq/hba.c` and `auth.c`), via [pgwire](https://github.com/sunng87/pgwire) (MIT/Apache-2.0) |
| `rustyelephant-wasm`, `rustyelephant-core::platform` | none: the engine in WebAssembly, and what takes the place of the operating system there |

The design is idiomatic Rust rather than a line-by-line translation.
`Result` takes the place of `ereport`/`longjmp`, and owned values take the
place of memory contexts. Behavior, SQLSTATEs and messages follow PostgreSQL.

## What works

- **SQL:** SELECT with WHERE, GROUP BY, HAVING, ORDER BY (ordinals, aliases, NULLS FIRST/LAST, `USING <`/`>`), LIMIT/OFFSET/FETCH, DISTINCT and DISTINCT ON, `TABLE name`, and `WITH` / `WITH RECURSIVE` queries (with SEARCH and CYCLE).
- **Joins:** INNER, LEFT, RIGHT, FULL and CROSS, with ON or USING (with PostgreSQL's merged USING columns), and NATURAL joins, also nested without parentheses (`a LEFT JOIN b JOIN c ON ... ON ...`). A FULL JOIN works with any condition; PostgreSQL has an error for those that it can neither hash nor merge.
- **Combining queries:** UNION, INTERSECT and EXCEPT (with ALL), and VALUES.
- **Subqueries:** in FROM (including column aliases and the alias-less form allowed since PostgreSQL 16), scalar subqueries, IN, EXISTS and `op ANY/ALL (subquery)` with any comparison operator, including correlated ones.
- **Expressions:** row constructors (`ROW(1, 'a')`, `(a, b)`) and row comparisons, CASE, CAST and `::`, BETWEEN [SYMMETRIC], IN, LIKE/ILIKE with ESCAPE, SIMILAR TO, the SQL forms of SUBSTRING, POSITION, OVERLAY and TRIM, `VARIADIC` arguments, IS [NOT] DISTINCT FROM, IS TRUE/UNKNOWN, three-valued logic, `E''` and `$$` strings, and `--` and nested `/* */` comments.
- **Aggregates:** every plain aggregate of pg_aggregate over the supported types (count, sum, avg, min, max, bool_and/or, every, bit_and/or/xor, any_value, string_agg, array_agg, the variance, stddev, regression and correlation aggregates), run by a port of nodeAgg.c through their transition and final functions, with DISTINCT, FILTER and `ORDER BY` inside the call. Aggregate calls are `Aggref` nodes of the parse tree (parse_agg.c), including aggregates of an outer query level (`select (select sum(o.b)) from t o` aggregates the outer query, and so does `select (select sum((select i.x from u i where i.id = o.id))) from t o`, where the columns that decide it are in a subquery), and subqueries see only the grouped columns of an aggregated outer query.
- **What nobody reads is not computed:** the select list, `ORDER BY`, `GROUP BY` and `DISTINCT` of a subquery in `EXISTS`, and columns of a subquery in FROM that the query does not use (if they are not volatile), as in PostgreSQL. `EXISTS (SELECT 1/0)` is true.
- **`WITHIN GROUP`:** the ordered-set aggregates `percentile_cont` (floats and intervals), `percentile_disc` and `mode`, the first two also with an array of percentiles, and the hypothetical-set aggregates `rank`, `dense_rank`, `percent_rank` and `cume_dist`. They work with `FILTER`, `GROUP BY` and grouping sets, in subqueries that refer to the query around them, in views (`pg_get_viewdef` and pg_dump print them) and in `EXPLAIN`. The rows of a group are sorted within `work_mem`, or on disk beyond it, and calls that sort the same input share it. As in PostgreSQL, they cannot be window functions.
- **COPY:** `COPY table [(cols)] FROM / TO STDIN | STDOUT | 'file' | PROGRAM 'cmd'` and `COPY (query) TO`, also of INSERT, UPDATE, DELETE and MERGE with RETURNING, in the text and CSV formats; `COPY ... TO` also in the JSON format, one object for each row, with FORCE_ARRAY as one array.
  - Options: the new and old option syntaxes, with DELIMITER, NULL, DEFAULT, HEADER (true, match or a line count), QUOTE, ESCAPE, FORCE_QUOTE / FORCE_NOT_NULL / FORCE_NULL, ENCODING (see [Encodings](#encodings-and-conversions)), FREEZE, ON_ERROR ignore / set_null with LOG_VERBOSITY and REJECT_LIMIT, and `COPY FROM ... WHERE`.
  - Input: parsed as copyfromparse.c does, with newline-style detection, backslash and octal/hex escapes, quoted CSV fields across lines and the `\.` end marker.
  - Rows: they get their defaults, CHECK, NOT NULL, unique and foreign key checks. Errors carry PostgreSQL's `COPY t, line n[, column c]: "..."` context, including the line-number-only form for rows that PostgreSQL buffers for multi-insert.
  - Clients: psql's `\copy`, psycopg's `cursor.copy()` and `pg_dump`'s data sections work.
- **Window functions:** `OVER (...)`, `OVER name` and the `WINDOW` clause (with PARTITION BY, ORDER BY, and windows built on other windows), ROWS, RANGE and GROUPS frames with offset PRECEDING/FOLLOWING and EXCLUDE CURRENT ROW / GROUP / TIES, row_number, rank, dense_rank, percent_rank, cume_dist, ntile, lag, lead, first_value, last_value and nth_value (with PostgreSQL 19's RESPECT/IGNORE NULLS), and every supported aggregate as a window aggregate (with FILTER). RANGE offsets use the btree `in_range` rules for integers, floats, numeric, date, time, timestamp, timestamptz and interval. Window functions work in grouped queries (`rank() over (order by sum(x))`), and give PostgreSQL's errors in every clause that forbids them.
- **Functions:** about 45 built-ins, covering string, math and session functions plus `pg_typeof`.
- **Types:** bool, int2/4/8, float4/8, **numeric** (arbitrary precision with PostgreSQL's scale rules, `select_div_scale`, NaN/±Infinity and `numeric(p,s)`), text, `varchar(n)` and `char(n)`, `bit(n)` and `bit varying(n)` (with `B''`/`X''` constants, the bitwise operators and functions), **bytea** (below), plus date/time types (below). Unknown-literal and parameter type resolution work as in PostgreSQL.
- **DDL/DML:** CREATE TABLE (PRIMARY KEY, UNIQUE, NOT NULL, CHECK, FOREIGN KEY / REFERENCES, DEFAULT, serial, identity and generated columns, named constraints), CREATE / ALTER / DROP SEQUENCE, CREATE TABLE AS and SELECT INTO, ALTER TABLE (see below), DROP and TRUNCATE, `CREATE [UNIQUE] INDEX` / `DROP INDEX` / `ALTER INDEX ... RENAME`. INSERT supports VALUES, SELECT, DEFAULT VALUES and OVERRIDING SYSTEM / USER VALUE, and INSERT, UPDATE and DELETE all support RETURNING and WITH queries (of SELECTs) in front. Constraint errors carry PostgreSQL's messages and DETAIL lines. The storage parameters of CREATE TABLE (`WITH (fillfactor = 70, ...)`) are checked and otherwise ignored: they tune PostgreSQL's heap and vacuum, and are not shown by `\d+` or dumped.
- **Transactions:** BEGIN, COMMIT and ROLLBACK (with AND CHAIN), isolation levels (see below), read-only transactions, `SAVEPOINT` / `RELEASE` / `ROLLBACK TO` (which also leaves the aborted state), the aborted-transaction state (25P02), and implicit transactions for multi-statement queries.  Also CHECKPOINT, DISCARD, `LOCK TABLE`, `SET TRANSACTION` (and `SET TRANSACTION SNAPSHOT` with `pg_export_snapshot()`), `PREPARE` / `EXECUTE` / `DEALLOCATE`, and SQL cursors (`DECLARE [SCROLL] CURSOR [WITH HOLD]`, `FETCH` and `MOVE` in every direction, `CLOSE`), whose results are computed at DECLARE.
- **Protocol:** simple and extended query, text and binary formats (including binary numeric), typed or inferred parameters, NOTICE/WARNING messages, SQLSTATE plus detail, hint and the error position PostgreSQL reports, SET/SHOW and `set_config()`, and empty queries.

## CHECK and FOREIGN KEY constraints

- **CHECK:** column and table CHECK constraints, with PostgreSQL's generated names (`t_col_check`, `t_check`, then `1`, `2`, ... across the schema), NO INHERIT, NOT VALID and NOT ENFORCED. They are enforced on INSERT and UPDATE in name order after NOT NULL, and give PostgreSQL's errors for subqueries, aggregates, window functions and non-boolean expressions.
- **FOREIGN KEY:** column `REFERENCES` and table `FOREIGN KEY (...) REFERENCES t [(...)]` constraints. They check the referenced table's primary key or matching unique constraint and the column types, and support MATCH SIMPLE / FULL and ON DELETE / ON UPDATE NO ACTION, RESTRICT, CASCADE, SET NULL and SET DEFAULT, with PostgreSQL 15's column lists for ON DELETE SET NULL / SET DEFAULT.
- **How checks run:** as in ri_triggers.c, they fire at the end of each statement. Cascades recurse through other foreign keys, NO ACTION re-checks that the old key has really gone, and the integer and float families compare across their types. Errors come from inside the cascaded statement, with PostgreSQL's `SQL statement "UPDATE ONLY ..."` context.
- **Concurrency:** as RI_FKey_check does, a new reference takes a KEY SHARE lock on the referenced key, so a concurrent delete or key change waits (other updates of the row go on). Checks and actions on the referenced side look at the latest committed rows, not the transaction's snapshot. Adding a foreign key locks the referenced table.
- **Deferral:** DEFERRABLE / INITIALLY DEFERRED foreign keys and `SET CONSTRAINTS ALL | names DEFERRED | IMMEDIATE`. Deferred checks run at COMMIT (or at statement end in autocommit), and savepoints roll back the checks queued after them.
- **ALTER TABLE:** `ADD CHECK` / `ADD FOREIGN KEY` check the existing rows unless NOT VALID, and `VALIDATE CONSTRAINT` checks them later (others can read and write the table meanwhile). `DROP` / `RENAME CONSTRAINT` work on these constraints. Renaming a table or column updates the CHECK expressions and the foreign keys of other tables. Dropping a column drops the constraints on it. DROP TABLE, DROP COLUMN and DROP CONSTRAINT refuse to break other tables' foreign keys without CASCADE, and with it drop them with PostgreSQL's notices. TRUNCATE requires the referencing tables too, or CASCADE.
- **Catalogs:** `pg_constraint` (`contype` c and f with conkey, confkey, confrelid, the action and match codes, deferrability, validation and enforcement), `pg_get_constraintdef()`, psql's "Check constraints", "Foreign-key constraints" and "Referenced by" sections, and `information_schema.table_constraints`, `check_constraints`, `referential_constraints`, `key_column_usage` and `constraint_column_usage`. SQLAlchemy reflects them as it does from PostgreSQL.

## Sequences and identity columns

- **Sequences:** `CREATE SEQUENCE [IF NOT EXISTS]` with AS, INCREMENT, MINVALUE / MAXVALUE (and NO ...), START, CACHE, [NO] CYCLE and OWNED BY; `ALTER SEQUENCE [IF EXISTS]` with the same options plus RESTART [WITH], RENAME TO and OWNER TO; `DROP SEQUENCE [IF EXISTS] [CASCADE]`. Option checks, defaults and errors are ported from `init_params()`, including how MINVALUE / MAXVALUE follow an `AS` type change.
- **Functions:** `nextval`, `currval`, `lastval` and both forms of `setval`, with PostgreSQL's errors. `currval` and `lastval` are per session. Values taken by a rolled-back transaction stay used. `SELECT * FROM seq` shows `last_value`, `log_cnt` and `is_called`, and `log_cnt` follows `nextval_internal()`'s 32-value logging.
- **Serial columns:** `serial` / `bigserial` / `smallserial` own a real sequence (`t_col_seq`, or `t_col_seq1` and so on when the name is taken), which can be altered, renamed and set like any other. `ALTER SEQUENCE ... OWNED BY` moves a sequence to a column or frees it, and `DROP SEQUENCE` refuses to break a default that uses it without CASCADE.
- **Identity columns:** `GENERATED ALWAYS | BY DEFAULT AS IDENTITY [(options, SEQUENCE NAME)]`; INSERT's `OVERRIDING SYSTEM VALUE` / `USER VALUE`, and PostgreSQL's errors for values given to GENERATED ALWAYS columns in INSERT and UPDATE. `ALTER COLUMN` supports `ADD GENERATED ... AS IDENTITY`, `SET GENERATED`, `SET` sequence options, `RESTART [WITH]` and `DROP IDENTITY [IF EXISTS]`. `TRUNCATE ... RESTART IDENTITY` restarts the tables' sequences.
- **Catalogs:** `pg_class` relkind `S`, `pg_sequence`, `pg_sequences` (with `last_value`), `pg_depend` (deptype `a`, or `i` for identity), `pg_attribute.attidentity`, `information_schema.sequences` and the identity columns of `information_schema.columns`, `pg_get_serial_sequence`, and psql's `\ds`, `\d seq` ("Owned by", "Sequence for identity column") and `\d t` ("generated always as identity").
- **pg_dump:** the sequence statements of a plain dump restore as they do in PostgreSQL: `CREATE SEQUENCE`, `ALTER SEQUENCE ... OWNED BY`, `ALTER TABLE ONLY ... SET DEFAULT nextval(...)`, `ADD GENERATED ... AS IDENTITY (SEQUENCE NAME ...)` and `setval`. The rest of a dump's preamble (`set_config`, `OWNER TO`) is the next step.
- **Storage:** a sequence's state is set outside transactions and WAL-logged at once, kept in the control file at checkpoints, and survives `kill -9`. A sequence owned by a column is part of its table's stored definition, so it follows table and column renames and is dropped with its column or table. Data directories from earlier versions keep their serial counters.

## Generated columns

`GENERATED ALWAYS AS (expression) STORED | VIRTUAL`, where VIRTUAL is the default as in PostgreSQL 18 and later.

- **STORED** columns are computed whenever a row is written, after the BEFORE ROW triggers: by INSERT, UPDATE, COPY, MERGE, ON CONFLICT and the actions of foreign keys. They can have indexes, keys and foreign keys.
- **VIRTUAL** columns are not stored. A query reads the expression in their place, as EXPLAIN shows, so an error in it comes when the column is read. They have the restrictions of PostgreSQL 19: no indexes or keys, no user-defined functions or types.
- **Constraints** (NOT NULL, CHECK), updatable views, RETURNING with `old` and `new`, triggers (`UPDATE OF` and WHEN conditions included), inheritance and partitions with expressions of their own, `CREATE TABLE ... LIKE INCLUDING GENERATED`.
- **ALTER TABLE:** `ADD COLUMN`, `ALTER COLUMN ... SET EXPRESSION AS (...)`, `DROP EXPRESSION`, and what depends on a column that an expression uses.
- **Catalogs:** `attgenerated`, `pg_attrdef`, `information_schema.columns` and `column_column_usage`, psql's `\d`, pg_dump.

Different from PostgreSQL: when several generated columns depend on one that is dropped, messages list them in the order of the table, not by age.

## LATERAL, sets in the select list, and rows compared with subqueries

- **LATERAL:** a subquery or function in FROM can use the items before it, with `CROSS JOIN`, `JOIN ... ON`, `LEFT JOIN` and a comma, in any nesting, in views and in the FROM and USING of UPDATE, DELETE and MERGE. References that are not allowed (from a RIGHT or FULL JOIN, or without the word LATERAL) fail with PostgreSQL's errors and hints. A simple LATERAL subquery becomes an ordinary join, so it can use a hash join or an index; the others run once for each row of the left side.
- **Set-returning functions** can be anywhere in a select list, ORDER BY, GROUP BY and DISTINCT ON: `generate_series(1, 3) * 10`, `(jsonb_each(j)).key`, `f(unnest(a))`, also in `INSERT ... VALUES` with one row. Calls at the same depth run in lockstep, and those in the arguments of another one run first, as in PostgreSQL's ProjectSet. In FROM, `ROWS FROM (f(...), g(...))` and `unnest(a, b)` put the rows of several functions side by side, with column definition lists and `WITH ORDINALITY`. Where a set makes no sense (WHERE, CASE, COALESCE, aggregates, ...) the errors are PostgreSQL's.
- **Rows and subqueries:** `(a, b) IN (SELECT ...)`, `NOT IN`, `op ANY` and `op ALL` with any operator (`<`, `LIKE`, `~`, ...), and `(a, b) = (SELECT ...)`, with SQL's rules for NULLs. `IN` and `= ANY` look the rows up in a hash table when the subquery does not use the outer row.
- **Plans:** LATERAL items take part in the choice of the join order. Conditions go into them, what they return is kept for rows with the same values (Memoize), and those that only select become part of the query. An `IN` over a subquery that reads the row is a semi-join, too.

## GROUPING SETS and aliases for joins

- **GROUPING SETS, ROLLUP and CUBE** in any combination and nesting, `GROUP BY ()`, `GROUP BY DISTINCT`, and `GROUPING(...)`. All sets are computed in one pass over the rows, in hash tables.
- **Columns that depend on a grouped primary key** can be used without grouping by them: `SELECT c.id, c.name, count(*) ... GROUP BY c.id`.
- **Aliases for joins:** `(a JOIN b ON ...) AS x (c, d)` hides the tables in it, and `JOIN b USING (id) AS x` names the merged columns.
- **Different from PostgreSQL:** `GROUP BY` of the same expression under two aliases (`SELECT g AS a, g AS b ... GROUP BY a, ROLLUP (b)`) counts it as one column. The order of the groups without ORDER BY can differ.

## Indexes on expressions and partial indexes

`CREATE [UNIQUE] INDEX ... ON t (lower(name), (a + b) DESC) WHERE active`

- **What is checked:** expressions and predicates have to be immutable, and cannot have subqueries, aggregates, window or set-returning functions, system columns or virtual generated columns. The errors are PostgreSQL's.
- **Unique ones** apply to the values of the expressions, and only to the rows that the predicate is true for. A row can come into a partial index or leave it by an UPDATE, and concurrent writers wait for each other as with other unique keys.
- **Queries** use an index when a condition is on its expression as written in the index (`lower(name) = 'x'`), and a partial one when the conditions imply its predicate. The proof is a port of predtest.c: `a > 10` implies `a > 5`, `a = 3` implies `a IN (1, 2, 3)` and `a IS NOT NULL`. A partial index can also be read as a whole.
- **ON CONFLICT** finds them by `(lower(name))` and by `(id) WHERE active`.
- **Options of the columns:** ASC, DESC, NULLS FIRST and LAST, `COLLATE "C"` and the `..._pattern_ops` classes are kept, shown and dumped. The entries are always in ascending order by bytes, which no plan relies on; `LIKE 'x%'` does not use an index.
- **Changes around them:** a renamed column, function or type is followed; dropping a column drops the indexes that use it; `ALTER COLUMN ... TYPE` builds them again; a function they call can only be dropped with CASCADE.
- **Partitioned tables**, `LIKE ... INCLUDING INDEXES`, `pg_get_indexdef()`, `pg_index`, psql's `\d` and pg_dump know them.

Constants are fixed when the index is made: `at > '2024-01-01'` means the moment that it was in the session's time zone then.

A function in an index can be called more often for a row than PostgreSQL calls it, which only shows if it has side effects (it has to be immutable).

**Other access methods:** `USING gist` for ranges, multiranges, points, boxes, polygons and circles, also several in one index, `USING spgist` for ranges, points, boxes and polygons, and `USING hash` for `=`. Their entries are in the same ordered pages as those of a btree index, so transactions, recovery and checkpoints treat them alike. For GiST and SP-GiST, the union of what is below each page is kept in memory, and a search skips the pages whose union cannot match. The first search after a start reads the whole index once to make them. Costs and choice of plan follow PostgreSQL's estimates, but the size of an SP-GiST index is taken to be that of a GiST index.

**GIN:** `USING gin` for arrays (`array_ops`: `&&`, `@>`, `<@`, `=`) and jsonb (`jsonb_ops`: `@>`, `?`, `?|`, `?&`, `@?`, `@@`; `jsonb_path_ops`: `@>`, `@?`, `@@`), over several columns, expressions and with `WHERE`.

- **Storage:** each key of a row is an entry of its own in the ordered pages that all indexes have, so transactions, recovery and checkpoints need nothing special. An update writes only the keys that go or come.
- **Search:** the keys of all conditions are read side by side until the shortest list ends, so a rare key next to a frequent one is fast.
- **Estimates:** `ANALYZE` gathers the most common elements of arrays, and `&&`, `@>`, `<@` and `= ANY (column)` are estimated from them as in PostgreSQL. The size of a GIN index is a guess, so its costs are close to PostgreSQL's but not the same.
- **Different from PostgreSQL:** there are no posting lists, so an index takes more space, and no pending list: `fastupdate` and `gin_pending_list_limit` have no effect, and `gin_clean_pending_list()` returns 0. An entry can have about 4 kB (PostgreSQL: 2.7 kB, compressed).
- **Speed** against PostgreSQL 19 with 300,000 rows: searches take 2 to 10 times as long, building an index 3 to 13 times, inserting 20,000 rows into a table with three GIN indexes 7 to 10 times. Deleting rows removes their entries at once, which PostgreSQL leaves to VACUUM: 20,000 rows take 1 second instead of 11 ms.

**Beyond the key:**

- **`INCLUDE (...)`** in btree, GiST and SP-GiST indexes and in key and exclusion constraints. The entries hold the values, so an index-only scan reads them there.
- **`NULLS NOT DISTINCT`** for unique indexes and constraints, also as the target of `ON CONFLICT`.
- **`WITH (...)`** for indexes, constraints and tables, with `ALTER TABLE` and `ALTER INDEX ... SET / RESET (...)`. The options are checked, stored, shown and dumped as in PostgreSQL, but they tune its heap and its page layout, so they change nothing in this storage.
- **`ALTER INDEX`** also has `ALTER COLUMN n SET STATISTICS` for the expressions of an index, which `ANALYZE` uses, and several actions in one command. `ALTER TABLE` with the name of an index does the same, and `ALTER INDEX ... RENAME TO` also renames tables and views, as in PostgreSQL.
- **`ADD PRIMARY KEY | UNIQUE USING INDEX`** makes a constraint of a unique index. For a primary key the rows are written again, because the table is stored in the order of its key.
- **`REPLICA IDENTITY`** `DEFAULT | FULL | NOTHING | USING INDEX` is stored, shown and dumped; there is no logical replication yet that would use it.

A nested loop can search a GIN, GiST or SP-GiST index for values of the outer side (`x.tags && y.tags`).

`<<`, `<<=`, `>>` and `>>=` of addresses, and `LIKE`, `~` and `starts_with()` with a fixed beginning, become a range of a btree index as in PostgreSQL. (`text_pattern_ops` changes nothing: a btree is always in the order of the bytes.)

Not yet: BRIN, GiST and SP-GiST for text, and a hash index as the inner side of a nested loop. A partial index is not used for a condition with a parameter (`a > $1`).

**BRIN:** `USING brin` with all operator classes of PostgreSQL: `minmax`, `minmax_multi`, `bloom` and `inclusion` (ranges, `inet`, `box`), over several columns, expressions and with `WHERE`; `pages_per_range`, `autosummarize` and the parameters of the classes; `brin_summarize_new_values()`, `brin_summarize_range()` and `brin_desummarize_range()`.

- **Ranges are runs of neighboring rows, not blocks:** a table is a tree in the order of its primary key here (or in that of insertion, without one). A range has about as many rows as `pages_per_range` pages would have in PostgreSQL. So an index helps for columns that follow the primary key. The number given to the functions is that of the range, times `pages_per_range`.
- **New rows:** those behind the last range are read by every search until VACUUM, automatic ANALYZE or `brin_summarize_new_values()` summarizes them, as in PostgreSQL. Rows behind the end of a range that was not full when it was made belong to these, too, where PostgreSQL adds them to the range. `autosummarize` is kept and shown, but changes nothing.
- **Transactions:** a writer adds an entry of its own when a value is new to a range, so writers do not wait for each other, and ROLLBACK takes it away again. Summarizing keeps writers of the table out while it runs; VACUUM leaves it out if somebody is writing.
- **Not used for** a `timestamp` column compared with a `timestamptz`, or the other way round, for a pattern with a fixed start (`LIKE 'abc%'`), and for `IN` with values that are not constants.
- **Speed** against PostgreSQL 19 with 300,000 rows: building takes 3 to 8 times as long, a search 5 times (2 ms).

## json and jsonb

- **json** is the input text, validated by a port of jsonapi.c, with PostgreSQL's DETAIL and "JSON data, line N: ..." CONTEXT lines. **jsonb** is a tree with its keys sorted by length then bytes and without duplicates, stored in tables, indexes (jsonb primary keys and unique indexes) and arrays.
- **Operators:** `->`, `->>`, `#>`, `#>>` on both types; `@>`, `<@`, `?`, `?|`, `?&`, `||`, `-`, `#-` and the comparison operators on jsonb, in PostgreSQL's sort order. json has no equality or ordering, so DISTINCT, GROUP BY, ORDER BY and UNION on it fail as in PostgreSQL.
- **Subscripts:** `j['a'][0]` in expressions, and `UPDATE ... SET j['a'][2] = ...`, which creates missing objects and arrays.
- **Building:** `to_json` / `to_jsonb`, `row_to_json`, `array_to_json`, `json[b]_build_object` / `_array` (with VARIADIC), `json[b]_object`; the aggregates `json[b]_agg`, `json[b]_object_agg` and their `_strict` and `_unique` forms, also as window functions. Records describe themselves (field names and types), so whole rows (`to_json(t)`, `json_agg(t)`, `t.*`) keep their column names, and a row an outer join did not find is null.
- **Functions:** `json[b]_typeof`, `_array_length`, `_extract_path[_text]`, `_strip_nulls`; `jsonb_set`, `jsonb_set_lax`, `jsonb_insert`, `jsonb_pretty`; casts from jsonb to bool and the number types, and between json, jsonb and text.
- **In FROM and the select list:** `json[b]_array_elements[_text]`, `_each[_text]`, `_object_keys`, `_to_record[set]` with a column definition list, and `_populate_record[set]`, whose base can be a row or `NULL::table`. `JOIN LATERAL function(...)`, inner or left, works for every set-returning function.
- **jsonpath:** the type, `@?`, `@@` and the `jsonb_path_*` functions.
- **SQL/JSON:** the constructors `JSON()`, `JSON_SCALAR()`, `JSON_SERIALIZE()`, `JSON_OBJECT()`, `JSON_ARRAY()` (also of a query), the aggregates `JSON_OBJECTAGG()` and `JSON_ARRAYAGG()`, also as window functions, `IS JSON`, the query functions `JSON_EXISTS()`, `JSON_QUERY()` and `JSON_VALUE()` with `PASSING`, `RETURNING`, wrappers, quotes, `ON EMPTY` and `ON ERROR`, and `JSON_TABLE()` with nested paths. They can be in views, defaults, checks, generated columns and indexes.

## uuid, network addresses, money and transaction ids

- **`uuid`** with `gen_random_uuid()`, `uuidv4()`, `uuidv7()`, `uuid_extract_version()` and `uuid_extract_timestamp()`, and casts to and from bytea.
- **`inet`, `cidr`, `macaddr`, `macaddr8`** with all their functions and operators, and the GiST and SP-GiST classes `inet_ops`. The number of rows for `<<` and `&&` is estimated with PostgreSQL's defaults, not from the statistics.
- **`money`** as in the locale C: `$1,234.50`.
- **`xid`, `cid`, `xid8`, `oid8`, `tid`, `pg_lsn`, `pg_snapshot`, `txid_snapshot`** with their functions. `pg_current_xact_id()`, `pg_current_snapshot()` and `pg_xact_status()` tell of this server's transactions. There are no system columns such as `ctid` and `xmin`.
- With an SP-GiST index on IPv6 addresses, PostgreSQL 19 does not find all addresses that overlap a network; this server does.

## Full-text search

Parser, dictionaries, stemmers, ranking and headlines are ports of PostgreSQL's code, so lexemes, positions, ranks and headlines are the same.

- **Types:** `tsvector` and `tsquery` with all their functions and operators, `ts_rewrite`, `ts_stat`, `ts_rank`, `ts_rank_cd`, `ts_headline` (also for json and jsonb), `to_tsvector`, the `to_tsquery` family with `websearch_to_tsquery`, `ts_parse`, `ts_debug` and `ts_lexize`, and the trigger functions `tsvector_update_trigger` and `tsvector_update_trigger_column`.
- **Languages:** the configurations that initdb makes, with the Snowball stemmers and stop words of all of them. `default_text_search_config` is `pg_catalog.english`.
- **Dictionaries:** the templates simple, synonym, thesaurus, ispell (Ispell, MySpell and Hunspell files) and snowball. PostgreSQL's stop words and sample files are built in. Put files of your own (`.dict`, `.affix`, `.stop`, `.syn`, `.ths`) into `tsearch_data` in the data directory.
- **`CREATE`, `ALTER`, `DROP` and `COMMENT ON TEXT SEARCH`** `CONFIGURATION`, `DICTIONARY`, `PARSER` and `TEMPLATE`, shown by psql's `\dF` commands and dumped by pg_dump. A parser or template can only name the built-in C functions.
- **Indexes:** GIN and GiST for tsvector and GiST for tsquery, also on expressions like `to_tsvector('english', body)`. A search with weights, positions or `!` reads the rows to check them. `siglen` is kept and shown, but changes nothing.
- **Estimates:** `ANALYZE` gathers the most common lexemes, and `@@` is estimated from them as in PostgreSQL.
- **Letters** are those of Unicode, as in a PostgreSQL database with the locale `C.UTF-8` of the C library. In a database with the locale C, PostgreSQL does not see words with other letters than a to z as words.
- **Not tracked:** an index or default that names a configuration does not keep it from being dropped.
- **Speed** against PostgreSQL 19 with 100,000 texts of 30 words: `to_tsvector` takes 1.6 times as long and `ts_headline` 1.3 times. A GIN index takes 5 times as long to build and 20 times as long for 10,000 new rows. Searches in it take 2 to 4 times as long, and 16 times for a phrase of frequent words. A GiST index builds in a third of the time, but a search in it takes 15 times as long.

## bytea

- **Input and output:** the hex format (`'\x0102ff'`, white space between digit pairs allowed) and the traditional escape format (`\\`, `\nnn`), with PostgreSQL's errors; output follows `bytea_output` (`hex` or `escape`), including in COPY, casts to text and psql.
- **Operators and functions:** comparison (byte-wise, then shorter first), `||`, `LIKE` / `NOT LIKE` (byte-wise, with `ESCAPE`), `length` / `octet_length` / `bit_length`, `substring` / `substr`, `overlay`, `position`, `btrim` / `ltrim` / `rtrim` and `trim(... FROM ...)`, `get_byte` / `set_byte`, `get_bit` / `set_bit`, `bit_count`, `reverse`, `min` / `max`, `string_agg(bytea, bytea)`.
- **Encodings:** `encode` / `decode` with `hex`, `base64` (76-character lines), `base64url`, `base32hex` and `escape`. For `convert()` and its relatives see [Encodings](#encodings-and-conversions).
- **Hashes:** `md5`, `sha224`, `sha256`, `sha384`, `sha512`, `crc32`, `crc32c`.
- **Casts:** to and from text (through the type's input and output), and to and from `int2` / `int4` / `int8` (big-endian bytes).
- **Wire and storage:** binary parameters and results are the raw bytes (bytearecv / byteasend); text parameters go through byteain. Values are stored as their bytes, in tables, indexes (bytea primary keys) and arrays, and round-trip through COPY and pg_dump in every format.

## Views

- **Statements:** `CREATE [OR REPLACE] VIEW name [(columns)] AS query [WITH [LOCAL | CASCADED] CHECK OPTION]`, `CREATE [OR REPLACE] RECURSIVE VIEW name (columns) AS query`, `DROP VIEW [IF EXISTS] ... [CASCADE]`, `ALTER VIEW ... RENAME TO / RENAME COLUMN / OWNER TO`, `COMMENT ON VIEW` and on view columns. OR REPLACE follows checkViewColumns(): columns may be added at the end but not dropped, renamed or retyped.
- **Queries:** a view in FROM expands to its query (views on views included, with PostgreSQL's infinite-recursion error). Unknown literals in a view's select list become text, as resolveTargetListUnknowns() does.
- **Dependencies:** DROP TABLE / VIEW and ALTER TABLE DROP COLUMN refuse to break a view without CASCADE, listing the dependents depth first in creation order, as findDependentObjects() reports them. ALTER COLUMN TYPE on a column a view uses gives PostgreSQL's "used by a view or rule" error.
- **Changing the columns of what a view reads:** a stored query goes on meaning the same columns. After `RENAME COLUMN`, `ADD COLUMN`, `DROP COLUMN` and `CREATE OR REPLACE VIEW`, each view, materialized view, `BEGIN ATOMIC` or `RETURN` function and policy that reads the table is analyzed again. If a name in it now means another column, or none, its text is rewritten: new names, `AS` for the result's own names, qualified names, lists of column aliases, and `USING` instead of `NATURAL`. The view's own columns keep their names, as in PostgreSQL.
- **pg_get_viewdef:** a port of ruleutils.c's get_query_def() deparses the view's analyzed query: the target list with its AS rules, FROM with joins, aliases and column alias lists, WHERE, GROUP BY, HAVING, WINDOW, ORDER BY, LIMIT / OFFSET, DISTINCT [ON], set operations with their parentheses, `WITH [RECURSIVE]` with column lists and `[NOT] MATERIALIZED`, sublinks (`IN`, `EXISTS`, `op ANY/ALL`, scalar, `ARRAY(...)`) and window specs, in the plain and the pretty forms. `pg_get_ruledef` gives the `_RETURN` rule.
- **Catalogs:** `pg_class` relkind `v`, `pg_attribute`, `pg_rewrite`, `pg_depend` (the rule's `i` and `n` rows), `pg_views`, `pg_description`, `information_schema.tables` / `columns` / `views`, and psql's `\dv`, `\d v` and `\d+ v` (with "View definition:").
- **pg_dump:** views dump and restore in every format, in dependency order, with their comments and check options.
- **Writing through views:** INSERT, UPDATE and DELETE work on automatically updatable views, by rewriteTargetView()'s rules: one table or updatable view in FROM, no DISTINCT, GROUP BY, HAVING, LIMIT, OFFSET, WITH, set operations, aggregates, window or set-returning functions. Columns that are plain columns of the table can be written, in any order and under any name; the others can be read in WHERE, SET and RETURNING. The view's conditions join the statement's, so its indexes are used. The errors name the reason, as PostgreSQL's do.
- **Check options:** `LOCAL` and `CASCADED`, given as `WITH ... CHECK OPTION`, as `CREATE VIEW ... WITH (check_option = ...)` or with `ALTER VIEW ... SET / RESET (check_option)`. They are checked for each new row, innermost view first.
- **View column defaults:** `ALTER VIEW ... ALTER COLUMN ... SET / DROP DEFAULT`; they win over the table's defaults for rows inserted through the view.
- **What is updatable:** `pg_relation_is_updatable`, `pg_column_is_updatable`, and `is_updatable` / `is_insertable_into` in information_schema.
- **`security_barrier` and `security_invoker`:** see Row-level security, and Roles and permissions.
- **Rules** on views: see Rules.
- **Not yet:** restoring a dump of a view with a whole-row column (`x.*::tab`); data-modifying `WITH` in the text that `pg_get_functiondef` gives (it is as written). A view whose `*` stands for two columns that nothing but their place tells apart (`t FULL JOIN u USING (x), u v`) refuses changes to the columns of its tables. After changes, some lists of aliases and the numbers in names that repeat (`x_1`) differ from PostgreSQL's; what they mean does not.

## Materialized views

- **Statements:** `CREATE MATERIALIZED VIEW [IF NOT EXISTS] name [(columns)] [WITH (options)] AS query [WITH [NO] DATA]`, `REFRESH MATERIALIZED VIEW [CONCURRENTLY] name [WITH [NO] DATA]`, `ALTER MATERIALIZED VIEW` (`RENAME`, `RENAME COLUMN`, `SET SCHEMA`, `OWNER TO`, `SET` and `RESET` of options), `DROP` and `COMMENT ON MATERIALIZED VIEW`.
- **They read like tables:** with indexes of every kind (the planner uses them), ANALYZE, automatic ANALYZE, `CREATE STATISTICS`, VACUUM, REINDEX, `LIKE`, COPY TO and privileges. Reading one that has no data yet is an error that says to refresh it. Only a refresh writes them: INSERT, UPDATE, DELETE, MERGE, TRUNCATE, COPY FROM, row locks, triggers and foreign keys give PostgreSQL's errors.
- **`REFRESH`** replaces all rows and builds the indexes anew. Readers wait until it commits.
- **`REFRESH ... CONCURRENTLY`** computes the rows, compares them with those that are there, and deletes and inserts only the differences, so others go on reading. It needs a unique index on plain columns without a WHERE clause.
- **The query runs as the owner** of the materialized view, whoever refreshes it, with the search path `pg_catalog, pg_temp`. Functions it calls cannot change the role, make temporary tables or types, or leave deferred triggers behind that would run later as the one who refreshes. ANALYZE has the same restrictions now for the functions in the indexes of a table.
- **Dependencies:** as for views, in both directions, and RENAME and SET SCHEMA of what the query reads are followed.
- **Catalogs:** `pg_class` (relkind `m`, `relispopulated`), `pg_matviews`, `pg_get_viewdef`, psql's `\dm` and `\d+`. pg_dump and pg_restore keep them, with or without their data, in every format.
- **Slower than PostgreSQL:** a plain REFRESH deletes the old rows one by one. With 500,000 rows and one index it took 6.5 s, where PostgreSQL took 0.3 s; CONCURRENTLY took 0.8 s against 1.9 s (one run each, on the same machine). CONCURRENTLY holds the new rows in memory.
- **Not yet:** `SET ACCESS METHOD`.

## UPDATE ... FROM and DELETE ... USING

- **The list** takes what FROM takes in a SELECT: tables, views, subqueries, joins, VALUES, functions and WITH queries. Its columns can be used in SET, WHERE and RETURNING (where `*` gives the target's columns, then the list's). It cannot reference the target.
- **Planning:** the target is joined with the list like tables in a SELECT, with conditions pushed down, hash joins and index lookups in the list's tables. The target itself is read in full unless WHERE has a condition on an index of its own, also when the list is small.
- **Several matches:** a target row that joins more than once is changed once, with one of the matches. Which one is undefined, as in PostgreSQL, and can be another than PostgreSQL's.
- **`SET (a, b) = (SELECT ...)`** and `= ROW(...)`. The subquery runs once for each column, which only shows if it has volatile functions.
- Both work on updatable views, on tables without a primary key, and in EXPLAIN.

## WITH queries

- **Run once:** as in PostgreSQL, a query of `WITH` runs once, however often it is read, so that `random()` or `nextval()` in it gives everybody the same values. One that is read once, does not change by that and has no `MATERIALIZED` becomes a part of the query that reads it; `NOT MATERIALIZED` does that for several. One that nothing reads is checked, but does not run.
- **As much as is read:** the rows are made when somebody wants them, so an endless recursion works under a `LIMIT`, also if it is read twice. They are kept in memory up to `work_mem`, then on disk. One with volatile functions that is read more than once runs to its end at the first read.
- **`SEARCH BREADTH | DEPTH FIRST BY ... SET`** and **`CYCLE ... SET ... [TO ... DEFAULT ...] USING`** with `WITH RECURSIVE`: PostgreSQL's rewrite of the two terms, its columns (`record`, `record[]`), their absence from `*` inside the query, and its errors. A mark with a cast (`TO 'yes'::text`) is accepted too: `pg_dump` writes that, and PostgreSQL refuses it.
- **In statements that change data** (INSERT, UPDATE, DELETE, MERGE with `WITH`) those with volatile functions run first, and once. `EXPLAIN` of such statements shows the others as subqueries.

## WITH queries that change data

`WITH d AS (DELETE FROM a WHERE ... RETURNING *) INSERT INTO b SELECT * FROM d` moves rows in one statement. INSERT, UPDATE, DELETE and MERGE can be WITH queries of any SELECT, INSERT, UPDATE, DELETE or MERGE, and of CREATE TABLE AS and COPY.

- **What the parts see:** all of them see the tables as they were before the statement. Only RETURNING passes changes from one part to another.
- **How often they run:** exactly once and to the end, even if nothing reads them or a LIMIT stops early.
- **The same row in two parts:** the first change stays, and the other part skips the row. A query that something reads runs before its reader; one that nothing reads runs at the end. PostgreSQL mixes the parts row by row, so it can choose differently where the outcome depends on that.
- **Constraints:** foreign keys are checked, and their actions run, after all parts.

## MERGE

- **Clauses:** `WHEN MATCHED`, `WHEN NOT MATCHED [BY TARGET]` and `WHEN NOT MATCHED BY SOURCE`, each with an optional `AND` condition, and the actions UPDATE, DELETE, INSERT and DO NOTHING. The first clause that applies to a row decides, as in PostgreSQL.
- **RETURNING** with `merge_action()`, `old` and `new`.
- **Also:** WITH in front of it, and MERGE inside WITH; updatable views; tables without a primary key; EXPLAIN.
- **Planning:** target rows are looked up in the primary key or an index if the ON condition allows it. With `NOT MATCHED BY SOURCE`, or without such an index, the target is read once and joined.
- **Order of the changes:** all deletes come first, then the updates, then the inserts, so only the final state has to be unique. PostgreSQL works row by row and may report a duplicate key that would be gone by the end.
- **Concurrency:** if another session changes a matched row, or inserts the key first while MERGE waits for it, the statement runs again on the new state. PostgreSQL reports a duplicate key in the latter case.
- **ON must be boolean.** PostgreSQL 19 accepts other types there and takes any value but 0 as true.

## old and new in RETURNING

`UPDATE t SET price = price * 1.1 RETURNING id, old.price, new.price` shows a row before and after the change, for INSERT, UPDATE, DELETE and MERGE. `old` is NULL for an inserted row, `new` for a deleted one. With ON CONFLICT DO UPDATE, `old.id IS NULL` tells inserted rows from updated ones, if `id` is never NULL. `RETURNING WITH (OLD AS o, NEW AS n) ...` gives them other names.

A whole row (`RETURNING old`) in which every column is NULL is shown as NULL, not as `(,)`.

## Types: enums, domains and rows

- **Enums:** `CREATE TYPE ... AS ENUM`, `ALTER TYPE ... ADD VALUE [IF NOT EXISTS] [BEFORE | AFTER]` and `RENAME VALUE`. They sort and compare in the order of their labels, in indexes too, and work with min, max, `enum_first`, `enum_last` and `enum_range`. A label added in a transaction cannot be used before it is committed, as in PostgreSQL. A renamed label is followed in defaults, constraints, generated columns and indexes; `RENAME VALUE` refuses if a view, a domain or the bound of a partition uses the label.
- **Domains:** `CREATE DOMAIN` with `DEFAULT`, `NOT NULL` and any number of `CHECK` constraints, over built-in types, arrays, enums, composite types and other domains. `ALTER DOMAIN` adds (also `NOT VALID`), validates, renames and drops constraints and checks the rows that exist. The constraints hold wherever a value gets the type: columns, casts, parameters, function arguments and results, PL/pgSQL variables, elements of arrays, fields of rows, COPY.
- **Composite types:** `CREATE TYPE ... AS (...)`, and the row type of every table and view. They can be columns, array elements, arguments, results and variables. `(c).field`, `(c).*`, `a[1].field`, `UPDATE t SET c.field = 1, a[2].field = 2`, `INSERT INTO t (c.field)`, `INSERT ... VALUES (row.*)`, `f(t)` and `t.f` for a function of a table's rows. Comparison, sorting, grouping and unique indexes on rows.
- **`ALTER TYPE ... ADD / DROP / ALTER / RENAME ATTRIBUTE`:** stored values follow, wherever they are inside other values. The same goes for adding and dropping columns of a table whose rows are stored in another one.
- **Dependencies:** `DROP TYPE` and `DROP DOMAIN` name what uses the type, down to single columns, attributes, defaults and constraints, and CASCADE drops just those.
- **Around them:** schemas, temporary types, `RENAME`, `SET SCHEMA`, `COMMENT ON TYPE / DOMAIN / CONSTRAINT ... ON DOMAIN`, json functions (`json_populate_record`, `row_to_json`), text and binary format for drivers (psycopg's enum and composite adapters), psql's `\dT`, `\dD` and `\d type`, `pg_type`, `pg_enum`, `pg_depend`, and pg_dump.

Different from PostgreSQL, or not yet:

- **Casts:** `CREATE CAST` with a function, `WITH INOUT` and `WITHOUT FUNCTION`, explicit, for assignment or implicit, `DROP CAST` and comments. Not there: foreign keys whose columns need such a cast.
- **Base types:** `CREATE TYPE name (INPUT = ..., OUTPUT = ..., ...)` if the two functions are those of one built-in type under other names (`LANGUAGE internal`): the values look like those of that type, with operators, casts and operator classes of their own.
- **Typed tables:** `CREATE TABLE ... OF type`, `ALTER TABLE ... OF` and `NOT OF`, and `ALTER TYPE ... CASCADE`, which changes the tables too. A row can be given where the row of a table that it inherits from, or of its type, is expected.
- **The domains of information_schema** (`cardinal_number`, `character_data`, `sql_identifier`, `time_stamp`, `yes_or_no`) can be used as types; the columns of its views still have the types below them.
- **Not there:** base types with functions in C, `ALTER TYPE ... SET (...)`, sorting and unique indexes with `record_image_ops`, and the rows of system tables as a type (`pg_class` as a column's type).
- **One place in an enum** takes about 50 insertions with `BEFORE` or `AFTER` next to each other; then `ADD VALUE` there fails with an error. PostgreSQL renumbers the labels.
- **Renaming an attribute** that a view or a table's CHECK constraint uses is refused. Domains' constraints follow it.
- **Changing a type** that a table uses rewrites the values at once, so `ALTER TYPE ... ADD ATTRIBUTE` takes time on large tables. PostgreSQL leaves old values as they are.

## Tablespaces

`CREATE TABLESPACE` with `OWNER`, `LOCATION` and options, `ALTER TABLESPACE ... RENAME TO | OWNER TO | SET | RESET`, `DROP TABLESPACE`, `GRANT CREATE ON TABLESPACE`, and the `TABLESPACE` clause of tables, indexes, constraints and materialized views. `ALTER TABLE | INDEX | MATERIALIZED VIEW ... SET TABLESPACE` and `... ALL IN TABLESPACE ... [OWNED BY ...] SET TABLESPACE` move what is there, and so does `REINDEX (TABLESPACE ...)`. `default_tablespace` and `temp_tablespaces` apply as in PostgreSQL.

- **On disk:** every table and index is a file of its own. In another tablespace it is at `LOCATION/PG_19_rustyelephant/`, with a link in the data directory. The TOAST data goes with its table.
- **Moves and crashes:** a file moves when the transaction has committed: it is copied, and then its link is replaced in one step. A server that stops in between puts every file where the catalog says when it starts again. With `allow_in_place_tablespaces`, `LOCATION ''` makes a tablespace inside the data directory.
- **Shown in** `pg_tablespace`, `pg_class.reltablespace`, `pg_tables`, `pg_indexes`, `pg_shdepend`, and by `pg_tablespace_location()`, `pg_tablespace_size()` and `pg_tablespace_databases()`. `pg_dump` writes the same as for PostgreSQL.
- **Limits:** the costs set for a tablespace are kept but the planner does not use them, `temp_tablespaces` uses its first entry, `REINDEX` does not change `relfilenode`, and there is no `ALTER DATABASE ... SET TABLESPACE`.

## Encodings and conversions

The database is always in UTF8. A client can have any of PostgreSQL's 41 encodings.

- **`client_encoding`**, also as `SET NAMES` and as a parameter of the connection, applies to all that goes over the wire: statements, parameters and rows in text and binary format, names of columns, errors, notices, `NOTIFY` and `COPY`. Bytes that are not valid in the client's encoding are an error, with PostgreSQL's message, and so is a character that the client's encoding does not have.
- **`convert()`, `convert_from()`, `convert_to()`, `length(bytea, encoding)` and `COPY ... ENCODING`** use the maps of PostgreSQL 19. `tests/driver/encoding_check.py` compares every character of every encoding, and all pairs that PostgreSQL converts directly, such as `EUC_JP` and `SJIS`. The maps are packed into 271 kB by `tools/gen_encodings.py`.
- **`CREATE [DEFAULT] CONVERSION`**, `ALTER CONVERSION ... RENAME TO | OWNER TO | SET SCHEMA`, `DROP CONVERSION` and `COMMENT ON CONVERSION` work with PostgreSQL's conversion functions. All 98 built-in conversions are in `pg_conversion`.
- **Clients are told** when a setting such as `client_encoding`, `TimeZone`, `DateStyle` or `search_path` changes (`ParameterStatus`).
- **Limits:** conversion functions of one's own would have to be in C, and there are none. With `client_encoding = sql_ascii`, PostgreSQL stores bytes of a `COPY` that are not valid UTF8; here they are an error.

## Collations

`CREATE COLLATION` (with `locale`, `lc_collate` and `lc_ctype`, `provider`, `FROM`, `IF NOT EXISTS`), `ALTER COLLATION ... RENAME TO | OWNER TO | SET SCHEMA | REFRESH VERSION`, `DROP COLLATION`, and `COLLATE` in expressions, columns, domains, composite types, range types, index columns, partition keys and `ON CONFLICT`.

- **What is there:** `C`, `POSIX` and `C.UTF-8` of the C library, and `C`, `C.UTF-8` and `PG_UNICODE_FAST` of the builtin provider, the locales in which PostgreSQL orders text by bytes too. Others, such as `en_US`, get PostgreSQL's error for a locale that the machine does not have, and ICU the one of a server built without it.
- **What a collation changes:** the letters and their case: `upper()`, `lower()`, `initcap()`, `casefold()`, `ILIKE`, and the classes of regular expressions. `upper('straße' COLLATE pg_unicode_fast)` is `STRASSE`, `upper('é' COLLATE "C")` is `é`. The order is always that of the bytes, so an index serves every collation.
- **Conflicts** between columns with different collations are found as in PostgreSQL (`parse_collate.c`), with its errors, for functions, operators, sorting, grouping, set operations and joins.
- **Dependencies:** a collation in use cannot be dropped without `CASCADE`, and the definitions that use it follow when it is renamed or moved.
- **Limits:** the default collation has the letters of `C.UTF-8` of the C library in Unicode 16 and 17, where PostgreSQL takes what the machine's C library knows. Characters that are new in Unicode 17 have a case, but the classes of regular expressions do not know them. Aggregates such as `max()` accept text without a clear collation, and `EXPLAIN` shows `COLLATE` in the sort keys of `ORDER BY` only.

## Range and multirange types

The six built-in ones (`int4range`, `int8range`, `numrange`, `tsrange`,
`tstzrange`, `daterange`), their multirange types, and `CREATE TYPE ... AS RANGE`:

- **Functions and operators:** all of `rangetypes.c` and `multirangetypes.c`, with `range_agg`, `range_intersect_agg`, `unnest`, and functions with `anyrange` and `anymultirange` arguments.
- **In tables:** as columns, primary keys, btree indexes and domains, in `ORDER BY` and `GROUP BY`, with the statistics that PostgreSQL's ANALYZE collects for them, and in the text and binary format for drivers.
- **`x <@ '[5,8)'`** with a constant range becomes `x >= 5 AND x < 8`, so an index on `x` is used.

- **Indexes:** GiST and SP-GiST indexes serve `&&`, `@>`, `<@`, `<<`, `>>`, `&<`, `&>`, `-|-`, `=` and `IS NULL`; how many rows these find is estimated as PostgreSQL does it (`rangesel()`).

Not yet: canonical functions of users' types.

### Geometric types

```sql
CREATE TABLE place (name text, at point);
CREATE INDEX ON place USING gist (at);
SELECT name FROM place WHERE at <@ circle '<(0,0),10>' ORDER BY at <-> point '(1,2)' LIMIT 5;
```

- **`point`, `lseg`, `line`, `box`, `path`, `polygon` and `circle`** with all functions, operators and casts that PostgreSQL has for them, in text and binary format. A coordinate or a corner is read and set by its number (`at[0]`, `b[1]`).
- **Comparisons** are PostgreSQL's: numbers that differ by no more than 0.000001 are the same, and `=` of boxes and circles compares their areas. The types have no order, so `DISTINCT`, `GROUP BY`, `UNIQUE` and `ORDER BY` refuse them.
- **Indexes:** GiST and SP-GiST serve the operators of PostgreSQL's operator classes. `ORDER BY column <-> point` reads the nearest entries first, without a sort. Entries are kept in Z-order, so what is near is mostly on the same page.
- **`extra_float_digits`** is followed by everything that prints a `float4` or `float8`.
- **Different from PostgreSQL:** rows at the same distance may come in another order. PostgreSQL 19 can fail with `index returned tuples in wrong order` for distances from circles; here they are sorted by the exact distance.
- **Checked** by `tests/driver/geo_check.py`: every function, operator and cast with random values, the binary format, and random changes and searches of a table with these indexes.

### Exclusion constraints and temporal keys

```sql
CREATE TABLE booking (room int4range, during tstzrange, EXCLUDE USING gist (room WITH =, during WITH &&));
CREATE TABLE price (id int4range, valid daterange, amount numeric, PRIMARY KEY (id, valid WITHOUT OVERLAPS));
CREATE TABLE sale (id int4range, valid daterange, FOREIGN KEY (id, PERIOD valid) REFERENCES price);
```

- **`EXCLUDE`** with GiST (`=` and `&&` of ranges and multiranges, `&&` and `~=` of geometric types), btree and hash (`=`), over columns and expressions, with `WHERE`, on partitioned tables, and in `LIKE ... INCLUDING INDEXES`. The search for a conflicting row and the insertion are one step of the storage, so two sessions cannot both miss the other's row.
- **`WITHOUT OVERLAPS`** in primary keys and unique constraints, and **`PERIOD`** in foreign keys: the referenced rows together have to cover the period.
- **`DEFERRABLE`** unique and exclusion constraints, with `INITIALLY DEFERRED` and `SET CONSTRAINTS`. A deferrable primary key is checked at the end of the statement.
- **`ON CONFLICT DO NOTHING`** with an exclusion constraint, by its name or without a target.

Not yet: other operators than those above in `EXCLUDE`, and primary keys that are `INITIALLY DEFERRED`.

## Functions and procedures

`CREATE [OR REPLACE] FUNCTION` and `PROCEDURE` in `LANGUAGE sql`, `LANGUAGE plpgsql` (the next section) and `LANGUAGE internal` (a built-in function under another name), with `CALL`, `ALTER`, `DROP` and `COMMENT ON` for both.

- **Arguments:** names, `DEFAULT`, `OUT`, `INOUT` and `VARIADIC`, overloading, and the polymorphic types (`anyelement`, `anyarray`, `anycompatible`, ...). Calls can name arguments (`f(a => 1)`), also those of built-in functions.
- **Results:** one value, `SETOF`, `RETURNS TABLE (...)`, `OUT` columns, `record` with a column definition list, and the rows of a table (`SETOF customers`). Functions work in expressions, in the select list, in FROM (also LATERAL and `WITH ORDINALITY`), in views, defaults and CHECK constraints.
- **Bodies:** `AS '...'` with any number of SELECT, INSERT, UPDATE, DELETE, MERGE and CALL statements, `RETURN expression`, and `BEGIN ATOMIC ... END`. They are checked when the function is created (unless `check_function_bodies` is off), with the error's position in the CREATE statement.
- **What a body sees:** the statements of a `VOLATILE` function see everything the transaction has done so far, those of `STABLE` and `IMMUTABLE` functions what the calling query sees; those cannot change data. The calling query does not see what its functions change, and fails if it would change a row that one of them has changed.
- **Speed:** a function that is one simple expression is inlined into the query, so it can use indexes. An immutable function of constants is evaluated once, in planning. Others analyze their body once per statement.
- **Catalogs:** `pg_proc`, `pg_language`, `regproc` and `regprocedure`, `pg_get_functiondef` and its relatives, `\df` and `\sf`. `pg_dump` dumps functions and orders them by what they need. DROP reports what depends on a function, and CASCADE drops the views and functions among it.

Differences and limits:

- **Languages:** `sql`, `plpgsql` and `internal`. Functions in C and window functions of your own are not implemented yet.
- **In a `LANGUAGE sql` body:** `CREATE`, `ALTER`, `DROP`, `GRANT` and the like work, and the statements after them see what they did; `COPY`, `SET`, `ANALYZE`, `EXPLAIN` and cursors do not work there yet.
- **`SETOF` functions** in the select list must be the whole expression. In FROM they are always run as functions; PostgreSQL inlines simple ones, which shows in EXPLAIN.
- **`BEGIN ATOMIC`** bodies are shown and dumped as written where they change data, not deparsed. Such a dump needs `search_path` to contain `public`.
- **`SET name TO value`** of a function changes what `current_setting()` gives in it, and the planner's settings, but not the time zone or the date and number formats.
- **READ COMMITTED:** all statements of a function use the snapshot of the statement that calls it. When a row in the way turns out to be newer than that, an `EXCEPTION` block does not catch the unique violation: the calling statement runs again with a new snapshot.

## Operators and aggregates of your own

- **Statements:** `CREATE`, `ALTER` (`SET (...)`, `OWNER TO`, `SET SCHEMA`), `DROP` and `COMMENT ON OPERATOR`, and `CREATE [OR REPLACE]`, `ALTER`, `DROP` and `COMMENT ON AGGREGATE` in the new and the old (`BASETYPE`) style. Checks and errors are ported from operatorcmds.c, pg_operator.c, aggregatecmds.c and pg_aggregate.c, with the shells that a commutator or negator leaves behind.
- **Operators** are found along the search path or as `OPERATOR(schema.op)`, by PostgreSQL's rules, and run as calls of their function, also in `op ANY (array)`. Views, defaults, constraints and SQL-standard bodies keep the operator they were made with.
- **Aggregates** run through their transition and final functions, with `FILTER`, `DISTINCT`, `ORDER BY`, polymorphic and `VARIADIC` arguments, `FINALFUNC_EXTRA`, and as window functions, with the inverse transition function when the start of the frame moves. Aggregates that do the same with their input share its state.
- **Dependencies, owners and dumps:** dropping a function, type or schema follows them, and pg_dump writes them as it does from PostgreSQL.
- **Operator classes and families:** `CREATE`, `ALTER` (`ADD`, `DROP`, `RENAME TO`, `OWNER TO`, `SET SCHEMA`), `DROP` and `COMMENT ON`, for all index access methods and with PostgreSQL's checks and dependencies; `ALTER OPERATOR FAMILY` also adds to the built-in ones. Btree and hash indexes, `ON CONFLICT` and partition keys take a class of yours, or your default one for a type. Hash partitions use its hash function.
- **What a class cannot do yet:** index entries, `ORDER BY ... USING` and range types always use the built-in order and equality of the type. Where a class of yours has another one, that is an error and not a wrong answer: for unique indexes, for sorting, and for a row whose range or list partition your comparison function would choose differently. GiST, SP-GiST, GIN and BRIN classes can be made and dumped, but not used in an index.
- **Ordered-set aggregates** (`CREATE AGGREGATE a(int ORDER BY int)`) can be called with `WITHIN GROUP`: those that use PostgreSQL's `ordered_set_transition` functions with one of its final functions, and those with functions of yours, which get the rows in the order they are read, as in PostgreSQL.
- **Not yet:** merge and hash joins on operators of yours (they run as nested loops), inverse transitions with an `internal` state, estimator functions of your own (they are kept but not asked), and support functions.

## PL/pgSQL

Functions, procedures and `DO` blocks, by a port of PL/pgSQL's scanner, grammar and executor.

- **Variables:** scalars with defaults, `CONSTANT` and `NOT NULL`, `%TYPE` and `%ROWTYPE` (also of system tables), `record`, arrays (`a[i] := x`, `a[1:2] := y`, `FOREACH x SLICE 1 IN ARRAY a`), variables of enum, domain and composite types, `refcursor`, labels, and `#variable_conflict`. A name that could be a variable or a column is an error, as in PostgreSQL.
- **Control:** `IF`, `CASE`, `LOOP`, `WHILE`, `FOR` over integers, queries, `EXECUTE` and cursors, `FOREACH`, `EXIT`, `CONTINUE`, `RETURN`, `RETURN NEXT`, `RETURN QUERY` and `ASSERT`.
- **SQL:** every statement the server runs outside a function, CREATE, ALTER, DROP and TRUNCATE included; `INTO [STRICT]`, `PERFORM`, `CALL` with output variables, `EXECUTE ... USING`, `GET DIAGNOSTICS`, and `SET`, `RESET` and `SHOW`.
- **Cursors:** bound and unbound, with arguments, `SCROLL`, `FETCH` and `MOVE` in every direction. A function can return an open cursor to the client.
- **Errors:** `RAISE` at every level with all its options; `EXCEPTION` blocks by condition name, `SQLSTATE` or `OTHERS`, which undo what their block did; `GET STACKED DIAGNOSTICS`. Messages have PostgreSQL's context lines, positions and fields (schema, table, column, constraint).
- **Transactions:** `COMMIT` and `ROLLBACK`, with `AND CHAIN`, in procedures and `DO` blocks that run outside a transaction block, and in those they call. What was committed stays when a later part fails. `SET TRANSACTION` works after them. Where PostgreSQL refuses them (functions, triggers, `EXCEPTION` blocks, `EXECUTE`, procedures with `SECURITY DEFINER` or settings of their own, loops over something else than a `SELECT`), they fail with the same errors. `FOR` loops over a query go on after a `COMMIT`; cursors opened with `OPEN` are closed.
- **Each statement** of such a procedure or `DO` block sees what others have committed by then, and waits for locks where it is: nothing before it runs again.
- **Notices** reach the client in order, before an error too, filtered by `client_min_messages`, but only when the whole command is done.

Speed, against PostgreSQL 19 on the same machine: loops and arithmetic take 4 to 7 times as long, recursive calls 1.5 times, and loops around queries and updates 1.5 to 4 times. `EXECUTE` takes about the same time.

Not yet, or different:

- **`SET CONSTRAINTS`** in functions.
- **Assignment** to a slice (`a[1:2]`).
- **`FOR` over a query** and the cursors of PL/pgSQL read all rows before the first one is used, so a loop over a very large result needs memory for it.
- **COPY** to or from files.
- **Immutable functions** in PL/pgSQL are not evaluated in planning.
- **A function that waits for a locked row** in READ COMMITTED (called by a query, or in a transaction block) runs again from the start of the client's statement, with what it did undone; its notices are sent once.
- `refcursor` values are described as `text`. `plpgsql.extra_warnings` and `extra_errors` have no effect. PL/pgSQL's reserved words are accepted as field names.

## Triggers

`CREATE [OR REPLACE] [CONSTRAINT] TRIGGER` on tables and views, with trigger functions in PL/pgSQL.

- **When:** `BEFORE`, `AFTER` and `INSTEAD OF` (on views); `INSERT`, `UPDATE [OF columns]`, `DELETE` and `TRUNCATE`; `FOR EACH ROW` or `STATEMENT`; `WHEN (condition)`. They fire in the order of their names, for INSERT, UPDATE, DELETE, MERGE, ON CONFLICT, COPY, TRUNCATE and the actions of foreign keys.
- **What a function gets:** `NEW`, `OLD`, `TG_OP` and the other `TG_` variables, arguments, and transition tables (`REFERENCING OLD TABLE AS ... NEW TABLE AS ...`). A `BEFORE` trigger can change the row or skip it.
- **Constraint triggers** can be `DEFERRABLE`; the deferred ones run at COMMIT, or when `SET CONSTRAINTS` asks for them.
- **Views** with `INSTEAD OF` triggers take INSERT, UPDATE and DELETE, whatever their query is.
- **Changing them:** `ALTER TRIGGER ... RENAME`, `COMMENT ON TRIGGER`, `DROP TRIGGER`, and `ALTER TABLE ... ENABLE [REPLICA | ALWAYS] / DISABLE TRIGGER name | ALL | USER`. `DISABLE TRIGGER ALL` also turns off the table's foreign key checks, as `pg_dump --disable-triggers` expects.
- **Catalogs:** `pg_trigger`, `pg_get_triggerdef`, `pg_trigger_depth()`, `information_schema.triggers`, psql's `\d`, and pg_dump.
- **Speed**, against PostgreSQL 19 on the same machine: updating 50,000 rows with a BEFORE and an AFTER row trigger takes 3.6 times as long, a statement trigger that copies a transition table of 100,000 rows 4 times.

Not yet, or different:

- **`ON CONFLICT` and `MERGE`** decide about all rows before they write, so their `BEFORE` row triggers do not see the statement's earlier rows.
- **On views with `INSTEAD OF` triggers:** MERGE, some forms of ON CONFLICT, and EXPLAIN.
- **Trigger functions in C:** only `suppress_redundant_updates_trigger()`.
- **`pg_trigger`** does not list the internal triggers of foreign keys.

## Event triggers

- **Commands:** `CREATE EVENT TRIGGER ... ON` `ddl_command_start`, `ddl_command_end`, `sql_drop`, `table_rewrite` or `login`, with `WHEN TAG IN (...)`; `ALTER EVENT TRIGGER ... ENABLE [REPLICA | ALWAYS] / DISABLE / OWNER TO / RENAME TO`, `DROP` and `COMMENT ON EVENT TRIGGER`. The functions are in PL/pgSQL, with `TG_EVENT` and `TG_TAG`. The setting `event_triggers` turns them off.
- **What they can ask:** `pg_event_trigger_ddl_commands()`, `pg_event_trigger_dropped_objects()`, `pg_event_trigger_table_rewrite_oid()` and `_reason()`.
- **How it works:** the catalog before a command is compared with the one after it. This is done only while there are event triggers; with 1,500 tables a command then takes about 50 ms longer, one that drops something up to 250 ms.
- **Catalogs:** `pg_event_trigger`, `pg_database.dathasloginevt`, psql's `\dy`, and pg_dump.

Different from PostgreSQL:

- **An error in the names of a command** (a table that does not exist) can come before `ddl_command_start` fires.
- **Dropped objects** do not list TOAST tables, the triggers of foreign keys, and the functions and the cast that come with a range type.
- **The `command` column** of `pg_event_trigger_ddl_commands()` is for functions in C, as in PostgreSQL.

## Large objects

- **Functions:** all those of PostgreSQL: `lo_create`, `lo_from_bytea`, `lo_get`, `lo_put`, `lo_open` and the ones for descriptors (`loread`, `lowrite`, `lo_lseek[64]`, `lo_tell[64]`, `lo_truncate[64]`, `lo_close`), `lo_unlink`, `lo_import` and `lo_export`. Clients call them by the FunctionCall message, too, so libpq's `lo_*` functions, psql's `\lo_import`, `\lo_export` and `\lo_list`, and pg_dump work.
- **Storage:** two tables, `pg_largeobject_metadata` and `pg_largeobject` with pages of 2 kB, in the same trees as all others: they follow transactions, savepoints, snapshots and crash recovery.
- **Rights and the rest:** `GRANT` and `REVOKE ... ON LARGE OBJECT`, default privileges, `ALTER LARGE OBJECT ... OWNER TO`, `COMMENT ON LARGE OBJECT`, `has_largeobject_privilege()`, `lo_compat_privileges`.
- **Different:** `pg_shdepend` has no rows for them.

## Rules

- **Commands:** `CREATE [OR REPLACE] RULE` for INSERT, UPDATE and DELETE on tables and views, `ALSO` and `INSTEAD`, with a condition, with no action, one, or several; `ALTER RULE ... RENAME`, `DROP RULE`, `COMMENT ON RULE`, and `ALTER TABLE ... ENABLE [REPLICA | ALWAYS]` and `DISABLE RULE`. `CREATE OR REPLACE RULE "_RETURN"` gives a view another query.
- **What they do** is what rewriteHandler.c does: the action runs for the rows that the statement is about, evaluated again for each action; rules fire by name, before UPDATE and DELETE and after INSERT; the actions are rewritten in turn; RETURNING takes the list of the rule. Rules of a table also fire when it is changed through a view, in a `WITH` query and in `COPY (INSERT ...) TO`. An action has the privileges of the relation's owner.
- **Rows of SELECT actions** go to clients of the simple protocol (psql), as PostgreSQL's do.
- **Definitions** are kept as text with full names. They follow renames and new columns, they depend on what they use, and `pg_get_ruledef()`, `pg_rules`, psql's `\d` and pg_dump print them as PostgreSQL does.
- **Different on purpose:** with a conditional `INSTEAD` rule for UPDATE on a table that is changed through a view, PostgreSQL 19 takes the new values for `OLD` where it decides which rows are left to the statement. Here `OLD` is the old row.
- **`NOTIFY` as an action** sends its message once for each statement, whether that changes rows or not, as in PostgreSQL.
- **Not yet:** the rules of `pg_settings`; `pg_get_ruledef()` of a view that got its query from `CREATE RULE "_RETURN"` leaves out the relation's name before columns, which PostgreSQL writes there.

## LISTEN and NOTIFY

- **Commands:** `LISTEN`, `NOTIFY`, `UNLISTEN` (with `*`), `pg_notify()`, `pg_listening_channels()` and `pg_notification_queue_usage()`, also in functions of SQL and PL/pgSQL, in triggers and as the action of a rule. `DISCARD ALL` ends the listening.
- **When:** they do their work when the transaction commits, and what a savepoint undoes is not sent. The same message is sent once per transaction. All listeners get the messages in the order of the commits, and can then see what the sender changed.
- **Delivery:** a client that waits gets a message at once, one that runs a statement before the next ReadyForQuery, and one in a transaction block when that is over.
- **The queue** is in memory, not in files. It holds `max_notify_queue_pages` pages of 8 kB, but at most a quarter of `--max-memory`. It only fills while a listener stays in a transaction or does not read; then `NOTIFY` fails with PostgreSQL's error. As in PostgreSQL, messages do not survive a restart.
- **In the browser:** the answer to a query has the messages in `notifications`.
- **Not yet:** `trace_notify` and `notify_buffers` have no effect.

## Inheritance and partitions

- **Inheritance:** `CREATE TABLE ... INHERITS (a, b)`, with PostgreSQL's merging of columns, defaults, CHECK and NOT NULL constraints and its notices, and `ALTER TABLE ... [NO] INHERIT`. A query on a table reads those below it too, unless it says `ONLY`.
- **Partitions:** `PARTITION BY RANGE | LIST | HASH`, on columns and expressions, with several key columns and levels. `CREATE TABLE ... PARTITION OF` with `FOR VALUES FROM ... TO` (MINVALUE, MAXVALUE), `IN`, `WITH (MODULUS, REMAINDER)` and `DEFAULT`, `ATTACH PARTITION` (which checks the rows, also those of the default partition) and `DETACH PARTITION [CONCURRENTLY]`. Hash partitions use PostgreSQL's hash functions, so rows are in the same partitions as there.
- **Rows** go to their partition with INSERT, COPY, MERGE and ON CONFLICT, and an UPDATE of the key moves them. The columns of a partition may be in another order than those of its parent.
- **ALTER TABLE** goes down to the tables below, and refuses with PostgreSQL's errors what would put them out of step: added, dropped, renamed and retyped columns, defaults, NOT NULL and CHECK constraints (`NO INHERIT`, `NOT ENFORCED`), keys.
- **Indexes, PRIMARY KEY and UNIQUE** of a partitioned table are made on every partition; an index that fits is attached instead. `CREATE INDEX ... ON ONLY` and `ALTER INDEX ... ATTACH PARTITION` work as pg_dump uses them.
- **Foreign keys** work from and to partitioned tables, with every action, also when rows move. **Row triggers** of a partitioned table fire for its partitions, statement triggers for the table that the statement names. **Identity columns** share the parent's sequence.
- **Pruning** is a port of partprune.c: partitions that cannot have matching rows are left out when the statement is planned, when it starts for values known only then (`Subplans Removed`), or while it runs, for the results of subqueries and for each outer row of a nested loop (`never executed`). `enable_partition_pruning` turns it off. EXPLAIN prints the plans as PostgreSQL does.
- **Lookups:** a nested loop finds the rows of a partitioned table, or of one that others inherit from, by an index of each partition, for inner, left, semi- and anti-joins, with `Memoize` where it helps. Partitions without such an index are read from start to end.
- **Exclusion:** partitions and inheriting tables whose CHECK constraints contradict the conditions of a query are not read, and neither is a table whose conditions contradict each other. `constraint_exclusion` chooses for which tables this is done, as in PostgreSQL.
- **Joins and groups by partition:** with `enable_partitionwise_join`, tables that are partitioned in the same way and joined by their partition keys are joined one pair of partitions after the other, also over several levels, with outer, semi- and anti-joins, and with bounds that are not the same. With `enable_partitionwise_aggregate`, `GROUP BY` with the partition key groups each partition by itself. Both are off by default, as in PostgreSQL.
- **Order:** indexes of the partitions, or of tables that inherit, give the rows in order without a sort of all of them: a `Merge Append`, or an `Append` where the partitions follow each other. `ORDER BY ... LIMIT` reads only the first rows of each.
- **Catalogs:** `pg_inherits`, `pg_partitioned_table`, the columns of pg_class, pg_attribute, pg_constraint, pg_index and pg_trigger, `pg_partition_tree()`, `pg_partition_ancestors()`, `pg_partition_root()`, `pg_get_partkeydef()`, `pg_get_partition_constraintdef()`, `satisfies_hash_partition()`, and psql's `\d`, `\d+` and `\dt`.

Different from PostgreSQL:

- **Locks:** ATTACH PARTITION and CREATE TABLE ... INHERITS lock the parent out until they commit (PostgreSQL lets others go on reading and writing). `DETACH ... CONCURRENTLY` takes the same lock as DETACH.
- **A row that another transaction moved to another partition:** a waiting UPDATE, DELETE or SELECT FOR UPDATE runs again and finds the row where it is now, instead of failing with `tuple to be locked was already moved to another partition`.
- **Plans:** no partial groups of partitions that are finished above them, no pruning by `timestamp` keys that are compared with `timestamptz` values.
- **Foreign keys to a partitioned table** show in pg_constraint once; PostgreSQL has further rows for each partition (`..._fkey_1`), and names those in some errors.

Not yet: typed tables (`OF type`), casts from a child's row type to its parent's.

## CREATE TABLE ... LIKE

`LIKE source [INCLUDING | EXCLUDING DEFAULTS | CONSTRAINTS | INDEXES | IDENTITY | COMMENTS | GENERATED | STATISTICS | STORAGE | COMPRESSION | ALL]`, between other columns and together with INHERITS, from a table, a view or a composite type.

## Row locks

`SELECT ... FOR UPDATE | NO KEY UPDATE | SHARE | KEY SHARE [OF table, ...] [NOWAIT | SKIP LOCKED]`, several of them in one query too.

- **Which locks conflict** is as in PostgreSQL, also with UPDATE and DELETE: an UPDATE that leaves the unique keys alone does not disturb `FOR KEY SHARE`, which is what foreign keys take.
- **What is locked:** only the rows the query returns, after ORDER BY and before LIMIT counts them, so `ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED` takes the next free job of a queue. The locks reach through views and subqueries, and work in joins, WITH queries, functions, cursors and tables without a primary key.
- **After waiting:** at read committed, the row's latest version is checked against the query again (EvalPlanQual) if the query reads one table; a query on several tables runs again as a whole. At repeatable read, a row changed since the snapshot is error 40001.
- **Order:** sessions that wait for the same row get it in the order they came. A session that has a weaker lock on the row already goes first.
- **Savepoints:** ROLLBACK TO gives up the locks taken since, and wakes those who wait for them.
- **Table changes** wait for those who have locked rows, except CREATE INDEX, CREATE TRIGGER, ENABLE / DISABLE TRIGGER and new foreign keys.

Different from PostgreSQL:

- **A cursor** locks all its rows when it is opened, not as they are fetched.
- **Memory:** each locked row takes some memory until the transaction ends.
- **`UPDATE` and `DELETE ... WHERE CURRENT OF`** change the row that a cursor is at: one of `DECLARE`, or a variable of PL/pgSQL, also in a loop over the cursor.
  - It works with `FOR UPDATE` and without it, for tables with partitions or children, and when the row has changed since, as in PostgreSQL. What PostgreSQL refuses (groups, sorts, views, cursors from earlier transactions) gives its errors.
  - If the primary key of the row was changed by another statement than one with `WHERE CURRENT OF`, the cursor does not find the row any more.

## Roles and permissions

- **Roles:** `CREATE / ALTER / DROP ROLE` (`USER`, `GROUP`) with every attribute, `RENAME`, `COMMENT ON ROLE`, and the settings of `ALTER ROLE ... [IN DATABASE ...] SET` and `ALTER DATABASE ... SET`, which a session gets when it starts. PostgreSQL's predefined roles (`pg_read_all_data`, `pg_monitor`, `pg_signal_backend`, ...) are there and work.
- **Membership:** `GRANT role TO role` with `ADMIN`, `INHERIT` and `SET` options and `GRANTED BY`, and `REVOKE` with `CASCADE`. `SET ROLE` and `SET SESSION AUTHORIZATION`, also `LOCAL`, follow transactions and savepoints.
- **`GRANT` and `REVOKE`** on tables, columns, views, sequences, functions, procedures, schemas, types, domains, languages and the database, `ON ALL ... IN SCHEMA`, `WITH GRANT OPTION`, and `ALTER DEFAULT PRIVILEGES`.
- **Owners:** what a role creates belongs to it; `OWNER TO`, `REASSIGN OWNED`, `DROP OWNED`. `DROP ROLE` names what still depends on the role.
- **Checks** are PostgreSQL's: every query, also inside functions, cursors, `COPY`, `EXPLAIN` and `MERGE`, down to single columns. Views read with their owner's privileges, or with `security_invoker` those of who asks. `SECURITY DEFINER` functions run as their owner, foreign keys' actions as the owner of the table. Schemas that a role may not use are not searched, and constraint errors do not show values that the role may not read.
- **To look at them:** psql's `\du`, `\dp`, `\ddp`, `\drg` and `\drds`, `pg_roles`, `pg_auth_members`, `pg_shdepend`, `pg_default_acl` and the `...acl` columns, the `has_..._privilege()` functions, `pg_has_role()`, `aclexplode()`, and the information schema's privilege views, which show each role what PostgreSQL would.
- **Dumps:** owners and privileges are in `pg_dump`'s output, and `pg_dumpall --roles-only` dumps and restores the roles with their passwords.

### Logging in

Without a `pg_hba.conf`, any existing role with `LOGIN` can connect without a password. To ask for passwords, put a file with that name into the data directory; it is read for every connection, so changes take effect at once:

```
# TYPE  DATABASE  USER      ADDRESS       METHOD
host    all       postgres  127.0.0.1/32  trust
host    all       +staff    10.0.0.0/8    scram-sha-256
host    all       all       all           reject
```

The first line that fits decides. The methods are `trust`, `reject`, `scram-sha-256`, `md5` and `password`. A connection that no line fits is refused, and so are all of them while the file has an error. Passwords (`CREATE ROLE ... PASSWORD '...'`) are stored as SCRAM-SHA-256 secrets, or as MD5 hashes with `password_encryption = 'md5'`; hashed ones from another server are taken as they are.

Different from PostgreSQL, or not yet:

- **There is no TLS.** Passwords are safe on the wire with `scram-sha-256`, but queries and results are readable, and so is everything with the method `password`. Use a tunnel or a private network.
- **`pg_hba.conf`:** no host names, regular expressions, included files, `samenet`, or other methods (`peer`, `cert`, `ldap`, ...).
- **Before this version** any user name could connect. Now the role has to exist: create it, or start a new data directory with `-U NAME`.
- **Privileges** on parameters (`GRANT SET ON PARAMETER`) are not there. Settings that need a superuser in PostgreSQL need one here, too.
- **Triggers that a foreign key's action fires** run as the current role, not as the table's owner.

## Row-level security

Policies decide which rows of a table a role can see and change:

```sql
CREATE TABLE orders (id int PRIMARY KEY, tenant text, total numeric);
CREATE POLICY own ON orders USING (tenant = current_setting('app.tenant', true));
ALTER TABLE orders ENABLE ROW LEVEL SECURITY;

SET app.tenant = 'acme';      -- in the application's session, as a role that does not own the table
SELECT * FROM orders;         -- acme's orders only
```

- **Commands:** `CREATE POLICY` with `AS PERMISSIVE | RESTRICTIVE`, `FOR` a command, `TO` roles, `USING` and `WITH CHECK`; `ALTER POLICY`, also `RENAME TO`; `DROP POLICY [IF EXISTS]`; `COMMENT ON POLICY`; and `ALTER TABLE ... ENABLE | DISABLE | FORCE | NO FORCE ROW LEVEL SECURITY`.
- **For whom:** everybody but superusers, roles with `BYPASSRLS`, and the owner of the table unless it is forced. In a view the policies are those for the view's owner, or for who asks with `security_invoker`. With `row_security = off` a query that a policy would change is an error, which is how `pg_dump` makes sure that it gets everything.
- **What it covers:** `SELECT`, also with `FOR UPDATE` and the like, `INSERT`, `UPDATE`, `DELETE`, `MERGE`, `ON CONFLICT`, `RETURNING`, `COPY ... TO`, cursors, functions and prepared statements, each with the policies that PostgreSQL applies and its errors. `TRUNCATE` and foreign keys are not covered, as there. `COPY ... FROM` is refused for a role under policies.
- **Nothing leaks:** conditions of the query that could tell something about a hidden row, by an error or by what a function does, are evaluated after those of the policies, and are not used to look rows up in an index. Error messages do not show the values of rows. The same holds for the condition of a view with `security_barrier`.
- **Subqueries** in policies are subject to the policies of the tables they read. A circle is an error, not an endless loop.
- **Custom settings** such as `app.tenant` work with `SET`, `SET LOCAL`, `set_config()` and `current_setting()`, and are empty after the transaction that `SET LOCAL` was in.
- **To look at them:** psql's `\d` and `\dp`, `pg_policy`, `pg_policies`, `pg_tables.rowsecurity`, `row_security_active()`. `pg_dump` has them all.

## Publications and subscriptions

**These are definitions only: this server has no logical replication. No change is ever sent to a subscriber or received from a publisher.** They are there so that schemas, dumps and tools that use them work.

- **`CREATE / ALTER / DROP PUBLICATION`** in all forms of PostgreSQL 19: tables with column lists and `WHERE`, `TABLES IN SCHEMA`, `ALL TABLES [EXCEPT (...)]`, `ALL SEQUENCES`, and the options. The checks of PostgreSQL hold: an UPDATE or DELETE of a published table needs a replica identity, which must cover the columns that the publication's conditions and lists use.
- **`CREATE / ALTER / DROP SUBSCRIPTION`** with every option and its checks, for a connection string or a foreign server. What has to reach the publisher is an error: create one with `connect = false`, and set `slot_name = NONE` before you drop it. An enabled subscription receives nothing.
- **Catalogs:** `pg_publication`, `pg_publication_rel`, `pg_publication_namespace`, `pg_publication_tables`, `pg_subscription`, psql's `\dRp+` and `\dRs+`, and pg_dump.

## Foreign data

- **`CREATE FOREIGN DATA WRAPPER`, `SERVER`, `USER MAPPING` and `FOREIGN TABLE`** (also as partitions and children) with their options, `ALTER`, `DROP`, owners, privileges and comments; the catalogs, `\des+`, `\det+`, `\deu+`, `\dew+`, and pg_dump.
- **Foreign tables cannot be read or written**, nor `IMPORT FOREIGN SCHEMA` be used: the handler of a wrapper is a library in C, which this server does not load.

## Unlogged tables

- **`CREATE UNLOGGED TABLE`** and `SET LOGGED / UNLOGGED`, with the rules for foreign keys and publications. They are written to the log like others: they are no faster, and keep their rows after a crash, when PostgreSQL empties them.

## Schemas

- **`CREATE SCHEMA [IF NOT EXISTS] name [AUTHORIZATION role] [elements]`**, with tables, views, indexes, sequences, triggers and `GRANT`s in one statement; foreign keys among them may point forwards. `ALTER SCHEMA ... RENAME TO / OWNER TO`, `COMMENT ON SCHEMA`, and `DROP SCHEMA ... [CASCADE]`, which names what depends on it as PostgreSQL does. `public` is a schema like others and can be dropped.
- **Qualified names** wherever PostgreSQL takes them: `schema.table`, `schema.table.column`, `schema.table.*`, functions, sequences in `nextval('s.q')`, `regclass` and `regproc` values, `%TYPE` and `%ROWTYPE`. Tables of the same name in two schemas can be joined without aliases.
- **`search_path`:** the effective path has the schemas that exist, with `"$user"` and `pg_catalog` at any place. It decides what a bare name means and where something new goes. Prepared statements, cached function plans, `SET LOCAL` and functions with `SET search_path` follow it. Names that are not on the path are printed with their schema.
- **Moving and renaming:** `ALTER TABLE / VIEW / SEQUENCE / FUNCTION ... SET SCHEMA`; owned sequences and indexes go along. Views, defaults, CHECK constraints, foreign keys and `BEGIN ATOMIC` bodies follow new names of tables, views, functions and schemas.
- **Catalogs:** `pg_namespace`, the namespace columns, `pg_table_is_visible` and `pg_function_is_visible`, `information_schema`, psql's `\dn` and `\d s.t`, and pg_dump of several schemas.

Different from PostgreSQL:

- **How it is stored:** definitions are SQL text, not trees with object ids. When something is created, the names in it are written with their schemas, and a rename rewrites the texts that mention it.
- **Not yet:** renaming one of several functions of one name while a view or default uses one of them.

## Temporary tables

- **`CREATE TEMP TABLE`** (`TEMPORARY`, `LOCAL TEMP`, or the schema `pg_temp`), `CREATE TEMP TABLE AS`, `SELECT INTO TEMP`, temporary views and sequences. Each session has its own; others neither see nor wait for them, and access by the real schema name is refused as in PostgreSQL. A temporary table hides a permanent one of the same name.
- **`ON COMMIT PRESERVE ROWS / DELETE ROWS / DROP`**.
- **The end:** they go when the session ends, however it ends, together with permanent views and functions that use them, and with `DISCARD TEMP` or `DISCARD ALL`. After a crash the server removes what was left when it starts.
- **`pg_temp`** in `search_path`, and as the schema of functions, which are found only by their qualified name.
- **A view on a temporary table** becomes temporary itself, with PostgreSQL's notice. Permanent and temporary tables cannot refer to each other with foreign keys.
- **Catalogs:** `pg_my_temp_schema()`, `pg_is_other_temp_schema()`, `relpersistence`, and `LOCAL TEMPORARY` in `information_schema`.

Different from PostgreSQL:

- **Storage:** temporary tables are kept like others and written to the WAL, so they are no faster than ordinary ones. `temp_buffers` does not exist.
- **Prepared statements** see a new temporary table that hides the table they were prepared on; PostgreSQL goes on with the old one until the plan is made again for another reason.
- **Views that use a sequence** (`nextval('q')`) are not known as its dependents: DROP SEQUENCE neither stops nor drops them. This holds for permanent sequences too.

## Table and advisory locks

- **`LOCK [TABLE] name, ... [IN mode MODE] [NOWAIT]`** in all eight modes; locking a view locks what it reads. Every statement takes the locks PostgreSQL's does (`ACCESS SHARE` to read, `ROW EXCLUSIVE` to write, `ACCESS EXCLUSIVE` for most of ALTER TABLE, DROP and TRUNCATE), so these also wait for transactions that have only read the table.
- **Queues:** a lock that has to wait stops those that come later and conflict with it, as in PostgreSQL. If only the order of a queue makes a deadlock, the order changes; otherwise one session gets error 40P01, at once and not after `deadlock_timeout`.
- **Advisory locks:** all of `pg_advisory_lock`, `pg_try_advisory_lock`, `pg_advisory_xact_lock`, `pg_advisory_unlock` and `pg_advisory_unlock_all`, shared and exclusive, with one or two keys.
- **Timeouts:** `lock_timeout`, `statement_timeout`, `transaction_timeout`, `idle_in_transaction_session_timeout` and `idle_session_timeout`, with units (`'2s'`, `'5min'`). The last three end the session, with PostgreSQL's FATAL error.
- **`SET LOCAL`** lasts until the transaction ends, and a transaction or savepoint that is rolled back takes back what it SET.
- **To look at them:** `pg_locks` (table and advisory locks; not rows and transactions) and `pg_blocking_pids()`.

Different from PostgreSQL:

- **While a statement waits,** the table and row locks it has already taken itself are released, and it starts over afterwards; those of earlier statements stay. LOCK TABLE and advisory locks wait in place.
- **`deadlock_timeout`** can be set but changes nothing. The same goes for the timeouts of idle sessions and of whole transactions.
- **Relations of the system catalog** are not locked by the statements that read them.

## INSERT ... ON CONFLICT

- **Actions:** `DO NOTHING`, `DO UPDATE SET ... [WHERE ...]` and PostgreSQL 19's `DO SELECT [WHERE ...]`, all with RETURNING. `excluded` is the row proposed for insertion; `INSERT INTO t AS alias` names the target.
- **Which index:** `ON CONFLICT (columns or expressions) [WHERE predicate]` finds the unique indexes on exactly these, `ON CONSTRAINT name` a primary key or unique constraint, and DO NOTHING without a target takes any unique index. Other unique indexes still raise their errors.
- **Semantics:** NOT NULL and CHECK constraints come before the conflict, defaults (sequences too) are drawn for every row, a second hit on the same row is error 21000, and foreign keys follow what was done to each row. Subqueries see the table as it was before the statement.
- **Concurrency:** a statement waits for a running transaction that holds its key, then acts on the outcome. Concurrent upserts of the same row lose no update. At repeatable read, a conflict with a row that the snapshot does not see is error 40001.
- **Views:** through updatable views, with `excluded` in the view's columns. An existing row has to be visible through the view.
- **EXPLAIN:** Conflict Resolution, Conflict Arbiter Indexes and Conflict Filter.
- **`DO SELECT FOR UPDATE / NO KEY UPDATE / SHARE / KEY SHARE`** locks the existing row.

## Sessions and commits

- **A session is a thread,** as it is a process in PostgreSQL: it reads the client's messages, runs the statements and sends the answers (`connection.rs`). Answers are collected and go out after `ReadyForQuery`, for a `Flush`, or when there is much of them, not message by message.
- **Clients that are gone** are noticed within 100 ms, and their statement is cancelled. PostgreSQL does that if `client_connection_check_interval` is set.
- **Group commit:** a commit is written to the log at once, but waits for the disk without holding up others. Commits that come in the meantime go to the disk together. They become visible when they are on it, in their order.
- **`synchronous_commit = off`:** a commit does not wait for the disk; a thread brings the log there every 200 ms (`wal_writer_delay`, which cannot be changed). If the power fails, the last commits may be lost, but never one before another that stays. A commit that drops a table or an index, or comes while others wait for the disk, waits as well. All other values are the same as `on`.
- **One database:** the server has the one that `-d` names (`postgres`). A client that asks for another gets `3D000 database "..." does not exist`, as in PostgreSQL. Clients that name none ask for one with the name of their role.

## Transaction isolation

- **READ COMMITTED**, the default: every statement sees what is committed when it starts, table definitions included. A statement that meets a row locked by another transaction waits for it; for what it does with a row that has changed, see below. Deferred constraints are checked against the latest state at COMMIT. READ UNCOMMITTED is the same, as in PostgreSQL.
- **REPEATABLE READ:** one snapshot, taken by the first query. Writing a row that changed since is error 40001.
- **SERIALIZABLE:** what is committed is what the transactions would have done one after the other. As in PostgreSQL (Serializable Snapshot Isolation, `storage/predicate.rs`), nobody waits for it: what a transaction reads is remembered, and one of them fails with error 40001 when a read and a write of others make a dangerous pattern. The application has to run that one again.
  - Single statements, functions, procedures, foreign keys and DDL follow it too, and so does `default_transaction_isolation`. All transactions that matter have to be SERIALIZABLE: others are not looked at.
  - `READ ONLY` transactions cost little, and stop being followed as soon as their snapshot is known to be safe. `READ ONLY DEFERRABLE` waits for such a snapshot, and then never fails. `pg_safe_snapshot_blocking_pids()` tells for whom it waits.
  - `pg_locks` shows what is remembered, as `SIReadLock`.
  - **Difference from PostgreSQL:** it remembers pages of an index, here it is the range of keys that was searched, so that other keys on the same page are no conflict. After 31 ranges or 10,000 rows of one table or index in one transaction, it is all of it. A sequential scan is all of the table, as in PostgreSQL. `max_pred_locks_per_transaction` and its relatives have no effect.
- **READ ONLY / READ WRITE** and `[NOT] DEFERRABLE`, in BEGIN, START TRANSACTION, `SET TRANSACTION`, `SET SESSION CHARACTERISTICS` and as parameters (`transaction_isolation`, `default_transaction_read_only`, ...), with PostgreSQL's rules on when they can change. DEFERRABLE matters for SERIALIZABLE READ ONLY.
- **Rows changed meanwhile:** at READ COMMITTED, an UPDATE or DELETE of one table that waited goes on with the latest version of just the rows it had found, if they still match (EvalPlanQual), as in PostgreSQL. `tests/driver/recheck_check.py` compares that.
- **Difference from PostgreSQL:** with FROM, USING, partitions or inheritance, and in MERGE, the whole statement runs again instead, so it can also find rows that only match since the other transaction committed, and its subqueries see the new state too. And rows are stored by their primary key: one that was deleted and inserted again with the same key counts as changed, where PostgreSQL takes it for another row.
- **Read-only transactions** can change temporary tables and sequences, and nothing else.

## ALTER TABLE and savepoints

ALTER TABLE supports several subcommands per statement:
- `ADD [COLUMN] [IF NOT EXISTS]`, with a default, NOT NULL, UNIQUE, PRIMARY KEY, serial or identity
- `DROP [COLUMN] [IF EXISTS]`
- `ALTER [COLUMN] ... [SET DATA] TYPE ... [USING expr]`
- `SET` / `DROP DEFAULT`, `SET` / `DROP NOT NULL`, and the identity subcommands (see above)
- `ADD [CONSTRAINT name] PRIMARY KEY | UNIQUE (...) | CHECK (...) | FOREIGN KEY (...) REFERENCES ...` (NOT VALID), `VALIDATE CONSTRAINT`, `DROP CONSTRAINT [IF EXISTS] [CASCADE]`
- `ALTER CONSTRAINT name [NOT] ENFORCED | [NOT] DEFERRABLE | INITIALLY DEFERRED | [NO] INHERIT`
- `INHERIT`, `NO INHERIT`, `ATTACH PARTITION`, `DETACH PARTITION` (see above)
- `RENAME [COLUMN]`, `RENAME TO`, `RENAME CONSTRAINT`, `SET SCHEMA`, and `ALTER TABLE IF EXISTS`

Errors, notices and constraint names follow PostgreSQL 19, including named NOT NULL constraints (PostgreSQL 18+: `t_col_not_null` rows in `pg_constraint`, kept across renames, droppable and addable with `ADD CONSTRAINT name NOT NULL col`). For example, `column "x" of relation "t" contains null values`, `could not create unique index ...` with a `Key (...)=(...) is duplicated.` detail, and the `USING x::integer` hint.

How it works:
- **Lock:** the statement takes the table's DDL lock. It waits for running writers, and new writers wait for it; a commit-time check catches transactions that wrote with an older definition.
- **Rewrite:** it computes the new definition and rewrites the rows when their shape or key changes. Adding or dropping a primary key re-keys the index-organized tree. Indexes are rebuilt or dropped as needed.
- **Catalog:** a stored definition that cannot be read (from a bug) affects only its relation: the server logs it, statements on the relation get an `XX001` error, and `DROP TABLE` removes it with its indexes. The rest of the database stays usable.
- **Catalog:** the stored CREATE statement is regenerated, with constraint names written out. Expressions are printed with a round-trip-safe SQL printer that has its own unit test.
- **Serial and identity columns:** they keep their sequence when columns before them are dropped, and keep the sequence's name across renames.
- **Crash safety:** everything is WAL-logged like other writes, so ALTER commits or rolls back atomically. Tests check this with `kill -9`, with three concurrent writers, and with ALTER rolled back to a savepoint.

Savepoints use the storage engine's undo marks (the same ones statement-level rollback uses). `ROLLBACK TO` undoes row changes and DDL: created tables, dropped indexes, ALTERs. SQLAlchemy needs savepoints to connect with psycopg, and its inspector and ORM now work.

Not yet: `SET (...)`, `SET STORAGE`, `SET STATISTICS`.

## Query planning

Rows stream through the plan: each node passes its rows on one at a time, and the node above says when it has enough. `LIMIT`, `EXISTS` and scalar subqueries therefore read only what they need, `WITH RECURSIVE` may be endless under a `LIMIT`, and only sorts, windows, the inner side of joins and the like hold rows, in memory up to `work_mem` and then on disk (see [Memory limits](#memory-limits)). A secondary index's rows are fetched in the table's order, as by PostgreSQL's bitmap scan.

The planner compares what the possible plans would cost, with PostgreSQL's formulas and the statistics of the tables, and runs the cheapest one:
- **Scans:** a table is read from start to end, through an index in the index's order, or by a bitmap scan (the rows an index finds, in the table's order). An index can serve equality on its leading columns, then a range or an `IN` list (or `a = 1 OR a = 2`) on the next one. A small table is simply read.
- **Index-only scans:** if an index has every column that a query reads, the table is not looked at. PostgreSQL has to check the table for rows that may be too new to see, until VACUUM has marked its pages; here the entries of an index have versions of their own, so that is never needed. EXPLAIN's costs still follow PostgreSQL's, which count those pages, and `VACUUM` sets `relallvisible`. For types where equal values can look different (`numeric` 1.0 and 1.00, `float8` 0 and -0, `char(n)`, intervals and others) the rows are read in the table all the same, which `EXPLAIN ANALYZE` counts as Heap Fetches. The entries of an expression index only serve the plain columns in it.
- **Join order:** all orders of up to 8 relations are tried, as with PostgreSQL's `join_collapse_limit`; larger FROM lists are joined in groups. Outer joins move only where that keeps the result the same.
- **Join methods:** nested loops (reading the inner side again, from memory, or by an index lookup for each outer row), hash joins, and **merge joins** of two inputs that are sorted, or that an index gives in order. All work for inner, left, right and full joins, but for index lookups, which cannot do right and full joins.
- **Speed:** hash joins, hash aggregates, `DISTINCT` and hashed subqueries use open-addressing hash tables, sorts compare the start of the first key before anything else, and scans copy only the columns that are read. With 1 million rows in memory (medians of five runs on one machine, without workers):

  | | rustyelephant | PostgreSQL 19 |
  |---|---|---|
  | sort by a number | 0.52 s | 0.31 s |
  | sort by a text | 0.50 s | 1.43 s |
  | hash join | 1.12 s | 1.23 s |
  | hash aggregate, 1 million groups | 1.18 s | 0.70 s |
  | hash aggregate, 1,000 groups | 0.22 s | 0.12 s |
  | `count(*)` | 0.12 s | 0.05 s |

- **Order without ORDER BY:** up to 10,000 groups of a hash aggregate come out sorted, more of them in the order they were found. PostgreSQL gives them in the order of its hash table. Do not rely on either.
- **ORDER BY** needs no sort if an index gives the rows in that order, forwards or backwards. With `LIMIT`, only the first rows are read.
- **Equal columns:** from `a.x = b.x AND b.x = 5` follows `a.x = 5`, and from `a.x = b.x AND b.x = c.x` that `a` and `c` can be joined directly.
- **Subqueries and views:** those that only select become part of the query around them. Conditions on the columns of others move into them, below DISTINCT, GROUP BY (for the grouping columns) and set operations, so a filter on a view can use an index of its table.
- **`IN` and `EXISTS`** in WHERE and ON become **semi-joins**, with all join methods; so do their opposites as **anti-joins** (`NOT IN` only where nothing can be NULL), and left joins of which only the rows without a match are wanted. If the subquery has a match at most, it is an ordinary join; it can also be read first, without its duplicates.
- **Other correlated subqueries** can use indexes on the outer row's values. In select lists, under OR, and in UPDATE and DELETE, `EXISTS` on an equality with the outer row, and `IN` over a subquery that does not depend on it, run once as a **hash table**.
- **`min()` and `max()`** of a table, of its partitions or of tables with `UNION ALL` read the first value of an index, if there is one; so they do in correlated subqueries.
- **`UNION ALL` of tables** in FROM or in a view is looked up, ordered and joined by the indexes of its tables. Arms with their own WHERE or with expressions are planned on their own: conditions move into them, but not lookups from a join or an order.
- **`UNION`, `INTERSECT` and `EXCEPT`** use a hash table, or sort and merge, whichever costs less.
- **Constants:** a subquery without FROM, or a VALUES list with one row, becomes part of the query. `USING (x)` or `COALESCE(a.x, b.x)` of a full join with a constant is looked up on both sides.
- **An OR over several tables** also limits each of them, if every arm says something of it.
- **ctid** is there for tables without a primary key, or with one that is a single integer: in queries, in the conditions of UPDATE, DELETE and MERGE, in joins and groups. It is made of the key that the row is stored under, so it is unique, but it does not move when the row is updated, and its pages are not PostgreSQL's. With another primary key it is an error. A condition on it reads the whole table. Not there: the other system columns (`xmin` and so on), and ctid in `RETURNING` of a table without a primary key.
- **CLUSTER and REPACK** put the rows of a table without a primary key in the order of an index. One with a primary key is always in the order of that; only the index is marked. Not there: `REPACK (CONCURRENTLY)` and `(ANALYZE)`.
- **Joins that change nothing** are left out: a left join of which nothing is read and that has a match at most, and a join of a table with itself by a unique key.
- **Conditions above groups** go below `DISTINCT`, `PARTITION BY`, `UNION` and `GROUP BY` only if they cannot tell equal rows apart (PostgreSQL 19's rule): `*=` on a row, or a comparison as another type, stays above.
- **Functions in FROM** that are immutable and have constant arguments are computed while the query is planned.
- **Nested loops** look rows up in an index by `=`, by `<`, `>` and BETWEEN, or both. With **Memoize** they keep what they found, up to `hash_mem`, for later rows with the same values.
- **Incremental sorts:** if the rows come in the order of the first keys, from an index, a sorted subquery or a join, only the groups with the same first keys are sorted. ORDER BY with LIMIT then stops early.
- **GROUP BY, DISTINCT, DISTINCT ON and window functions** use rows in order, too, from an index or an (incremental) sort, if that costs less than a hash table. Their keys are taken in the order that helps most. Then one group is worked on at a time, and LIMIT stops early.
- **ORDER BY with LIMIT** keeps only the rows that can still be wanted while it sorts.
- **Conditions** are simplified (`NOT (a = 1)` is `a <> 1`, constant expressions are computed once) and cheap ones run first. Those that do not depend on a row are checked once, before the scan starts, and one that is never true skips its scan.

The settings `enable_seqscan`, `enable_indexscan`, `enable_indexonlyscan`, `enable_bitmapscan`, `enable_nestloop`, `enable_hashjoin`, `enable_mergejoin`, `enable_material` and `enable_sort` work as in PostgreSQL: what is off is used only if there is no other way. EXPLAIN then says `Disabled: true`.

UPDATE and DELETE choose between an index and the whole table in the same way. The full WHERE condition is always rechecked, so an index plan can only narrow a scan, never change its result.

`tests/driver/join_check.py` compares random joins (2 to 5 relations of all kinds, with NULLs, subqueries, ORDER BY and LIMIT, under different `enable_...` settings) with PostgreSQL. `tests/driver/group_check.py` does the same for GROUP BY, DISTINCT, DISTINCT ON and window functions.

Run times in milliseconds before and after plans were chosen by cost (`f` and `g` 200,000 rows each, `d1` 2,000, `d2` 500; the median of three runs on a machine with two cores, where a run can take twice as long as another):

| Query | Before | After |
|---|---|---|
| `f` and `g` joined on the primary key | 725 | 321 |
| `f` joined with itself and a few rows of `d1` | 1103 | 208 |
| `f` joined with one row of `d1`, found by name | 411 | 1.6 |
| `f` left join `g` for 199 rows of `f` | 716 | 1.5 |
| `ORDER BY v LIMIT 5`, with an index on `v` | 105 | 0.5 |
| three quarters of `f`, by an indexed column | 196 | 92 |
| one row by its primary key | 0.6 | 0.7 |

With index-only scans, counting the rows of `f` for 100 rows of `d1`, by an index on the column that joins them, went from 132 ms to 5.9 ms, and counting all rows of `f` from 95 ms to 64 ms.

Before and after semi-joins, on the same tables (`g` has the rows of `f`):

| Query | Before | After |
|---|---|---|
| rows of `d1` that `f` refers to (`IN`) | 107 | 42 |
| rows of `d1` with a large value in `f` (`EXISTS`) | 387 | 23 |
| rows of `f` for a few of `d1` (`IN`) | 103 | 1.4 |
| `NOT EXISTS` of 200,000 rows in 200,000 | 969 | 390 |
| `max(v)`, with an index on `v` | 97 | 0.4 |

Before and after the last changes to the planner:

| Query | Before | After |
|---|---|---|
| `f` left joined with `d1`, of which nothing is read | 115 | 84 |
| `f` joined with itself by its key | 249 | 74 |
| first 20 rows of `f` by `d1, v`, with an index on `d1` | 77 | 1.2 |
| rows of `f` in one of 299 ranges of `v`, given by `d1` | 14,775 | 4.0 |

With groups in the order of an index, on the same table `f`:

| Query | Before | After |
|---|---|---|
| first 10 groups by `d1` | 133 | 8.1 |
| first 10 values of `d1` (`DISTINCT`) | 102 | 1.8 |
| `count(DISTINCT d2)` for the first 10 groups | 305 | 3.8 |
| `row_number()` in partitions by `d1`, first 10 rows | 422 | 1.6 |
| a running sum in partitions by `d1`, all rows | 586 | 409 |

A join of `d2`, `d1` and `f`, written so that the first two have no condition between them, was stopped after 30 seconds before, and takes about 0.2 seconds now.

```
=> EXPLAIN SELECT * FROM orders o JOIN customers c ON c.id = o.customer WHERE o.id < 2000;
 Nested Loop
   ->  Index Scan using orders_pkey on orders o
         Index Cond: (id < 2000)
   ->  Index Scan using customers_pkey on customers c
         Index Cond: (id = o.customer)
```

### EXPLAIN

EXPLAIN shows the plan that runs, in PostgreSQL's words, with conditions, sort and group keys, subplans and window definitions printed by the port of ruleutils.c.
- **Options:** ANALYZE (actual times, rows and loops of each node, rows removed by filters), VERBOSE, TIMING, SUMMARY and FORMAT (text, JSON, XML, YAML). BUFFERS, WAL and SETTINGS are checked as in PostgreSQL but print nothing.
- **Costs:** the estimated costs, rows and widths are computed with PostgreSQL's formulas from the statistics of the tables (`COSTS OFF` leaves them out). For a plan of the same shape over the same data they are PostgreSQL's numbers. The cost settings (`seq_page_cost`, `random_page_cost`, `cpu_tuple_cost`, `cpu_index_tuple_cost`, `cpu_operator_cost`, `effective_cache_size`, `work_mem`, `hash_mem_multiplier`) change them.
- **Statements:** SELECT, INSERT, UPDATE, DELETE, EXECUTE, DECLARE CURSOR and CREATE TABLE AS; with ANALYZE only queries, since the scans of INSERT, UPDATE and DELETE are not measured yet.
- **Conditions** are simplified as in PostgreSQL: tests for NULL of a `NOT NULL` column disappear, and a relation or join that cannot have rows is not read (`Result` with `One-Time Filter: false` and `Replaces`).
- **Index conditions:** a btree index checks every condition on its columns, also those after a range or a gap (skip scan), row comparisons, `= ANY (array)` and `IS NULL`. Pages of the index that cannot match are skipped.
- **Windows** stop at conditions like `row_number() OVER (...) <= 3` (`Run Condition`), and conditions on columns that all windows are partitioned by are checked before the window.
- **`GROUP BY`** leaves out columns that depend on a unique index of the others, and `count(x)` of a column that is never NULL counts rows.
- **`NOT IN`** becomes an anti join where neither side can be NULL, by `NOT NULL` columns or the conditions of the subquery. Conditions with volatile functions are checked at the table whose columns they use, behind its row-security conditions.
- **Partial aggregates:** rows can be grouped below a join, and the results finished above it (`Partial` and `Finalize` nodes; `enable_eager_aggregate`, `min_eager_agg_group_size`). With `enable_partitionwise_aggregate` the same happens for each partition when the groups are not by the partition key. It works for every aggregate that has a combine function, users' ones with `COMBINEFUNC` too.
- **Parallel plans:** a query that reads much is divided among worker threads, with the costs, settings and limits of PostgreSQL (`max_parallel_workers_per_gather`, `max_parallel_workers`, `parallel_setup_cost`, `parallel_tuple_cost`, `min_parallel_table_scan_size`, the table option `parallel_workers`, `parallel_leader_participation`, `debug_parallel_query` and others). EXPLAIN shows them as PostgreSQL does, with the workers that were launched.
  - **What workers do:** sequential, index, index-only and bitmap scans, nested loops, merge and hash joins (with one hash table for all in a Parallel Hash Join, which does right and full joins, too), partial groups, sorts below Gather Merge, `UNION` and partitions (Parallel Append).
  - **Where:** `SELECT`, `CREATE TABLE AS`, `SELECT INTO`, materialized views, and queries in SQL and PL/pgSQL functions. As in PostgreSQL, nothing that writes or locks rows is divided, nor a query that calls a function which is not `PARALLEL SAFE` (or `RESTRICTED`, above the workers).
  - **Two limits of their own:** a transaction that is SERIALIZABLE and could still fail reads alone, and so does the WebAssembly build.
  - **Speed:** on a machine with two cores and 3 million rows, scans, groups, joins and the first rows of a sort take half the time with two workers (`count(*)` 0.20 s instead of 0.38 s, a self-join by the key 0.34 s instead of 0.69 s). Queries that cost less than `parallel_setup_cost` are planned without looking for workers.
  - **Differences:** a subquery in FROM that is planned on its own is not divided together with the query around it, nor are partial aggregates below a join or partitionwise groups. The rows of a Gather on the inner side of a nested loop are kept instead of read again, so EXPLAIN ANALYZE shows one loop.
- **Several indexes for one scan:** a Bitmap Heap Scan can combine indexes with BitmapOr and BitmapAnd, for conditions with OR and AND, also with partial, GIN, GiST and BRIN indexes, for joins by an OR, and for the rows of UPDATE and DELETE. The bitmaps hold row keys, not pages, so EXPLAIN ANALYZE has no `Heap Blocks`. Arms of an OR with `<` or `>` become separate index scans rather than one with `ANY`.
- **Differences from PostgreSQL's plans:** a join of a table with itself by a unique index on expressions stays. The subqueries of UPDATE and DELETE stay subplans. Grouping sets are always hashed. The estimates for a partition use its own statistics, not its parent's. An index is not used by a condition on its second key only (skip scans), and GROUP BY keeps columns that the primary key makes superfluous. The rows of a table with a primary key are stored in its order, so the correlation of a column, and with it the cost of an index scan, can differ from PostgreSQL's, whose rows are in the order they were inserted.

### EXPLAIN ANALYZE of statements that change data

`EXPLAIN ANALYZE` runs `INSERT`, `UPDATE`, `DELETE` and `MERGE`, also in `WITH` and with rules, and `CREATE TABLE AS`, `SELECT INTO` and `CREATE MATERIALIZED VIEW`. It shows what PostgreSQL shows: the rows of every node, `Tuples: inserted=... updated=... deleted=... skipped=...` of a `MERGE`, `Tuples Inserted` and `Conflicting Tuples` of `ON CONFLICT`, and the calls of triggers and foreign keys. The statement runs as it always does; its counts are then put into the plan that `EXPLAIN` shows (`observe.rs`).

- **Not shown:** subqueries in the `SET` list of an `UPDATE`, and the `Storage` line of CTE scans.

## Statistics

- **`ANALYZE`** looks at the rows of a table, or at a random sample of 300 for each unit of `default_statistics_target` if there are more, and keeps for each column what PostgreSQL's does: the fraction of nulls, the average width, the number of distinct values, the most common ones, a histogram and the correlation. With all rows in the sample the numbers are PostgreSQL's to the last digit. Tables with others below them get statistics of the whole family, too.
- **To look at them:** `pg_stats`, `pg_statistic`, and `reltuples` and `relpages` in `pg_class` (which a superuser can set with `UPDATE pg_class`, as tests of plans do; nothing else of a catalog can be changed this way). There are no heap files here: `relpages` is the number of pages that the rows would fill in PostgreSQL.
- **`VACUUM`** only counts the rows, as `CREATE INDEX` does, since old row versions clean up after themselves. `VACUUM FULL` also fills the pages of a table and its indexes and makes their files as small as they can be; use it once for tables that an earlier version left with many sparse pages. It takes the lock of a plain `VACUUM`, not PostgreSQL's ACCESS EXCLUSIVE.
- **What uses it:** the planner, and the estimates of EXPLAIN. The expressions of indexes have statistics of their own.
- **How many rows there are now** is measured on the first 30,000 rows of a table and kept until the table has changed a lot. EXPLAIN measures again.
- **Automatic ANALYZE:** every minute (`autovacuum_naptime`), a thread analyzes the tables of which more than 50 rows plus a tenth have changed since the last time, the neediest first. The thresholds are PostgreSQL's parameters and storage parameters (`autovacuum_analyze_threshold`, `autovacuum_analyze_scale_factor`, `autovacuum_enabled`), and so are the pauses that keep it from slowing others down (`autovacuum_vacuum_cost_delay`). `-c autovacuum=off` switches it off.
  - `ANALYZE (SKIP_LOCKED)` and `VACUUM (SKIP_LOCKED)` skip locked tables, too.
  - It skips a table that somebody has locked, and gives way after `deadlock_timeout` to a statement that waits for it. Reading and writing go on meanwhile.
  - Partitioned tables and temporary tables have to be analyzed by hand, as in PostgreSQL.
  - `pg_stat_all_tables` shows when it ran, `pg_stat_autovacuum_scores` how close each table is, and `pg_stat_activity` the launcher and its worker. There is one worker.
  - Errors, and runs longer than `log_autoanalyze_min_duration`, go to the server's log.
- **What ANALYZE reads:** all rows of the table, in small steps, of which it keeps a sample (30,000 rows by default). PostgreSQL reads only some of the pages.
- **Functions in the expressions of indexes** run as the table's owner during ANALYZE, whoever runs it.
- **`CREATE STATISTICS`** tells ANALYZE to look at several columns or expressions together. All kinds of PostgreSQL are there: `ndistinct`, `dependencies`, `mcv`, and the statistics of expressions.
  - The planner uses them for conditions with AND, OR and NOT, for the number of groups, and for joins that hash by several columns.
  - `ALTER STATISTICS` (target, name, owner, schema), `DROP STATISTICS`, `COMMENT ON STATISTICS` and `CREATE TABLE (LIKE ... INCLUDING STATISTICS)` work, and so do `\d`, `\dX` and `pg_dump`.
  - The catalogs are `pg_statistic_ext`, `pg_statistic_ext_data`, `pg_stats_ext` and `pg_stats_ext_exprs`.
  - Limits: no statistics on virtual generated columns.
- **Statistics from elsewhere**, as `pg_dump --statistics` writes them: `pg_restore_relation_stats()`, `pg_restore_attribute_stats()`, `pg_restore_extended_stats()` and the `pg_clear_*_stats()` functions, with PostgreSQL's warnings for what cannot be used. The planner uses them, and the next ANALYZE replaces them. Those of the system catalog's own tables cannot be restored.
- **Not yet:** statistics of the elements of arrays, `ALTER COLUMN ... SET STATISTICS`. There is no automatic VACUUM, because nothing needs it but the share of pages that index-only scans are planned with. The columns of type `anyarray` have the type `text`.

CREATE INDEX holds a per-table DDL lock, like PostgreSQL's ShareLock. New writers to the table wait, writers already running are waited for, and the build then reads a fresh snapshot, so it can't miss rows. As a safety net, a writer whose commit overlaps an index change of the same table fails with 40001 (single statements retry automatically).

Measured on a 50,000-row table (`tests/storage/index_bench.py`):

| | index on | index off |
|---|---|---|
| point lookup | 0.6 ms | 38 ms |
| update by key | 0.7 ms | 29 ms |
| join of 2,000 orders to customers | 0.13 s | 112 s |
| 1,000-row range | 2.5 ms | 28 ms |

With secondary indexes on the same table size:

| | no secondary index | with index |
|---|---|---|
| lookup by email (unique index) | 38 ms | 0.6 ms |
| update by email | 36 ms | 0.6 ms |
| `city = …`, 100 matching rows | 42 ms | 1.1 ms |

## Date and time

`date`, `time(p)`, `timestamp(p)`, `timestamptz(p)` and `interval` use PostgreSQL's
representations: days and microseconds since 2000-01-01, and intervals as separate
months, days and microseconds. Binary wire format matches, so drivers can use it.

- **Input and output:** ISO, `MDY`, month names, AM/PM, BC, `infinity`, `epoch`,
  `allballs`, time zone names and offsets, and intervals in PostgreSQL syntax,
  ISO 8601 (`P1Y2M`), `@ … ago` and SQL qualifiers (`interval '1 day 02:03' hour to minute`).
  Input and output follow `DateStyle` and `IntervalStyle`.
- **Time zones:** read from the system tzdata (TZif files plus POSIX rules for
  dates past the table), so DST gaps and overlaps resolve as in PostgreSQL.
  `SET TimeZone`, `SET TIME ZONE 2` and the client's `TimeZone` startup
  parameter all work.
- **Operators** follow PostgreSQL's operator table, including its unknown-literal
  rules (`date + '1'` fails with "operator is not unique", as it does in
  PostgreSQL). Intervals are added month first, then day, then time, with DST
  taken into account for timestamptz.
- **Functions:** `now()` and the `current_*` / `localtime*` values (fixed per
  transaction), `clock_timestamp`, `extract` / `date_part` (numeric results,
  every field), `date_trunc` (with an optional zone), `age`, `justify_*`,
  `make_date/time/timestamp/timestamptz/interval`, `isfinite`, `AT TIME ZONE`,
  `to_char`, `to_timestamp` and `to_date`.
- Datetime columns can be keys, secondary indexes, sorted, grouped, aggregated
  (`min`, `max`, `sum` and `avg` of interval), and survive crash recovery.

Not yet: fields and precision in the interval type of a column
(`interval day to second(2)`); in a literal they work.

## System catalogs

psql's describe commands (`\d`, `\d table`, `\d index`, `\d sequence`, `\dt`,
`\di`, `\ds`, `\dn`, `\du`, with patterns) print the same output as
PostgreSQL 19. Drivers and ORMs can introspect the database the same way.

- **Catalog relations:** all 219 tables and views that a new PostgreSQL 19 database has in `pg_catalog` and `information_schema`, with their column names, types and oids. the statistics types are `text`, and information_schema's domains are the types under them.
- **How they're built:** rustyelephant stores only the CREATE statements, in catalog tree 1. The tables and the older views are computed from that catalog under the statement's snapshot; the other views run from PostgreSQL's own definitions (see below). Objects the engine keeps implicitly get derived oids: the primary-key index (the table tree itself), constraints and column defaults. Sequences have oids of their own. Relations with nothing to show (policies, publications) are present and empty.
- **Name resolution:** `pg_catalog` is searched first unless `search_path` puts it elsewhere, as in PostgreSQL.
- **Types:**
  - `oid` and `regclass` / `regtype` / `regproc` / `regprocedure` / `regoper` / `regoperator` / `regnamespace` / `regrole`, with name input and output
  - `name`, `"char"`, `pg_node_tree`, `int2vector`, `oidvector`
  - arrays with up to six dimensions and any lower bounds: literals, `ARRAY[[1,2],[3,4]]`, `ARRAY(subquery)`, subscripts and slices (`a[2][1]`, `a[1:2]`, `a[:][2:]`), also as targets in INSERT, UPDATE and PL/pgSQL, `op ANY/ALL (array)`, `||`, `@>`, `<@`, `&&`, `array_agg` of arrays, all functions of arrays, nested JSON arrays both ways, and the text and binary wire formats. The elements keep their length or precision (`varchar(5)[]`). GIN indexes serve `@>`, `<@`, `&&` and `=`. Checked by `tests/driver/array_check.py` with random arrays, statements and assignments
- **Functions:** `format_type`, `pg_get_expr`, `pg_get_indexdef`, `pg_get_constraintdef`, `pg_get_userbyid`, `pg_table_is_visible`, `pg_get_serial_sequence`, `to_regclass`, `current_schemas`, `quote_ident`, `array_to_string`, `array_upper`, `cardinality` and more. `pg_get_expr` deparses column defaults with a port of `ruleutils.c`, from the expression tree that a port of parse analysis builds (`'-1'::integer`, `(1 + (2 * 3))` or `1 + 2 * 3` when pretty, `SUBSTRING(... FROM ...)`, `CASE` with its line breaks, `= ANY (ARRAY[...])`).
- **Set-returning functions in FROM:** `generate_series` (integer, numeric and timestamp), `unnest`, `generate_subscripts`, `string_to_table`, `regexp_matches` and `regexp_split_to_table`, with `WITH ORDINALITY` and column aliases.
- **Number formatting:** `to_char` for numeric, integer and float values and `to_number`, with every picture element (`9`, `0`, `.`, `D`, `,`, `G`, `S`, `MI`, `PL`, `SG`, `PR`, `L`, `RN`, `TH`, `V`, `EEEE`, `FM`, quoted text) and PostgreSQL's picture errors.
- **Text functions:** `format()`, `string_to_array` / `string_to_table`, `translate`, `starts_with` and `^@`, `overlay`, `to_hex`/`to_bin`/`to_oct`, `unistr`, `parse_ident` and the rest of varlena.c's functions.
- **Regular expressions:** `~`, `~*`, `!~`, `!~*`, `regexp_replace`, `regexp_match`, `regexp_matches`, `regexp_split_to_table`/`_array`, `regexp_count`, `regexp_instr`, `regexp_substr`, `regexp_like` and `substring(... FROM pattern)`, with PostgreSQL's flags and error messages. All three syntaxes (advanced, extended and basic), back references, lookahead and lookbehind are there. Matches are those of PostgreSQL's engine, also where greedy and lazy quantifiers are mixed: `regexp_replace('ab', 'a|ab', 'X')` gives `X`.
- **Other syntax:** `OPERATOR(pg_catalog.op)`, `COLLATE`, and `SHOW TRANSACTION ISOLATION LEVEL`.
- **Speed:** `\d table` takes about 80 ms with 300 tables.

### Views of the running server

110 views run from their definitions in `system_views.sql` and `information_schema.sql`, over ports of the functions that they call. `pg_views`, `\d+` and `\sv` show the definitions. Clients that need them work, such as psycopg's named cursors, which look into `pg_cursors`.

- **Kept plans:** a prepared statement, of SQL or of the client's protocol, is analyzed and planned once, and again only when something changes that its plan depends on: a definition, the statistics, the role, a setting, or the size of its tables by a quarter. The planner does not look at the values of parameters, so all plans are what PostgreSQL calls generic ones. `INSERT`, `UPDATE`, `DELETE` and `MERGE` keep the resolved statement and how they find their rows.
- **Cursors and prepared statements:** `pg_cursors` and `pg_prepared_statements` list those of SQL and of the client's protocol. A statement that the client prepared can be run with `EXECUTE`, and a cursor of `DECLARE` can be described as a portal. A `NO SCROLL` cursor does not go backward.
- **Settings:** `pg_settings`, `SHOW ALL` and `pg_settings_get_flags()` know all 420 parameters of PostgreSQL 19 that it shows, with units, ranges, descriptions and where a value is from. `SET` checks every value as PostgreSQL does (`'64MB'`, `'1.5 h'`, enums, ranges) and refuses what needs a restart.
- **Sessions:** `pg_stat_activity` has the client, state, statement, times, transaction number, and what a session waits for: a lock, the client, or `pg_sleep()`. Others' statements need `pg_read_all_stats`.
- **Tables and indexes:** `pg_stat_all_tables` and `pg_stat_all_indexes` (and their `sys`, `user` and `xact` forms) count scans, rows read, inserted, updated and deleted, and runs of VACUUM and ANALYZE. `pg_stat_user_functions` counts calls when `track_functions` is on.
- **The whole server:** `pg_stat_database` (transactions, rows, deadlocks, temporary files, session times), `pg_stat_wal`, `pg_stat_checkpointer`, `pg_hba_file_rules`, `pg_wait_events`, `pg_timezone_names` and `pg_timezone_abbrevs`. `pg_stat_reset()` and its relatives set counters back.
- **information_schema:** also `domains`, `attributes`, `parameters`, `routines`, `element_types`, `view_table_usage`, `constraint_table_usage`, `sql_features` and the rest.

What they do not say:
- **Counters** show a transaction's counts when it ends. They outlast a restart: a shutdown writes them to `pg_stat/pgstat.stat` in the data directory, and the next start reads and removes that file.
  - After a crash or a `kill -9` they start at zero, as in PostgreSQL, and so does what automatic ANALYZE knows of changed rows.
  - A file that is damaged, or that does not belong to the state of the data, is not used; the log says so.
- **NULL means "not counted".** That goes for blocks read and hit (`pg_statio_*`, `pg_stat_database`): there is no buffer cache whose hits could be counted. `n_dead_tup` is 0, because old versions of rows go with the undo log.
- **Empty views:** what does not exist here gives no rows: replication, prepared transactions, shared memory. `pg_stat_io`, `pg_stat_slru` and the progress views are empty too.
- **Many parameters change nothing.** `pg_settings` shows PostgreSQL's default for `shared_buffers`, `max_connections` and others that this server does not use.
- **Memory:** `pg_backend_memory_contexts` has one row, for the whole process.
- **Not there:** changing a parameter with `UPDATE pg_settings`, and calling the functions that return one record, such as `pg_stat_get_wal()`, outside FROM.

**Differences from PostgreSQL:**
- Tables report the `heap` access method so that dumps restore into PostgreSQL unchanged; the storage underneath is the OrioleDB-style engine described above.
- `pg_table_size` and the other size functions return NULL, because page counts aren't visible to the catalog layer.
- `pg_database` lists only the current database, with `datcollate` `C`, the byte order rustyelephant compares text in, and `datctype` `C.UTF-8`, for its letters.

pg_proc, pg_operator, pg_aggregate, pg_cast, pg_am, pg_opclass, pg_opfamily, pg_amop, pg_amproc and pg_description have the rows that PostgreSQL 19.0 ships (`tools/gen_rows.py`), whether or not what they describe has been ported.

## pg_dump and pg_restore

`pg_dump` runs against rustyelephant in every format (plain, custom, directory with parallel `-j` workers, tar, `--inserts`, `--column-inserts`, `-s`, `-a`), and its output restores with psql or `pg_restore` (also in parallel). A dump of a database made in PostgreSQL 19, restored into rustyelephant and dumped again, is byte for byte the dump PostgreSQL makes, and it restores back into PostgreSQL unchanged. `tests/dump/run.sh` checks this round trip for every format, and after a restart.

What it takes:
- **Statements of a dump:** the `SET` preamble, `set_config()`, `ALTER TABLE [ONLY] ... OWNER TO` and `ALTER SEQUENCE ... OWNER TO`, `COMMENT ON` (below), the sequence statements, `TRUNCATE ONLY` (parallel pg_restore), and empty queries (pg_restore sends comment blocks).
- **What pg_dump asks:** the `tableoid` system column, implicitly LATERAL functions in FROM (`FROM pg_sequence, pg_get_sequence_data(seqrelid)`), record-returning functions (`pg_get_sequence_data`, `pg_options_to_table`), `PREPARE` / `EXECUTE`, cursors for `--inserts`, `LOCK TABLE`, `pg_export_snapshot()` and `SET TRANSACTION SNAPSHOT` (parallel workers see the leader's snapshot), `acldefault()`, `array_remove()`, `name[i]`, `pg_is_in_recovery()`, about 30 more catalog relations (empty where nothing of the kind exists), `pg_init_privs` and the schemas' ACLs, `pg_depend` rows for schemas and for defaults that use sequences, and `current_schemas()` following `search_path`.
- **search_path:** with a schema off the path (pg_dump sets it empty), `pg_get_expr` and `pg_get_constraintdef` qualify relation names as PostgreSQL does (`nextval('public.s'::regclass)`, `REFERENCES public.t(id)`). Name lookup itself still finds `public` objects either way.
- **COMMENT ON** `TABLE`, `COLUMN`, `INDEX`, `SEQUENCE`, `CONSTRAINT ... ON` and `SCHEMA`, with PostgreSQL's errors; NULL or `''` removes a comment. Comments are kept with the objects' definitions, so they follow renames and go with drops, and they show in `pg_description`, `obj_description()`, `col_description()` and psql's `\d+` and `\dn+`. The public schema keeps its default comment ("standard public schema") until it is changed.

Roles restore from `pg_dumpall --roles-only`; the same script checks that they dump as PostgreSQL's do.

Not yet: `CREATE DATABASE`, which a full `pg_dumpall` has, and other object kinds a dump can contain (extensions, ...).

## WebAssembly

`rustyelephant-wasm` is the engine as a WebAssembly module (`wasm32-wasip1`) with one session, for browsers and Node.js. It has no server and no wire protocol: JavaScript hands it SQL and gets the results.

```
rustup target add wasm32-wasip1
crates/rustyelephant-wasm/build.sh                              # makes web/rustyelephant.wasm
python3 -m http.server -d crates/rustyelephant-wasm/web 8000    # the demo: http://localhost:8000
```

```js
import { RustyElephant } from "./rustyelephant.js";
const db = await RustyElephant.open(fetch("rustyelephant.wasm"));
db.query("select 1 as one").results[0].rows; // [["1"]]
```

`query()` blocks until the statement is done, so the demo calls it in a worker (`worker.js`). `web/wasi.js` gives the module what it needs of an operating system, with files in memory: temporary files, and a data directory if one is asked for (`{directory: "/data"}`). Nothing outlives the page yet.

What is different there (`rustyelephant-core::platform`):
- **No threads:** `statement_timeout` is checked by the statement itself, autovacuum does not run (use ANALYZE), and waiting for another session's lock is an error (55P03).
- **A panic ends the module**, since it can't be unwound: the database has to be opened again.
- **Time zones** come with the module (`tzdata.bin`, made by `tools/gen_tzdata.py` from the tz database, which is in the public domain).
- **No programs or server files:** `COPY ... PROGRAM` fails, and COPY to and from files sees the files in memory. `COPY FROM STDIN` has no client to ask.
- **Floating point:** the C library is musl's, so the last digit of functions like `cbrt()` can differ from glibc's.

## Testing

GitHub Actions (`.github/workflows/ci.yml`) builds rustyelephant on Linux, macOS and Windows for every push to `main` and every pull request, and runs the unit tests and the checks below there, against PostgreSQL 19. PostgreSQL's own regression and isolation suites run on Linux, `pg_dump` on Linux and macOS, and the WebAssembly module is built and tested, too. The programs are kept with each run.

`tests/run_checks.py` runs the same checks anywhere, each with a fresh PostgreSQL and a fresh rustyelephant. A new check has to be added to its list. `tests/compat/platforms.py` lists what differs between PostgreSQL on Linux and on the other systems.

```
tests/run_checks.py --pg /usr/lib/postgresql/19/bin   # all of these but the isolation tests, one after the other
cargo test                                  # unit tests, including storage (MVCC, recovery, CoW, eviction)
node tests/wasm/run.mjs                     # the WebAssembly module, after crates/rustyelephant-wasm/build.sh
tests/compat/run.sh                         # psql output vs. a real PostgreSQL
python3 tests/driver/psycopg_check.py 5433 5440   # driver-level comparison
python3 tests/driver/large_transaction_check.py target/release/rustyelephant-server  # transactions larger than their memory: old snapshots, savepoints, rollback, kill -9
python3 tests/driver/checkpoint_check.py target/release/rustyelephant-server  # how long a checkpoint makes others wait, and kill -9 during checkpoints
python3 tests/driver/space_check.py target/release/rustyelephant-server  # the space of deleted rows: files, old snapshots, rollbacks, a queue, VACUUM FULL beside writers, kill -9
python3 tests/driver/autoanalyze_check.py target/release/rustyelephant-server  # automatic ANALYZE
python3 tests/driver/column_follow_check.py 5433 5440 1  # random views and functions while columns are renamed, added and dropped (1: the seed)
python3 tests/driver/matview_check.py 5433 5440 target/release/rustyelephant-server  # REFRESH beside readers and writers, restarts, crashes
python3 tests/driver/restart_check.py target/release/rustyelephant-server  # counters over a restart, orderly shutdown, crashes
python3 tests/driver/views_check.py 5433 5440     # pg_cursors, pg_prepared_statements and pg_stat_activity through psycopg
python3 tests/driver/reflection_check.py 5433 5440 # catalog introspection through psycopg and SQLAlchemy
python3 tests/driver/scan_check.py 5433 5440      # scanner errors psql cannot send as written
python3 tests/driver/merge_check.py 5433 5440   # MERGE: extended protocol, and sessions merging into the same rows
python3 tests/driver/function_check.py 5433 5440   # functions: extended protocol, and sessions moving money with them
python3 tests/driver/plpgsql_check.py 5433 5440   # PL/pgSQL: notices and error fields, sessions with exception blocks, cancelling loops
python3 tests/driver/procedure_check.py 5433 5440 1   # COMMIT and ROLLBACK in procedures: what other sessions see, waiting, pipelines, random procedures, busy sessions
python3 tests/driver/serializable_check.py 5433 5440 1   # SERIALIZABLE: random transactions at the same time have to be those of some order, safe snapshots, busy sessions
python3 tests/driver/plancache_check.py 5433 5440     # prepared statements after everything their plans depend on has changed
python3 tests/driver/connection_check.py 5440          # many connections, clients that vanish or do not read, commits at the same time
python3 tests/driver/modifying_with_check.py 5433 5440   # INSERT, UPDATE and DELETE in WITH: extended protocol, and a queue emptied by six sessions
python3 tests/driver/read_committed_check.py 5433 5440   # READ COMMITTED blocks under concurrency, stress runs included
python3 tests/driver/index_only_check.py 5433 5440 # index-only scans under changes and old snapshots
python3 tests/driver/join_check.py 5433 5440      # random joins under different planner settings
python3 tests/driver/group_check.py 5433 5440     # random GROUP BY, DISTINCT and window functions
python3 tests/driver/aggregate_level_check.py 5433 5440 # random aggregates over columns of several query levels
python3 tests/driver/rule_check.py 5433 5440 1 # random rules on tables and views, and statements on them
python3 tests/driver/rule_mix_check.py 5433 5440 1 # more random rules: through views, on each other, and definitions after renames and drops
python3 tests/driver/notify_check.py 5433 5440 1 # LISTEN and NOTIFY: every message of the protocol, random steps of four sessions, busy senders, slow clients
python3 tests/driver/spill_check.py 5433 5440     # random joins, groupings and sorts that need temporary files
python3 tests/driver/index_check.py 5433 5440     # expression and partial indexes under concurrency
python3 tests/driver/upsert_check.py 5433 5440    # ON CONFLICT under concurrency, and a stress run
python3 tests/driver/fk_race_check.py 5433 5440   # foreign keys under concurrency, and a stress run
python3 tests/driver/recheck_check.py 5433 5440 1 # UPDATE and DELETE of rows that others change
python3 tests/driver/role_check.py target/release/rustyelephant-server   # logging in with passwords, pg_hba.conf, GRANTs at the same time, kill -9
python3 tests/driver/session_end_check.py 5433 5440 # transaction_timeout, the idle timeouts and unknown databases: how and when sessions end
python3 tests/driver/cancel_check.py 5440         # cancel requests and clients that go away
python3 tests/driver/frame_check.py 5433 5440     # random window frames, in memory and on disk
python3 tests/driver/memory_check.py target/release/rustyelephant-server  # memory limits; starts its own server
python3 tests/driver/stream_check.py target/release/rustyelephant-server  # results on their way: errors, cancels, slow clients
python3 tests/driver/ddl_race_check.py 5440       # concurrent DDL on the same tables
python3 tests/driver/concurrent_dml_check.py 5440 # concurrent single statements, simple and extended protocol
python3 tests/driver/deep_query_check.py 5440     # very deep and very long statements
python3 tests/driver/json_check.py 5433 5440      # json and jsonb parameters and results, text and binary
python3 tests/driver/schema_check.py 5433 5440    # search paths, and commands that meet in one schema
python3 tests/driver/types_check.py 5433 5440 target/release/rustyelephant-server  # enums, domains and rows through psycopg, between sessions, after kill -9; pg_terminate_backend
python3 tests/driver/temp_check.py 5433 5440 target/release/rustyelephant-server  # temporary tables between sessions, at disconnect and after kill -9
python3 tests/driver/table_lock_check.py 5433 5440  # table and advisory locks between sessions, timeouts
python3 tests/driver/row_lock_check.py 5433 5440  # row locks between sessions, a job queue, a counter
python3 tests/driver/trigger_check.py 5433 5440   # notices, deferred triggers, concurrent totals
python3 tests/driver/partition_check.py 5433 5440 # partitions between sessions: attach, detach, moving rows, a stress run
python3 tests/driver/part_lookup_check.py 5433 5440  # random lookups in partitions, and pruning while statements run
python3 tests/driver/refute_check.py 5433 5440    # random CHECK constraints and conditions, and the tables they leave out
python3 tests/driver/lateral_check.py 5433 5440   # random queries with LATERAL items below inner and outer joins
python3 tests/driver/bitmap_check.py 5433 5440   # random conditions with OR and AND over tables with several indexes
python3 tests/driver/eager_check.py 5433 5440    # random queries with aggregates that can be computed in part
python3 tests/driver/union_all_check.py 5433 5440 # random queries of UNION ALL in FROM and in views
python3 tests/driver/partwise_check.py 5433 5440  # random joins and groups of partitioned tables, by partition, and their order
python3 tests/driver/sequence_check.py 5433 5440  # currval/lastval per session, concurrent nextval
python3 tests/storage/crash_and_concurrency.py target/release/rustyelephant-server
tests/pg_regress/run.py --psql /path/to/pg19/bin/psql  # PostgreSQL's own regression suite
tests/dump/run.sh                           # pg_dump / pg_restore round trip in every format
```

`tests/pg_regress` holds PostgreSQL 19.0's regression and isolation suites, scored per
statement against a baseline; see [the current results](tests/pg_regress/RESULTS.md) and [its README](tests/pg_regress/README.md).

The storage script kills the server with `kill -9` in the middle of work. It
checks recovery, row locks, serialization failures, deadlocks, isolation,
restart with a small page budget, and ALTER TABLE: committed and
uncommitted rewrites across a crash, savepoint rollback of DDL, a serial
column that moves, and ALTER under concurrent inserts.

`tests/compat` runs each `.sql` file through `psql -a` (the PostgreSQL 19
client) against a reference PostgreSQL 19.0 (`REF_PORT`, default 5433; the
`postgresql-19` package from apt.postgresql.org, initialized with
`--locale=C.UTF-8 --lc-collate=C`, `TimeZone = 'Europe/Madrid'`, trust authentication) and against rustyelephant (`OXIDE_PORT`,
default 5440), then diffs the output. Every file currently produces output
identical to PostgreSQL 19.0. `coercion.sql` covers type coercion and common-type resolution
(the parse_coerce.c port); `resolution.sql` covers operator and function
resolution, including PostgreSQL's error reports; `integers.sql` covers
integer input, numeric literals and the int.c functions; `floats.sql` covers
float input and output, arithmetic errors, the math and trig functions,
the float aggregates and seeded `random()`; `numerics.sql` covers numeric
input, typmods, the numeric functions, the integer and numeric statistics
aggregates and the hash functions; `aggregates.sql` covers the aggregates, their NULL, NaN and infinity rules and the input
order ordered aggregates impose; `ruleutils.sql` covers how pg_get_expr, information_schema and psql show column defaults;
`constraints.sql` covers CHECK and FOREIGN KEY constraints: naming, enforcement, every referential action, MATCH FULL, deferral and SET CONSTRAINTS, ALTER TABLE, DROP/TRUNCATE dependencies, psql's \d and the catalogs; `comments.sql` covers COMMENT ON and pg_description; `explain.sql` covers EXPLAIN's options, formats and conditions on plans both servers choose, conditions moved into views, and ANALYZE / VACUUM; `index_order.sql` covers rows in the order of an index, and merge joins; `streaming.sql` covers reading only as many rows as needed, hashed subqueries, divisions of long numerics and the checks of WITH RECURSIVE; `json.sql` covers json and jsonb: input errors, operators, functions, aggregates, set-returning functions, whole rows, subscripts, tables and views; `views.sql` covers views: creation and its errors, queries through views, dependencies and CASCADE, pg_get_viewdef in both forms over a wide range of query shapes, the catalogs, psql's \d and \dv, and `op ANY/ALL (subquery)`; `view_with.sql` covers `WITH` and set operations in view definitions, recursive views, and tables that have the name of a WITH query; `with_once.sql` covers what WITH queries run once, how much of them and where their names come from; `search_cycle.sql` covers SEARCH and CYCLE; `column_changes.sql` covers what views, functions and policies become when the columns they read are renamed, added and dropped; `prepare_cursor.sql` covers PREPARE / EXECUTE and SQL cursors; `sequences.sql` covers sequences and their options and errors, serial and identity columns through CREATE and ALTER TABLE, OWNED BY, the catalogs and psql's \d, and a pg_dump-style restore; `copy.sql` covers COPY in both directions: formats, every option and its errors, headers, ON_ERROR, files, programs, `\copy`, transactions and the error contexts; `windows.sql` covers the window functions, every frame mode and bound, RANGE offsets over each in_range type, IGNORE NULLS, window clauses and their errors; `formatting.sql` runs the to_char/to_number
queries of PostgreSQL's own numeric, int4 and int8 regression tests plus
float and error cases; `texts.sql` covers the text functions,
LIKE/SIMILAR TO, `format()` and the regular expression functions and their
errors; `exists.sql` covers what `EXISTS` ignores and unused columns of subqueries; `aggregate_levels.sql` covers which query an aggregate belongs to; `notify.sql` covers LISTEN, NOTIFY and UNLISTEN; `procedure_transactions.sql` covers COMMIT and ROLLBACK in procedures and DO blocks; `serializable.sql` covers what one session sees of SERIALIZABLE; `rules.sql`, `rule_actions.sql`, `rule_errors.sql` and `rule_effects.sql` cover rules: what they make of a statement, what the commands refuse, the catalogs, privileges, views, functions and column changes; `within_group.sql` covers ordered-set and hypothetical-set aggregates; `brin.sql` covers BRIN indexes; `publications_foreign_data.sql` and `subscriptions.sql` cover those objects, their checks, catalogs and psql's commands; `object_addresses.sql` covers the descriptions and identities of objects; `sql_function_commands.sql` covers commands that define things in SQL functions; `functions.sql`, `function_catalog.sql` and `function_effects.sql` cover functions and procedures: calls and errors, the catalogs and dependencies, what they change and see; `schemas.sql` and `schema_objects.sql` cover schemas, the search path, and renaming and moving what is in them; `types_basic.sql`, `types_domain.sql` and `types_row.sql` cover enums, domains and composite types: their errors, dependencies and changes, rows of tables as values, and all of them in functions, views, json and COPY; `roles_basic.sql`, `roles_privileges.sql`, `roles_catalog.sql` and `roles_checks.sql` cover roles: their commands and memberships, privileges and owners, the catalogs and information schema as different roles see them, and what each statement needs; `plpgsql.sql` and `plpgsql_control.sql` (PostgreSQL's own file) cover PL/pgSQL; `function_visibility.sql` covers what a function sees of the functions it calls; `toast.sql` covers large values and the STORAGE and COMPRESSION of columns; `array_input.sql` covers array literals and their errors; `arrays.sql` covers arrays of several dimensions, slices and what can be done with them; `not_null_not_valid.sql` covers NOT NULL constraints that are NOT VALID; `returning_old_new.sql` covers old and new in RETURNING: every statement, their names, whole rows, subqueries, views and the errors; `merge.sql` covers MERGE: its actions, sources, RETURNING and merge_action(), conditions that hold without a source row, rows met twice, constraints, identity columns, views, WITH, the errors, and hashed right and full joins; `table_options.sql` covers the storage parameters of CREATE TABLE; `modifying_with.sql` covers INSERT, UPDATE and DELETE inside WITH: what each part sees, rows and keys that two parts change, order, constraints, failures, savepoints, CREATE TABLE AS, COPY, prepared statements, EXPLAIN and the errors; `update_from.sql` covers UPDATE ... FROM, DELETE ... USING, WITH in front of INSERT, UPDATE and DELETE, and multiple-column SET; `transaction_modes.sql` covers isolation levels, read-only transactions and their settings; `on_conflict.sql` covers INSERT ... ON CONFLICT: its actions, which index is meant, the errors, identity columns, foreign keys, views and EXPLAIN; `updatable_views.sql` covers INSERT, UPDATE and DELETE through views: why views are not updatable, computed, renamed and repeated
columns, views on views, check options, view defaults, RETURNING, the catalogs and EXPLAIN; `system_views.sql` and `system_settings.sql` cover the statistics views, information_schema, settings, cursors and prepared statements; `catalog.sql` covers psql's describe commands,
catalog and information_schema queries, arrays, reg* types and
set-returning functions; `alter_savepoint.sql` covers ALTER TABLE (including
psql's view of the result and its error messages) and savepoints; `datetime.sql` runs under UTC, Europe/Madrid,
America/New_York, Asia/Kolkata and a numeric offset. The comparison is byte for byte, error cursors
(`at character N` and psql's `LINE n:` lines) included; `scan.sql` covers the scanner (string
continuation, E'' and U&'' escapes with UESCAPE, dollar quoting, identifier
folding and truncation, operator splitting, numeric literals and their
errors); `grammar.sql` checks operator precedence and associativity by reading
expressions back through `pg_get_expr`, and `statements.sql` the
statement-level grammar and its syntax errors; `cursors.sql` covers
where those cursors point (`LOOSE=1` strips them). The psycopg check (29 cases)
covers parameters, binary results (including dates, timestamps and intervals), prepared statements, SQLSTATE-mapped
exceptions and transaction status. The reflection check (29 cases) covers psycopg's
`TypeInfo` lookups, `reg*` and array parameters, binary arrays, hand-written
catalog queries, and SQLAlchemy 2's inspector (tables, columns with
defaults, primary keys, indexes, unique constraints) plus an ORM round trip. The copy check runs psycopg's COPY API (write_row, raw writes,
reading rows, a failed COPY, COPY inside a rolled-back transaction).
`grouping_sets.sql` covers GROUPING SETS, ROLLUP, CUBE, GROUPING() and columns
that depend on a grouped key, `join_aliases.sql` aliases for joins;
`lateral.sql` covers LATERAL subqueries and functions, `target_sets.sql`
set-returning functions in expressions, and `row_subqueries.sql` rows compared
with subqueries and `op ANY` / `op ALL`: results, errors, views and plans.
`index_expressions.sql` covers expression and partial indexes: definitions,
errors, unique keys, ON CONFLICT, ALTER TABLE, dependencies, partitions and
plans. `generated_columns.sql` covers generated columns in every statement that reads
or writes them. The inheritance and partition suites (`inherit_basic.sql`, `partition_basic.sql`,
`partition_dml.sql`, `partition_ddl.sql`, `create_table_like.sql`) cover the
sections above; the partition check runs scenarios between sessions on both
servers, then moves rows between partitions while others are attached,
detached and indexed, and attaches indexes from several sessions at once.
The psycopg check also writes through a view with a check option.
The constraint check compares SQLAlchemy's reflection of foreign keys and
CHECK constraints. The window check runs window queries with bound
frame offsets and lag defaults over the extended protocol, in text and binary.
The bytea check sends Python bytes as binary parameters and reads bytea back in
text, binary and escape formats, in arrays and through COPY. The TOAST check
(`toast_check.py`) compares random changes of tables with values of up to 250 kB,
and with `race` it lets sessions change and read such values at the same time.
The plan check (`plan_check.py`) runs random conditions, joins, windows and groupings over tables with several indexes,
under different `enable_...` settings and between random changes, and compares the rows with PostgreSQL's.

The BRIN check (`brin_check.py`) makes random tables with every BRIN operator class, changes them,
and compares random conditions with PostgreSQL and with a scan of the table; then it does so while
others write, summarize and forget ranges.

The GIN check
(`gin_check.py`) compares searches of random arrays and jsonb values under changing
indexes, and with `race` what an index finds with what a scan finds while others write.
The text search check
(`tsearch_check.py`) does the same for random texts in all languages, queries, headlines and
ranks; it needs a database `u8` with the locale C.UTF-8 in PostgreSQL.
The pipeline check
covers the extended protocol's pipelines: an error discards the messages up to
the next Sync, the statements before a Sync run in one implicit transaction
(a failure rolls them all back, a deferred constraint fails at the Sync), and
BEGIN inside a pipeline makes the block explicit; part of it compares the raw
wire messages.

## Statement depth

Sessions run on 256 MB stacks (only deep statements touch the memory). The parser limits nesting and the recursive passes check the stack they use, so a statement that is too deep fails with `54001 stack depth limit exceeded` instead of ending the server (`stack.rs`). Chains of 10,000 operators work; VALUES, IN and ARRAY lists don't nest and have no such limit.

## Cancelling statements

A cancel request (Ctrl-C in psql, `PQcancel`, a driver's `cancel()`) stops the running statement with `57014 canceling statement due to user request`, also while it waits for a row lock. When a client goes away in the middle of a statement, the statement stops the same way and its transaction is rolled back. `check_for_interrupts()` (`interrupt.rs`) runs in every row loop.

`pg_cancel_backend(pid)` does the same from another session, and `pg_terminate_backend(pid [, timeout])` ends the session: its statement stops, no `EXCEPTION` block can catch that, its transaction is rolled back, its locks and temporary tables go, and the client gets PostgreSQL's FATAL error, also when it was idle. With a timeout the function waits until that is done. A session is known to these functions once it has run a statement. The timeouts work in the same way.

## Memory limits

What a sort, a hash table or a join keeps goes to **temporary files** once it is larger than `work_mem` (for hash tables, `work_mem` times `hash_mem_multiplier`), so these can work on more data than fits into memory:

- **Sorts** write sorted runs and merge them (`Sort Method: external merge` in EXPLAIN ANALYZE).
- **Hash joins** of all kinds split both sides into batches, and split them again when a batch turns out too large. Rows that all have the same key cannot be split; as in PostgreSQL, such a batch stays in memory.
- **Hash aggregates**, grouping sets, `DISTINCT` and `UNION` finish the groups that fit and write the rows of the others to disk.
- **Nested loops and merge joins** write down the rows of the inner side that they read again.
- **Tables** are read in pieces, and `generate_series()` in FROM makes its rows one at a time.

`temp_file_limit` limits the space of a session's files (`53400`); only a superuser can change it. The files are in `pgsql_tmp` in the data directory (with `--in-memory`, in the system's directory for temporary files). On Unix they have no name once they are open, so they are gone when a statement ends, however it ends; what is left over elsewhere is removed at the next start.

- **Window functions** keep one partition at a time, `WITH RECURSIVE` the rows of its last round, and `INTERSECT` and `EXCEPT` count one side; all of them go to disk in the same way. So do the rows of cursors, and those that `INSERT ... SELECT` reads, or that `UPDATE` and `DELETE` find.

**Results go to the client as they are made**, so they can be of any size, and the first rows come at once. This is so for queries and `COPY ... TO` that only read. A query that could still have to wait for another transaction (`FOR UPDATE`, functions of users, functions like `nextval()` or `pg_advisory_lock()`) first runs to its end, because a statement that waited starts over here; so do `RETURNING` and data-modifying `WITH` queries. The rows of queries and cursors then wait in memory up to `work_mem`, and on disk after that; those of `RETURNING` and of data-modifying `WITH` queries wait in memory. As in PostgreSQL, an error can come after some rows have gone out. If the client does not read, the query waits; it can be cancelled.

**What a transaction has written** goes to disk, too, so an `INSERT ... SELECT`, `UPDATE` or `DELETE` can change more rows than fit into memory. The pages and undo records in memory belong to the storage (`--max-pages`, and half as much undo), not to the statement. With `--in-memory` they stay there.

**Still in memory** are all rows that a statement changes in a table with triggers, foreign keys (on either side) or deferrable constraints, or with `RETURNING`, `ON CONFLICT`, `WITH`, `UPDATE ... FROM` or `DELETE ... USING`; and those of an UPDATE that sets a column of a unique key, or an UPDATE or DELETE in a partitioned table or one with children. So are the data of a `COPY ... FROM STDIN`, the inputs of `count(DISTINCT x)` and `agg(x ORDER BY y)` that need another order than the first such aggregate, the values that `array_agg` and `string_agg` collect, and set-returning functions other than `generate_series()` in FROM. A statement that needs too much for these fails with `53200 out of memory` rather than having the kernel kill the server:

- `--statement-memory MB`: what one statement may use; half of `--max-memory` by default.
- `--max-memory MB`: what the server may use; 60% of the machine's or container's memory by default. Past it, one large statement at a time is stopped; the other large ones pause until its memory is back, and small ones go on. What is counted stays within a few percent of the limit, but the allocator needs more: the process can grow about a third larger, and up to 60% larger while many sessions load and sort large amounts at once.

The server's allocator does the counting (`memory.rs`, over [mimalloc](https://github.com/microsoft/mimalloc), MIT), and `check_for_interrupts()` raises the error. Single values are limited to 1 GB as in PostgreSQL (`MaxAllocSize`). With `--in-memory`, stored data counts toward `--max-memory` too, but small statements are never stopped, so the data itself can still outgrow the machine.

## Known gaps (next milestones)

- **Storage:** see the OrioleDB gaps above. Data files use rustyelephant's own format, not PostgreSQL's heap.
- **Planner:** grouping sets do not use the order of an index. A merge join stops when one side has no more rows that can match, but an inner side that is not an index scan is read to its end if the outer one has more than 1000 rows. A subquery with its own ORDER BY, LIMIT or GROUP BY is planned on its own. EXPLAIN ANALYZE counts the memory and disk space of sorts and hash tables as PostgreSQL does, but the figures can differ, most of all for hash aggregates on disk, which work in another way here. Sort details are missing for the second and later sorts of window functions. PostgreSQL's catalog relations have no statistics or indexes here. The size of an index is computed, not measured; the estimates do not know stable functions such as `now()`, extended statistics or the COST and ROWS of user functions. EXPLAIN ANALYZE does not run INSERT, UPDATE or DELETE.
- **Indexes:** btree, and GiST, SP-GiST, GIN, BRIN and hash as described above. The options of `WITH (...)`, `fillfactor` included, have no effect. `REINDEX` works; its CONCURRENTLY is accepted, but writers wait.
- **Not implemented yet:**
  - values of more than 4 kB in an index, also if they could be compressed; lz4; `pg_column_compression()`, `pg_column_size()` of columns, and the `pg_toast` relations
  - primary keys that are INITIALLY DEFERRED
  - logical replication: publications and subscriptions are only objects of the catalog
  - reading foreign tables, `CREATE TRANSFORM`
  - COPY of INSERT, UPDATE, DELETE or MERGE with RETURNING, system columns other than `tableoid`, COPY's BINARY format; column statistics of `WITH` queries that run once (joins with them are planned by their number of rows)
- **Sequences:** CACHE is stored and shown but values are handed out one at a time (as with CACHE 1), and a column can own only one sequence. `log_cnt` does not restart after a checkpoint as PostgreSQL's does.
- **UPDATE and unique keys:** an UPDATE that changes several primary or unique keys succeeds whenever the result is unique (as the SQL standard says), while PostgreSQL checks each row as it goes and fails `UPDATE t SET id = id + 1` when the next key still exists.
- **Sort order of ties:** rows that compare equal under ORDER BY or a window's sort come out in a stable order, while PostgreSQL's sort (quicksort, and radix sort for 40 or more integer keys in PostgreSQL 19) does not preserve their input order. Results agree whenever the sort keys decide the order; `row_number()` over tied rows can number them differently.
- **Numeric details:** `sqrt`, `exp`, `ln` and `^` with numeric arguments compute in float8.

## License

rustyelephant is released under the [PostgreSQL License](LICENSE). The notices of
the projects that code was ported from (OrioleDB, Henry Spencer's regular
expression package, Ryu, Snowball) are in [licenses](licenses).
