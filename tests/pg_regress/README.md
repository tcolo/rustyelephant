# PostgreSQL's own tests

**[RESULTS.md](RESULTS.md) has the current results.**

Unmodified copies of PostgreSQL 19.0's `src/test/regress` (243 scheduled SQL
files) and `src/test/isolation` (139 scheduled specs, 1,751 interleavings), and
`run.py`, which runs them against rustyelephant. See `COPYRIGHT` for the
PostgreSQL licence.

```
cargo build --release -p rustyelephant-server
tests/pg_regress/run.py --psql /path/to/pg19/bin/psql                  # everything
tests/pg_regress/run.py --psql /path/to/pg19/bin/psql numeric int8     # some files
tests/pg_regress/run.py --isolation --isolationtester /path/to/isolationtester
```

`psql` must be version 19. `isolationtester` is not packaged everywhere; build it
from the PostgreSQL source with `make -C src/test/isolation`.

`run.py` starts its own server on port 5441 with a temporary data directory, calls
`psql` as `pg_regress` does, and restarts the server after a crash, a timeout
(40 s per file) or runaway memory (4 GB). The SQL files share one database, as
upstream; each isolation spec gets an empty one.

A file passes only if its output is byte-identical to PostgreSQL's. Files are
also scored statement by statement, because one unsupported statement fails a
whole file. Every failing statement is written with its expected and actual
output to `/tmp/rustyelephant-regress/sql/results/<test>.fail`, and
`reasons.txt` ranks the error messages.

## In CI

```
tests/pg_regress/run.py --psql ... --check tests/pg_regress/baseline.json
tests/pg_regress/run.py --isolation --isolationtester ... --check tests/pg_regress/isolation/baseline.json
```

`--check` exits 1 if a file loses more than 1% of its statements against the
baseline, stops being identical, or newly crashes or hangs. The 1% is there because
`psql_pipeline` varies by a few statements between runs. After an improvement, write the new
baseline with `--json`, and RESULTS.md from it with `tests/pg_regress/results.py`.

## Checking the runner itself

Against a real PostgreSQL 19.0 (`--no-server --port ...`, with `--libdir` pointing
at the directory of `regress.so`) all 243 files and all 139 isolation specs are
identical. The databases `regression` and `isolation_regression` must exist there.
