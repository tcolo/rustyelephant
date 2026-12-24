//! Diamond-hardened joins must never change results: run generated queries
//! with rustyelephant.diamond_join off, on and force and compare.

use rustyelephant_core::{Database, Datum, Session};

fn run(s: &mut Session, sql: &str) -> Result<Vec<Vec<Datum>>, String> {
    let mut last = Ok(vec![]);
    for r in s.execute_sql(sql) {
        last = r.map(|x| x.rows).map_err(|e| format!("{} ({})", e.message, e.sqlstate));
    }
    last
}

fn sorted(v: Vec<Vec<Datum>>) -> Vec<String> {
    let mut out: Vec<String> = v.iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

fn mode(s: &mut Session, m: &str) {
    run(s, &format!("SET rustyelephant.diamond_join = {m}")).unwrap();
}

fn plan(s: &mut Session, sql: &str) -> String {
    run(s, &format!("EXPLAIN (COSTS OFF) {sql}")).unwrap().into_iter().map(|r| r[0].to_text().unwrap()).collect::<Vec<_>>().join("\n")
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % n
    }
}

const TABLES: [&str; 5] = ["t0", "t1", "t2", "t3", "t4"];

/// a int, b bigint, c text, d numeric, each with few values and some NULLs
fn setup() -> Session {
    let mut s = Session::new(Database::new("postgres"), "postgres");
    let mut rng = Rng(3);
    for (n, t) in TABLES.iter().enumerate() {
        run(&mut s, &format!("CREATE TABLE {t} (a int, b bigint, c text, d numeric)")).unwrap();
        let mut v = |k: usize| if rng.below(8) == 0 { "NULL".to_string() } else { rng.below(k).to_string() };
        let rows: Vec<String> = (0..14)
            .map(|_| {
                let (a, b, c, d) = (v(6), v(6), v(5), v(5));
                let c = if c == "NULL" { c } else { format!("'{c}'") };
                format!("({a}, {b}, {c}, {d}.{})", if n % 2 == 0 { "0" } else { "00" }).replace("NULL.00", "NULL").replace("NULL.0", "NULL")
            })
            .collect();
        run(&mut s, &format!("INSERT INTO {t} VALUES {}", rows.join(", "))).unwrap();
    }
    run(&mut s, "CREATE INDEX ON t3 (a); CREATE INDEX ON t4 (b)").unwrap();
    s
}

#[test]
fn same_results() {
    let mut s = setup();
    let mut rng = Rng(11);
    let (mut diamonds, mut rows) = (0, 0);
    for _ in 0..600 {
        let n = 3 + rng.below(3);
        let from: Vec<String> = (0..n).map(|i| format!("{} x{i}", TABLES[rng.below(5)])).collect();
        let mut conds = Vec::new();
        // connect them, then add some more
        for i in 1..n + rng.below(3) {
            let (x, y) = if i < n { (i, rng.below(i)) } else { (rng.below(n), rng.below(n)) };
            conds.push(match rng.below(9) {
                0..=2 => format!("x{x}.a = x{y}.a"),
                3 => format!("x{x}.a = x{y}.b"),
                4 => format!("x{x}.b = x{y}.b"),
                5 => format!("x{x}.c = x{y}.c"),
                6 => format!("x{x}.d = x{y}.a"),
                7 => format!("x{x}.d = x{y}.d"),
                _ => format!("x{x}.a + 1 = x{y}.b"),
            });
        }
        match rng.below(8) {
            0 => conds.push("x0.a < x2.b".into()),
            1 => conds.push(format!("x{}.a > 2", rng.below(n))),
            2 => conds.push("(x0.c = x1.c OR x2.a = 1)".into()),
            3 => conds.push("EXISTS (SELECT 1 FROM t0 z WHERE z.a = x1.a AND z.b <> x2.b)".into()),
            4 => conds.push("x0.a = x0.b".into()),
            _ => {}
        }
        let tail = format!("FROM {} WHERE {}", from.join(", "), conds.join(" AND "));
        for list in ["*", "count(*)", "count(*), sum(x1.a), min(x2.c)"] {
            let sql = format!("SELECT {list} {tail}");
            mode(&mut s, "off");
            assert!(!plan(&mut s, &sql).contains("Diamond Join"));
            let want = sorted(run(&mut s, &sql).unwrap());
            rows += want.len();
            for m in ["on", "force"] {
                mode(&mut s, m);
                diamonds += plan(&mut s, &sql).contains("Diamond Join") as usize;
                assert_eq!(sorted(run(&mut s, &sql).unwrap()), want, "{m}: {sql}");
            }
        }
    }
    assert!(diamonds > 1000 && rows > 10_000, "{diamonds} {rows}");
}

#[test]
fn explain_and_setting() {
    let mut s = setup();
    let sql = "SELECT * FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.d < z.d";
    assert_eq!(
        plan(&mut s, sql),
        "Diamond Join
  Hash Cond: ((x.a = y.a) AND (y.b = z.b))
  Join Filter: (x.d < z.d)
  ->  Seq Scan on t0 x
  ->  Hash
        ->  Seq Scan on t1 y
  ->  Hash
        ->  Seq Scan on t2 z"
    );
    // a join of two is an ordinary hash join
    assert!(plan(&mut s, "SELECT * FROM t0 x, t1 y WHERE x.a = y.a").contains("Hash Join"));
    // an index is used unless told otherwise
    let sql = "SELECT * FROM t0 x JOIN t1 y ON x.c = y.c JOIN t3 z ON y.a = z.a";
    assert!(plan(&mut s, sql).contains("Index Scan"));
    mode(&mut s, "force");
    assert!(plan(&mut s, sql).starts_with("Diamond Join"));
    assert!(run(&mut s, "SET rustyelephant.diamond_join = maybe").unwrap_err().contains("22023"));
}

/// Joins that are, contain or are next to something LATERAL
const LATERAL: [&str; 8] = [
    // the joins inside read the row in front
    "SELECT o.a, q.* FROM t3 o, LATERAL (SELECT x.b, z.c FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.b = o.b ORDER BY 1, 2 LIMIT 3) q",
    "SELECT o.a, q.n FROM t3 o LEFT JOIN LATERAL (SELECT count(*) n FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND z.c = o.c) q ON true",
    "SELECT o.a, q.a FROM t3 o CROSS JOIN LATERAL (SELECT x.a + o.a AS a FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.b = o.b) q",
    "SELECT * FROM t0 x, t1 y, t2 z, LATERAL (SELECT x.a + z.a AS s OFFSET 0) l WHERE x.a = y.a AND y.b = z.b AND l.s > 2",
    "SELECT * FROM t0 x, t1 y, t2 z, generate_series(1, x.a) g WHERE x.a = y.a AND y.b = z.b AND g = z.a",
    "SELECT * FROM t3 o JOIN t0 x ON x.c = o.c JOIN t1 y ON x.a = y.a JOIN generate_series(0, o.a) g ON g = y.b",
    "SELECT * FROM t0 x JOIN LATERAL (SELECT * FROM t1 WHERE t1.a = x.a) y ON true JOIN LATERAL (SELECT * FROM t2 WHERE t2.b = y.b) z ON true JOIN t3 w ON w.c = z.c",
    "SELECT * FROM (SELECT p.*, q.b AS qb FROM v p, LATERAL (SELECT y.b FROM t1 y, t2 z, t3 w WHERE y.b = z.b AND z.a = w.a AND y.a = p.a) q) r WHERE r.a = 2",
];

#[test]
fn views_subqueries_and_limits() {
    let mut s = setup();
    run(&mut s, "CREATE VIEW v AS SELECT x.a, y.b, z.c FROM t0 x JOIN t1 y ON x.a = y.a JOIN t2 z ON y.b = z.b").unwrap();
    for sql in LATERAL.into_iter().chain([
        "SELECT * FROM v WHERE a = 2",
        "SELECT * FROM v JOIN t4 ON t4.a = v.a JOIN t3 ON t3.c = v.c",
        "SELECT v.a, count(*) FROM v GROUP BY v.a",
        "SELECT a, (SELECT count(*) FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.b = o.b) FROM t3 o",
        "SELECT * FROM t3 o WHERE EXISTS (SELECT 1 FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND z.c = o.c)",
        "SELECT o.a, q.n FROM t3 o LEFT JOIN (SELECT x.a, count(*) n FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b GROUP BY x.a) q ON q.a = o.a",
        "SELECT count(*) FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.a > 100",
        "SELECT count(*) FROM (SELECT x.a FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b LIMIT 5) q",
        // NULLs in an array key are equal, as they are to =
        "SELECT count(*) FROM t0 x, t1 y, t2 z WHERE ARRAY[x.a] = ARRAY[y.a] AND ARRAY[y.a] = ARRAY[z.a]",
        "SELECT count(*) FROM t0 x, t1 y, t2 z WHERE x.a::float8 = y.d::float8 AND y.d = z.d",
        // grouping sets: an empty one has a row even if the join has none
        "SELECT count(*) FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b GROUP BY GROUPING SETS ((), ())",
        "SELECT count(*) FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.a > 100 GROUP BY ROLLUP (x.a)",
        "SELECT x.a, z.c, GROUPING(x.a, z.c), count(*), sum(y.b) FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b GROUP BY CUBE (x.a, z.c)",
        "SELECT j.a, count(*) FROM (t0 x JOIN t1 y USING (a) JOIN t2 z USING (a)) AS j (a) GROUP BY ROLLUP (j.a) HAVING count(*) > 2",
        // rows compared with subqueries, whose joins they are
        "SELECT count(*) FROM t3 WHERE (a, b) IN (SELECT x.a, z.b FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b)",
        "SELECT count(*) FROM t3 WHERE a < ALL (SELECT x.a FROM t0 x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.a > 3)",
    ]) {
        mode(&mut s, "off");
        let want = sorted(run(&mut s, sql).unwrap());
        for m in ["on", "force"] {
            mode(&mut s, m);
            assert_eq!(sorted(run(&mut s, sql).unwrap()), want, "{m}: {sql}");
        }
    }
    mode(&mut s, "on");
    assert!(plan(&mut s, LATERAL[0]).contains("Diamond Join"));
    let sql = "UPDATE t4 SET c = 'u' FROM t0 x, t1 y WHERE t4.a = x.a AND x.c = y.c RETURNING t4.a";
    assert!(run(&mut s, sql).is_ok());
}

/// Row-level security: a condition of the user must not see a row that a
/// policy hides, or it could tell what is in it. leak() fails if it does.
#[test]
fn hidden_rows_stay_hidden() {
    let mut s = setup();
    let must = |s: &mut Session, sql: &str| run(s, sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    must(
        &mut s,
        "CREATE TABLE sec (a int, b bigint, hidden bool, owner text);
         INSERT INTO sec SELECT a, b, h, CASE WHEN h THEN 'boss' ELSE 'joe' END FROM generate_series(0, 5) a, generate_series(0, 4) b, (VALUES (true), (false)) v(h);
         CREATE TABLE boss (name text); INSERT INTO boss VALUES ('boss');
         CREATE FUNCTION leak(h bool) RETURNS bool LANGUAGE plpgsql IMMUTABLE COST 0.0001 AS $$ BEGIN IF h THEN RAISE EXCEPTION 'saw a hidden row'; END IF; RETURN true; END $$;
         CREATE FUNCTION leak(n int, h bool) RETURNS int LANGUAGE plpgsql IMMUTABLE COST 0.0001 AS $$ BEGIN IF h THEN RAISE EXCEPTION 'saw a hidden row'; END IF; RETURN n; END $$;
         ALTER TABLE sec ENABLE ROW LEVEL SECURITY;
         CREATE VIEW barrier WITH (security_barrier) AS SELECT x.a, y.b, x.hidden FROM sec x JOIN t1 y ON x.a = y.a JOIN t2 z ON y.b = z.b WHERE NOT x.hidden;
         CREATE VIEW plain AS SELECT * FROM sec;
         CREATE ROLE joe; GRANT SELECT ON ALL TABLES IN SCHEMA public TO joe; GRANT CREATE ON SCHEMA public TO joe",
    );
    let policies = [
        "NOT hidden",
        "owner = 'joe'",
        // these cannot be checked without a subquery
        "NOT EXISTS (SELECT 1 FROM boss WHERE boss.name = sec.owner)",
        "owner NOT IN (SELECT name FROM boss)",
        "(SELECT count(*) FROM boss WHERE boss.name = owner) = 0",
    ];
    let mut rows = 0;
    for policy in policies {
        must(&mut s, &format!("RESET ROLE; DROP POLICY IF EXISTS p ON sec; CREATE POLICY p ON sec USING ({policy}); SET ROLE joe"));
        for sql in [
            "SELECT * FROM sec x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(x.hidden)",
            "SELECT * FROM t1 y, sec x, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(x.hidden) AND x.b < z.b",
            // with columns of two tables, so that it is a condition of the join
            "SELECT * FROM t1 y, t2 z, sec x WHERE x.a = y.a AND y.b = z.b AND leak(y.b::int, x.hidden) > 1",
            "SELECT * FROM t1 y, t2 z, sec x WHERE x.a = y.a AND y.b = z.b AND leak(z.b::int, x.hidden) = y.b",
            // in a join key
            "SELECT * FROM sec x, t1 y, t2 z WHERE leak(x.a, x.hidden) = y.a AND y.b = z.b",
            "SELECT count(*) FROM t1 y, t2 z, sec x WHERE leak(x.a, x.hidden) = y.a AND y.b = z.b",
            // twice, in subqueries, in a view and in LATERAL
            "SELECT * FROM sec x, sec y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(x.hidden) AND leak(y.hidden) AND leak(1, x.hidden OR y.hidden) = 1",
            "SELECT * FROM (SELECT * FROM sec OFFSET 0) x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(x.hidden)",
            "SELECT q.b FROM (SELECT x.b, x.hidden FROM sec x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b) q WHERE leak(q.hidden)",
            "SELECT * FROM t1 y, t2 z, LATERAL (SELECT * FROM sec x WHERE x.a = y.a AND leak(x.hidden)) q WHERE y.b = z.b",
            "SELECT * FROM t3 o WHERE EXISTS (SELECT 1 FROM sec x, t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND x.b = o.b AND leak(x.hidden))",
            "SELECT * FROM barrier v, t3 w, t4 u WHERE v.a = w.a AND w.b = u.b AND leak(v.hidden)",
            "SELECT v.a FROM barrier v WHERE leak(v.hidden)",
            "SELECT * FROM sec x JOIN t1 y ON x.a = y.a JOIN t2 z ON y.b = z.b AND leak(y.a, x.hidden) = y.a LEFT JOIN t3 w ON w.a = x.a AND leak(x.hidden)",
        ] {
            mode(&mut s, "off");
            let want = run(&mut s, sql).map(sorted);
            for m in ["on", "force"] {
                mode(&mut s, m);
                let got = run(&mut s, sql).map(sorted);
                assert!(got.is_ok(), "{policy}: {m} (off: {}): {got:?}: {sql}", if want.is_ok() { "ok" } else { "fails too" });
                assert_eq!(got, want, "{policy}: {m}: {sql}");
                rows += got.unwrap().len();
            }
        }
    }
    // statements that change the rows, which also have the policy's condition
    must(&mut s, "RESET ROLE; GRANT ALL ON ALL TABLES IN SCHEMA public TO joe; CREATE VIEW upd WITH (security_barrier) AS SELECT * FROM sec WHERE NOT hidden");
    for policy in policies {
        must(&mut s, &format!("RESET ROLE; DROP POLICY IF EXISTS p ON sec; CREATE POLICY p ON sec USING ({policy}); GRANT ALL ON upd TO joe; SET ROLE joe"));
        for sql in [
            "UPDATE sec x SET b = x.b FROM t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(x.hidden) RETURNING x.a, x.b",
            "UPDATE sec x SET b = x.b FROM t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(y.a, x.hidden) = y.a RETURNING x.a, x.b",
            "UPDATE upd x SET b = x.b FROM t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(y.a, x.hidden) = y.a RETURNING x.a, x.b",
            "UPDATE t0 u SET c = u.c FROM sec x, t1 y WHERE u.a = x.a AND x.b = y.b AND leak(u.a, x.hidden) = u.a RETURNING u.a, u.b",
            "DELETE FROM sec x USING t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(y.a, x.hidden) = y.a RETURNING x.a, x.b",
            "DELETE FROM upd x USING t1 y, t2 z WHERE x.a = y.a AND y.b = z.b AND leak(y.a, x.hidden) = y.a RETURNING x.a, x.b",
            "WITH m AS (MERGE INTO sec x USING (SELECT DISTINCT y.a FROM t1 y JOIN t2 z ON y.b = z.b) q ON x.a = q.a AND leak(x.hidden) WHEN MATCHED AND leak(q.a, x.hidden) = q.a THEN UPDATE SET b = x.b RETURNING x.a, x.b) SELECT * FROM m",
        ] {
            let mut want = None;
            for m in ["off", "on", "force"] {
                mode(&mut s, m);
                must(&mut s, "BEGIN");
                let got = run(&mut s, sql).map(sorted);
                must(&mut s, "ROLLBACK");
                if m == "off" && got.is_err() {
                    // not of these joins: a condition on the table alone goes
                    // to its scan, while a policy with a correlated subquery
                    // stays above it
                    assert!(policy.contains("count(*)") && sql.contains("leak(x.hidden)"), "{policy}: {got:?}: {sql}");
                    break;
                }
                assert!(got.is_ok(), "{policy}: {m}: {got:?}: {sql}");
                assert_eq!(*want.get_or_insert_with(|| got.clone()).as_ref().unwrap(), got.unwrap(), "{policy}: {m}: {sql}");
            }
        }
    }
    assert!(rows > 1000, "{rows}");
    // a join with a table that has a policy is still a diamond
    must(&mut s, "RESET ROLE; DROP POLICY p ON sec; CREATE POLICY p ON sec USING (NOT hidden); SET ROLE joe");
    mode(&mut s, "on");
    assert!(plan(&mut s, "SELECT * FROM t1 y, sec x, t2 z WHERE x.a = y.a AND y.b = z.b").contains("Diamond Join"));
}

/// The costs of EXPLAIN: as many rows as for the plan it replaces
#[test]
fn estimated_rows() {
    let mut s = setup();
    run(&mut s, "ANALYZE").unwrap();
    let top = |s: &mut Session, sql: &str| -> (f64, f64, String) {
        let plan: Vec<String> = run(s, &format!("EXPLAIN {sql}")).unwrap().into_iter().map(|r| r[0].to_text().unwrap()).collect();
        let part = |name: &str, end: char| plan[0].split(name).nth(1).unwrap().split(end).next().unwrap().to_string();
        let total = part("cost=", ' ').split("..").nth(1).unwrap().parse().unwrap();
        (part("rows=", ' ').parse().unwrap(), total, plan.join("\n"))
    };
    for sql in [
        "SELECT * FROM t1 x, t2 y, t3 z WHERE x.a = y.a AND y.b = z.b",
        "SELECT * FROM t1 x, t2 y, t3 z WHERE x.a = y.a AND y.b = z.b AND x.b < z.a",
        "SELECT * FROM t1 x, t2 y, t3 z, t4 u WHERE x.a = y.a AND y.b = z.b AND u.a = x.a AND x.b > 2",
    ] {
        mode(&mut s, "off");
        let (want, _, _) = top(&mut s, sql);
        mode(&mut s, "force");
        let (rows, total, plan) = top(&mut s, sql);
        assert!(plan.starts_with("Diamond Join"), "{plan}");
        assert!(rows <= want * 1.5 + 1.0 && want <= rows * 1.5 + 1.0, "{want}: {plan}");
        assert!(total > 0.0 && total.is_finite(), "{plan}");
    }
}
