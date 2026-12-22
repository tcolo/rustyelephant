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
| `src/include/catalog/pg_{type,proc,operator,cast,aggregate,range}.dat`, including `proargdefaults` | `pgcat/data.rs` (generated) | done, verified row by row |
| `parser/parse_coerce.c`: `can_coerce_type`, `find_coercion_pathway`, `IsBinaryCoercible`, `select_common_type[_from_oids]`, `TypeCategory`, `IsPreferredType`, `check_generic_type_consistency`, `enforce_generic_type_consistency` | `pgcat/parse_coerce.rs` | done |
| `catalog/namespace.c`: `FuncnameGetCandidates` (variadic and default expansion), `OpernameGetOprid`, `OpernameGetCandidates` | `pgcat/namespace.rs` | done, without named arguments |
| `parser/parse_oper.c`: `oper`, `left_oper`, `binary_oper_exact`, `oper_select_candidate`, `op_error`, and `make_op` / `make_scalar_array_op` | `pgcat/parse_oper.rs`; the binder's `make_op` | done; every operator expression is resolved this way |
| `parser/parse_func.c`: `func_get_detail`, `func_match_argtypes`, `func_select_candidate`, `FuncNameAsType`, the error reports | `pgcat/parse_func.rs` | done; every scalar function call is resolved this way |
| `parser/parse_expr.c`: `transformCaseExpr`'s result-type order | `analyze.rs` | done |
| `utils/adt/numeric.c`: `numeric_power`, `numeric_sqrt`, `numeric_exp`, `numeric_ln`, `numeric_log`, `power_var`, `power_var_int`, `exp_var`, `ln_var`, `log_var`, `estimate_ln_dweight`, `sqrt_var` | `numeric/power.rs` | done |
| `utils/adt/numeric.c`: `numeric_in` (`set_var_from_str`, `set_var_from_non_decimal_integer_str`), `make_result`'s format limits (weight, display scale 16383), `apply_typmod`'s report, `numeric_mul`'s scale rule, `numeric_scale`, `numeric_min_scale`, `numeric_trim_scale`, `numeric_div_trunc`, `numeric_gcd`/`lcm` (`gcd_var`), `width_bucket_numeric`, `numeric_inc`, and `numeric_accum`/`int*_accum` with `numeric_stddev_internal` (variance and stddev over integer and numeric inputs) | `numeric/input.rs`, `numeric/power.rs`, `exec.rs` | done; the representation is still rustyelephant's own (base 10^9), not NumericVar |
| `common/hashfn.c` (`hash_bytes`, `hash_bytes_uint32`) and the hash support functions of `access/hash/hashfunc.c` and `numeric.c` (`hashint2/4/8`, `hashoid`, `hashfloat4/8`, `hashtext`, `hashname`, `hash_numeric`) | `adt/hashfn.rs` | done; values match PostgreSQL on little-endian machines |
| `src/backend/catalog/system_functions.sql` and SQL-language `prosrc`: `RETURN` bodies and single-`SELECT` `BEGIN ATOMIC` bodies (`obj_description`, `col_description`, ...) | `pgcat/data.rs` (`sql_body`), inlined by the binder as `inline_function()` does | done except `ts_debug` (set-returning) |
| `parse_coerce.c`: `coerce_type` node building, domains | | not yet |
| fmgrtab: dispatch from `prosrc` to Rust implementations | `fmgr.rs` (about 290 entries plus the `has_*_privilege` family, each checked against pg_proc); operators by prosrc (`op_impl`); set-returning functions by prosrc; cast functions called by name | done: every called built-in goes through resolution and the table; only grammar constructs (`COALESCE`, `NULLIF`, `GREATEST`, `LEAST`, `CURRENT_DATE` and the other SQL value functions) and `pg_typeof` are built by hand |
| aggregates: resolution over pg_proc/pg_aggregate; an aggregate is any name whose pg_proc rows are aggregates | `bind_agg`, `is_aggregate` | done |
| `utils/adt/numutils.c`: `pg_strtoint16_safe`, `pg_strtoint32_safe`, `pg_strtoint64_safe` (int2in/int4in/int8in: hex, octal, binary, underscores) | `adt/numutils.rs` | done |
| `utils/adt/int.c`, `int8.c`: bitwise operators, shifts, `gcd`, `lcm`, `larger`/`smaller`; `numeric_fac` | `adt/int.rs` | done (arithmetic and comparisons were already matched; to be checked against the C) |
| `utils/adt/float.c` and `utils/float.h`: `float4in`/`float8in` (with a `strtod` that accepts hex floats and reports ERANGE like glibc), arithmetic overflow/underflow checks, `dtof`, `dpow`, `dexp`, `dlog1`, `dlog10`, `dsqrt`, `dcbrt`, the trig and degree-trig functions (`sind` etc. with their exactness tricks), hyperbolic functions, `erf`, `erfc`, `gamma`, `lgamma`, `width_bucket_float8`, and the `float8_accum` / `float8_regr_accum` aggregates (`avg`, `variance`, `stddev`, `regr_*`, `covar_*`, `corr` over float inputs); `common/d2s.c`/`f2s.c` output thresholds; `numeric.c` `float4_numeric`/`float8_numeric` | `adt/float.rs` | done; math functions call glibc's libm, as PostgreSQL does |
| `common/pg_prng.c` and `utils/adt/pseudorandomfuncs.c`: xoroshiro128** with splitmix64 seeding; `random()`, `random_normal()`, `random(min, max)`, `setseed()` | `adt/pg_prng.rs`, `funcs.rs` | done; a seed gives PostgreSQL's exact sequence |
| `parser/scan.l`, the whole scanner: whitespace and nested comments, `{quotecontinue}` (string continuation across newlines and `--` comments), `xq`/`xe`/`xus`/`xb`/`xh`/`xd`/`xui`/`xdolq` states with every escape rule (`\x`, octal, `\u`/`\U` with surrogate pairs, `unescape_single_char`) and the `pg_verifymbstr` check, `N''` as `NCHAR`, `{identifier}` with `downcase_identifier` (ASCII only) and `truncate_identifier` (NOTICE), `{operator}` trimming and the `TYPECAST`, `DOT_DOT`, `COLON_EQUALS`, `EQUALS_GREATER`, `LESS_EQUALS`, `GREATER_EQUALS`, `NOT_EQUALS` tokens, `{param}`/`{param_junk}`, `{other}`, `scanner_yyerror` messages ("at or near" the token, "at end of input"); `parser.c` `base_yylex` for `UIDENT`/`USCONST` with `UESCAPE` (`check_uescapechar`, `str_udeescape`). Lexical errors are raised when the parser reaches the failing token, as with flex, so an earlier syntax error wins | `scan.rs` | done; bit-string constants (`B''`, `X''`) are scanned but rejected, since there is no `bit` type yet |
| `parser/scan.l`: numeric literal rules (`decinteger`, `hexinteger`, `octinteger`, `bininteger`, `numeric`, `real`, fail and junk rules, `process_integer_literal`); `parse_node.c` `make_const` for oversize integers | `scan.rs` (`scan_number`), `analyze.rs` (`bind_literal`) | done; the parser also accepts generic prefix operators (`~x`) |
| `utils/adt/varlena.c`: `text_overlay`, `text_substring`'s length rules, `text_to_array` / `text_to_table` (`split_text`), `text_format` (`format()` with positions, widths, `*` widths, `%I`/`%L`, and VARIADIC), `text_starts_with` (`^@`), `textoctetlen`, `to_hex`/`to_bin`/`to_oct`, `unistr`, `replace_text_regexp` and its replacement escapes; `oracle_compat.c` `translate`, `chr`; `misc.c` `parse_ident` | `adt/varlena.rs`, `adt/regexp.rs` | done |
| `utils/adt/formatting.c`, number half: `parse_format` (NUM keywords, quoted literals), `NUMDesc_prepare` with its errors, `NUM_processor`, `NUM_numpart_to_char`, `NUM_numpart_from_char`, `NUM_eat_non_data_chars`, `int_to_roman`, `roman_to_int`, `get_th`, `numeric_to_char`, `int4_to_char`, `int8_to_char`, `float4_to_char`, `float8_to_char`, `numeric_to_number`; `numeric.c` `numeric_out_sci` | `adt/formatting.rs` | done; the C locale's symbols (as the server's LC_NUMERIC/LC_MONETARY are C); the date/time half of formatting.c is still the older code in `datetime_ops.rs` |
| `utils/adt/like.c`, `like_match.c`: `MatchText`, `do_like_escape` (`LIKE ... ESCAPE`) | `adt/like.rs` | done; ILIKE lowercases both sides first, as in multibyte databases |
| `utils/adt/regexp.c`: `parse_re_flags`, `setup_regexp_matches`, `regexp_replace` (all forms), `regexp_count`, `regexp_instr`, `regexp_like`, `regexp_match`, `regexp_matches`, `regexp_split_to_table`/`_array`, `regexp_substr`, `substring(... FROM pattern)`, `similar_escape_internal` (`SIMILAR TO` and `substring(... SIMILAR ...)`) | `adt/regexp.rs` | done |
| `regex/regc_lex.c` (the whole lexer: `***` directors, embedded options, escapes, brackets, bounds, expanded mode) and the checking parts of `regcomp.c` (`parse`, `parseqatom`, `scannum`, `brackpart`) | `adt/regexp.rs`, which translates the checked pattern for the `regex` crate | done for syntax and error messages; the matching engine itself (`regcomp.c` NFA building, `regexec.c`, `rege_dfa.c`) is not ported, see the deviations below |
| `parser/gram.y`: `substr_list`, `position_list`, `overlay_list`, `trim_list`, `NORMALIZE`, `IS [NOT] [form] NORMALIZED`, `LIKE/ILIKE ... ESCAPE`, `SIMILAR TO ... ESCAPE`, `VARIADIC` arguments | `parser.rs` | done; they produce the same calls gram.y does |
| `optimizer/util/clauses.c` `evaluate_function`: an immutable SQL function of constants runs as a function, so its errors carry `CONTEXT: SQL function "..." statement 1` | `analyze.rs` (`BExpr::Context`) | done (at execution, not plan, time) |
| `utils/adt/int.c`, `int8.c`, `float.c`, the rest of `numeric.c`, the older text functions in `funcs.rs`, `datetime.c`, `timestamp.c`, `arrayfuncs.c` | existing Rust code, to be checked against the C | later |
| `include/nodes/primnodes.h` (the expression nodes: Const, FuncExpr, OpExpr, DistinctExpr, NullIfExpr, ScalarArrayOpExpr, BoolExpr, RelabelType, CoerceViaIO, ArrayCoerceExpr, CollateExpr, CaseExpr, CaseTestExpr, ArrayExpr, CoalesceExpr, MinMaxExpr, SQLValueFunction, NullTest, BooleanTest) and `nodeFuncs.c` `exprType`, `exprTypmod`, `exprIsLengthCoercion`, `applyRelabelType` | `nodes.rs` | done for these nodes |
| `parser/parse_expr.c` `transformExpr` (constants, casts, operators, AND/OR/NOT with the grammar's flattening, IS [NOT] NULL/TRUE/..., IS DISTINCT FROM, BETWEEN, IN lists as `= ANY (ARRAY[...])`, LIKE, CASE, COALESCE/GREATEST/LEAST/NULLIF, SQL value functions, ARRAY[], COLLATE, function calls), `parse_node.c` `make_const`, `parse_oper.c` `make_op`/`make_scalar_array_op`, `parse_func.c` `ParseFuncOrColumn`/`make_fn_arguments` (with variadic arrays), the node builders of `parse_coerce.c` (`coerce_to_target_type`, `coerce_type`, `coerce_type_typmod`, `build_coercion_expression`, `find_typmod_coercion_function`, `hide_coercion_node`, `coerce_to_boolean`, `coerce_to_common_type`), `catalog/heap.c` `cookDefault`; `transformColumnRef` (Var), `transformParamRef` and the variable-parameter coercion hook (Param), `transformSubLink` (EXISTS, EXPR, ARRAY, IN / `= ANY` / `<> ALL`), `transformContainerSubscripts`, `transformCollateClause`, `make_row_comparison_op` / `make_row_distinct_op` and RowExpr | `parse_expr.rs` | done: every query expression goes through this transform (a `Transformer` over the binder's `ParseState`); aggregates are still built by the binder and come back as `Node::Bound` |
| `executor/execExpr.c` `ExecInitExpr` (the step of building executable expressions from the parse-analysis tree): OpExpr through the operator's implementation function, FuncExpr through pg_cast, SQL-function inlining (`inline_function`, `evaluate_function`'s error context) or fmgr, the coercion nodes, CaseExpr/CaseTestExpr, ScalarArrayOpExpr, SubLink, SubscriptingRef, RowExpr, RowCompareExpr | `analyze.rs` (`exec_node`) | done |
| `parser/parse_clause.c` `transformFromClauseItem` for joins (`transformJoinUsingClause`, the merged USING columns, NATURAL), `transformDistinctOnClause`, `addTargetToSortList` (ORDER BY USING); `parse_cte.c` / `analyze.c` for WITH (`transformWithClause`, `checkWellFormedRecursion`, the recursive term's type check); `executor/nodeRecursiveunion.c`, `nodeWorktablescan.c`; `commands/createas.c` (CREATE TABLE AS, SELECT INTO); `access/transam/xact.c` AND CHAIN; `utils/adt/rowtypes.c` `record_out` | `analyze.rs`, `exec.rs`, `engine.rs`, `types.rs` | done; WITH queries are evaluated once per reference (no CTE materialization), data-modifying WITH and SEARCH/CYCLE are not implemented |
| `utils/adt/ruleutils.c`: `pg_get_expr`, `deparse_expression_pretty`, `get_rule_expr` for the nodes above, `get_rule_expr_paren`, `isSimpleNode`, `appendContextKeyword`, `get_oper_expr`, `get_func_expr`, `get_func_sql_syntax`, `get_coercion_expr`, `get_const_expr`, `simple_quote_literal`, `generate_function_name`, `generate_operator_name`, `quote_identifier` | `ruleutils.rs`, `pgcat::quote_identifier` | done for expressions; `pg_get_indexdef`, `pg_get_constraintdef` and `pg_get_viewdef` are still small hand-written versions in `syscat.rs` |
| `include/parser/kwlist.h` | `pgcat/kwlist.rs` (generated by `tools/gen_kwlist.py`) | done; drives `quote_identifier` |
| `parser/gram.y`: `b_expr` for column `DEFAULT` (so `DEFAULT 1 NOT NULL` is a default plus a constraint), `NOT_LA`, the `COERCE_SQL_SYNTAX` marking of grammar-built calls | `parser.rs`, `ast.rs` | done |
| `executor/nodeAgg.c`: `initialize_aggregate`, `advance_transition_function` (strict transition functions, `noTransValue`, NULL states), `finalize_aggregate`, `process_ordered_aggregate_*` (sorted and DISTINCT inputs); the transition and final functions of the plain aggregates: `int8inc*`, `int2/int4_sum`, the `*larger`/`*smaller` and bitwise functions, `float4pl`/`float8pl`, `booland`/`boolor_statefunc`, `float8_accum`/`float8_regr_accum` and their finals (float8[] states), `int2/int4_avg_accum` and `int8_avg` (int8[] states), numeric.c's `NumericAggState` and `Int128AggState` functions with `numeric_avg`, `numeric_sum`, `numeric_poly_*` and the variance/stddev finals, timestamp.c's interval average and sum, `array_agg_transfn`/`finalfn`, `string_agg_transfn`/`finalfn`, `any_value_transfn`; `planner.c` `adjust_group_pathkeys_for_groupagg` (the input sort that presorts ordered and DISTINCT aggregates, which decides the order the other aggregates see) | `node_agg.rs`, `exec.rs` (`exec_agg`) | done for every plain aggregate over the types rustyelephant has; not ported: moving-aggregate, combine and serialization functions, ordered-set and hypothetical-set aggregates (WITHIN GROUP), and the aggregates over money, bit, inet, json/jsonb, xml, ranges and bytea |
| `parser/gram.y` token locations (`@n`) and `parser/parse_node.c` `parser_errposition`, `nodeFuncs.c` `exprLocation` (leftmost location of a raw tree); the error positions of `parse_expr.c`, `parse_coerce.c` (`coerce_type` on an unknown Const reports at the constant, `coerce_to_boolean`, `select_common_type` at the conflicting input, `transformAssignedExpr`), `parse_oper.c`/`parse_func.c`, `parse_relation.c` (`parserOpenTable`), `parse_agg.c` (nested aggregates), `parse_clause.c`, `analyze.c` `transformSetOperationTree`, `parse_type.c` `typenameType`, `indexcmds.c` `ComputeIndexAttrs`; `transformAExprIn`'s fallback to `=` / `OR` when the list has no common type | `ast.rs` (`Loc`, `Expr::location`), `parser.rs`, `analyze.rs` (`errpos`, `select_common_type_at`, `assign_errpos`) | done: every compat suite now matches PostgreSQL's error cursors byte for byte |
| `commands/copy.c` (DoCopy, ProcessCopyOptions with every option check, CopyGetAttnums), `copyfromparse.c` (CopyReadLineText with newline styles and the end-of-copy marker, CopyReadAttributesText / CopyReadAttributesCSV, header lines and HEADER MATCH, NextCopyFrom with FORCE_NOT_NULL / FORCE_NULL, DEFAULT and ON_ERROR), `copyfrom.c` (CopyFrom: defaults, WHERE, constraints, multi-insert buffering of index errors, CopyFromErrorCallback, ON_ERROR notices), `copyto.c` (CopyAttributeOutText / CopyAttributeOutCSV, headers, FORCE_QUOTE), files and programs; gram.y CopyStmt with both option syntaxes; the COPY sub-protocol through pgwire | `copy.rs`, `engine.rs` (`copy_from`, COPY in `execute_inner`, `copy_in_*`), `parser.rs`, server `CopyHandler` | done for text and CSV; BINARY and JSON formats are not yet |
| `utils/adt/ri_triggers.c` (RI_FKey_check, the NO ACTION / RESTRICT checks with ri_Check_Pk_Match, cascaded DELETE and UPDATE, SET NULL / SET DEFAULT with column lists, RI_Initial_Check, ri_ReportViolation and the SPI query text in error contexts), `commands/trigger.c` deferred trigger state (SET CONSTRAINTS, COMMIT-time firing, savepoints), `executor/execMain.c` ExecConstraints / ExecRelCheck, `catalog/heap.c` AddRelationNewConstraints and `ChooseConstraintName`/`makeObjectName`, `commands/tablecmds.c` ATAddCheckNNConstraint / ATAddForeignKeyConstraint (transformFkeyGetPrimaryKey, transformFkeyCheckAttrs, type checks), ATExecValidateConstraint, dependency errors and CASCADE of DROP TABLE / COLUMN / CONSTRAINT and TRUNCATE; gram.y ConstraintElem / ColConstraintElem / key_actions / ConstraintAttributeSpec with processCASbits, parse_utilcmd.c transformConstraintAttrs; ruleutils.c pg_get_constraintdef for CHECK and FOREIGN KEY; the information_schema constraint views | `ri.rs`, `engine.rs` (`add_check`, `add_fkey`, `resolve_fkey`, `alter_table`), `parser.rs`, `syscat.rs` | done |
| `commands/sequence.c` (DefineSequence, AlterSequence, ResetSequence, `init_params` with every check, `nextval_internal` with its SEQ_LOG_VALS logging, SetSequence, currval/lastval and the session's SeqTable, process_owned_by), `parse_utilcmd.c` transformColumnDefinition's serial and identity handling (generateSerialSequence, the NULL / DEFAULT / identity conflicts), `tablecmds.c` ATExecAddIdentity / ATExecSetIdentity / ATExecDropIdentity, `rewriteHandler.c` rewriteTargetListIU's GENERATED ALWAYS and OVERRIDING rules, `dependency.c`'s errors for sequences in defaults, `ChooseRelationName`; gram.y CreateSeqStmt, AlterSeqStmt, SeqOptElem, NumericOnly, `GENERATED ... AS IDENTITY`, `alter_identity_column_option_list`, `OVERRIDING ... VALUE`, `RESTART IDENTITY` | `sequence.rs`, `engine.rs` (`column_from_def`, `insert`, `update`, `alter_table`), `parser.rs`, `syscat.rs`, storage (`seq_update`, the `SeqSet` WAL record) | done; CACHE hands out one value at a time |
| `commands/comment.c` (CommentObject, CreateComments: empty comments removed), `commands/prepare.c` (PrepareQuery, ExecuteQuery with EvaluateParams, DeallocateQuery), `commands/portalcmds.c` and `tcop/pquery.c` PortalRunFetch (DECLARE CURSOR, FETCH / MOVE in every direction, CLOSE, WITH HOLD across COMMIT), `utils/time/snapmgr.c` ExportSnapshot / ImportSnapshot, `utils/misc/guc_funcs.c` set_config_by_name, `utils/adt/acl.c` acldefault, `arrayfuncs.c` array_remove, the implicit LATERAL of functions in FROM (`parse_clause.c`), `ruleutils.c`'s qualification of relations not on the search path, `catalog/namespace.c` fetch_search_path (current_schemas); gram.y CommentStmt, PrepareStmt, ExecuteStmt, DeclareCursorStmt, FetchStmt, ClosePortalStmt, LockStmt, `SET TRANSACTION SNAPSHOT` | `engine.rs` (`comment_on`, `Cursor`, PREPARE / EXECUTE), `parser.rs`, `analyze.rs`, `syscat.rs`, storage (`import_snapshot`) | done; cursors materialize their result at DECLARE |
| `utils/adt/bytea.c` (byteain, byteaout and bytea_output, bytea_substring, bytea_overlay, byteapos, get/set_byte, get/set_bit, bit_count, bytea_reverse, the int2/4/8 casts, bytea_string_agg, bytea_larger/smaller, byteacmp), `utils/adt/encode.c` (hex, base64, base64url, base32hex and escape encode/decode, with their errors), `oracle_compat.c` dobyteatrim, `like.c` / `like_match.c` SB_MatchText and SB_do_like_escape (the matcher is now generic over characters and bytes), `mbutils.c` pg_convert / convert_from / convert_to / length_in_encoding for UTF8, LATIN1 and SQL_ASCII with report_invalid_encoding / report_untranslatable_char, `cryptohashfuncs.c` md5 and sha224..sha512, crc32 / crc32c; `tcop/postgres.c` exec_execute_message's implicit transaction block, which ends at Sync (finish_xact_command), and the discard-until-Sync rule after an error | `adt/bytea.rs`, `adt/like.rs`, `types.rs`, `storage/codec.rs`, `node_agg.rs`, `fmgr.rs`, `engine.rs` (`begin_pipeline`, `sync`), the server's `on_sync` | done, except TOAST-sized values and the uuid casts |
| `commands/view.c` (DefineView, checkViewColumns, the CHECK OPTION), `rewrite/rewriteHandler.c` view expansion (with the infinite-recursion error), `catalog/dependency.c` findDependentObjects / reportDependentObjects for views (depth-first DETAIL lines, CASCADE notices), `tablecmds.c` ATExecAlterColumnType's "used by a view or rule"; `utils/adt/ruleutils.c` pg_get_viewdef / pg_get_ruledef: make_ruledef, get_query_def, get_select_query_def, get_basic_select_query, get_target_list, get_from_clause / get_from_clause_item with get_rte_alias and set_relation_column_names' alias rules, get_setop_query, get_rule_sortgroupclause, get_rule_orderby, get_rule_windowclause / get_rule_windowspec / get_window_frame_options, get_sublink_expr, get_variable's varprefix rule; `parse_target.c` resolveTargetListUnknowns; `parse_expr.c` transformSubLink for `op ANY/ALL (subquery)`; `planner.c` generate_recursion_path's hashability check; gram.y ViewStmt, `DROP VIEW`, `ALTER VIEW`, `COMMENT ON VIEW` | `views.rs`, `viewdef.rs` (the analyzed query that get_query_def walks), `ruleutils.rs` (`deparse_query`), `analyze.rs` (view expansion), `engine.rs`, `parser.rs`, `syscat.rs` | done for reading; DML through views is not ported yet |
| `executor/nodeWindowAgg.c` (partitions, peer groups, frame head/tail for ROWS, RANGE and GROUPS with offsets and the null rules of RANGE, EXCLUDE, aggregates over the frame restarted only when the frame head moves, offset checks, RESPECT/IGNORE NULLS seeks), `utils/adt/windowfuncs.c` (row_number, rank, dense_rank, percent_rank, cume_dist, ntile, lag/lead, first/last/nth_value), the btree `in_range` functions of int.c, int8.c, float.c, numeric.c, date.c and timestamp.c; `parser/parse_func.c` / `parse_agg.c` `transformWindowFuncCall`, `parse_clause.c` `transformWindowDefinitions` and `transformFrameOffset` (in_range candidate selection); gram.y `over_clause`, `window_specification`, `opt_frame_clause`, `null_treatment`, `window_clause`; `planner.c` `select_active_windows` (window processing order) | `node_window.rs`, `parse_expr.rs` (`transform_window_call`), `analyze.rs` (`exec_window_func`, `transform_window_definitions`, `window_agg_plan`), `parser.rs` | done; tied rows are sorted stably (PostgreSQL's tuplesort is not stable) |
| `parser/parse_agg.c`: `transformAggregateCall` (Aggref nodes built in parse_expr, with their arguments, ORDER BY and FILTER analyzed below the aggregation), `check_agg_arguments` (nested aggregates, agglevelsup: an aggregate whose columns all belong to an outer query is that query's aggregate and turns it into an aggregated query), the ParseExprKind errors (WHERE, GROUP BY, FILTER, UPDATE, RETURNING, VALUES, DEFAULT, ...), `check_ungrouped_columns` for outer references ("subquery uses ungrouped column"); ruleutils `get_agg_expr` | `parse_expr.rs` (`transform_aggregate`), `analyze.rs` (`exec_aggref`, `begin_aggregate`, `outer_aggregate`) | done |
| `utils/adt/varbit.c`: `bit_in`/`varbit_in`/`varbit_out`, `bit()`/`varbit()` length coercions, `bit_cmp` and the comparison operators, `bitcat`, `bit_and`/`bit_or`/`bitxor`/`bitnot`, `bitshiftleft`/`bitshiftright`, `bitsubstring`, `bit_overlay`, `bitposition`, `bitgetbit`/`bitsetbit`, `bitlength`/`bitoctetlength`/`bit_bit_count`, `bitfromint4/8`/`bittoint4/8`, `varbit_send`; the bit_and/bit_or/bit_xor aggregates; `parse_node.c` `make_const` for BCONST/XCONST; gram.y `Bit`/`ConstBit` | `adt/varbit.rs` | done |
| `parser/gram.y` expressions: the precedence table (`%left`/`%right`/`%nonassoc` from UNION down to `.`), with nonassociative comparison, IS DISTINCT FROM, BETWEEN and LIKE/ILIKE/SIMILAR (while the postfix IS NULL / IS TRUE / ISNULL and IN (...) forms chain, as in the LALR tables), generic `Op` at one level (so `~~` binds tighter than LIKE), prefix `qual_Op` only for the generic Op token, `doNegate`, `BETWEEN [A]SYMMETRIC`, `subquery_Op sub_type '('`, `opt_indirection` only after a columnref, PARAM or parenthesized expression, columnref as ColId (col_name keywords included) and type_func_name keywords only as function names | `parser.rs` (`expr_prec`, `infix_info`, `unary`) | done; checked through ruleutils (`grammar.sql`) |
| `parser/gram.y` statements: `target_el` with `BareColLabel` (kwlist.h BARE_LABEL), `TABLE relation`, `sortby` with `USING <`/`>` and `NULLS_LA`, `VALUES` list lengths, empty `OptTableElementList`, the `create_as_target` column list, `into_clause`, `NATURAL` joins, `VariableResetStmt` and `SET ... TO DEFAULT`, DML target relation locations | `parser.rs`, `engine.rs` | done for these; the parser is still hand-written, so other statements follow gram.y only as far as `statements.sql` checks |

### How resolution is wired in

- **Operators.** The binder hands the operand types to `oper()` /
  `left_oper()`. Errors ("operator does not exist", "is not unique", with
  PostgreSQL's DETAIL and HINT) come from the port. The chosen operator's
  declared types decide the coercions, and its implementation function
  (`oprcode`, by `prosrc`) picks the executor node: comparison, arithmetic,
  date/time arithmetic, text or array concatenation, LIKE or regex. An
  operator PostgreSQL has but rustyelephant cannot execute reports
  `0A000 operator ... is not implemented yet` and names the C function.
- **Functions.** Every call goes through `func_get_detail()`. "Does not
  exist" and "is not unique" errors come from the port, with the real
  catalog behind them. `typename(x)` calls that PostgreSQL treats as casts
  become casts, and so do cast functions called by name (`float8(int4)` is
  `i4tod`). Found functions are built by the existing hand-written code. The
  binder then builds the call from the pg_proc row: an internal-language
  function is looked up by `prosrc` in `fmgr.rs`, with its arguments
  coerced to the declared types (defaults appended from `proargdefaults`);
  a SQL-language function's body is parsed and inlined with the arguments
  substituted for `$n`.
- **Aggregates and set-returning functions** resolve the same way; the
  argument and result types come from the chosen pg_proc row. A function PostgreSQL has but
  rustyelephant does not implement reports `0A000 ... is not implemented
  yet` with the C function that implements it.
- **Known deviations.** `numeric.c`'s `mul_var` and inexact `div_var` skip
  digits beyond a few guard digits; the port computes exactly and then
  rounds, which can differ only when a carry would have crossed the guard
  digits. A bare `bpchar` (no length) operand compares as text. Inlined
  SQL-language functions evaluate an argument once per use in the body
  (PostgreSQL declines to inline when that would repeat a volatile
  argument). Named arguments (`make_interval(days => 3)`) are not parsed.
  Errors inside an inlined SQL function body or a column default report no
  cursor (PostgreSQL reports these from the function's own text). An
  identifier-truncation NOTICE from the scanner is lost when the first
  statement of the query string fails, and in the extended protocol.
  Regular expressions run on the `regex` crate until the Spencer engine in
  `src/backend/regex` is ported: it finds the leftmost-first match where
  PostgreSQL prefers the longest match at the leftmost position
  (`regexp_replace('ab', 'a|ab', 'X')` gives `Xb`, PostgreSQL `X`), and
  back references, lookahead/lookbehind constraints and basic regular
  expressions (flag `b`) report "not implemented yet". Character classes
  use Unicode properties. `normalize()`, `is_normalized()` and `casefold()`
  parse but are not implemented (they need the Unicode normalization
  tables).

## Order and why

1. ~~Operator and function resolution~~ (done).
2. ~~Built-in function dispatch keyed by `prosrc`~~ (done).
3. **`utils/adt` types and functions**, checked against the C code.
4. ~~**`ruleutils.c`** for expressions~~ (done, on parse-analysis trees for column defaults), ~~**`nodeAgg.c`**~~ (done), ~~AST locations and error cursors~~ (done), ~~the scanner~~ (done), ~~the expression grammar~~ (done), the remaining statement grammar as statements are added, ~~the binder rebuilt on `parse_expr.rs`'s trees~~ (done), ~~WITH, NATURAL joins, DISTINCT ON, CREATE TABLE AS, row constructors, AND CHAIN~~ (done).
