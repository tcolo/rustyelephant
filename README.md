# rustyelephant

A port of PostgreSQL to Rust, written from the PostgreSQL sources and
documentation. It is an independent codebase and does not use pgrust.

- **Milestone 1:** a server that `psql` and ordinary drivers connect to over the
  PostgreSQL v3 wire protocol. It has PostgreSQL's SQL grammar, type rules, error
  codes and output formatting.
- **Milestone 2 (this release):** persistent, transactional storage modeled on
  [OrioleDB](https://github.com/orioledb/orioledb), PostgreSQL's alternative
  storage engine, in place of the heap.

```
cargo run --release -p rustyelephant-server -- -p 5432 -D ./data
psql -h 127.0.0.1 -p 5432 -U postgres
```

Options: `-D DATADIR` (default `./data`), `--in-memory`, `--checkpoint-timeout SECS`
(default 60) and `--max-pages N` (the in-memory page budget). Authentication is
`trust`. Ctrl-C writes a checkpoint before exiting. A `kill -9` is safe too: the
WAL is replayed on startup.

## Storage engine (OrioleDB design)

| OrioleDB concept | rustyelephant (`rustyelephant-core::storage`) |
|---|---|
| Index-organized tables | Each table is a B+-tree keyed by its primary key, or by a hidden ctid when it has none. Leaf tuples are the rows (`btree.rs`). |
| Dual pointers | A downlink points to an in-memory page or to a storage block. Pages load on demand, and clean, fully frozen pages are evicted back to storage pointers. There is no buffer mapping table. |
| Undo-log MVCC | The newest version stays in the page. Older versions form a chain of undo records that readers follow to the version their snapshot sees. Transaction ids (oxid) are 64-bit, and snapshots use commit sequence numbers (CSN). Undo is trimmed once no snapshot needs it, and page compaction removes dead rows, so there is no VACUUM. |
| Row locks | The writer of the newest version holds the row. A conflicting writer rolls its statement back, waits for that transaction, then retries or fails with 40001. A waits-for graph detects deadlocks (40P01). |
| Row-level WAL | Each commit writes its row changes as one group with a checksum and syncs before acknowledging. A torn tail is detected and ignored (`wal.rs`). |
| Copy-on-write checkpoints | Changed pages, and the parents that point to them, go to blocks that the current image doesn't use. Per-tree map files hold the root and used blocks, and an atomically replaced `control` file makes the new image current. A crash at any point leaves a consistent image plus WAL. |
| System trees | Table definitions live in a catalog tree, so CREATE, DROP and TRUNCATE TABLE are transactional. |

Data directory layout: `control`, `trees/<oid>.data` (8 KB blocks with CRC-32C),
`trees/<oid>.<checkpoint>.map` and `wal/<checkpoint>.wal`.

**Not ported from OrioleDB yet:**
- lock-free page reads (one engine-wide lock for now)
- page chunks and high keys
- persisting the undo log (checkpoint images hold committed versions only, so recovery is plain redo)
- compression
- TOAST (rows must fit in half a page)
- secondary index trees (non-primary-key UNIQUE checks scan the table)
- parallel WAL apply

## Layout

| Crate / module | PostgreSQL counterpart |
|---|---|
| `rustyelephant-core::lexer` | `src/backend/parser/scan.l` |
| `rustyelephant-core::parser`, `ast` | `gram.y`, `nodes/parsenodes.h` |
| `rustyelephant-core::analyze` | `parser/analyze.c`, `parse_expr.c`, `parse_coerce.c`, `parse_agg.c`, `parse_target.c` (plus a minimal planner) |
| `rustyelephant-core::optimizer` | `optimizer/path/indxpath.c`, `joinpath.c` (index paths, parameterized joins; no costs yet), `commands/explain.c` |
| `rustyelephant-core::plan` | `nodes/primnodes.h`, `nodes/plannodes.h` |
| `rustyelephant-core::exec` | `executor/nodeAgg.c`, `nodeNestloop.c`, `nodeSort.c`, `execExprInterp.c` … |
| `rustyelephant-core::types`, `numeric`, `funcs` | `utils/adt/*` (int, float, varlena, bool, numeric.c) |
| `rustyelephant-core::catalog` | system catalog metadata (stored in the catalog tree) |
| `rustyelephant-core::storage` | OrioleDB `src/btree`, `src/transam` (undo, CSN), `src/recovery` (WAL), `src/checkpoint` |
| `rustyelephant-core::engine` | `tcop/postgres.c`, `tcop/utility.c`, `nodeModifyTable.c`, `access/transam/xact.c` |
| `rustyelephant-server` | `libpq` backend protocol, via [pgwire](https://github.com/sunng87/pgwire) (MIT/Apache-2.0) |

The design is idiomatic Rust rather than a line-by-line translation.
`Result` takes the place of `ereport`/`longjmp`, and owned values take the
place of memory contexts. Behavior, SQLSTATEs and messages follow PostgreSQL.

## What works

- **SQL:** SELECT with WHERE, GROUP BY, HAVING, ORDER BY (ordinals, aliases, NULLS FIRST/LAST), LIMIT/OFFSET/FETCH and DISTINCT.
- **Joins:** INNER, LEFT, RIGHT, FULL and CROSS, with ON or USING.
- **Combining queries:** UNION, INTERSECT and EXCEPT (with ALL), and VALUES.
- **Subqueries:** in FROM (including column aliases and PostgreSQL 16's alias-less form), scalar subqueries, IN and EXISTS, including correlated ones.
- **Expressions:** CASE, CAST and `::`, BETWEEN, IN, LIKE/ILIKE, IS [NOT] DISTINCT FROM, IS TRUE/UNKNOWN, three-valued logic, `E''` and `$$` strings, and `--` and nested `/* */` comments.
- **Aggregates:** count (including `count(DISTINCT)`), sum, avg, min, max, bool_and/or and string_agg, all with FILTER.
- **Functions:** about 45 built-ins, covering string, math and session functions plus `pg_typeof`.
- **Types:** bool, int2/4/8, float4/8, **numeric** (arbitrary precision with PostgreSQL's scale rules, `select_div_scale`, NaN/±Infinity and `numeric(p,s)`), text, `varchar(n)` and `char(n)`. Unknown-literal and parameter type resolution work as in PostgreSQL.
- **DDL/DML:** CREATE TABLE (PRIMARY KEY, UNIQUE, NOT NULL, DEFAULT, serial), DROP and TRUNCATE. INSERT supports VALUES, SELECT and DEFAULT VALUES, and INSERT, UPDATE and DELETE all support RETURNING. Constraint errors carry PostgreSQL's messages and DETAIL lines.
- **Transactions:** BEGIN, COMMIT and ROLLBACK at repeatable read, the aborted-transaction state (25P02), and implicit transactions for multi-statement queries. Statements outside a block retry with a fresh snapshot after a conflict, which gives them read committed behavior. Also CHECKPOINT, DEALLOCATE and DISCARD.
- **Protocol:** simple and extended query, text and binary formats (including binary numeric), typed or inferred parameters, NOTICE/WARNING messages, SQLSTATE plus detail, hint and syntax-error position, and SET/SHOW.

## Query planning

The optimizer pass uses the table's primary-key tree in three ways:
- **WHERE on the key:** equality on a leading prefix of the key columns, then a range (`<`, `<=`, `>`, `>=`, `BETWEEN`) or an `IN` list on the next column, becomes an **Index Scan**.
- **Joins on the full primary key** become a **Nested Loop** whose inner side is one key lookup per outer row. This works for inner and left joins, whether the condition is in ON or in WHERE.
- **Correlated subqueries** keyed on the outer row get the same lookups.

UPDATE and DELETE use the same key ranges. The full WHERE condition is always rechecked, so an index plan can only narrow a scan, never change its result. `SET enable_indexscan = off` turns this off, and the test suite runs over 400 generated queries both ways to confirm the results match.

```
=> EXPLAIN SELECT * FROM orders o JOIN customers c ON c.id = o.customer WHERE o.id < 2000;
 Nested Loop
   ->  Index Scan using orders_pkey on orders
         Index Cond: key range
   ->  Index Scan using customers_pkey on customers
         Index Cond: key = outer row
```

Measured on a 50,000-row table (`tests/storage/index_bench.py`):

| | index on | index off |
|---|---|---|
| point lookup | 0.6 ms | 38 ms |
| update by key | 0.7 ms | 29 ms |
| join of 2,000 orders to customers | 0.13 s | 112 s |
| 1,000-row range | 2.5 ms | 28 ms |

## Testing

```
cargo test                                  # unit tests, including storage (MVCC, recovery, CoW, eviction)
tests/compat/run.sh                         # psql output vs. a real PostgreSQL
python3 tests/driver/psycopg_check.py 5433 5440   # driver-level comparison
python3 tests/storage/crash_and_concurrency.py target/release/rustyelephant-server
```

The storage script kills the server with `kill -9` in the middle of work. It
checks recovery, row locks, serialization failures, deadlocks, isolation, and
restart with a small page budget.

`tests/compat` runs each `.sql` file through `psql -a` against a reference
PostgreSQL (`REF_PORT`, default 5433) and against rustyelephant (`OXIDE_PORT`,
default 5440), then diffs the output. Both files currently produce output
identical to PostgreSQL 16. The comparison ignores error cursor positions,
because only syntax errors report them so far. The psycopg check (22 cases)
covers parameters, binary results, prepared statements, SQLSTATE-mapped
exceptions and transaction status.

## Known gaps (next milestones)

- **Storage:** see the OrioleDB gaps above. Data files use rustyelephant's own format, not PostgreSQL's heap.
- **Planner:** primary-key access only, and no cost model. Plans are chosen by rule: index scans for equality, ranges and IN on key columns, and key lookups for joins on the full primary key. There are no hash or merge joins, statistics, or secondary indexes. EXPLAIN shows plan shapes without costs.
- **Not implemented yet:** date/time, arrays, JSON, bytea and other types; WITH/CTEs, window functions, ALTER, indexes, views, sequences as objects, COPY, `pg_catalog` (so psql's `\d` doesn't work), and password authentication.
- **Numeric details:** `sqrt`, `exp`, `ln` and `^` with numeric arguments compute in float8.
