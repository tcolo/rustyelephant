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
    // it stands for hash joins: whether they are the best is the planner's
    // to say
    run(&mut s, "SET enable_mergejoin = off").unwrap();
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
    // an index is used if that is cheaper, unless told otherwise
    run(&mut s, "RESET enable_mergejoin; CREATE TABLE many (a int PRIMARY KEY, x int); INSERT INTO many SELECT i, i FROM generate_series(1, 5000) i; ANALYZE").unwrap();
    let sql = "SELECT * FROM t0 x JOIN t1 y ON x.c = y.c JOIN many z ON y.a = z.a";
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

/// The planner is told how many rows there are, and what they cost: about
/// what it says of the hash joins
#[test]
fn estimates() {
    let mut s = setup();
    run(&mut s, "CREATE TABLE big (a int, b int); INSERT INTO big SELECT i % 500, i % 50 FROM generate_series(1, 20000) i; CREATE TABLE da (a int, n int); INSERT INTO da SELECT i, i FROM generate_series(0, 499) i; CREATE TABLE db (b int, m int); INSERT INTO db SELECT i, i FROM generate_series(0, 49) i").unwrap();
    run(&mut s, "ANALYZE").unwrap();
    let sql = "EXPLAIN SELECT * FROM big x JOIN da ON da.a = x.a JOIN db ON db.b = x.b WHERE da.n < 100";
    let mut numbers = |m: &str| -> (String, f64, f64) {
        mode(&mut s, m);
        let line = run(&mut s, sql).unwrap()[0][0].to_text().unwrap();
        let after = |k: &str| line.split(k).nth(1).unwrap().split(' ').next().unwrap().trim_start_matches(|c: char| c == '=').parse::<f64>().unwrap();
        (line.clone(), after(".."), after("rows="))
    };
    let (off, on) = (numbers("off"), numbers("on"));
    assert!(off.0.starts_with("Hash Join") && on.0.starts_with("Diamond Join"), "{} / {}", off.0, on.0);
    assert!((0.8..1.25).contains(&(on.2 / off.2)) && (0.5..2.0).contains(&(on.1 / off.1)), "{} / {}", off.0, on.0);
}
