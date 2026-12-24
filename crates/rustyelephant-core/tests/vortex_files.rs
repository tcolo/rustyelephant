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

/// Small tables with few values and NULLs, a large one, and one with a
/// unique key; each is a file too
fn join_setup(files: &Files) -> Session {
    let mut s = Session::new(Database::new("postgres"), "postgres");
    let mut r = Rng(23);
    for (t, n, k) in [("s0", 14, 6), ("s1", 20, 6), ("s2", 9, 6), ("big", 5000, 400), ("dim", 400, 400)] {
        run(&mut s, &format!("CREATE TABLE {t} (a int, b bigint, c text, d numeric(8,2), e date, f float8)")).unwrap();
        let rows: Vec<String> = (0..n)
            .map(|i| {
                let mut v = |k: usize, f: &dyn Fn(usize) -> String| if r.below(12) == 0 { "NULL".to_string() } else { f(r.below(k)) };
                let a = if t == "dim" { i.to_string() } else { v(k, &|x| x.to_string()) };
                let b = v(k, &|x| x.to_string());
                let c = if t == "dim" { format!("'{i}'") } else { v(k, &|x| format!("'{x}'")) };
                format!("({a}, {b}, {c}, {}, {}, {})", v(5, &|x| format!("{x}.50")), v(5, &|x| format!("DATE '2000-01-01' + {x}")), v(5, &|x| format!("{x} / 2.0")))
            })
            .collect();
        for c in rows.chunks(500) {
            run(&mut s, &format!("INSERT INTO {t} VALUES {}", c.join(", "))).unwrap();
        }
        run(&mut s, &format!("COPY {t} TO '{}' (FORMAT vortex)", files.path(t))).unwrap();
    }
    s
}

#[test]
fn joins() {
    let files = Files::new("joins");
    let mut s = join_setup(&files);
    let mut r = Rng(31);
    let (mut rows, mut large) = (0, 0);
    for round in 0..900 {
        let n = 2 + r.below(4);
        // at most one of the large ones where every row can have many matches
        let mut names: Vec<&str> = (0..n).map(|_| r.pick(&["s0", "s1", "s2"])).collect();
        let star = round % 3 == 0;
        if star {
            names = std::iter::once("big").chain((1..n.min(4)).map(|_| r.pick(&["dim", "dim", "s2"]))).collect();
            let at = r.below(names.len());
            names.swap(0, at);
        }
        let n = names.len();
        let mut conds = Vec::new();
        for i in 1..n + if star { 0 } else { r.below(3) } {
            let (x, y) = if i < n { (i, if star { names.iter().position(|t| *t == "big").unwrap().min(i - 1) } else { r.below(i) }) } else { (r.below(n), r.below(n)) };
            conds.push(match r.below(if star { 4 } else { 9 }) {
                0 => format!("x{x}.a = x{y}.a"),
                1 => format!("x{x}.c = x{y}.c"),
                2 => format!("x{x}.a = x{y}.b"),
                3 => format!("x{x}.a = x{y}.a AND x{x}.c = x{y}.a::text"),
                4 => format!("x{x}.d = x{y}.d"),
                5 => format!("x{x}.e = x{y}.e"),
                6 => format!("x{x}.f = x{y}.f"),
                7 => format!("x{x}.d = x{y}.a"),
                _ => format!("x{x}.a + 1 = x{y}.b"),
            });
        }
        let last = n - 1;
        match r.below(9) {
            0 => conds.push(format!("x0.d < x{last}.d")),
            1 => conds.push(format!("(x0.f > x1.f OR x{last}.a = 3)")),
            2 => conds.push("x0.e > DATE '2000-01-02'".into()),
            3 => conds.push(format!("x{last}.b % 3 = 1")),
            4 => conds.push("EXISTS (SELECT 1 FROM s2 z WHERE z.a = x1.a AND z.b <> x0.b)".into()),
            5 => conds.push("x1.c LIKE '%3%'".into()),
            _ => {}
        }
        let cond = conds.join(" AND ");
        let select = match r.below(6) {
            0 => format!("SELECT * FROM @ WHERE {cond}"),
            1 => format!("SELECT count(*) FROM @ WHERE {cond}"),
            2 => format!("SELECT count(*), count(*) FILTER (WHERE x0.a > 2), sum(x1.d), avg(x0.f), min(x{last}.c), max(x0.e) FROM @ WHERE {cond}"),
            3 => format!("SELECT x{last}.c, x0.e, count(*), sum(x0.d * x1.d), max(x1.b) FROM @ WHERE {cond} GROUP BY 1, 2"),
            4 => format!("SELECT x0.a + x1.b, upper(x{last}.c) FROM @ WHERE {cond}"),
            _ => format!("SELECT q.a, w.b, count(*) FROM (SELECT x0.a, x1.c FROM @ WHERE {cond}) q LEFT JOIN s2 w ON w.a = q.a GROUP BY 1, 2"),
        };
        let from = |file: &mut dyn FnMut(usize) -> bool| {
            let list: Vec<String> = names.iter().enumerate().map(|(i, t)| if file(i) { format!("read_vortex('{}') x{i}", files.path(t)) } else { format!("{t} x{i}") }).collect();
            select.replace('@', &list.join(", "))
        };
        let mut go = |diamond: &str, vectorize: &str, sql: &str| {
            run(&mut s, &format!("SET rustyelephant.diamond_join = {diamond}; SET rustyelephant.vectorize = {vectorize}")).unwrap();
            run(&mut s, sql).map(text)
        };
        let want = go("off", "off", &from(&mut |_| false));
        let some = r.below(n);
        for sql in [from(&mut |_| true), from(&mut |i| i == some), from(&mut |i| i != some)] {
            for (diamond, vectorize) in [("on", "on"), ("on", "on; SET rustyelephant.join_filters = off"), ("force", "on; RESET rustyelephant.join_filters"), ("on", "off"), ("off", "on")] {
                assert_eq!(go(diamond, vectorize, &sql), want, "{diamond} {vectorize}: {sql}");
            }
        }
        let n = want.unwrap().len();
        rows += n;
        large += (n > 2048) as usize;
    }
    assert!(rows > 50_000 && large > 5, "{rows} {large}");

    // LIMIT stops it, EXPLAIN ANALYZE counts, and a join in LATERAL
    let (big, dim) = (files.path("big"), files.path("dim"));
    run(&mut s, "RESET ALL").unwrap();
    let one = |s: &mut Session, sql: &str| run(s, sql).unwrap();
    assert_eq!(one(&mut s, &format!("SELECT x.a FROM read_vortex('{big}') x JOIN dim y ON x.a = y.a LIMIT 7")).len(), 7);
    run(&mut s, "SET rustyelephant.join_filters = off").unwrap();
    let plan = one(&mut s, &format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) SELECT y.c, count(*) FROM dim y JOIN read_vortex('{big}') x ON x.a = y.a GROUP BY 1"));
    let plan: Vec<String> = plan.into_iter().map(|r| r[0].to_text().unwrap()).collect();
    let total = one(&mut s, "SELECT count(*) FROM big x JOIN dim y ON x.a = y.a")[0][0].to_text().unwrap();
    assert!(plan.iter().any(|l| l.contains(&format!("Diamond Join (actual rows={total}.00 loops=1)"))), "{plan:#?}");
    assert!(plan.iter().any(|l| l.contains("Seq Scan on dim y (actual rows=400.00 loops=1)")), "{plan:#?}");
    assert!(plan.iter().any(|l| l.contains("read_vortex x (actual rows=5000.00 loops=1)")), "{plan:#?}");
    // grouping sets over a join, and over one without rows
    for tail in ["GROUP BY ROLLUP (y.c, x.e)", "AND x.a > 100000 GROUP BY GROUPING SETS ((), (x.e))", "GROUP BY GROUPING SETS ((), ())"] {
        let sql = |x: &str| format!("SELECT count(*) FROM {x} x JOIN dim y ON x.a = y.a WHERE x.a = x.a {tail}");
        let want = text(one(&mut s, &sql("big")));
        assert_eq!(text(one(&mut s, &sql(&format!("read_vortex('{big}')")))), want, "{tail}");
    }
    run(&mut s, "RESET rustyelephant.join_filters").unwrap();
    let lateral = |x: &str, y: &str| format!("SELECT v.a, q.* FROM s1 v, LATERAL (SELECT count(*), sum(x.d) FROM {x} x, {y} y WHERE x.a = y.a AND y.b = v.b) q");
    let want = text(one(&mut s, &lateral("big", "dim")));
    assert_eq!(text(one(&mut s, &lateral(&format!("read_vortex('{big}')"), &format!("read_vortex('{dim}')")))), want);
    assert_eq!(text(one(&mut s, &lateral(&format!("read_vortex('{big}')"), "dim"))), want);
}

/// A file that is large enough to read its join columns first
#[test]
fn join_filters() {
    let files = Files::new("filters");
    let mut s = Session::new(Database::new("postgres"), "postgres");
    let must = |s: &mut Session, sql: &str| run(s, sql).unwrap_or_else(|e| panic!("{e}: {sql}"));
    must(&mut s, "CREATE TABLE f (id int, a int, b bigint, c text, d date, p numeric(10,2))");
    for i in 0..3 {
        // (NULLs, and values that come in order)
        must(&mut s, &format!("INSERT INTO f SELECT g, nullif((g * 7919::bigint % 20000)::int, 13), g % 5000, 'c' || g % 300, date '2000-01-01' + g / 1000, g / 100.0 FROM generate_series({}, {}) g", i * 100_000 + 1, (i + 1) * 100_000));
    }
    must(&mut s, "CREATE TABLE x AS SELECT g AS a, 'n' || g % 25 AS n, g::bigint * 2 AS w, 'c' || g AS c, date '2000-01-01' + g AS d FROM generate_series(0, 19999) g");
    for t in ["f", "x"] {
        must(&mut s, &format!("COPY {t} TO '{}' (FORMAT vortex)", files.path(t)));
    }
    let (f, x) = (format!("read_vortex('{}')", files.path("f")), format!("read_vortex('{}')", files.path("x")));
    let explain = |s: &mut Session, sql: &str| -> u64 {
        // the rows that the scan of f gave
        let plan = must(s, &format!("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF) {sql}"));
        let line = plan.into_iter().map(|r| r[0].to_text().unwrap()).find(|l| l.contains("read_vortex f ")).expect("the scan");
        // ("never executed": none)
        line.split("rows=").nth(1).map_or(0, |n| n.split('.').next().unwrap().parse().unwrap())
    };
    let mut few = 0;
    for tail in [
        // read first: one row in 25, and by two relations
        "F f JOIN X x ON f.a = x.a WHERE x.n = 'n3'",
        "F f, X x, X y WHERE f.a = x.a AND f.b = y.w AND x.n = 'n3' AND y.n = 'n4'",
        "F f, X x, X y WHERE f.a = x.a AND f.b = y.w AND x.n = 'n3' AND f.id % 3 = 1 AND f.p > 100 AND f.p < y.a",
        // a list, a range, text, dates
        "F f JOIN X x ON f.a = x.a WHERE x.a IN (5, 13, 77)",
        "F f JOIN X x ON f.c = x.c WHERE x.a < 9",
        "F f JOIN X x ON f.d = x.d WHERE x.a BETWEEN 100 AND 150",
        "F f JOIN X x ON f.d = x.d AND f.a = x.a",
        "F f JOIN X x ON f.a = x.a AND f.b = x.w WHERE x.n = 'n7'",
        // nothing, and everything
        "F f JOIN X x ON f.a = x.a WHERE x.a = 13",
        "F f JOIN X x ON f.a = x.a WHERE x.a > 100000",
        "F f JOIN X x ON f.a = x.a",
        "F f JOIN X x ON f.a + 1 = x.a WHERE x.n = 'n3'",
        // a chain: x is narrowed by y, and f by what is left of x
        "F f JOIN X x ON f.b = x.a JOIN X y ON x.w = y.a WHERE y.n = 'n1'",
    ] {
        let sql = |f: &str, x: &str| format!("SELECT count(*), sum(f.p), min(f.c), max(f.d), min(f.id), sum(x.w) FROM {}", tail.replace("F f", &format!("{f} f")).replace("X x", &format!("{x} x")).replace("X y", &format!("{x} y")));
        let want = must(&mut s, &sql("f", "x"));
        for (a, b) in [(f.as_str(), x.as_str()), (f.as_str(), "x"), ("f", x.as_str())] {
            for on in ["on", "off"] {
                must(&mut s, &format!("SET rustyelephant.join_filters = {on}"));
                assert_eq!(must(&mut s, &sql(a, b)), want, "{on}: {}", sql(a, b));
            }
        }
        must(&mut s, "RESET rustyelephant.join_filters");
        few += (explain(&mut s, &sql(&f, "x")) < 300_000 / 10) as usize;
    }
    assert!(few >= 8, "{few}");
    // the same rows, in the same order
    let sql = |on: &str| format!("SET rustyelephant.join_filters = {on}; SELECT f.id, x.n FROM {f} f JOIN x ON f.a = x.a WHERE x.n = 'n3'");
    assert_eq!(must(&mut s, &sql("on")), must(&mut s, &sql("off")));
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
            // the file next to a table with a policy that the join has to check
            "SELECT x.a, y.b FROM read_vortex('@') y, sec x WHERE x.b = y.b AND leak(y.a, x.hidden) = y.a AND y.b < 900",
            "SELECT count(*) FROM read_vortex('@') y JOIN v ON v.b = y.b JOIN small s ON s.a = v.a WHERE leak(s.b, v.hidden) = s.b",
            "SELECT s.a FROM small s WHERE EXISTS (SELECT 1 FROM v WHERE v.a = s.a AND leak(v.hidden) AND v.b > 4990)",
        ] {
            let sql = &sql.replace('@', &sec);
            let [table, off, on] = three(&mut s, &files, sql);
            assert!(on.is_ok(), "{c}: {on:?}: {sql}");
            assert_eq!(off, on, "{c}: {sql}");
            assert_eq!(table, on, "{c}: {sql}");
            for set in ["join_filters = off", "diamond_join = force", "diamond_join = off"] {
                must(&mut s, &format!("SET rustyelephant.{set}"));
                assert_eq!(three(&mut s, &files, sql)[1], on, "{c}: {set}: {sql}");
            }
            must(&mut s, "RESET rustyelephant.diamond_join; RESET rustyelephant.join_filters");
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
