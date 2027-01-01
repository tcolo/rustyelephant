# Results of PostgreSQL's own tests

PostgreSQL 19.0's regression and isolation tests against rustyelephant, 1 January 2027.

| Suite | Files identical | Passed | Share |
|---|---:|---:|---:|
| Regression (SQL) | 61 of 243 | 50,091 of 54,961 statements | 91.1% |
| Isolation (concurrent sessions) | 93 of 139 | 1,402 of 1,751 interleavings | 80.1% |

A statement passes only if its whole output is byte for byte PostgreSQL's, messages and plans included. One different statement is enough for a file not to be identical.

148 more statements return the right rows in another order, which SQL allows; they count as not passed.

This file is written by `tests/pg_regress/results.py` from the two `baseline.json`. [README.md](README.md) says how to run the tests.

## How far the regression files are

| Statements passed | Files |
|---|---:|
| identical | 61 |
| 95% and more | 60 |
| 90% to 95% | 38 |
| 75% to 90% | 43 |
| 50% to 75% | 22 |
| less than 50% | 19 |

## Where most is missing: regression files

| Test | Not passed | Statements | Share | Most frequent error |
|---|---:|---:|---:|---|
| stats_import | 266 | 135 / 401 | 33.7% | `function pg_restore_extended_stats(unknown, unknown, unknown, unknown, unknown, unknown, unknown, un...` |
| foreign_key | 186 | 1,540 / 1,726 | 89.2% | `foreign keys whose columns need a cast of CREATE CAST are not implemented yet` |
| join | 177 | 905 / 1,082 | 83.6% | `column "xN" does not exist` |
| tablespace | 177 | 85 / 262 | 32.4% | `tablespace "regress_tblspace" does not exist` |
| privileges | 162 | 1,320 / 1,482 | 89.1% | `function lo_open(oid, integer) is not implemented yet` |
| event_trigger | 135 | 97 / 232 | 41.8% | `CREATE EVENT is not implemented yet` |
| alter_table | 110 | 1,740 / 1,850 | 94.1% | `only RENAME TO, SET (...), RESET (...) and ATTACH PARTITION of ALTER INDEX are implemented yet` |
| create_am | 101 | 42 / 143 | 29.4% | `ALTER TABLE ... SET is not implemented yet` |
| stats_rewrite | 96 | 73 / 169 | 43.2% | `syntax error at or near "'test'"` |
| pg_dependencies | 93 | 0 / 93 | 0.0% | `input of values of type pg_dependencies is not implemented yet` |
| window | 93 | 366 / 459 | 79.7% | `RANGE with offset PRECEDING/FOLLOWING is not supported for these types` |
| largeobject | 93 | 58 / 151 | 38.4% | `function lo_open(oid, integer) is not implemented yet` |
| rowtypes_alter | 92 | 405 / 497 | 81.5% | `cached plan must not change result type` |
| misc_functions | 90 | 72 / 162 | 44.4% | `function test_canonicalize_path(unknown) does not exist` |
| portals | 82 | 272 / 354 | 76.8% | `syntax error at or near "OF"` |
| pg_ndistinct | 75 | 0 / 75 | 0.0% | `input of values of type pg_ndistinct is not implemented yet` |
| regex | 71 | 33 / 104 | 31.7% | `invalid regular expression: lookahead and lookbehind constraints are not implemented yet` |
| stats | 71 | 436 / 507 | 86.0% | `syntax error at or near ":"` |
| create_view | 70 | 276 / 346 | 79.8% | `relation "ttNv" does not exist` |
| updatable_views | 64 | 1,140 / 1,204 | 94.7% | `MERGE into a view with INSTEAD OF triggers is not implemented yet` |

## Where most is missing: isolation tests

| Test | Not passed | Interleavings | Share | Most frequent error |
|---|---:|---:|---:|---|
| reindex-concurrently-toast | 60 | 0 / 60 | 0.0% | `setup failed: ERROR:  syntax error at or near "-"` |
| eval-plan-qual-trigger | 39 | 0 / 39 | 0.0% | `duplicate key value violates unique constraint "trigtest_pkey"` |
| stats | 36 | 20 / 56 | 35.7% | `syntax error at or near "'a'"` |
| eval-plan-qual | 21 | 35 / 56 | 62.5% | `tuple to be updated was already modified by an operation triggered by the current command` |
| detach-partition-concurrently-4 | 16 | 4 / 20 | 20.0% | `canceling statement due to user request` |
| ddl-dependency-locking | 15 | 2 / 17 | 11.8% | `cannot drop schema testschema because other objects depend on it` |
| detach-partition-concurrently-1 | 13 | 0 / 13 | 0.0% | stopped: timeout |
| partition-key-update-1 | 13 | 0 / 13 | 0.0% | `setup failed: ERROR:  there is no unique constraint matching given keys for referenced table "foo_range_parted1"` |
| detach-partition-concurrently-3 | 11 | 8 / 19 | 42.1% | `canceling statement due to user request` |
| type-ddl-locking | 11 | 0 / 11 | 0.0% | `type "testdom" does not exist` |
| inherit-temp | 9 | 0 / 9 | 0.0% | different output |
| merge-update | 9 | 8 / 17 | 47.1% | `EXPLAIN ANALYZE is only implemented for queries` |
| propagate-lock-delete | 8 | 0 / 8 | 0.0% | `setup failed: ERROR:  there is no unique constraint matching given keys for referenced table "parent"` |
| rowtypes-alter | 7 | 0 / 7 | 0.0% | different output |
| intra-grant-inplace | 6 | 4 / 10 | 40.0% | stopped: timeout |
| tablespace-dependency-locking | 6 | 0 / 6 | 0.0% | `setup failed: ERROR:  CREATE TABLESPACE is not implemented yet` |
| insert-conflict-specconflict | 5 | 0 / 5 | 0.0% | stopped: timeout |
| reindex-concurrently | 5 | 1 / 6 | 16.7% | different output |
| horizons | 5 | 0 / 5 | 0.0% | different output |
| sequence-ddl | 4 | 1 / 5 | 20.0% | `nextval: reached maximum value of sequence "seqN" (N)` |

## Most frequent reasons in the regression files

2,035 statements fail without an error, with different output (often a plan of EXPLAIN or a different message). 417 only follow an earlier error in their transaction. The errors of the others:

| Statements | Files | Error |
|---:|---:|---|
| 98 | 2 | `input of values of type pg_dependencies is not implemented yet` |
| 82 | 2 | `input of values of type pg_ndistinct is not implemented yet` |
| 53 | 1 | `function pg_restore_extended_stats(unknown, unknown, unknown, unknown, unknown, unknown, unknown, un...` |
| 40 | 3 | `syntax error at or near "OF"` |
| 36 | 1 | `invalid regular expression: lookahead and lookbehind constraints are not implemented yet` |
| 33 | 2 | `function lo_open(oid, integer) is not implemented yet` |
| 32 | 6 | `syntax error at or near ":"` |
| 29 | 4 | `COPY FORMAT JSON is not implemented yet` |
| 29 | 3 | `CREATE EVENT is not implemented yet` |
| 25 | 2 | `invalid regular expression: back references are not implemented yet` |
| 24 | 1 | `function test_enc_conversion(bytea, text, text, boolean) does not exist` |
| 22 | 1 | `function test_canonicalize_path(unknown) does not exist` |
| 21 | 1 | `function has_largeobject_privilege(oid, text) is not implemented yet` |
| 21 | 1 | `type xml is not implemented yet` |
| 21 | 2 | `tablespace "regress_tblspace" does not exist` |
| 20 | 11 | `LANGUAGE c is not implemented yet` |
| 20 | 3 | `ALTER TABLE ... SET is not implemented yet` |
| 19 | 5 | `only RENAME TO, SET (...), RESET (...) and ATTACH PARTITION of ALTER INDEX are implemented yet` |
| 19 | 2 | `CREATE COLLATION is not implemented yet` |
| 19 | 1 | `subscription "regress_testsubN" does not exist` |
| 18 | 3 | `DROP EVENT is not implemented yet` |
| 17 | 8 | `could not access file "/nonexistent/regress.so": No such file or directory` |
| 17 | 1 | `syntax error at or near ":="` |
| 17 | 1 | `syntax error at or near "TABLESPACE"` |
| 16 | 1 | `syntax error at or near "OVERLAPS"` |
| 16 | 5 | `EXPLAIN ANALYZE is only implemented for queries` |
| 15 | 1 | `relation "virtual_gen_stats" does not exist` |
| 14 | 1 | `function binary_coercible(oid, oid) does not exist` |
| 14 | 1 | `function pg_clear_extended_stats(text, text, text, text, boolean) is not implemented yet` |
| 14 | 2 | `privileges on large objects are not implemented yet` |
| 14 | 1 | `syntax error at or near "SYSTEM"` |
| 12 | 2 | `ALTER CONVERSION is not implemented yet` |
| 11 | 2 | `a literal of this type cannot be transformed yet` |
| 11 | 3 | `syntax error at or near "EXECUTE"` |
| 11 | 2 | `function lo_unlink(oid) is not implemented yet` |
| 11 | 2 | `function lo_create(oid) is not implemented yet` |
| 11 | 2 | `ALTER EVENT is not implemented yet` |
| 10 | 2 | `type "internal" does not exist` |
| 10 | 1 | `function pg_restore_extended_stats(unknown, unknown, unknown, unknown, unknown, unknown, unknown, unknown, unknown, boolean) is not implemented yet` |
| 10 | 1 | `function pg_restore_extended_stats(unknown, unknown, unknown, unknown, unknown, unknown, unknown, un...` |

## All regression files

| Test | Identical | Statements | Share | Most frequent error |
|---|---|---:|---:|---|
| test_setup | no | 77 / 82 | 93.9% | `could not access file "/nonexistent/regress.so": No such file or directory` |
| boolean | no | 98 / 99 | 99.0% | `invalid input syntax for type boolean: "of"` |
| char | no | 27 / 32 | 84.4% | different output |
| name | yes | 40 / 40 | 100.0% |  |
| varchar | yes | 22 / 22 | 100.0% |  |
| text | yes | 74 / 74 | 100.0% |  |
| int2 | yes | 76 / 76 | 100.0% |  |
| int4 | yes | 101 / 101 | 100.0% |  |
| int8 | no | 173 / 174 | 99.4% | different output |
| oid | no | 34 / 37 | 91.9% | `invalid input syntax for type oid: "N"` |
| float4 | yes | 100 / 100 | 100.0% |  |
| float8 | no | 182 / 184 | 98.9% | `input is out of range` |
| bit | yes | 133 / 133 | 100.0% |  |
| numeric | no | 1,044 / 1,061 | 98.4% | different output |
| txid | yes | 47 / 47 | 100.0% |  |
| uuid | yes | 75 / 75 | 100.0% |  |
| enum | yes | 173 / 173 | 100.0% |  |
| money | yes | 113 / 113 | 100.0% |  |
| rangetypes | no | 426 / 428 | 99.5% | `operator text ~>=~ text is not implemented yet` |
| pg_lsn | yes | 31 / 31 | 100.0% |  |
| regproc | no | 91 / 138 | 65.9% | `a literal of this type cannot be transformed yet` |
| strings | no | 565 / 580 | 97.4% | `invalid regular expression: back references are not implemented yet` |
| md5 | yes | 14 / 14 | 100.0% |  |
| numerology | yes | 89 / 89 | 100.0% |  |
| point | yes | 43 / 43 | 100.0% |  |
| lseg | yes | 16 / 16 | 100.0% |  |
| line | yes | 35 / 35 | 100.0% |  |
| box | no | 97 / 101 | 96.0% | different output |
| path | yes | 23 / 23 | 100.0% |  |
| polygon | yes | 62 / 62 | 100.0% |  |
| circle | yes | 22 / 22 | 100.0% |  |
| date | no | 269 / 271 | 99.3% | `date out of range` |
| time | yes | 44 / 44 | 100.0% |  |
| timetz | yes | 57 / 57 | 100.0% |  |
| timestamp | no | 159 / 177 | 89.8% | `timestamp out of range` |
| timestamptz | no | 368 / 406 | 90.6% | `unit "timezone" not supported for type timestamp without time zone` |
| interval | no | 425 / 446 | 95.3% | `interval out of range` |
| inet | no | 114 / 116 | 98.3% | different output |
| macaddr | yes | 35 / 35 | 100.0% |  |
| macaddr8 | yes | 71 / 71 | 100.0% |  |
| multirangetypes | no | 642 / 643 | 99.8% | different output |
| geometry | no | 161 / 162 | 99.4% | different output |
| horology | no | 374 / 399 | 93.7% | `syntax error at or near "OVERLAPS"` |
| tstypes | no | 237 / 238 | 99.6% | `type cstring is not implemented yet` |
| regex | no | 33 / 104 | 31.7% | `invalid regular expression: lookahead and lookbehind constraints are not implemented yet` |
| type_sanity | no | 52 / 71 | 73.2% | `type "cstring" does not exist` |
| opr_sanity | no | 93 / 133 | 69.9% | `function binary_coercible(oid, oid) does not exist` |
| misc_sanity | no | 3 / 5 | 60.0% | different output |
| comments | yes | 7 / 7 | 100.0% |  |
| expressions | no | 73 / 81 | 90.1% | `the definition of view "bpchar_view" cannot be stored` |
| unicode | no | 3 / 3 | 100.0% | different output |
| xid | yes | 84 / 84 | 100.0% |  |
| mvcc | yes | 11 / 11 | 100.0% |  |
| database | no | 14 / 27 | 51.9% | `this form of ALTER DATABASE is not implemented yet` |
| stats_import | no | 135 / 401 | 33.7% | `function pg_restore_extended_stats(unknown, unknown, unknown, unknown, unknown, unknown, unknown, un...` |
| pg_ndistinct | no | 0 / 75 | 0.0% | `input of values of type pg_ndistinct is not implemented yet` |
| pg_dependencies | no | 0 / 93 | 0.0% | `input of values of type pg_dependencies is not implemented yet` |
| oid8 | yes | 49 / 49 | 100.0% |  |
| encoding | no | 3 / 3 | 100.0% | different output |
| euc_kr | no | 4 / 5 | 80.0% | `invalid source encoding name "EUC_KR"` |
| copy | no | 168 / 202 | 83.2% | `COPY FORMAT JSON is not implemented yet` |
| copyselect | no | 34 / 36 | 94.4% | `SELECT ... INTO is not allowed here` |
| copydml | no | 58 / 62 | 93.5% | `COPY query must have a RETURNING clause` |
| copyencoding | no | 26 / 36 | 72.2% | `argument to option "encoding" must be a valid encoding name` |
| insert | no | 386 / 402 | 96.0% | `subfield "ifN" is of type text[] but expression is of type text` |
| insert_conflict | no | 343 / 353 | 97.2% | `syntax error at or near "("` |
| create_function_c | no | 6 / 10 | 60.0% | `syntax error at or near "LOAD"` |
| create_misc | no | 87 / 88 | 98.9% | different output |
| create_operator | yes | 120 / 120 | 100.0% |  |
| create_procedure | no | 109 / 115 | 94.8% | `procedure cp_testfuncN(integer) does not exist` |
| create_table | no | 305 / 348 | 87.6% | `aggregate functions are not allowed in partition bound expressions` |
| create_type | no | 53 / 98 | 54.1% | `type "widget" does not exist` |
| create_schema | yes | 34 / 34 | 100.0% |  |
| create_index | no | 663 / 721 | 92.0% | `operator text ~<~ text is not implemented yet` |
| create_index_spgist | no | 158 / 202 | 78.2% | `operator text ~<~ text is not implemented yet` |
| create_view | no | 276 / 346 | 79.8% | `relation "ttNv" does not exist` |
| index_including | no | 131 / 137 | 95.6% | `only RENAME TO, SET (...), RESET (...) and ATTACH PARTITION of ALTER INDEX are implemented yet` |
| index_including_gist | yes | 52 / 52 | 100.0% |  |
| create_aggregate | yes | 61 / 61 | 100.0% |  |
| create_function_sql | no | 179 / 196 | 91.3% | `syntax error at or near "RETURN"` |
| create_cast | yes | 24 / 24 | 100.0% |  |
| constraints | no | 597 / 642 | 93.0% | `relation "circles" does not exist` |
| triggers | no | 1,064 / 1,092 | 97.4% | `function trigger_return_old() does not exist` |
| select | no | 89 / 91 | 97.8% | different output |
| inherit | no | 979 / 1,003 | 97.6% | different output |
| typed_table | yes | 37 / 37 | 100.0% |  |
| vacuum | no | 315 / 362 | 87.0% | `function pg_column_toast_chunk_id(text) is not implemented yet` |
| drop_if_exists | no | 138 / 161 | 85.7% | `DROP CONVERSION is not implemented yet` |
| updatable_views | no | 1,140 / 1,204 | 94.7% | `MERGE into a view with INSTEAD OF triggers is not implemented yet` |
| roleattributes | yes | 80 / 80 | 100.0% |  |
| create_am | no | 42 / 143 | 29.4% | `ALTER TABLE ... SET is not implemented yet` |
| hash_func | no | 30 / 44 | 68.2% | `function hash_record(hash_test_tN) is not implemented yet` |
| errors | no | 82 / 87 | 94.3% | `DROP TUPLE is not implemented yet` |
| infinite_recurse | yes | 8 / 8 | 100.0% |  |
| sanity_check | no | 2 / 3 | 66.7% | different output |
| select_into | no | 54 / 67 | 80.6% | `syntax error at or near "EXECUTE"` |
| select_distinct | no | 94 / 101 | 93.1% | different output |
| select_distinct_on | no | 20 / 23 | 87.0% | different output |
| select_implicit | no | 42 / 44 | 95.5% | different output |
| select_having | yes | 23 / 23 | 100.0% |  |
| subselect | no | 380 / 442 | 86.0% | `syntax error at or near "system"` |
| union | no | 186 / 213 | 87.3% | different output |
| case | no | 57 / 64 | 89.1% | `function array_eq(arrdomain, arrdomain) is not implemented yet` |
| join | no | 905 / 1,082 | 83.6% | `column "xN" does not exist` |
| aggregates | no | 585 / 617 | 94.8% | `sorting by the comparison function of another operator class is not implemented yet` |
| transactions | no | 431 / 461 | 93.5% | `column a.xmin does not exist` |
| random | yes | 68 / 68 | 100.0% |  |
| portals | no | 272 / 354 | 76.8% | `syntax error at or near "OF"` |
| arrays | no | 513 / 522 | 98.3% | different output |
| btree_index | no | 148 / 164 | 90.2% | `only RENAME TO, SET (...), RESET (...) and ATTACH PARTITION of ALTER INDEX are implemented yet` |
| hash_index | yes | 113 / 113 | 100.0% |  |
| update | no | 266 / 289 | 92.0% | `column "xmin" does not exist` |
| delete | yes | 10 / 10 | 100.0% |  |
| namespace | no | 38 / 42 | 90.5% | different output |
| prepared_xacts | yes | 3 / 3 | 100.0% |  |
| brin | no | 74 / 77 | 96.1% | `ctid is not implemented here yet` |
| gin | no | 58 / 59 | 98.3% | different output |
| gist | no | 81 / 84 | 96.4% | different output |
| spgist | no | 38 / 41 | 92.7% | `spgist indexes with operator class "text_ops" are not implemented yet` |
| privileges | no | 1,320 / 1,482 | 89.1% | `function lo_open(oid, integer) is not implemented yet` |
| init_privs | yes | 4 / 4 | 100.0% |  |
| security_label | no | 20 / 28 | 71.4% | `syntax error at or near "SECURITY"` |
| collate | no | 103 / 149 | 69.1% | `CREATE COLLATION is not implemented yet` |
| matview | no | 182 / 191 | 95.3% | `EXPLAIN ANALYZE is only implemented for queries` |
| lock | no | 128 / 134 | 95.5% | `infinite recursion detected in rules for relation "lock_viewN"` |
| replica_identity | yes | 86 / 86 | 100.0% |  |
| rowsecurity | no | 1,290 / 1,329 | 97.1% | `syntax error at or near "OF"` |
| object_address | no | 87 / 90 | 96.7% | `CREATE TRANSFORM is not implemented yet` |
| tablesample | no | 10 / 60 | 16.7% | `syntax error at or near "SYSTEM"` |
| groupingsets | no | 177 / 225 | 78.7% | different output |
| drop_operator | no | 8 / 12 | 66.7% | `column "ctid" does not exist` |
| password | yes | 53 / 53 | 100.0% |  |
| identity | no | 273 / 288 | 94.8% | `syntax error at or near "SET"` |
| generated_stored | no | 500 / 510 | 98.0% | `relation "gtest_tableoid" does not exist` |
| join_hash | no | 275 / 281 | 97.9% | different output |
| brin_bloom | no | 38 / 40 | 95.0% | `ctid is not implemented here yet` |
| brin_multi | no | 175 / 179 | 97.8% | `ctid is not implemented here yet` |
| create_table_like | no | 200 / 209 | 95.7% | `primary key constraints are not supported on foreign tables` |
| alter_generic | no | 300 / 336 | 89.3% | `ALTER CONVERSION is not implemented yet` |
| alter_operator | yes | 70 / 70 | 100.0% |  |
| misc | no | 61 / 69 | 88.4% | `LANGUAGE c is not implemented yet` |
| async | yes | 12 / 12 | 100.0% |  |
| dbsize | no | 22 / 25 | 88.0% | different output |
| merge | no | 577 / 597 | 96.6% | `EXPLAIN ANALYZE is only implemented for queries` |
| misc_functions | no | 72 / 162 | 44.4% | `function test_canonicalize_path(unknown) does not exist` |
| nls | no | 6 / 8 | 75.0% | `LANGUAGE c is not implemented yet` |
| sysviews | no | 26 / 30 | 86.7% | different output |
| tsrf | no | 66 / 76 | 86.8% | different output |
| tid | no | 41 / 50 | 82.0% | `function currtidN(text, tid) is not implemented yet` |
| tidscan | no | 33 / 49 | 67.3% | `syntax error at or near "OF"` |
| tidrangescan | no | 42 / 74 | 56.8% | `internal error: index out of bounds: the len is N but the index is N` |
| collate.utf8 | no | 3 / 3 | 100.0% | different output |
| collate.icu.utf8 | yes | 3 / 3 | 100.0% |  |
| incremental_sort | no | 125 / 134 | 93.3% | `path element at position N is not an integer: "Full-sort Groups"` |
| create_role | no | 145 / 146 | 99.3% | `CREATE DATABASE is not implemented yet` |
| without_overlaps | yes | 674 / 674 | 100.0% |  |
| generated_virtual | no | 498 / 519 | 96.0% | `relation "gtest_tableoid" does not exist` |
| rules | no | 629 / 639 | 98.4% | different output |
| psql | no | 1,226 / 1,275 | 96.2% | `there is no parameter $N` |
| psql_crosstab | yes | 40 / 40 | 100.0% |  |
| psql_pipeline | no | 345 / 371 | 93.0% | `relation "psql_pipeline_defer" does not exist` |
| amutils | no | 3 / 10 | 30.0% | `function pg_indexam_has_property(oid, text) is not implemented yet` |
| stats_ext | no | 881 / 920 | 95.8% | `relation "virtual_gen_stats" does not exist` |
| collate.linux.utf8 | yes | 3 / 3 | 100.0% |  |
| collate.windows.win1252 | yes | 3 / 3 | 100.0% |  |
| select_parallel | no | 240 / 250 | 96.0% | different output |
| write_parallel | no | 19 / 22 | 86.4% | `syntax error at or near "execute"` |
| vacuum_parallel | no | 14 / 15 | 93.3% | different output |
| maintain_every | yes | 16 / 16 | 100.0% |  |
| publication | no | 938 / 945 | 99.3% | `type "xml" does not exist` |
| subscription | no | 234 / 265 | 88.3% | `subscription "regress_testsubN" does not exist` |
| select_views | no | 48 / 52 | 92.3% | `relation "iexit" does not exist` |
| portals_p2 | yes | 41 / 41 | 100.0% |  |
| portals_inflight | no | 32 / 37 | 86.5% | `a utility command in a PL/pgSQL function is not implemented yet` |
| foreign_key | no | 1,540 / 1,726 | 89.2% | `foreign keys whose columns need a cast of CREATE CAST are not implemented yet` |
| dependency | no | 67 / 68 | 98.5% | different output |
| guc | no | 224 / 247 | 90.7% | `unrecognized configuration parameter "default_with_oids"` |
| bitmapops | yes | 12 / 12 | 100.0% |  |
| combocid | no | 42 / 62 | 67.7% | `column "cmin" does not exist` |
| tsearch | no | 457 / 460 | 99.3% | `index row size N exceeds maximum N for index "test_tsvector_wide_a_b_idx"` |
| tsdicts | yes | 131 / 131 | 100.0% |  |
| foreign_data | no | 615 / 627 | 98.1% | `function test_fdw_handler() does not exist` |
| window | no | 366 / 459 | 79.7% | `RANGE with offset PRECEDING/FOLLOWING is not supported for these types` |
| xmlmap | no | 9 / 40 | 22.5% | `type xml is not implemented yet` |
| functional_deps | no | 39 / 40 | 97.5% | `column "p.name" must appear in the GROUP BY clause or be used in an aggregate function` |
| advisory_lock | yes | 38 / 38 | 100.0% |  |
| indirect_toast | no | 22 / 31 | 71.0% | `function make_tuple_indirect(record) does not exist` |
| equivclass | no | 80 / 96 | 83.3% | different output |
| stats_rewrite | no | 73 / 169 | 43.2% | `syntax error at or near "'test'"` |
| alter_column_type | no | 175 / 215 | 81.4% | `relation "attbl" already exists` |
| json | no | 469 / 477 | 98.3% | `invalid input syntax for type json` |
| jsonb | no | 1,098 / 1,123 | 97.8% | `function pg_column_size(jsonb) is not implemented yet` |
| json_encoding | yes | 47 / 47 | 100.0% |  |
| jsonpath | yes | 260 / 260 | 100.0% |  |
| jsonpath_encoding | yes | 35 / 35 | 100.0% |  |
| jsonb_jsonpath | yes | 928 / 928 | 100.0% |  |
| sqljson | no | 265 / 283 | 93.6% | `syntax error at or near "JSON"` |
| sqljson_queryfuncs | no | 377 / 381 | 99.0% | `domain sqljsonb_int_not_null does not allow null values` |
| sqljson_jsontable | no | 143 / 145 | 98.6% | `value for domain dintN_N violates check constraint "dintN_N_check"` |
| plancache | no | 90 / 97 | 92.8% | different output |
| limit | no | 60 / 86 | 69.8% | `syntax error at or near "WITH"` |
| plpgsql | no | 901 / 935 | 96.4% | `function fN(text) does not exist` |
| copy2 | no | 297 / 321 | 92.5% | `domain dcheck_ign_errN does not allow null values` |
| temp | no | 165 / 211 | 78.2% | `syntax error at or near "'twophase_tab'"` |
| domain | no | 471 / 486 | 96.9% | `function pg_basetype(regtype) is not implemented yet` |
| rangefuncs | no | 401 / 428 | 93.7% | `function coalesce(record) does not exist` |
| prepare | no | 24 / 33 | 72.7% | `syntax error at or near "EXECUTE"` |
| conversion | no | 22 / 58 | 37.9% | `function test_enc_conversion(bytea, text, text, boolean) does not exist` |
| truncate | no | 186 / 193 | 96.4% | different output |
| alter_table | no | 1,740 / 1,850 | 94.1% | `only RENAME TO, SET (...), RESET (...) and ATTACH PARTITION of ALTER INDEX are implemented yet` |
| sequence | no | 254 / 265 | 95.8% | `syntax error at or near "SET"` |
| polymorphism | no | 407 / 439 | 92.7% | `syntax error at or near ":="` |
| rowtypes | no | 253 / 294 | 86.1% | `could not identify column "fN" in record data type` |
| returning | no | 125 / 156 | 80.1% | `ctid is not implemented here yet` |
| largeobject | no | 58 / 151 | 38.4% | `function lo_open(oid, integer) is not implemented yet` |
| with | no | 284 / 307 | 92.5% | `operator does not exist: text < integer` |
| xml | no | 1 / 7 | 14.3% | `relation "xmltest" does not exist` |
| rowtypes_alter | no | 405 / 497 | 81.5% | `cached plan must not change result type` |
| partition_join | no | 626 / 650 | 96.3% | `syntax error at or near "TABLESAMPLE"` |
| partition_prune | no | 771 / 815 | 94.6% | `EXPLAIN of this statement is not implemented yet` |
| reloptions | no | 64 / 72 | 88.9% | `relation "pg_class" does not exist` |
| hash_part | no | 12 / 29 | 41.4% | `function satisfies_hash_partition(oid, integer, integer, integer[]) is not implemented yet` |
| indexing | no | 621 / 654 | 95.0% | `relation "idxpartN_expr_idx" does not exist` |
| partition_aggregate | no | 119 / 138 | 86.2% | different output |
| partition_info | yes | 78 / 78 | 100.0% |  |
| tuplesort | no | 101 / 108 | 93.5% | different output |
| explain | no | 34 / 63 | 54.0% | `EXPLAIN of this statement is not implemented yet` |
| memoize | no | 85 / 96 | 88.5% | different output |
| stats | no | 436 / 507 | 86.0% | `syntax error at or near ":"` |
| predicate | no | 135 / 137 | 98.5% | different output |
| numa | no | 5 / 7 | 71.4% | `function pg_numa_available() is not implemented yet` |
| eager_aggregate | no | 122 / 126 | 96.8% | different output |
| planner_est | no | 18 / 22 | 81.8% | `function generate_series(timestamp with time zone, timestamp with time zone, interval, unknown) is not implemented yet` |
| attribute_version | no | 73 / 111 | 65.8% | `relation "rowself_tbl" does not exist` |
| compression | no | 43 / 53 | 81.1% | `function pg_column_compression(text) is not implemented yet` |
| compression_lz4 | no | 3 / 4 | 75.0% | different output |
| compression_pglz | no | 3 / 21 | 14.3% | `function test_pglz_decompress(bytea, integer, boolean) does not exist` |
| cluster | no | 253 / 276 | 91.7% | `REPACK (ANALYZE) is not implemented yet` |
| oidjoins | no | 0 / 1 | 0.0% | `function pg_get_catalog_foreign_keys() is not implemented yet` |
| event_trigger | no | 97 / 232 | 41.8% | `CREATE EVENT is not implemented yet` |
| event_trigger_login | no | 6 / 14 | 42.9% | `CREATE EVENT is not implemented yet` |
| fast_default | no | 270 / 295 | 91.5% | `function set(unknown) does not exist` |
| tablespace | no | 85 / 262 | 32.4% | `tablespace "regress_tblspace" does not exist` |

## All isolation tests

| Test | Identical | Interleavings | Share | Most frequent error |
|---|---|---:|---:|---|
| read-only-anomaly | yes | 1 / 1 | 100.0% |  |
| read-only-anomaly-2 | yes | 2 / 2 | 100.0% |  |
| read-only-anomaly-3 | yes | 1 / 1 | 100.0% |  |
| read-write-unique | yes | 2 / 2 | 100.0% |  |
| read-write-unique-2 | yes | 2 / 2 | 100.0% |  |
| read-write-unique-3 | yes | 1 / 1 | 100.0% |  |
| read-write-unique-4 | yes | 3 / 3 | 100.0% |  |
| simple-write-skew | yes | 6 / 6 | 100.0% |  |
| receipt-report | yes | 210 / 210 | 100.0% |  |
| temporal-range-integrity | yes | 20 / 20 | 100.0% |  |
| project-manager | yes | 20 / 20 | 100.0% |  |
| classroom-scheduling | yes | 20 / 20 | 100.0% |  |
| total-cash | yes | 20 / 20 | 100.0% |  |
| referential-integrity | yes | 35 / 35 | 100.0% |  |
| ri-trigger | yes | 10 / 10 | 100.0% |  |
| partial-index | yes | 20 / 20 | 100.0% |  |
| two-ids | yes | 90 / 90 | 100.0% |  |
| multiple-row-versions | yes | 1 / 1 | 100.0% |  |
| index-only-scan | yes | 6 / 6 | 100.0% |  |
| index-only-bitmapscan | yes | 1 / 1 | 100.0% |  |
| predicate-lock-hot-tuple | yes | 1 / 1 | 100.0% |  |
| update-conflict-out | yes | 2 / 2 | 100.0% |  |
| deadlock-simple | yes | 1 / 1 | 100.0% |  |
| deadlock-hard | yes | 1 / 1 | 100.0% |  |
| deadlock-soft | yes | 1 / 1 | 100.0% |  |
| deadlock-soft-2 | yes | 1 / 1 | 100.0% |  |
| deadlock-parallel | no | 0 / 1 | 0.0% | different output |
| detach-partition-concurrently-1 | no | 0 / 13 | 0.0% | stopped: timeout |
| detach-partition-concurrently-2 | no | 3 / 5 | 60.0% | `removing partition "d_lp_fk_N" violates foreign key constraint "d_lp_fk_r_a_fkey_N"` |
| detach-partition-concurrently-3 | no | 8 / 19 | 42.1% | `canceling statement due to user request` |
| detach-partition-concurrently-4 | no | 4 / 20 | 20.0% | `canceling statement due to user request` |
| fk-contention | yes | 3 / 3 | 100.0% |  |
| fk-deadlock | yes | 14 / 14 | 100.0% |  |
| fk-deadlock2 | yes | 11 / 11 | 100.0% |  |
| fk-partitioned-1 | yes | 14 / 14 | 100.0% |  |
| fk-partitioned-2 | yes | 6 / 6 | 100.0% |  |
| fk-snapshot | no | 6 / 7 | 85.7% | `insert or update on table "fk_parted_pk_N" violates foreign key constraint "fk_parted_pk_a_fkey"` |
| fk-snapshot-2 | yes | 9 / 9 | 100.0% |  |
| fk-snapshot-3 | yes | 18 / 18 | 100.0% |  |
| fk-concurrent-pk-upd | yes | 6 / 6 | 100.0% |  |
| fk-crosstype-recheck | no | 1 / 3 | 33.3% | `insert or update on table "fkct_fk" violates foreign key constraint "fkct_fk_t_fkey"` |
| fk-fastpath-null-key | yes | 2 / 2 | 100.0% |  |
| subxid-overflow | yes | 4 / 4 | 100.0% |  |
| eval-plan-qual | no | 35 / 56 | 62.5% | `tuple to be updated was already modified by an operation triggered by the current command` |
| eval-plan-qual-dropped-column | no | 0 / 2 | 0.0% | `setup failed: ERROR:  CREATE CAST is not implemented yet` |
| eval-plan-qual-resjunk | yes | 3 / 3 | 100.0% |  |
| eval-plan-qual-rowtype-alter | no | 1 / 4 | 25.0% | `returned record type does not match expected record type` |
| eval-plan-qual-trigger | no | 0 / 39 | 0.0% | `duplicate key value violates unique constraint "trigtest_pkey"` |
| eval-plan-qual-partition-prune | yes | 2 / 2 | 100.0% |  |
| inplace-inval | yes | 2 / 2 | 100.0% |  |
| intra-grant-inplace | no | 4 / 10 | 40.0% | stopped: timeout |
| intra-grant-inplace-db | no | 0 / 1 | 0.0% | different output |
| lock-update-delete | yes | 12 / 12 | 100.0% |  |
| lock-update-traversal | yes | 3 / 3 | 100.0% |  |
| inherit-temp | no | 0 / 9 | 0.0% | different output |
| temp-schema-cleanup | yes | 2 / 2 | 100.0% |  |
| insert-conflict-do-nothing | yes | 2 / 2 | 100.0% |  |
| insert-conflict-do-nothing-2 | yes | 8 / 8 | 100.0% |  |
| insert-conflict-do-update | yes | 2 / 2 | 100.0% |  |
| insert-conflict-do-update-2 | yes | 2 / 2 | 100.0% |  |
| insert-conflict-do-update-3 | no | 0 / 1 | 0.0% | different output |
| insert-conflict-do-update-4 | yes | 3 / 3 | 100.0% |  |
| insert-conflict-specconflict | no | 0 / 5 | 0.0% | stopped: timeout |
| insert-conflict-do-select | yes | 6 / 6 | 100.0% |  |
| insert-conflict-serializable | yes | 7 / 7 | 100.0% |  |
| merge-insert-update | no | 5 / 8 | 62.5% | different output |
| merge-delete | yes | 25 / 25 | 100.0% |  |
| merge-update | no | 8 / 17 | 47.1% | `EXPLAIN ANALYZE is only implemented for queries` |
| merge-match-recheck | no | 22 / 24 | 91.7% | `no partition of relation "target_pa" found for row` |
| merge-join | no | 1 / 4 | 25.0% | different output |
| delete-abort-savept | yes | 7 / 7 | 100.0% |  |
| delete-abort-savept-2 | yes | 4 / 4 | 100.0% |  |
| aborted-keyrevoke | yes | 14 / 14 | 100.0% |  |
| multixact-no-deadlock | yes | 1 / 1 | 100.0% |  |
| multixact-no-forget | yes | 10 / 10 | 100.0% |  |
| multixact-stats | no | 0 / 1 | 0.0% | `function pg_get_multixact_stats in FROM is not implemented yet` |
| lock-committed-update | yes | 24 / 24 | 100.0% |  |
| lock-committed-keyupdate | yes | 18 / 18 | 100.0% |  |
| update-locked-tuple | yes | 6 / 6 | 100.0% |  |
| reindex-concurrently | no | 1 / 6 | 16.7% | different output |
| reindex-concurrently-toast | no | 0 / 60 | 0.0% | `setup failed: ERROR:  syntax error at or near "-"` |
| reindex-schema | no | 0 / 2 | 0.0% | different output |
| propagate-lock-delete | no | 0 / 8 | 0.0% | `setup failed: ERROR:  there is no unique constraint matching given keys for referenced table "parent"` |
| tuplelock-conflict | yes | 32 / 32 | 100.0% |  |
| tuplelock-update | yes | 1 / 1 | 100.0% |  |
| tuplelock-upgrade-no-deadlock | yes | 9 / 9 | 100.0% |  |
| tuplelock-partition | no | 1 / 2 | 50.0% | different output |
| freeze-the-dead | yes | 1 / 1 | 100.0% |  |
| nowait | yes | 6 / 6 | 100.0% |  |
| nowait-2 | yes | 3 / 3 | 100.0% |  |
| nowait-3 | yes | 1 / 1 | 100.0% |  |
| nowait-4 | yes | 1 / 1 | 100.0% |  |
| nowait-5 | yes | 1 / 1 | 100.0% |  |
| skip-locked | yes | 20 / 20 | 100.0% |  |
| skip-locked-2 | yes | 3 / 3 | 100.0% |  |
| skip-locked-3 | yes | 1 / 1 | 100.0% |  |
| skip-locked-4 | yes | 1 / 1 | 100.0% |  |
| drop-index-concurrently-1 | yes | 1 / 1 | 100.0% |  |
| multiple-cic | no | 0 / 1 | 0.0% | different output |
| alter-domain-validate | yes | 1 / 1 | 100.0% |  |
| alter-table-1 | yes | 137 / 137 | 100.0% |  |
| alter-table-2 | yes | 48 / 48 | 100.0% |  |
| alter-table-3 | yes | 48 / 48 | 100.0% |  |
| alter-table-4 | no | 1 / 4 | 25.0% | different output |
| create-trigger | yes | 25 / 25 | 100.0% |  |
| sequence-ddl | no | 1 / 5 | 20.0% | `nextval: reached maximum value of sequence "seqN" (N)` |
| rowtypes-alter | no | 0 / 7 | 0.0% | different output |
| async-notify | yes | 13 / 13 | 100.0% |  |
| vacuum-no-cleanup-lock | yes | 5 / 5 | 100.0% |  |
| timeouts | yes | 8 / 8 | 100.0% |  |
| vacuum-concurrent-drop | no | 3 / 6 | 50.0% | `relation "partN" does not exist` |
| vacuum-conflict | no | 12 / 16 | 75.0% | different output |
| vacuum-skip-locked | yes | 16 / 16 | 100.0% |  |
| stats | no | 20 / 56 | 35.7% | `syntax error at or near "'a'"` |
| horizons | no | 0 / 5 | 0.0% | different output |
| predicate-hash | yes | 40 / 40 | 100.0% |  |
| predicate-gist | yes | 40 / 40 | 100.0% |  |
| predicate-gin | no | 30 / 31 | 96.8% | `could not serialize access due to read/write dependencies among transactions` |
| partition-concurrent-attach | no | 2 / 3 | 66.7% | `new row for relation "tpart_default" violates partition constraint` |
| partition-drop-index-locking | no | 0 / 2 | 0.0% | different output |
| partition-key-update-1 | no | 0 / 13 | 0.0% | `setup failed: ERROR:  there is no unique constraint matching given keys for referenced table "foo_range_parted1"` |
| partition-key-update-2 | yes | 2 / 2 | 100.0% |  |
| partition-key-update-3 | yes | 8 / 8 | 100.0% |  |
| partition-key-update-4 | yes | 4 / 4 | 100.0% |  |
| plpgsql-toast | yes | 7 / 7 | 100.0% |  |
| cluster-conflict | no | 0 / 2 | 0.0% | `syntax error at or near "CLUSTER"` |
| cluster-conflict-partition | no | 0 / 4 | 0.0% | `syntax error at or near "CLUSTER"` |
| cluster-toast-value-reuse | no | 0 / 1 | 0.0% | `setup failed: ERROR:  syntax error at or near "CLUSTER"` |
| truncate-conflict | no | 6 / 8 | 75.0% | `permission denied for table truncate_tab` |
| serializable-parallel | yes | 2 / 2 | 100.0% |  |
| serializable-parallel-2 | yes | 1 / 1 | 100.0% |  |
| serializable-parallel-3 | yes | 1 / 1 | 100.0% |  |
| matview-write-skew | yes | 8 / 8 | 100.0% |  |
| lock-nowait | yes | 1 / 1 | 100.0% |  |
| ddl-dependency-locking | no | 2 / 17 | 11.8% | `cannot drop schema testschema because other objects depend on it` |
| tablespace-dependency-locking | no | 0 / 6 | 0.0% | `setup failed: ERROR:  CREATE TABLESPACE is not implemented yet` |
| pub-concurrent-drop | no | 0 / 1 | 0.0% | different output |
| type-ddl-locking | no | 0 / 11 | 0.0% | `type "testdom" does not exist` |
| drop-owned-grant | yes | 1 / 1 | 100.0% |  |
