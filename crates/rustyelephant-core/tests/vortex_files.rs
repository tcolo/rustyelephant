//! A Vortex file must give the results of the table it was written from,
//! with and without the vectorized executor: generated queries over both.

use rustyelephant_core::{Database, Datum, Session};

fn run(s: &mut Session, sql: &str) -> Result<Vec<Vec<Datum>>, String> {
    let mut last = Ok(vec![]);
    for r in s.execute_sql(sql) {
        last = r.map(|x| x.rows).map_err(|e| format!("{} ({})", e.message, e.sqlstate));
    }
    last
}

fn text(v: Vec<Vec<Datum>>) -> Vec<String> {
    let mut out: Vec<String> = v.iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.0 >> 33) as usize % n
    }
    fn pick<'a>(&mut self, v: &[&'a str]) -> &'a str {
        v[self.below(v.len())]
    }
}

struct Files(std::path::PathBuf);
impl Files {
    fn new(name: &str) -> Files {
        let d = std::env::temp_dir().join(format!("rustyelephant-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        Files(d)
    }
    fn path(&self, f: &str) -> String {
        self.0.join(f).to_str().unwrap().to_string()
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const COLUMNS: &str = "a smallint, b int, c bigint, d real, e double precision, f numeric(9,2), g text, h date, i timestamp, j timestamptz, k bool, l numeric(38,10)";

/// Few values, with extremes and NULLs, over more than one batch
fn setup(files: &Files) -> Session {
    let mut s = Session::new(Database::new("postgres"), "postgres");
    run(&mut s, &format!("CREATE TABLE t ({COLUMNS})")).unwrap();
    let mut rng = Rng(5);
    let mut rows = Vec::new();
    for n in 0..5000 {
        let edge = rng.below(400) == 0;
        let v = [
            rng.pick(if edge { &["32767", "-32768"] } else { &["0", "1", "2", "-3", "7"] }).to_string(),
            if edge { rng.pick(&["2147483647", "-2147483648"]).to_string() } else { (rng.below(50) as i64 - 10).to_string() },
            if edge { rng.pick(&["9223372036854775807", "-9223372036854775808"]).to_string() } else { (rng.below(40) as i64 * 100_000_000_000).to_string() },
            rng.pick(&["0", "1.5", "-2.25", "3e10", "'NaN'", "'Infinity'", "'-0'"]).to_string(),
            rng.pick(if edge { &["'-Infinity'", "1e300", "'NaN'"] } else { &["0", "0.1", "-7.25", "123456.789", "'-0'"] }).to_string(),
            format!("{}.{:02}", rng.below(200) as i64 - 100, rng.below(100)),
            rng.pick(&["''", "'a'", "'B'", "'ab%'", "'größe'", "'zebra'", "'日本'"]).to_string(),
            format!("DATE '2000-01-01' + {}", rng.below(60) as i64 - 30),
            format!("TIMESTAMP '1999-12-31 12:00' + {} * INTERVAL '7 hours'", rng.below(30)),
            format!("TIMESTAMPTZ '1969-12-31 12:00Z' + {} * INTERVAL '7 hours'", rng.below(30)),
            rng.pick(&["true", "false"]).to_string(),
            rng.pick(&["0", "1.0000000001", "-9999999999999999999999999999.9999999999", "9999999999999999999999999999.9999999999"]).to_string(),
        ];
        // the last rows have no NULLs: a batch without a mask
        let v: Vec<String> = v.into_iter().map(|x| if n < 4200 && rng.below(9) == 0 { "NULL".into() } else { x }).collect();
        rows.push(format!("({})", v.join(", ")));
    }
    for c in rows.chunks(500) {
        run(&mut s, &format!("INSERT INTO t VALUES {}", c.join(", "))).unwrap();
    }
    run(&mut s, &format!("COPY t TO '{}' (FORMAT vortex)", files.path("t.vortex"))).unwrap();
    s
}

/// The results over the table, and over the file in both ways
fn three(s: &mut Session, files: &Files, sql: &str) -> [Result<Vec<String>, String>; 3] {
    let file = sql.replace("FROM t", &format!("FROM read_vortex('{}') t", files.path("t.vortex")));
    let mut go = |set: &str, sql: &str| {
        run(s, &format!("SET rustyelephant.vectorize = {set}")).unwrap();
        run(s, sql).map(text)
    };
    [go("on", sql), go("on", &file), go("off", &file)]
}

fn number(r: &mut Rng) -> &'static str {
    r.pick(&[
        "a", "b", "c", "d", "e", "f", "l", "a + 1", "b * 2", "b - a", "c / 7", "b % 5", "-b", "f + 1", "f * f", "f * 1.5", "f - b", "l * 2", "l + 0.00001", "e * 2", "e + 1.5", "e - e", "e / 3", "d + d", "b::bigint",
        "a::int + b", "b::float8", "f::float8", "b::numeric", "length(g)", "CASE WHEN k THEN b ELSE a END", "coalesce(b, -1)", "abs(f)",
    ])
}

fn condition(r: &mut Rng) -> String {
    let op = r.pick(&["=", "<>", "<", "<=", ">", ">="]);
    match r.below(16) {
        0 => format!("a {op} {}", r.pick(&["1", "0", "40000", "2::bigint"])),
        1 => format!("b {op} {}", r.pick(&["7", "2147483647", "9999999999", "a"])),
        2 => format!("{} {op} c", r.pick(&["100000000000", "0", "b"])),
        3 => format!("d {op} {}", r.pick(&["'NaN'", "1.5", "0"])),
        4 => format!("e {op} {}", r.pick(&["'NaN'", "0.1", "0", "d"])),
        5 => format!("f {op} {}", r.pick(&["10", "10.5", "10.123", "1e20", "l", "b"])),
        6 => format!("g {op} {}", r.pick(&["'a'", "'größe'", "''", "'b'"])),
        7 => format!("h {op} DATE '2000-01-03'"),
        8 => format!("i {op} TIMESTAMP '2000-01-02 09:00'"),
        9 => format!("j {op} {}", r.pick(&["TIMESTAMPTZ '1970-01-01 00:00Z'", "'infinity'"])),
        10 => r.pick(&["k", "NOT k", "k IS NOT TRUE", "k = (b > 3)", "k IS NULL"]).into(),
        11 => format!("{} IS {}NULL", r.pick(&["a", "e", "f", "g", "h", "b + 0"]), r.pick(&["", "NOT "])),
        12 => format!("b {}IN (1, 2, 3, 30)", r.pick(&["", "NOT "])),
        13 => format!("g {}LIKE {}", r.pick(&["", "NOT "]), r.pick(&["'%b%'", "'a_\\%'", "'zeb%'"])),
        14 => format!("({} OR {})", condition(r), condition(r)),
        _ => format!("NOT ({} AND {})", condition(r), condition(r)),
    }
}

#[test]
fn same_results() {
    let files = Files::new("same");
    let mut s = setup(&files);
    let mut r = Rng(17);
    let (mut rows, mut errors) = (0, 0);
    for _ in 0..1200 {
        // (conditions here cannot fail: which of two errors comes first is
        // not defined)
        let tail = match r.below(4) {
            0 => String::new(),
            n => format!(" WHERE {}", (0..n).map(|_| condition(&mut r)).collect::<Vec<_>>().join(" AND ")),
        };
        let agg = |r: &mut Rng| {
            let f = r.pick(&["sum", "avg", "min", "max", "count", "stddev", "var_pop"]);
            let filter = if r.below(4) == 0 { format!(" FILTER (WHERE {})", condition(r)) } else { String::new() };
            format!("{f}({}){filter}", number(r))
        };
        let sql = match r.below(4) {
            0 => format!("SELECT {}, {}, g FROM t{tail}", number(&mut r), number(&mut r)),
            1 => format!("SELECT count(*), {}, {}, min(g), max(h), min(i), max(j), bool_and(k), min(a) FROM t{tail}", agg(&mut r), agg(&mut r)),
            2 => {
                let keys: Vec<&str> = (0..1 + r.below(3)).map(|_| r.pick(&["a", "b % 4", "d", "e", "f > 0", "g", "h", "i", "j", "k", "c", "l", "upper(g)", "f"])).collect();
                format!("SELECT {}, count(*), {}, {}, string_agg(g, ',') IS NULL FROM t{tail} GROUP BY {}", keys.join(", "), agg(&mut r), agg(&mut r), (1..=keys.len()).map(|n| n.to_string()).collect::<Vec<_>>().join(", "))
            }
            _ => format!("SELECT x, sum(y), count(DISTINCT y) FROM (SELECT g AS x, {} AS y FROM t{tail}) q GROUP BY x HAVING count(*) > 3", number(&mut r)),
        };
        let [table, fast, slow] = three(&mut s, &files, &sql);
        match &table {
            Ok(v) => rows += v.len(),
            Err(_) => errors += 1,
        }
        // (two columns can fail in different rows)
        if let (Err(_), Err(_), Err(_)) = (&table, &fast, &slow) {
            continue;
        }
        assert_eq!(fast, table, "vectorized: {sql}");
        assert_eq!(slow, table, "by rows: {sql}");
    }
    assert!(rows > 100_000 && (20..900).contains(&errors), "{rows} {errors}");
}

#[test]
fn errors_and_rights() {
    let files = Files::new("errors");
    let mut s = setup(&files);
    let t = files.path("t.vortex");
    let e = |s: &mut Session, sql: &str| run(s, sql).unwrap_err();
    // the same error as from the table
    for x in ["b + 2147483647", "1 / (b - 7)", "a * 32767::smallint", "c * 100", "e * 1e200 * 1e200", "b::smallint"] {
        let [table, fast, slow] = three(&mut s, &files, &format!("SELECT {x} FROM t"));
        assert!(table.is_err() && fast == table && slow == table, "{x}: {table:?} {fast:?} {slow:?}");
    }
    // AND does not evaluate what it need not
    let [table, fast, _] = three(&mut s, &files, "SELECT count(*) FILTER (WHERE b <> 7 AND 1 / (b::bigint - 7) = 0) FROM t");
    assert!(table.is_ok() && fast == table, "{table:?} {fast:?}");

    assert!(e(&mut s, "SELECT * FROM read_vortex('/no/such/file')").contains("58P01"));
    assert!(e(&mut s, "SELECT * FROM read_vortex('t.vortex')").contains("42602"));
    assert!(e(&mut s, "SELECT * FROM t, read_vortex(t.g)").contains("string constant"));
    let junk = files.path("junk");
    std::fs::write(&junk, "not a vortex file at all").unwrap();
    assert!(e(&mut s, &format!("SELECT * FROM read_vortex('{junk}')")).contains("58030"));
    let out = files.path("out.vortex");
    for (q, m) in [
        ("SELECT 1.5 AS x", "cannot be written"),
        ("SELECT ARRAY[1] AS x", "cannot be written"),
        ("SELECT 'NaN'::numeric(5,2) AS x", "cannot be written"),
        ("SELECT DATE 'infinity' AS x", "cannot be written"),
        ("SELECT TIMESTAMP 'infinity' AS x", "cannot be written"),
        ("SELECT 1 AS x, 2 AS x", "more than once"),
    ] {
        assert!(e(&mut s, &format!("COPY ({q}) TO '{out}' (FORMAT vortex)")).contains(m), "{q}");
        // and nothing is left behind
        assert!(!std::path::Path::new(&out).exists() && std::fs::read_dir(&files.0).unwrap().count() == 2, "{q}");
    }
    assert!(e(&mut s, "COPY t TO STDOUT (FORMAT vortex)").contains("0A000"));
    assert!(e(&mut s, &format!("COPY t FROM '{t}' (FORMAT vortex)")).contains("0A000"));

    run(&mut s, "CREATE ROLE joe; SET ROLE joe").unwrap();
    assert!(e(&mut s, &format!("SELECT * FROM read_vortex('{t}')")).contains("42501"));
    run(&mut s, "RESET ROLE; GRANT pg_read_server_files TO joe; SET ROLE joe").unwrap();
    assert!(run(&mut s, &format!("SELECT count(*) FROM read_vortex('{t}')")).is_ok());
}

#[test]
fn in_other_plans() {
    let files = Files::new("plans");
    let mut s = setup(&files);
    let t = files.path("t.vortex");
    for sql in [
        "SELECT * FROM t LIMIT 5",
        "SELECT t.b, y.g FROM t JOIN (VALUES (3, 'q'), (4, 'r')) y(b, g) ON t.b = y.b",
        "SELECT count(*) FROM t WHERE b > (SELECT avg(b) FROM t)",
        "SELECT v.n, (SELECT count(*) FROM t WHERE b = v.n) FROM generate_series(1, 5) v(n)",
        "SELECT g, count(*) FROM t WHERE b = ANY (ARRAY[1, 2]) GROUP BY g ORDER BY g",
        "SELECT count(*) FROM t WHERE false",
        // grouping sets
        "SELECT g, k, GROUPING(g, k), count(*), sum(f), avg(b), min(h) FROM t WHERE b > 0 GROUP BY CUBE (g, k)",
        "SELECT a, count(*) FROM t GROUP BY ROLLUP (a) HAVING count(*) > 10",
        "SELECT count(*), sum(b) FROM t WHERE b > 1000000000000 GROUP BY GROUPING SETS ((), (), (a))",
        // LATERAL: a scan that is run for each row of the item before it
        "SELECT v.n, q.* FROM generate_series(1, 4) v(n), LATERAL (SELECT count(*), sum(f) FROM t WHERE b = v.n AND c > v.n * 2) q",
        "SELECT v.n, q.g FROM generate_series(1, 4) v(n) LEFT JOIN LATERAL (SELECT g, b::bigint + v.n AS s FROM t WHERE b % 7 = v.n ORDER BY g, b LIMIT 2) q ON true",
        "SELECT count(*) FROM generate_series(1, 4) v(n), LATERAL (SELECT * FROM t OFFSET 0) q WHERE q.a = v.n",
        "SELECT count(*) FROM t WHERE (b, a) IN (SELECT n, n FROM generate_series(1, 9) n)",
        "SELECT count(*) FROM (SELECT generate_series(1, a) + b::bigint AS s FROM t WHERE a < 9) q WHERE s > 3",
        "SELECT x.b, y.c, count(*) FROM (SELECT * FROM t WHERE b < 4) x JOIN (SELECT * FROM t WHERE c < 500000000000) y ON x.b = y.a JOIN (VALUES (0), (1), (2)) z(n) ON z.n = y.a GROUP BY 1, 2",
        "SELECT sum(b) FROM t WHERE b > 1000000000000",
    ] {
        let [table, fast, slow] = three(&mut s, &files, sql);
        assert!(table.is_ok(), "{sql}: {table:?}");
        assert_eq!((&fast, &slow), (&table, &table), "{sql}");
    }
    // (LATERAL means nothing for a function of a constant)
    let n = run(&mut s, &format!("SELECT count(*) FROM (VALUES (1), (2)) v(n), LATERAL read_vortex('{t}') f WHERE f.b = v.n")).unwrap();
    assert_eq!(n, run(&mut s, "SELECT count(*) FROM t WHERE b IN (1, 2)").unwrap());
    // no rows, and a view over a file that then changes
    run(&mut s, &format!("COPY (SELECT * FROM t WHERE false) TO '{t}.0' (FORMAT vortex); CREATE VIEW v AS SELECT * FROM read_vortex('{t}.0')")).unwrap();
    assert_eq!(run(&mut s, "SELECT count(*), sum(b) FROM v").unwrap(), [[Datum::Int8(0), Datum::Null]]);
    run(&mut s, &format!("COPY t TO '{t}.0' (FORMAT vortex)")).unwrap();
    assert_eq!(run(&mut s, "SELECT count(*) FROM v").unwrap(), [[Datum::Int8(5000)]]);
}

/// Rows that a view or a policy hides must not get to a function
#[test]
fn hidden_rows_stay_hidden() {
    let files = Files::new("hidden");
    let mut s = setup(&files);
    let must = |s: &mut Session, sql: &str| run(s, sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    let (sec, all, seen) = (files.path("sec.vortex"), files.path("all.vortex"), files.path("seen.vortex"));
    must(
        &mut s,
        &format!(
            "CREATE TABLE sec (a int, b int, hidden bool, owner text);
             INSERT INTO sec SELECT g % 7, g, g % 3 = 0, CASE WHEN g % 3 = 0 THEN 'boss' ELSE 'joe' END FROM generate_series(1, 5000) g;
             COPY sec TO '{sec}' (FORMAT vortex);
             CREATE TABLE boss (name text); INSERT INTO boss VALUES ('boss');
             CREATE FUNCTION leak(h bool) RETURNS bool LANGUAGE plpgsql IMMUTABLE COST 0.0001 AS $$ BEGIN IF h THEN RAISE EXCEPTION 'saw a hidden row'; END IF; RETURN true; END $$;
             CREATE FUNCTION leak(n int, h bool) RETURNS int LANGUAGE plpgsql IMMUTABLE COST 0.0001 AS $$ BEGIN IF h THEN RAISE EXCEPTION 'saw a hidden row'; END IF; RETURN n; END $$;
             CREATE TABLE small (a int, b int); INSERT INTO small SELECT g, g % 4 FROM generate_series(0, 6) g;
             ALTER TABLE sec ENABLE ROW LEVEL SECURITY;
             CREATE ROLE joe; GRANT pg_write_server_files, pg_read_server_files TO joe; GRANT SELECT ON ALL TABLES IN SCHEMA public TO joe"
        ),
    );
    let conditions = ["NOT hidden", "owner = 'joe'", "owner <> 'boss' AND b > 0", "upper(owner) = 'JOE'", "NOT EXISTS (SELECT 1 FROM boss WHERE name = owner)", "(SELECT count(*) FROM boss WHERE name = owner) = 0"];
    for c in conditions {
        must(&mut s, &format!("RESET ROLE; DROP VIEW IF EXISTS v; CREATE VIEW v WITH (security_barrier) AS SELECT * FROM read_vortex('{sec}') WHERE {c}; GRANT SELECT ON v TO joe; DROP POLICY IF EXISTS p ON sec; CREATE POLICY p ON sec USING ({c}); SET ROLE joe"));
        for sql in [
            "SELECT * FROM v WHERE leak(hidden)",
            "SELECT a, b FROM v WHERE leak(a, hidden) = 3 AND b < 1000",
            "SELECT count(*) FROM v WHERE leak(hidden) AND a = 1",
            "SELECT a, count(*), sum(b), min(leak(b, hidden)) FROM v GROUP BY a",
            "SELECT leak(a, hidden), max(b) FROM v WHERE a <> 2 GROUP BY 1",
            "SELECT * FROM v, small s WHERE v.a = s.a AND leak(v.hidden) AND v.b < 200",
            "SELECT count(*) FROM v, small s, small t WHERE v.a = s.a AND s.b = t.b AND leak(t.a, v.hidden) = t.a",
            "SELECT count(*) FROM v LEFT JOIN small s ON v.a = s.a AND leak(s.a, v.hidden) = s.a WHERE leak(v.hidden)",
            "SELECT count(*) FROM v, sec x WHERE v.b = x.b AND leak(v.hidden) AND leak(x.hidden)",
            "SELECT count(*) FROM v, sec x WHERE v.b = x.b AND leak(1, v.hidden OR x.hidden) = 1",
            "SELECT s.a FROM small s WHERE EXISTS (SELECT 1 FROM v WHERE v.a = s.a AND leak(v.hidden) AND v.b > 4990)",
        ] {
            let [table, off, on] = three(&mut s, &files, sql);
            assert!(on.is_ok(), "{c}: {on:?}: {sql}");
            assert_eq!(off, on, "{c}: {sql}");
            assert_eq!(table, on, "{c}: {sql}");
        }
        // a file has only the rows that its writer may see
        must(&mut s, &format!("COPY sec TO '{seen}' (FORMAT vortex)"));
        let n = |s: &mut Session, q: &str| text(must(s, q));
        assert_eq!(n(&mut s, &format!("SELECT count(*), count(*) FILTER (WHERE hidden) FROM read_vortex('{seen}')")), n(&mut s, "SELECT count(*), 0::bigint FROM sec"), "{c}");
        must(&mut s, &format!("RESET ROLE; COPY sec TO '{all}' (FORMAT vortex)"));
        assert_eq!(n(&mut s, &format!("SELECT count(*) FROM read_vortex('{all}')")), n(&mut s, "SELECT 5000::bigint"), "{c}");
    }
}

#[test]
fn estimated_rows() {
    let files = Files::new("estimates");
    let mut s = setup(&files);
    let plan = run(&mut s, &format!("EXPLAIN SELECT * FROM read_vortex('{}') t", files.path("t.vortex"))).unwrap();
    let line = plan[0][0].to_text().unwrap();
    assert!(line.contains("rows=5000 "), "{line}");
}
