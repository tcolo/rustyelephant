//! Conditions of a query that fail for a hidden row must never see it.

use rustyelephant_core::{Database, Session};

/// (see semi_joins() for the stack)
#[test]
fn hidden_rows_do_not_reach_conditions() {
    let size = 64 << 20;
    rustyelephant_core::stack::set_stack_size(size);
    std::thread::Builder::new().stack_size(size).spawn(hidden_rows).unwrap().join().unwrap();
}

fn hidden_rows() {
    let mut s = Session::new(Database::new("postgres"), "postgres");
    let mut run = |sql: &str| s.execute_sql(sql).into_iter().map(|r| r.map(|x| x.rows.len()).map_err(|e| e.message)).last().unwrap();
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, tenant text, q int); CREATE INDEX ON t (q); CREATE TABLE dim (k int)",
        "INSERT INTO t SELECT i, CASE i % 3 WHEN 0 THEN 'a' WHEN 1 THEN 'b' END, CASE i % 3 WHEN 0 THEN i % 50 + 1 ELSE 0 END FROM generate_series(1, 6000) i",
        "INSERT INTO dim SELECT generate_series(0, 60)",
        "CREATE FUNCTION is_mine(x text) RETURNS bool LANGUAGE plpgsql COST 100000 AS $$ BEGIN RETURN x = 'a'; END $$",
        "CREATE ROLE bob; GRANT SELECT ON t, dim TO bob; ALTER TABLE t ENABLE ROW LEVEL SECURITY",
    ] {
        run(sql).unwrap();
    }
    for policy in ["tenant = 'a'", "is_mine(tenant)"] {
        run(&format!("RESET ROLE; DROP POLICY IF EXISTS p ON t; CREATE POLICY p ON t USING ({policy}); SET ROLE bob")).unwrap();
        for set in ["RESET enable_hashjoin; RESET enable_seqscan", "SET enable_hashjoin = off; SET enable_seqscan = off"] {
            run(set).unwrap();
            // (a tenant that is NULL makes the policy NULL, not false)
            assert_eq!(run("SELECT id FROM t WHERE 100 / q > 0"), Ok(2000), "{policy}, {set}");
            // the row is looked up in an index for each row of dim
            let joined = run("SELECT t.id FROM t JOIN dim ON k = q AND 100 / q > k");
            assert!(joined.as_ref().is_ok_and(|n| *n > 0), "{policy}, {set}: {joined:?}");
        }
    }
}

/// The same of scans that read an index only, whole or partial: one that has
/// what the policy reads, and one whose predicate is the policy
#[test]
fn index_only_scans() {
    let mut s = Session::new(Database::new("postgres"), "postgres");
    let mut run = |sql: &str| s.execute_sql(sql).into_iter().map(|r| r.map(|x| x.rows).map_err(|e| e.message)).last().unwrap();
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, tenant text, q int, wide text); CREATE TABLE dim (k int)",
        "INSERT INTO t SELECT i, CASE i % 3 WHEN 0 THEN 'a' WHEN 1 THEN 'b' END, CASE i % 3 WHEN 0 THEN i % 50 + 1 ELSE 0 END, repeat('x', 200) FROM generate_series(1, 6000) i",
        "INSERT INTO dim SELECT generate_series(0, 60)",
        "CREATE ROLE bob; GRANT SELECT ON t, dim TO bob; ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "CREATE POLICY p ON t USING (tenant = 'a')",
    ] {
        run(sql).unwrap();
    }
    for index in ["(q, tenant)", "(tenant, q)", "(q) WHERE tenant = 'a'"] {
        run("RESET ROLE; RESET enable_seqscan; RESET enable_hashjoin; RESET enable_mergejoin; DROP INDEX IF EXISTS i").unwrap();
        run(&format!("CREATE INDEX i ON t {index}")).unwrap();
        run("VACUUM ANALYZE t").unwrap();
        run("SET ROLE bob; SET enable_seqscan = off; SET enable_hashjoin = off; SET enable_mergejoin = off; SET enable_bitmapscan = off").unwrap();
        let mut only = 0;
        for (sql, rows) in [
            ("SELECT q FROM t WHERE 100 / q > 0", 2000),
            ("SELECT q FROM t WHERE q >= 0 AND 100 / q > 0", 2000),
            ("SELECT q FROM t WHERE q < 1 AND 100 / q > 0", 0),
            ("SELECT q FROM t WHERE 100 / q > 0 ORDER BY q LIMIT 7", 7),
            ("SELECT q FROM t WHERE 100 / q > 0 ORDER BY q DESC LIMIT 7", 7),
            ("SELECT q FROM dim JOIN t ON q = k AND 100 / q >= k", 0),
            ("SELECT q FROM dim JOIN t ON q = k WHERE 100 / q > 0", 2000),
        ] {
            let got = run(sql).unwrap_or_else(|e| panic!("{index}: {sql}: {e}"));
            // (0 for the join: only that it does not fail)
            assert!(got.len() == rows || rows == 0 && sql.contains("dim"), "{index}: {sql}: {}", got.len());
            only += format!("{:?}", run(&format!("EXPLAIN (COSTS OFF) {sql}")).unwrap()).contains("Index Only Scan") as usize;
        }
        assert!(only >= 3, "{index}: {only} index-only scans");
    }
}

/// Subqueries that became semi-joins and anti-joins: a hidden row on either
/// side reaches neither the conditions of the subquery nor those of the join
/// On a stack as the server's sessions have it: without optimization, the
/// planner's frames are too large for the thread of a test
#[test]
fn semi_joins() {
    let size = 64 << 20;
    rustyelephant_core::stack::set_stack_size(size);
    std::thread::Builder::new().stack_size(size).spawn(semi_joins_on_it).unwrap().join().unwrap();
}

fn semi_joins_on_it() {
    let mut s = Session::new(Database::new("postgres"), "postgres");
    let mut run = |sql: &str| s.execute_sql(sql).into_iter().map(|r| r.map(|x| x.rows).map_err(|e| e.message)).last().unwrap();
    for sql in [
        "CREATE TABLE t (id int PRIMARY KEY, tenant text, q int); CREATE INDEX ON t (q); CREATE TABLE dim (k int NOT NULL); CREATE INDEX ON dim (k)",
        "INSERT INTO t SELECT i, CASE i % 3 WHEN 0 THEN 'a' WHEN 1 THEN 'b' END, CASE i % 3 WHEN 0 THEN i % 50 + 1 ELSE 0 END FROM generate_series(1, 6000) i",
        "INSERT INTO dim SELECT generate_series(0, 60)",
        "CREATE FUNCTION is_mine(x text) RETURNS bool LANGUAGE plpgsql COST 100000 AS $$ BEGIN RETURN x = 'a'; END $$",
        "CREATE ROLE bob; GRANT SELECT ON t, dim TO bob; ALTER TABLE t ENABLE ROW LEVEL SECURITY; ANALYZE",
    ] {
        run(sql).unwrap();
    }
    let methods = ["hashjoin", "mergejoin", "nestloop"];
    let mut joins = 0;
    for policy in ["tenant = 'a'", "is_mine(tenant)"] {
        run(&format!("RESET ROLE; DROP POLICY IF EXISTS p ON t; CREATE POLICY p ON t USING ({policy}); SET ROLE bob")).unwrap();
        for only in methods {
            for seq in ["on", "off"] {
                for m in methods {
                    run(&format!("SET enable_{m} = {}; SET enable_seqscan = {seq}", m == only)).unwrap();
                }
                for (sql, rows) in [
                    ("SELECT k FROM dim WHERE k IN (SELECT q FROM t WHERE 100 / q > 0)", 50),
                    ("SELECT k FROM dim WHERE EXISTS (SELECT 1 FROM t WHERE q = k AND 100 / q > 0)", 50),
                    ("SELECT k FROM dim WHERE EXISTS (SELECT 1 FROM t WHERE q = k AND 100 / q + k > 0)", 50),
                    ("SELECT k FROM dim WHERE NOT EXISTS (SELECT 1 FROM t WHERE q = k AND 100 / q + k > 0)", 11),
                    ("SELECT id FROM t WHERE q IN (SELECT k FROM dim) AND 100 / q > 0", 2000),
                    ("SELECT id FROM t WHERE EXISTS (SELECT 1 FROM dim WHERE k = q AND 100 / q + k > 0)", 2000),
                    ("SELECT id FROM t WHERE NOT EXISTS (SELECT 1 FROM dim WHERE k = q AND 100 / q + k > 0)", 0),
                    ("SELECT k FROM dim LEFT JOIN t ON q = k AND 100 / q + k > 0 WHERE id IS NULL", 11),
                    ("SELECT min(q) FROM t WHERE 100 / q > 0 HAVING min(q) = 1", 1),
                    // lookups by a range, kept rows, incremental sorts, and
                    // joins that are left out
                    ("SELECT k FROM dim JOIN t ON q >= k AND q < k + 1 AND 100 / q > 0", 2000),
                    ("SELECT k FROM dim JOIN t ON q > k AND q <= k AND 100 / q > 0", 0),
                    ("SELECT x.k FROM dim x JOIN dim y ON y.k > 50 LEFT JOIN t ON q = x.k AND 100 / q > 0 WHERE id IS NULL", 110),
                    ("SELECT x.id FROM t x JOIN t y ON x.id = y.id AND 100 / y.q > 0", 2000),
                    ("SELECT y.id FROM dim LEFT JOIN t y ON y.id = k * 3 AND 100 / y.q > 0", 61),
                    ("SELECT k FROM dim LEFT JOIN t y ON y.id = k AND 100 / y.q > 0", 61),
                    ("SELECT id FROM t WHERE 100 / q > 0 ORDER BY q, 100 / q, id LIMIT 7", 7),
                    ("SELECT max(q) FROM t WHERE 100 / q > 0 HAVING max(q) = 50", 1),
                ] {
                    let got = run(sql).unwrap_or_else(|e| panic!("{policy}, {only}, {seq}: {sql}: {e}"));
                    assert_eq!(got.len(), rows, "{policy}, {only}, {seq}: {sql}");
                    let plan = format!("{:?}", run(&format!("EXPLAIN (COSTS OFF) {sql}")).unwrap());
                    joins += (plan.contains("Semi") || plan.contains("Anti")) as usize;
                }
            }
        }
    }
    assert!(joins >= 40, "{joins} semi-joins and anti-joins");
}
