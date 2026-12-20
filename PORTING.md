# Porting from the PostgreSQL 19.0 source

rustyelephant started as a reimplementation that matched PostgreSQL's
behavior. From here on, modules are ported from the PostgreSQL 19.0 source
code, one at a time, keeping every compatibility suite green after each
step.

## Source

- PostgreSQL 19.0 release tarball, `postgresql-19.0.tar.bz2` from
  ftp.postgresql.org, sha256
  `a89fd70efbad6a08c7dbed8d4872e3af30170d9e5ca9dc7906523be95b4e692d`
  (checked against the published `.sha256` file).
- The PostgreSQL License allows this; ported files carry the PostgreSQL
  Global Development Group and University of California copyright lines,
  as does `LICENSE`.
- The storage engine stays OrioleDB-style (index-organized B+-trees,
  undo-log MVCC, copy-on-write checkpoints); it is not ported from the heap.
- Nothing comes from pgrust.

## Method

1. **Catalog data is generated, not written by hand.**
   `tools/gen_catalog.py` reads `src/include/catalog/*.dat` and the matching
   headers and does what `genbki.pl` does: applies `BKI_DEFAULT` /
   `BKI_ARRAY_DEFAULT` values, substitutes build constants (`NAMEDATALEN`,
   `ALIGNOF_POINTER`, ...), creates the array types declared with
   `array_type_oid`, and resolves type, function and operator references to
   oids. The output is `crates/rustyelephant-core/src/pgcat/data.rs`.

   ```
   python3 -I tools/gen_catalog.py PATH/TO/postgresql-19.0 > crates/rustyelephant-core/src/pgcat/data.rs
   python3 -I tools/check_catalog.py crates/rustyelephant-core/src/pgcat/data.rs 5433
   ```

   `tools/check_catalog.py` compares every generated row with a live
   PostgreSQL 19.0 server. Current result: pg_type 197, pg_proc 3415,
   pg_operator 805, pg_cast 249, pg_aggregate 163 rows, no differences.

2. **Ported code lives in modules named after the C file** it comes from
   (`pgcat/parse_coerce.rs` for `src/backend/parser/parse_coerce.c`), keeps
   the C function names in its doc comments, and follows the C control flow.
   Branches for objects rustyelephant doesn't have yet (domains, composite
   types, inheritance) are noted rather than invented.

3. **Each port replaces the hand-written logic it covers**, and the compat
   suites (diffed against PostgreSQL 19.0) decide whether it is right. A new
   suite is added for each module to cover the cases the old code got wrong.

## Status

| PostgreSQL 19.0 source | rustyelephant | State |
|---|---|---|
| `src/include/catalog/pg_{type,proc,operator,cast,aggregate}.dat` | `pgcat/data.rs` (generated) | done, verified row by row |
| `parser/parse_coerce.c`: `can_coerce_type`, `find_coercion_pathway`, `IsBinaryCoercible`, `select_common_type[_from_oids]`, `TypeCategory`, `IsPreferredType` | `pgcat/parse_coerce.rs`, used by the binder's coercion and common-type choice | done |
| `parser/parse_expr.c`: `transformCaseExpr`'s result-type order | `analyze.rs` | done |
| `parse_coerce.c`: `coerce_type` node building, polymorphic resolution (`enforce_generic_type_consistency`), domains | | not yet |
| `parser/parse_oper.c`, `parser/parse_func.c`: operator and function resolution over pg_operator / pg_proc | | next |
| `utils/fmgr` builtins: dispatch from `prosrc` to Rust implementations of `utils/adt/*.c` | | after resolution |
| `utils/adt/int.c`, `int8.c`, `float.c`, `numeric.c`, `varlena.c`, `datetime.c`, `timestamp.c`, `arrayfuncs.c` | existing Rust code, to be checked against the C | later |
| `utils/adt/ruleutils.c` (deparsing) | small approximation in `syscat.rs` | later |
| `executor/nodeAgg.c` with pg_aggregate transition functions | hand-written aggregates | later |
| `parser/scan.l`, `parser/gram.y` | hand-written recursive-descent parser | later |

## Order and why

1. **Operator and function resolution** (`parse_oper.c`, `parse_func.c`):
   with pg_proc and pg_operator generated, rustyelephant can resolve every
   built-in call exactly as PostgreSQL does, and report "not implemented"
   (not "does not exist") for the functions it can't run yet.
2. **Built-in function dispatch** keyed by `prosrc`, so each ported
   `utils/adt` function plugs in by its C name.
3. **`utils/adt` types and functions**, checked against the C code.
4. **`ruleutils.c`**, then **`nodeAgg.c`**, then the grammar.
