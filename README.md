# rustyelephant

A port of PostgreSQL to Rust, written from the PostgreSQL sources and
documentation. It is an independent codebase and does not use pgrust.

**Milestone 1 (this release):** a server that `psql` and ordinary drivers connect
to over the PostgreSQL v3 wire protocol. It has PostgreSQL's SQL grammar, type
rules, error codes and output formatting, and stores data in memory.

```
cargo run --release -p rustyelephant-server -- -p 5432
psql -h 127.0.0.1 -p 5432 -U postgres
```

Authentication is `trust`, and data lives in memory until the server stops.

## Layout

| Crate / module | PostgreSQL counterpart |
|---|---|
| `rustyelephant-core::lexer` | `src/backend/parser/scan.l` |
| `rustyelephant-core::parser`, `ast` | `gram.y`, `nodes/parsenodes.h` |
| `rustyelephant-core::analyze` | `parser/analyze.c`, `parse_expr.c`, `parse_coerce.c`, `parse_agg.c`, `parse_target.c` (plus a minimal planner) |
| `rustyelephant-core::plan` | `nodes/primnodes.h`, `nodes/plannodes.h` |
| `rustyelephant-core::exec` | `executor/nodeAgg.c`, `nodeNestloop.c`, `nodeSort.c`, `execExprInterp.c` … |
| `rustyelephant-core::types`, `numeric`, `funcs` | `utils/adt/*` (int, float, varlena, bool, numeric.c) |
| `rustyelephant-core::catalog` | system catalogs + heap, in memory |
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
- **Transactions:** BEGIN, COMMIT and ROLLBACK, the aborted-transaction state (25P02), and implicit transactions for multi-statement queries.
- **Protocol:** simple and extended query, text and binary formats (including binary numeric), typed or inferred parameters, NOTICE/WARNING messages, SQLSTATE plus detail, hint and syntax-error position, and SET/SHOW.

## Testing

```
cargo test                                  # unit tests
tests/compat/run.sh                         # psql output vs. a real PostgreSQL
python3 tests/driver/psycopg_check.py 5433 5440   # driver-level comparison
```

`tests/compat` runs each `.sql` file through `psql -a` against a reference
PostgreSQL (`REF_PORT`, default 5433) and against rustyelephant (`OXIDE_PORT`,
default 5440), then diffs the output. Both files currently produce output
identical to PostgreSQL 16. The comparison ignores error cursor positions,
because only syntax errors report them so far. The psycopg check (22 cases)
covers parameters, binary results, prepared statements, SQLSTATE-mapped
exceptions and transaction status.

## Known gaps (next milestones)

- **Storage:** in-memory only. Next is a port of the page format, heap AM, buffer manager and WAL, so that real `PGDATA` can be read and written.
- **Concurrency:** BEGIN copies the catalog, and COMMIT uses first-committer-wins (40001 on conflict). This stands in for MVCC (`heapam_visibility.c`, `procarray.c`), which is still to be ported.
- **Planner:** only sequential scans and nested loops, with no indexes. Uniqueness is checked by scanning.
- **Not implemented yet:** date/time, arrays, JSON, bytea and other types; WITH/CTEs, window functions, ALTER, indexes, views, sequences as objects, COPY, `pg_catalog` (so psql's `\d` doesn't work), and password authentication.
- **Numeric details:** `sqrt`, `exp`, `ln` and `^` with numeric arguments compute in float8.
