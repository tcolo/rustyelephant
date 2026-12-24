//! Conditions of a query that fail for a hidden row must never see it.

use rustyelephant_core::{Database, Session};

#[test]
fn hidden_rows_do_not_reach_conditions() {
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
            assert!(run("SELECT t.id FROM t JOIN dim ON k = q AND 100 / q > k").is_ok_and(|n| n > 0), "{policy}, {set}");
        }
    }
}
