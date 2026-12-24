//! Row-level security and security_barrier views over tables USING vortex:
//! nothing about a hidden row gets out, wherever it lies (in a file, dead in
//! one, in the row store) and however the query is run. A condition that
//! fails or calls a function for a hidden row would tell of it.

use rustyelephant_core::storage::Options;
use rustyelephant_core::{Database, Datum, Session};

type Rows = Vec<Vec<Datum>>;

fn run(s: &mut Session, sql: &str) -> Result<(Rows, Vec<String>), String> {
    let mut last = Ok((vec![], vec![]));
    for r in s.execute_sql(sql) {
        last = r.map(|x| (x.rows, x.notices.into_iter().map(|n| n.1).collect())).map_err(|e| format!("{} ({})", e.message, e.sqlstate));
        if last.is_err() {
            break;
        }
    }
    last
}
fn ok(s: &mut Session, sql: &str) -> Rows {
    run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}")).0
}
fn sorted(v: &Rows) -> Vec<String> {
    let mut out: Vec<String> = v.iter().map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

struct Dir(std::path::PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("rustyelephant-vs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
}
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Ways to run a query
const WAYS: [&str; 5] = [
    "",
    "SET rustyelephant.vectorize = off;",
    "SET rustyelephant.diamond_join = force;",
    "SET rustyelephant.diamond_join = off;",
    "SET enable_hashjoin = off; SET enable_seqscan = off;",
];
const RESET: &str = "RESET rustyelephant.vectorize; RESET rustyelephant.diamond_join; RESET enable_hashjoin; RESET enable_seqscan";

/// Rows of tenant 'a' are nice. Those of 'b' are such that the conditions of
/// the tests fail for them: q is 0, n is no number.
fn setup(s: &mut Session) {
    for t in ["h", "v"] {
        let using = if t == "v" { " USING vortex" } else { "" };
        ok(s, &format!("CREATE TABLE {t} (id int PRIMARY KEY, tenant text, q int, n text, d numeric(8,2)){using}; CREATE INDEX ON {t} (q)"));
        ok(s, &format!("INSERT INTO {t} SELECT i, CASE WHEN i % 3 = 0 THEN 'a' ELSE 'b' END, CASE WHEN i % 3 = 0 THEN i % 50 + 1 ELSE 0 END, CASE WHEN i % 3 = 0 THEN i::text ELSE 'secret' || i END, i / 4.0 FROM generate_series(1, 6000) i"));
    }
    ok(s, "VACUUM (FREEZE) v");
    for t in ["h", "v"] {
        // some rows are in the row store, some dead in the file, and some
        // changed hands
        ok(s, &format!("UPDATE {t} SET d = d + 1 WHERE id % 41 = 0; DELETE FROM {t} WHERE id % 43 = 0; UPDATE {t} SET tenant = 'b', q = 0, n = 'secret' WHERE id % 111 = 0"));
        ok(s, &format!("INSERT INTO {t} VALUES (7001, 'a', 7, '7', 1), (7002, 'b', 0, 'secret', 1), (7003, NULL, 0, 'secret', 1)"));
    }
    ok(s, "CREATE TABLE dim (k int, name text); INSERT INTO dim SELECT i, 'k' || i FROM generate_series(0, 60) i");
    ok(s, "CREATE TABLE mine (tenant text); INSERT INTO mine VALUES ('a')");
    // it says what it is called with
    ok(s, "CREATE FUNCTION spy(x text) RETURNS bool LANGUAGE plpgsql COST 0.0001 AS $$ BEGIN RAISE NOTICE 'spy %', x; RETURN true; END $$");
    ok(s, "CREATE FUNCTION is_mine(x text) RETURNS bool LANGUAGE plpgsql COST 100000 AS $$ BEGIN RETURN x = 'a'; END $$");
    ok(s, "CREATE ROLE bob; GRANT SELECT, INSERT, UPDATE, DELETE ON h, v, dim, mine TO bob");
    ok(s, "SET app.tenant = 'a'");
}

/// What says which rows bob sees: comparisons that a file can check, and
/// others that it cannot
const POLICIES: [&str; 6] = [
    "tenant = 'a'",
    "tenant = current_setting('app.tenant')",
    "is_mine(tenant)",
    "lower(tenant) = 'a'",
    "tenant IN (SELECT m.tenant FROM mine m)",
    "tenant = 'a' OR tenant IS NOT DISTINCT FROM 'a'",
];

/// Conditions and joins that fail for rows of tenant b
const PROBES: [&str; 25] = [
    "SELECT id FROM @ WHERE 100 / q > 3",
    "SELECT id FROM @ WHERE n::int > 100",
    "SELECT id FROM @ WHERE q < 40 AND 100 / q > 3 AND d > 10",
    "SELECT id, 100 / q FROM @",
    "SELECT id FROM @ WHERE id BETWEEN 100 AND 400 AND 100 / q > 3",
    "SELECT id FROM @ WHERE id = 100 AND 100 / q > 3",
    "SELECT count(*), sum(100 / q), min(n::int) FROM @",
    "SELECT count(*) FILTER (WHERE 100 / q > 3) FROM @",
    "SELECT 100 / q, count(*), sum(d) FROM @ GROUP BY 100 / q",
    "SELECT id FROM @ WHERE CASE WHEN id > 0 THEN 1 / q END IS NOT NULL",
    "SELECT x.id, m.name FROM @ x JOIN dim m ON m.k = 100 / x.q",
    "SELECT x.id, m.name FROM @ x JOIN dim m ON m.k = x.q WHERE 100 / x.q > 3",
    "SELECT x.id, m.name FROM @ x JOIN dim m ON m.k = x.q AND 100 / x.q > m.k",
    "SELECT count(*) FROM @ x JOIN @ y ON x.id = y.n::int JOIN dim m ON m.k = 100 / y.q",
    "SELECT count(*), sum(1 / x.q) FROM @ x JOIN @ y ON x.id = y.id JOIN dim m ON m.k = y.q",
    "SELECT x.id FROM @ x LEFT JOIN dim m ON m.k = 100 / x.q WHERE 100 / x.q < 90",
    "SELECT m.name, count(*) FROM dim m JOIN @ x ON m.k = x.q WHERE EXISTS (SELECT 1 FROM @ y WHERE y.id = x.id AND 1 / y.q >= 0) GROUP BY m.name",
    "SELECT id FROM @ ORDER BY 100 / q, id LIMIT 9",
    "SELECT id FROM @ WHERE 100 / q > 3 ORDER BY id DESC LIMIT 9",
    "SELECT id FROM @ ORDER BY id LIMIT 9",
    "SELECT q FROM @ WHERE 100 / q > 3 ORDER BY q, 1 LIMIT 9",
    "SELECT min(q), max(q), min(id) FROM @",
    "SELECT min(id) FROM @ WHERE 100 / q > 3",
    "SELECT m.name FROM dim m WHERE EXISTS (SELECT 1 FROM @ x WHERE x.q = m.k AND 100 / x.q > m.k)",
    "SELECT x.id FROM @ x WHERE x.id IN (SELECT y.n::int FROM @ y WHERE 100 / y.q > 3) AND NOT EXISTS (SELECT 1 FROM dim m WHERE m.k = 100 / x.q)",
];

fn as_bob(s: &mut Session, way: &str, sql: &str) -> Result<(Rows, Vec<String>), String> {
    ok(s, &format!("{RESET}; {way} SET ROLE bob"));
    let r = run(s, sql);
    ok(s, &format!("RESET ROLE; {RESET}"));
    r
}

/// Every probe under every policy and in every way of running it gives what
/// it gives on a table that has only the visible rows
#[test]
fn hidden_rows_tell_nothing() {
    let dir = Dir::new("policies");
    let db = Database::open("postgres", Some(&dir.0), Options { sync_commit: false, ..Options::default() }).unwrap();
    let mut s = Session::new(db.clone(), "postgres");
    setup(&mut s);
    let oid = ok(&mut s, "SELECT 'v'::regclass::oid::bigint")[0][0].as_i64().unwrap() as u32;
    let (files, live) = db.storage.file_stats(oid);
    assert!(files > 0 && live > 5000, "{files} {live}");
    // the probes do fail for hidden rows
    for sql in &PROBES[..4] {
        assert!(run(&mut s, &sql.replace('@', "v")).is_err(), "{sql}");
    }
    ok(&mut s, "CREATE TABLE seen AS SELECT * FROM h WHERE tenant = 'a'");
    ok(&mut s, "ALTER TABLE h ENABLE ROW LEVEL SECURITY; ALTER TABLE v ENABLE ROW LEVEL SECURITY");
    let mut n = 0;
    for policy in POLICIES {
        for t in ["h", "v"] {
            ok(&mut s, &format!("DROP POLICY IF EXISTS p ON {t}; CREATE POLICY p ON {t} USING ({policy})"));
        }
        for probe in PROBES {
            let want = sorted(&ok(&mut s, &probe.replace('@', "seen")));
            assert!(!want.is_empty() || probe.contains("id = 100"), "{probe}");
            for way in WAYS {
                for t in ["h", "v"] {
                    let got = as_bob(&mut s, way, &probe.replace('@', t)).unwrap_or_else(|e| panic!("{t}, {policy}, {way} {probe}: {e}"));
                    assert_eq!(sorted(&got.0), want, "{t}, {policy}, {way} {probe}");
                    n += 1;
                }
            }
        }
        // a function that is cheap, and so would like to be called first
        for (probe, rows) in [("SELECT id FROM @ WHERE spy(n)", 1), ("SELECT count(*) FROM @ WHERE spy(n) AND q > 5", 1), ("SELECT x.id FROM @ x JOIN dim m ON m.k = x.q WHERE spy(x.n)", 1), ("SELECT id FROM @ WHERE id = 100 AND spy(n)", 0)] {
            for way in WAYS {
                let (_, said) = as_bob(&mut s, way, &probe.replace('@', "v")).unwrap();
                assert!(said.len() >= rows && !said.iter().any(|m| m.contains("secret")), "{policy}, {way} {probe}: {:?}", said.iter().find(|m| m.contains("secret")));
            }
        }
    }
    assert_eq!(n, POLICIES.len() * PROBES.len() * WAYS.len() * 2);
}

/// The same of a view with security_barrier, and what a plain view lets out
#[test]
fn barrier_views() {
    let dir = Dir::new("views");
    let db = Database::open("postgres", Some(&dir.0), Options { sync_commit: false, ..Options::default() }).unwrap();
    let mut s = Session::new(db, "postgres");
    setup(&mut s);
    ok(&mut s, "CREATE TABLE seen AS SELECT * FROM h WHERE tenant = 'a'");
    for policy in POLICIES {
        ok(&mut s, &format!("DROP VIEW IF EXISTS w; CREATE VIEW w WITH (security_barrier) AS SELECT * FROM v WHERE {policy}; GRANT SELECT ON w TO bob"));
        for probe in PROBES {
            let want = sorted(&ok(&mut s, &probe.replace('@', "seen")));
            for way in WAYS {
                let got = as_bob(&mut s, way, &probe.replace('@', "w")).unwrap_or_else(|e| panic!("{policy}, {way} {probe}: {e}"));
                assert_eq!(sorted(&got.0), want, "{policy}, {way} {probe}");
            }
        }
        for way in WAYS {
            let (_, said) = as_bob(&mut s, way, "SELECT id FROM w WHERE spy(n)").unwrap();
            assert!(!said.is_empty() && !said.iter().any(|m| m.contains("secret")), "{policy}, {way}");
        }
    }
}

/// What bob writes: only rows that he sees change, and rows on their way to
/// files and back do not change what he sees. Files that he writes have his
/// rows only.
#[test]
fn writes_and_copies() {
    let dir = Dir::new("writes");
    let db = Database::open("postgres", Some(&dir.0.join("db")), Options { sync_commit: false, ..Options::default() }).unwrap();
    let mut s = Session::new(db, "postgres");
    setup(&mut s);
    for t in ["h", "v"] {
        ok(&mut s, &format!("CREATE POLICY p ON {t} USING (tenant = current_setting('app.tenant')); ALTER TABLE {t} ENABLE ROW LEVEL SECURITY"));
    }
    let hidden = "SELECT * FROM @ WHERE tenant IS DISTINCT FROM 'a'";
    let before = sorted(&ok(&mut s, &hidden.replace('@', "v")));
    for sql in [
        "UPDATE @ SET d = d + 100 / q WHERE 100 / q > 3 RETURNING id, d",
        "DELETE FROM @ WHERE n::int % 7 = 0 RETURNING *",
        "UPDATE @ SET q = 9 WHERE id = 100 RETURNING id",
        "INSERT INTO @ VALUES (8001, 'a', 1, '1', 1) RETURNING id",
        // not his to write, and a key that a hidden row has
        "INSERT INTO @ VALUES (8002, 'b', 1, '1', 1)",
        "INSERT INTO @ VALUES (100, 'a', 1, '1', 1)",
        "INSERT INTO @ VALUES (100, 'a', 1, '1', 1) ON CONFLICT (id) DO UPDATE SET q = 5",
        "INSERT INTO @ VALUES (100, 'a', 1, '1', 1) ON CONFLICT DO NOTHING RETURNING id",
        "MERGE INTO @ USING dim ON id = k WHEN MATCHED THEN UPDATE SET d = 1 / q",
        "UPDATE @ SET tenant = 'b' WHERE id = 6",
        "SELECT id FROM @ WHERE 100 / q > 3 ORDER BY id FOR UPDATE",
    ] {
        let both = ["h", "v"].map(|t| as_bob(&mut s, "", &sql.replace('@', t)).map(|r| sorted(&r.0)).map_err(|e| e.replace("\"h", "\"v")));
        assert_eq!(both[0], both[1], "{sql}");
        if let Err(e) = &both[1] {
            assert!(!e.contains("22012") && !e.contains("secret"), "{sql}: {e}");
        }
        assert_eq!(sorted(&ok(&mut s, &hidden.replace('@', "v"))), before, "{sql}");
        ok(&mut s, "VACUUM (FREEZE) v");
        let all = ["h", "v"].map(|t| sorted(&as_bob(&mut s, "", &format!("SELECT * FROM {t}")).unwrap().0));
        assert_eq!(all[0], all[1], "after {sql}");
    }
    let path = dir.0.join("out.vortex").to_str().unwrap().to_string();
    ok(&mut s, "GRANT pg_write_server_files, pg_read_server_files TO bob");
    for from in ["v", "(SELECT * FROM v WHERE 100 / q > 0)"] {
        as_bob(&mut s, "", &format!("COPY {from} TO '{path}' (FORMAT vortex)")).unwrap();
        let r = ok(&mut s, &format!("SELECT count(*) > 0, count(*) FILTER (WHERE tenant IS DISTINCT FROM 'a') FROM read_vortex('{path}')"));
        assert_eq!(r, [[Datum::Bool(true), Datum::Int8(0)]], "{from}");
    }
    // joined with a file of his own, whose values narrow what is read
    let sql = format!("SELECT count(*), sum(100 / x.q) FROM v x JOIN read_vortex('{path}') f ON f.id = x.id WHERE x.n::int > 0");
    let plain = as_bob(&mut s, "SET rustyelephant.vectorize = off;", "SELECT count(*), sum(100 / q) FROM v").unwrap().0;
    for way in WAYS {
        assert_eq!(as_bob(&mut s, way, &sql).unwrap().0, plain, "{way}");
    }
}
