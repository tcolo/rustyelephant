// What WebAssembly has to do in its own way (platform.rs): run
// crates/rustyelephant-wasm/build.sh, then: node tests/wasm/run.mjs

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { RustyElephant } from "../../crates/rustyelephant-wasm/web/rustyelephant.js";

const wasm = await WebAssembly.compile(await readFile(new URL("../../crates/rustyelephant-wasm/web/rustyelephant.wasm", import.meta.url)));
const quiet = { log: () => {} };
const db = await RustyElephant.open(wasm);

/** the rows of the last result */
function rows(sql, on = db) {
  const a = on.query(sql);
  assert.equal(a.error, null, `${sql}: ${a.error?.message}`);
  return a.results.at(-1).rows;
}
function fails(sql, code, on = db) {
  const { error } = on.query(sql);
  assert.equal(error?.code, code, `${sql}: ${JSON.stringify(error)}`);
}

const tests = {
  "queries and errors"() {
    assert.deepEqual(rows("create table t (a int primary key, b text); insert into t values (1, 'ü'), (2, null); table t"), [["1", "ü"], ["2", null]]);
    const { results, error } = db.query("select 1; select 1/0");
    assert.equal(results.length, 1);
    assert.equal(error.message, "division by zero");
    assert.equal(db.query("selec").error.position, 1);
    const many = db.query("select * from generate_series(1, 5000)", { maxRows: 10 }).results[0];
    assert.deepEqual([many.rows.length, many.rowCount], [10, 5000]);
  },
  "PL/pgSQL, with its notices"() {
    const a = db.query("do $$ begin raise notice 'hello'; end $$");
    assert.equal(a.error, null);
    assert.match(JSON.stringify(a), /hello/);
  },
  "transactions go on from query to query"() {
    assert.equal(db.query("begin").status, "transaction");
    rows("delete from t");
    assert.equal(db.query("rollback").status, "idle");
    assert.deepEqual(rows("select count(*) from t"), [["2"]]);
  },
  "time zones"() {
    assert.deepEqual(rows("select timestamptz '2026-07-01 12:00+00' at time zone 'europe/madrid', timestamptz '2026-12-01 12:00+00' at time zone 'America/New_York'"), [["2026-07-01 14:00:00", "2026-12-01 07:00:00"]]);
    assert.ok(Number(rows("select count(*) from pg_timezone_names")[0][0]) > 500);
    fails("set timezone = 'Europe/Nowhere'", "22023");
  },
  "locks of the only session"() {
    rows("begin; select pg_advisory_xact_lock(1); savepoint x; select pg_advisory_lock(2); rollback to x; lock table t; commit");
    rows("select pg_advisory_unlock_all()");
    assert.deepEqual(rows("select usename, state from pg_stat_activity where pid = pg_backend_pid()"), [["postgres", "active"]]);
  },
  "random numbers"() {
    rows("create role someone login password 'secret'");
    assert.match(rows("select rolpassword from pg_authid where rolname = 'someone'")[0][0], /^SCRAM-SHA-256\$/);
  },
  "statement_timeout, without a thread for it"() {
    rows("set statement_timeout = 200");
    const start = performance.now();
    fails("select pg_sleep(20)", "57014");
    fails("select count(*) from generate_series(1, 100000) a, generate_series(1, 100000) b", "57014");
    assert.ok(performance.now() - start < 5000);
    rows("reset statement_timeout");
    assert.deepEqual(rows("select sum(g) from generate_series(1, 100000) g"), [["5000050000"]]);
  },
  "sorts that go to temporary files"() {
    rows("set work_mem = '64kB'");
    assert.deepEqual(rows("select a from (select g * 7919 % 100003 a from generate_series(1, 100000) g order by 1 limit 100000) s order by a desc limit 1"), [["100002"]]);
    rows("reset work_mem");
    assert.deepEqual(db.wasi.children("tmp"), []);
  },
  "deep nesting is an error, not a crash"() {
    fails(`select ${"(".repeat(100000)}1${")".repeat(100000)}`, "54001");
    fails(`select ${"-(".repeat(100000)}1${")".repeat(100000)}`, "54001");
    rows("create function f(n int) returns int language plpgsql as $$ begin return f(n + 1); end $$");
    fails("select f(1)", "54001");
    rows("create function g(n int) returns int language sql volatile as $$ select g(n + 1) $$");
    fails("select g(1)", "54001");
    assert.deepEqual(rows("select 1"), [["1"]]);
  },
  "programs can't be run"() {
    assert.ok(db.query("copy t to program 'cat'").error);
    assert.ok(db.query("copy t from stdin").error);
    assert.deepEqual(rows("copy t to stdout"), [["1\tü"], ["2\t\\N"]]);
  },
  async "a data directory"() {
    const one = await RustyElephant.open(wasm, { directory: "/data", ...quiet });
    rows("create table kept as select g from generate_series(1, 10000) g; create index on kept (g)", one);
    one.close();
    rows("select 1"); // (the other database goes on)
    const two = await RustyElephant.open(wasm, quiet);
    fails("select * from kept", "42P01", two);
    // the files that one left, in the hands of a new instance
    const three = await RustyElephant.open(wasm, { directory: "/data", files: one.wasi.nodes, ...quiet });
    assert.deepEqual(rows("select count(*), sum(g) from kept", three), [["10000", "50005000"]]);
    // as after a crash: it is not closed
    rows("insert into kept values (0)", three);
    const four = await RustyElephant.open(wasm, { directory: "/data", files: three.wasi.nodes, ...quiet });
    assert.deepEqual(rows("select count(*) from kept", four), [["10001"]]);
  },
};

let failed = 0;
for (const [name, test] of Object.entries(tests)) {
  try {
    await test();
    console.log(`ok      ${name}`);
  } catch (e) {
    failed++;
    console.log(`FAILED  ${name}\n${e.stack}`);
  }
}
process.exit(failed ? 1 : 0);
