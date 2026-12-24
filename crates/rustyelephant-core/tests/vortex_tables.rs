//! Tables USING vortex: whatever happens to rows, and wherever they are, a
//! table with columnar files must be like one without. Each test does the
//! same to twins, `h` (heap) and `v` (vortex).

use rustyelephant_core::storage::Options;
use rustyelephant_core::{Database, Datum, Session};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn run(s: &mut Session, sql: &str) -> Result<Vec<Vec<Datum>>, String> {
    let mut last = Ok(vec![]);
    for r in s.execute_sql(sql) {
        last = r.map(|x| x.rows).map_err(|e| format!("{} ({})", e.message, e.sqlstate));
        if last.is_err() {
            break;
        }
    }
    last
}

fn ok(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn sorted(v: Vec<Vec<Datum>>) -> Vec<String> {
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

struct Dir(PathBuf);
impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("rustyelephant-vt-{name}-{}", std::process::id()));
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

fn open(dir: &Path) -> Arc<Database> {
    Database::open("postgres", Some(dir), Options { sync_commit: false, ..Options::default() }).unwrap()
}
fn session(db: &Arc<Database>) -> Session {
    Session::new(db.clone(), "postgres")
}

fn copy(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for f in std::fs::read_dir(from).unwrap() {
        let f = f.unwrap();
        let at = to.join(f.file_name());
        if f.file_type().unwrap().is_dir() { copy(&f.path(), &at) } else { drop(std::fs::copy(f.path(), at).unwrap()) }
    }
}

fn files(db: &Database, s: &mut Session, table: &str) -> (usize, u64) {
    let oid = ok(s, &format!("SELECT '{table}'::regclass::oid::bigint"))[0][0].as_i64().unwrap();
    db.storage.file_stats(oid as u32)
}

const COLUMNS: &str = "a int, b bigint, c text, d numeric(9,2), e date, f float8";

/// The same rows, asked for in several ways
fn compare(s: &mut Session, r: &mut Rng, what: &str) {
    let x = r.below(300);
    let mut list = vec![
        "SELECT * FROM @".to_string(),
        "SELECT count(*), sum(a), min(c), max(d), count(b) FROM @".into(),
        format!("SELECT * FROM @ WHERE id = {x}"),
        format!("SELECT * FROM @ WHERE id BETWEEN {x} AND {}", x + r.below(90)),
        format!("SELECT * FROM @ WHERE a = {}", r.below(20)),
        format!("SELECT * FROM @ WHERE a > {} AND d < 50 AND c <> 'x3'", r.below(20)),
        "SELECT c, count(*), sum(d) FROM @ GROUP BY c".into(),
        "SELECT x.id, y.id FROM @ x JOIN @ y ON x.id = y.a WHERE x.a < 9".into(),
        "SELECT count(*) FROM @ x JOIN @ y ON x.id = y.a JOIN @ z ON y.id = z.a".into(),
        "SELECT id FROM @ ORDER BY id DESC LIMIT 7".into(),
        // semi-joins and anti-joins
        "SELECT x.id FROM @ x WHERE EXISTS (SELECT 1 FROM @ y WHERE y.a = x.id)".into(),
        "SELECT x.id FROM @ x WHERE NOT EXISTS (SELECT 1 FROM @ y WHERE y.a = x.id AND y.d > 20)".into(),
        "SELECT x.id, x.c FROM @ x WHERE x.a IN (SELECT y.id FROM @ y WHERE y.d < 70)".into(),
        "SELECT x.id FROM @ x JOIN @ z ON z.id = x.a WHERE EXISTS (SELECT 1 FROM @ y WHERE y.a = z.id)".into(),
    ];
    // the first and the last of an index: in that order, piece by piece
    let n = 1 + r.below(40);
    for sql in [
        format!("SELECT id FROM @ ORDER BY id LIMIT {n}"),
        format!("SELECT * FROM @ ORDER BY id DESC LIMIT {n} OFFSET 3"),
        format!("SELECT id, c FROM @ WHERE id > {x} ORDER BY id LIMIT {n}"),
        format!("SELECT id, c FROM @ WHERE id <= {x} ORDER BY id DESC LIMIT {n}"),
        format!("SELECT id FROM @ WHERE id BETWEEN {x} AND {} ORDER BY id", x + 70),
        format!("SELECT a FROM @ WHERE a >= {} ORDER BY a LIMIT {n}", r.below(200)),
        "SELECT min(id), max(id) FROM @".into(),
        "SELECT min(a), max(a) FROM @".into(),
        format!("SELECT min(id), max(id) FROM @ WHERE id > {x}"),
        format!("SELECT max(id) FROM @ WHERE id < {x}"),
        // from an index only
        format!("SELECT a FROM @ WHERE a BETWEEN {} AND 250 ORDER BY a", r.below(200)),
        "SELECT count(id), count(a) FROM @".into(),
        "SELECT a FROM @ ORDER BY a DESC LIMIT 12".into(),
    ] {
        ok(s, "SET enable_seqscan = off; SET enable_sort = off");
        let both = ["h", "v"].map(|t| ok(s, &sql.replace('@', t)));
        ok(s, "RESET enable_seqscan; RESET enable_sort");
        // (as text: NaN is not equal to itself)
        assert_eq!(format!("{:?}", both[0]), format!("{:?}", both[1]), "{what}: {sql}");
        assert_eq!(format!("{:?}", ok(s, &sql.replace('@', "v"))), format!("{:?}", both[0]), "{what}: {sql}");
    }
    for sql in list.drain(..) {
        let want = sorted(ok(s, &sql.replace('@', "h")));
        for set in ["on", "off"] {
            ok(s, &format!("SET rustyelephant.vectorize = {set}"));
            assert_eq!(sorted(ok(s, &sql.replace('@', "v"))), want, "{what}, vectorize {set}: {sql}");
        }
    }
}

fn change(r: &mut Rng, next: &mut usize) -> String {
    let mut value = |r: &mut Rng| {
        let mut v = |r: &mut Rng, s: String| if r.below(10) == 0 { "NULL".to_string() } else { s };
        let (a, b, c, d, e) = (r.below(300), r.below(1000), r.below(6), r.below(9999), r.below(900));
        [v(r, a.to_string()), v(r, b.to_string()), v(r, format!("'x{c}'")), v(r, format!("{}.{:02}", d / 100, d % 100)), v(r, format!("DATE '2020-01-01' + {e}")), r.pick(&["0.5", "NULL", "'NaN'", "-0.0", "1e300"]).to_string()].join(", ")
    };
    let id = r.below(*next + 5);
    match r.below(10) {
        0..=2 => {
            let rows: Vec<String> = (0..1 + r.below(40)).map(|_| { *next += 1; format!("({}, {})", *next, value(r)) }).collect();
            format!("INSERT INTO @ VALUES {}", rows.join(", "))
        }
        3 => format!("INSERT INTO @ VALUES ({id}, {}) ON CONFLICT (id) DO UPDATE SET a = excluded.a, c = 'again'", value(r)),
        // fails if the key is there, in a file or not
        4 => format!("INSERT INTO @ VALUES ({id}, {})", value(r)),
        5 => format!("UPDATE @ SET a = a + 1, c = c || 'u' WHERE id = {id}"),
        6 => format!("UPDATE @ SET b = {} WHERE a = {}", r.below(1000), r.below(300)),
        // under another key
        7 => { *next += 1; format!("UPDATE @ SET id = {next} WHERE id = {id}") }
        8 => format!("DELETE FROM @ WHERE id BETWEEN {id} AND {}", id + r.below(12)),
        _ => format!("DELETE FROM @ WHERE id = {id}"),
    }
}

/// Transactions with savepoints and rollbacks, with rows on their way to
/// files and back between any two of them; restarts and crashes
#[test]
fn twins() {
    let (mut moved, mut restarts) = (0, 0);
    for seed in 1..=2 {
        let dir = Dir::new(&format!("twins{seed}"));
        let mut at = dir.0.join("0");
        let mut db = open(&at);
        let mut s = session(&db);
        for t in ["h", "v"] {
            let using = if t == "v" { " USING vortex" } else { "" };
            ok(&mut s, &format!("CREATE TABLE {t} (id int PRIMARY KEY, {COLUMNS}){using}; CREATE INDEX ON {t} (a)"));
        }
        let mut r = Rng(seed);
        let mut next = 0;
        for step in 0..160 {
            let block = r.below(3) == 0;
            if block {
                ok(&mut s, "BEGIN");
            }
            for _ in 0..1 + r.below(4) {
                let sql = change(&mut r, &mut next);
                if block {
                    ok(&mut s, "SAVEPOINT pair");
                }
                let both = ["h", "v"].map(|t| {
                    if block {
                        ok(&mut s, "SAVEPOINT p");
                    }
                    let done = run(&mut s, &format!("{} RETURNING *", sql.replace('@', t))).map(sorted).map_err(|e| e.replace("\"h_", "\"v_"));
                    if block && done.is_err() {
                        ok(&mut s, "ROLLBACK TO p");
                    }
                    done
                });
                assert_eq!(both[0], both[1], "seed {seed}: {sql}");
                if block && r.below(5) == 0 {
                    ok(&mut s, "ROLLBACK TO pair");
                }
            }
            if block {
                if r.below(2) == 0 {
                    compare(&mut s, &mut r, &format!("seed {seed}, step {step}, in a block"));
                }
                ok(&mut s, r.pick(&["COMMIT", "COMMIT", "ROLLBACK"]));
            }
            match r.below(12) {
                0..=2 => {
                    ok(&mut s, "VACUUM (FREEZE) v");
                    moved += files(&db, &mut s, "v").1;
                }
                3 => ok(&mut s, "CHECKPOINT").clear(),
                // what a crash leaves behind is what is in the directory
                4 => {
                    let to = dir.0.join(format!("{}", step + 1));
                    copy(&at, &to);
                    (at, restarts) = (to, restarts + 1);
                    db = open(&at);
                    s = session(&db);
                }
                _ => {}
            }
            if step % 4 == 0 {
                compare(&mut s, &mut r, &format!("seed {seed}, step {step}"));
            }
        }
    }
    assert!(moved > 1000 && restarts > 8, "{moved} {restarts}");
}

/// A crash after any record of the WAL, or in the middle of one: what was
/// committed until then is there, and nothing else
#[test]
fn crash_anywhere() {
    let dir = Dir::new("crash");
    let at = dir.0.join("db");
    let db = open(&at);
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE v (id int PRIMARY KEY, c text) USING vortex; CREATE TABLE n (x int) USING vortex");
    ok(&mut s, "INSERT INTO v SELECT i, 'r' || i FROM generate_series(1, 300) i; INSERT INTO n SELECT generate_series(1, 50)");
    // (the first use of files makes a checkpoint)
    ok(&mut s, "VACUUM (FREEZE) n");
    let wal = || {
        let f = std::fs::read_dir(at.join("wal")).unwrap().map(|f| f.unwrap().path()).max().unwrap();
        (f.clone(), std::fs::read(f).unwrap())
    };
    let state = |s: &mut Session| (sorted(ok(s, "SELECT * FROM v")), sorted(ok(s, "SELECT * FROM n")));
    let mut states = vec![(wal().1.len(), state(&mut s))];
    let steps = [
        "VACUUM (FREEZE) v",
        "UPDATE v SET c = 'new' WHERE id % 50 = 0",
        "DELETE FROM v WHERE id BETWEEN 100 AND 120",
        "VACUUM (FREEZE) v",
        "BEGIN; UPDATE v SET c = 'never' WHERE id < 20; ROLLBACK",
        "INSERT INTO v VALUES (110, 'back'), (1000, 'more')",
        "DELETE FROM n WHERE x > 10",
        "VACUUM (FREEZE) v, n",
        "UPDATE v SET id = id + 5000 WHERE id < 9",
        "DELETE FROM v WHERE id > 40",
        "VACUUM (FREEZE) v",
        "INSERT INTO n VALUES (77)",
        "DROP TABLE n; CREATE TABLE n (x int)",
    ];
    for sql in steps {
        ok(&mut s, sql);
        states.push((wal().1.len(), state(&mut s)));
    }
    let (path, all) = wal();
    // the ends of the records
    let mut ends = vec![0];
    while let Some(b) = all.get(*ends.last().unwrap()..).filter(|b| b.len() >= 8) {
        ends.push(ends.last().unwrap() + 8 + u32::from_le_bytes(b[..4].try_into().unwrap()) as usize);
    }
    let start = states[0].0;
    let cuts: Vec<usize> = ends.iter().copied().filter(|e| *e >= start).flat_map(|e| [e, e + 11]).filter(|e| *e <= all.len()).collect();
    assert!(cuts.len() > 60, "{}", cuts.len());
    for cut in cuts {
        let to = dir.0.join("cut");
        let _ = std::fs::remove_dir_all(&to);
        copy(&at, &to);
        std::fs::write(to.join("wal").join(path.file_name().unwrap()), &all[..cut]).unwrap();
        for again in 0..2 {
            let db = open(&to);
            let mut s = session(&db);
            // (of a step with several transactions either state may be there)
            let k = states.iter().rposition(|x| x.0 <= cut).unwrap();
            let got = if run(&mut s, "SELECT 1 FROM n LIMIT 1").is_err() { continue } else { state(&mut s) };
            assert!(got == states[k].1 || states.get(k + 1).is_some_and(|n| got == n.1 || got.0 == n.1.0), "cut at {cut}, step {k}, opened {again}");
            // it works on, and a checkpoint has it all
            if again == 0 {
                ok(&mut s, "INSERT INTO v VALUES (-1, 'x'); DELETE FROM v WHERE id = -1; VACUUM (FREEZE) v; CHECKPOINT");
            }
        }
    }
}

/// Transactions that began before rows went to files, or came back, go on
/// seeing what they saw
#[test]
fn old_snapshots() {
    let dir = Dir::new("snapshots");
    let db = open(&dir.0);
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE v (id int PRIMARY KEY, a int, c text) USING vortex");
    ok(&mut s, "INSERT INTO v SELECT i, i % 7, 'c' || i FROM generate_series(1, 5000) i");
    let mut readers: Vec<(Session, Vec<String>)> = Vec::new();
    let all = "SELECT * FROM v";
    for round in 0..12 {
        let mut o = session(&db);
        ok(&mut o, "BEGIN ISOLATION LEVEL REPEATABLE READ");
        let rows = sorted(ok(&mut o, all));
        readers.push((o, rows));
        ok(&mut s, &format!("UPDATE v SET a = {round} WHERE id % 13 = {round}; DELETE FROM v WHERE id % 97 = {round}; INSERT INTO v VALUES ({}, 1, 'n')", 10_000 + round));
        if round % 4 == 3 {
            // the oldest go: rows can move
            for (mut o, _) in readers.drain(..3) {
                ok(&mut o, "COMMIT");
            }
        }
        ok(&mut s, "VACUUM (FREEZE) v");
        for (n, (o, want)) in readers.iter_mut().enumerate() {
            assert!(sorted(ok(o, all)) == *want, "round {round}, reader {n}");
            let r = ok(o, "SELECT count(*), sum(a), max(id) FROM v WHERE a < 100");
            assert_eq!(r[0][0].as_i64(), Some(want.len() as i64), "round {round}, reader {n}");
        }
    }
    drop(readers);
    ok(&mut s, "VACUUM (FREEZE) v");
    let n = ok(&mut s, "SELECT count(*) FROM v")[0][0].as_i64().unwrap() as u64;
    assert_eq!(files(&db, &mut s, "v").1, n);
}

/// Two transactions and a row in a file: they wait, fail and go on as for
/// any other row
#[test]
fn conflicts() {
    let dir = Dir::new("conflicts");
    let db = open(&dir.0);
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE v (id int PRIMARY KEY, a int) USING vortex; INSERT INTO v SELECT i, 0 FROM generate_series(1, 5000) i; CREATE TABLE c (v int REFERENCES v)");
    let freeze = |s: &mut Session| {
        ok(s, "VACUUM (FREEZE) v");
        assert_eq!(files(&db, s, "v").1, 5000);
    };
    freeze(&mut s);
    // REPEATABLE READ: whoever comes second fails
    let (mut x, mut y) = (session(&db), session(&db));
    for o in [&mut x, &mut y] {
        ok(o, "BEGIN ISOLATION LEVEL REPEATABLE READ");
        ok(o, "SELECT count(*) FROM v");
    }
    ok(&mut x, "UPDATE v SET a = 1 WHERE id = 7; COMMIT");
    assert!(run(&mut y, "UPDATE v SET a = 2 WHERE id = 7").unwrap_err().contains("40001"));
    ok(&mut y, "ROLLBACK");
    // the same, but the first one's row goes to a file again meanwhile: not
    // while the second one's snapshot needs the version before
    ok(&mut y, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM v");
    ok(&mut x, "UPDATE v SET a = 3 WHERE id = 8");
    ok(&mut s, "VACUUM (FREEZE) v");
    assert!(run(&mut y, "DELETE FROM v WHERE id = 8").unwrap_err().contains("40001"));
    ok(&mut y, "ROLLBACK");
    freeze(&mut s);
    // counters: no update is lost while rows move
    let stop = Arc::new(AtomicBool::new(false));
    std::thread::scope(|t| {
        let mover = t.spawn(|| {
            let mut s = session(&db);
            while !stop.load(Ordering::Relaxed) {
                ok(&mut s, "VACUUM (FREEZE) v");
            }
        });
        let all: Vec<_> = (0..4)
            .map(|n| {
                let db = &db;
                t.spawn(move || {
                    let mut s = session(db);
                    let mut r = Rng(n);
                    for _ in 0..150 {
                        let id = 100 + r.below(5);
                        match r.below(3) {
                            0 => ok(&mut s, &format!("BEGIN; SELECT * FROM v WHERE id = {id} FOR UPDATE; UPDATE v SET a = a + 1 WHERE id = {id}; COMMIT")),
                            1 => ok(&mut s, &format!("INSERT INTO v VALUES ({id}, 0) ON CONFLICT (id) DO UPDATE SET a = v.a + 1")),
                            _ => ok(&mut s, &format!("UPDATE v SET a = a + 1 WHERE id = {id}")),
                        };
                        assert_eq!(ok(&mut s, "SELECT count(*) FROM v")[0][0].as_i64(), Some(5000));
                    }
                })
            })
            .collect();
        all.into_iter().for_each(|h| h.join().unwrap());
        stop.store(true, Ordering::Relaxed);
        mover.join().unwrap();
    });
    assert_eq!(ok(&mut s, "SELECT sum(a) FROM v WHERE id >= 100")[0][0].as_i64(), Some(600));
    // a foreign key keeps a row in a file, and leaves it there
    freeze(&mut s);
    ok(&mut s, "INSERT INTO c VALUES (4000)");
    assert_eq!(files(&db, &mut s, "v").1, 5000);
    assert!(run(&mut s, "DELETE FROM v WHERE id = 4000").unwrap_err().contains("23503"));
    assert!(run(&mut s, "INSERT INTO c VALUES (6000)").unwrap_err().contains("23503"));
    ok(&mut x, "BEGIN; INSERT INTO c VALUES (4001)");
    ok(&mut s, "SET lock_timeout = 100");
    assert!(run(&mut s, "DELETE FROM v WHERE id = 4001").unwrap_err().contains("55P03"));
    ok(&mut x, "ROLLBACK");
    ok(&mut s, "DELETE FROM v WHERE id = 4001");
}

/// What else can be done to a table
#[test]
fn definitions() {
    let dir = Dir::new("definitions");
    let db = open(&dir.0);
    let mut s = session(&db);
    let am = "SELECT amname::text FROM pg_class c JOIN pg_am a ON a.oid = c.relam WHERE relname = ";
    // without a primary key; types that files cannot have
    ok(&mut s, "CREATE TABLE v (a int, b text, c numeric(5,1)) USING vortex; INSERT INTO v SELECT i, i, i / 10.0 FROM generate_series(1, 5000) i");
    // (alone: in one string, the rows would not be committed yet)
    ok(&mut s, "VACUUM v");
    assert_eq!(files(&db, &mut s, "v"), (1, 5000));
    assert_eq!(ok(&mut s, &format!("{am}'v'")), [[Datum::Text("vortex".into())]]);
    for (sql, check) in [
        ("ALTER TABLE v ADD COLUMN d int DEFAULT 5", "SELECT sum(d) = 25000 AND count(*) = 5000 FROM v"),
        ("ALTER TABLE v ALTER COLUMN a TYPE bigint USING a * 10000000000", "SELECT max(a) = 50000000000000 FROM v"),
        ("ALTER TABLE v DROP COLUMN b", "SELECT sum(c) = 1250250 FROM v"),
        ("ALTER TABLE v RENAME COLUMN c TO x", "SELECT sum(x) = 1250250 FROM v"),
        ("ALTER TABLE v ADD PRIMARY KEY (a)", "SELECT x = 3 FROM v WHERE a = 300000000000"),
        ("CREATE INDEX ON v (x)", "SELECT a = 300000000000 FROM v WHERE x = 3"),
        ("ALTER TABLE v ADD CHECK (d = 5)", "SELECT count(*) = 5000 FROM v WHERE d = 5"),
        ("ALTER TABLE v RENAME TO w; ALTER TABLE w RENAME TO v", "SELECT count(*) = 5000 FROM v"),
        ("ALTER TABLE v SET ACCESS METHOD heap", "SELECT count(*) = 5000 FROM v"),
        ("ALTER TABLE v SET ACCESS METHOD vortex", "SELECT count(*) = 5000 FROM v"),
        ("ALTER TABLE v ADD COLUMN j jsonb", "SELECT count(*) = 5000 FROM v WHERE j IS NULL"),
    ] {
        ok(&mut s, sql);
        for sql in [check, "VACUUM v", check] {
            let r = ok(&mut s, sql);
            assert!(r.is_empty() || r == [[Datum::Bool(true)]], "{sql}: {r:?}");
        }
        let want = if sql.contains("heap") || sql.contains("jsonb") { (0, 0) } else { (1, 5000) };
        assert_eq!(files(&db, &mut s, "v"), want, "{sql}");
    }
    // values that a file cannot give back stay
    ok(&mut s, "CREATE TABLE odd (t timestamp, d date) USING vortex; INSERT INTO odd VALUES ('infinity', 'infinity'), ('2020-01-01', '2020-01-01'), (NULL, '-infinity')");
    ok(&mut s, "VACUUM (FREEZE) odd");
    assert_eq!(files(&db, &mut s, "odd"), (1, 1));
    assert_eq!(ok(&mut s, "SELECT count(*) FROM odd WHERE t = 'infinity' OR d = 'infinity' OR d = '-infinity'")[0][0].as_i64(), Some(2));
    // gone with the table, and files are deleted after a checkpoint
    ok(&mut s, "TRUNCATE odd; CREATE TABLE p (a int) PARTITION BY RANGE (a); CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (100) USING vortex; INSERT INTO p SELECT generate_series(0, 99)");
    ok(&mut s, "VACUUM (FREEZE) p");
    assert_eq!((files(&db, &mut s, "odd"), files(&db, &mut s, "p1")), ((0, 0), (1, 100)));
    assert_eq!(ok(&mut s, "SELECT count(*) FROM p WHERE a > 49")[0][0].as_i64(), Some(50));
    for sql in ["DROP TABLE p", "CHECKPOINT", "CHECKPOINT"] {
        ok(&mut s, sql);
    }
    assert_eq!(std::fs::read_dir(dir.0.join("columnar")).unwrap().count(), 0);
    assert!(run(&mut s, "CREATE TABLE x (a int) USING nothing").unwrap_err().contains("42704"));
    assert!(run(&mut s, "CREATE TABLE x (a int) PARTITION BY RANGE (a) USING vortex").unwrap_err().contains("0A000"));
    ok(&mut s, "SET default_table_access_method = vortex; CREATE TABLE y AS SELECT 1 AS a");
    assert_eq!(ok(&mut s, &format!("{am}'y'")), [[Datum::Text("vortex".into())]]);
}

/// Many rows go to files without VACUUM
#[test]
fn in_the_background() {
    let dir = Dir::new("background");
    let db = open(&dir.0);
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE v (id int PRIMARY KEY, a int) USING vortex; INSERT INTO v SELECT i, i FROM generate_series(1, 150000) i");
    for _ in 0..600 {
        assert_eq!(ok(&mut s, "SELECT count(*), sum(a) FROM v")[0][1].as_i64(), Some(11250075000));
        if files(&db, &mut s, "v").1 == 150_000 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("the rows are where they were");
}

/// Sessions that write the same file at once: it is always one of theirs,
/// complete
#[test]
fn copies_to_one_file() {
    let dir = Dir::new("copies");
    let db = Database::new("postgres");
    let path = dir.0.join("t.vortex").to_str().unwrap().to_string();
    let write = |n: usize| format!("COPY (SELECT {n} AS n, i FROM generate_series(1, {}) i) TO '{path}' (FORMAT vortex)", n * 3000);
    ok(&mut session(&db), &write(1));
    std::thread::scope(|t| {
        for n in 1..=4 {
            let (db, write) = (&db, &write);
            t.spawn(move || {
                let mut s = session(db);
                (0..15).for_each(|_| drop(ok(&mut s, &write(n))));
            });
        }
        let mut s = session(&db);
        for _ in 0..60 {
            let r = ok(&mut s, &format!("SELECT count(*), min(n), max(n), max(i) FROM read_vortex('{path}')"));
            let v: Vec<i64> = r[0].iter().map(|d| d.as_i64().unwrap()).collect();
            assert!(v[1] == v[2] && v[0] == v[1] * 3000 && v[3] == v[0], "{v:?}");
        }
    });
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
}

/// Rows on their way to files while the table is dropped, emptied or gets
/// other columns: nothing is lost, and what is on disk can be opened
#[test]
fn moves_and_definitions() {
    let dir = Dir::new("ddl");
    let at = dir.0.join("db");
    let db = open(&at);
    let mut s = session(&db);
    ok(&mut s, "CREATE TABLE keep (id int PRIMARY KEY, a int) USING vortex; INSERT INTO keep SELECT i, i FROM generate_series(1, 3000) i");
    let stop = AtomicBool::new(false);
    std::thread::scope(|t| {
        t.spawn(|| {
            let mut s = session(&db);
            while !stop.load(Ordering::Relaxed) {
                // (the table may be gone, or not be there yet)
                for sql in ["VACUUM (FREEZE) v", "VACUUM (FREEZE) keep"] {
                    if let Err(e) = run(&mut s, sql) {
                        assert!(e.contains("42P01"), "{e}");
                    }
                }
            }
        });
        for round in 0..40 {
            ok(&mut s, "CREATE TABLE v (id int PRIMARY KEY, a int, b text) USING vortex");
            ok(&mut s, "INSERT INTO v SELECT i, i, 'b' || i FROM generate_series(1, 2000) i");
            ok(&mut s, &format!("UPDATE keep SET a = a + 1 WHERE id % 40 = {round}"));
            ok(&mut s, "ALTER TABLE v DROP COLUMN a");
            ok(&mut s, "ALTER TABLE v ADD COLUMN c int DEFAULT 7");
            let r = ok(&mut s, "SELECT count(*), sum(c), count(DISTINCT b) FROM v");
            assert_eq!(r[0].iter().map(|d| d.as_i64().unwrap()).collect::<Vec<_>>(), [2000, 14000, 2000], "round {round}");
            if round % 2 == 0 {
                ok(&mut s, "TRUNCATE v");
                assert_eq!(ok(&mut s, "SELECT count(*) FROM v")[0][0].as_i64(), Some(0));
            }
            ok(&mut s, "DROP TABLE v");
            if round % 10 == 9 {
                ok(&mut s, "CHECKPOINT");
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let want = sorted(ok(&mut s, "SELECT * FROM keep"));
    drop(s);
    let to = dir.0.join("after");
    copy(&at, &to);
    let db = open(&to);
    let mut s = session(&db);
    assert_eq!(sorted(ok(&mut s, "SELECT * FROM keep")), want);
    assert!(run(&mut s, "SELECT 1 FROM v").is_err());
}

/// What is not committed never gets to a file; what a crash leaves behind of
/// a move that was not finished goes
#[test]
fn unfinished() {
    let dir = Dir::new("unfinished");
    let at = dir.0.join("db");
    let db = open(&at);
    let (mut s, mut o) = (session(&db), session(&db));
    ok(&mut s, "CREATE TABLE v (id int PRIMARY KEY, a int) USING vortex; INSERT INTO v SELECT i, 0 FROM generate_series(1, 100) i");
    ok(&mut o, "BEGIN; INSERT INTO v SELECT i, 1 FROM generate_series(101, 9000) i; DELETE FROM v WHERE id <= 10; UPDATE v SET a = 5 WHERE id BETWEEN 11 AND 20");
    ok(&mut s, "VACUUM (FREEZE) v");
    assert_eq!(files(&db, &mut s, "v").1, 80);
    assert_eq!(ok(&mut s, "SELECT count(*), sum(a) FROM v")[0].iter().map(|d| d.as_i64().unwrap()).collect::<Vec<_>>(), [100, 0]);
    ok(&mut o, "ROLLBACK");
    ok(&mut s, "VACUUM (FREEZE) v");
    assert_eq!(files(&db, &mut s, "v").1, 100);
    let to = dir.0.join("after");
    copy(&at, &to);
    // a file nothing names, and one that was being written
    let some = std::fs::read_dir(to.join("columnar")).unwrap().next().unwrap().unwrap().path();
    std::fs::copy(&some, to.join("columnar/16384.99.vortex")).unwrap();
    std::fs::write(to.join("columnar/16384.98.vortex.1.0.tmp"), "part").unwrap();
    let db = open(&to);
    let mut s = session(&db);
    assert_eq!(ok(&mut s, "SELECT count(*), sum(a) FROM v")[0].iter().map(|d| d.as_i64().unwrap()).collect::<Vec<_>>(), [100, 0]);
    let left: Vec<_> = std::fs::read_dir(to.join("columnar")).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    assert!(!left.iter().any(|f| f.contains(".99.") || f.ends_with(".tmp")), "{left:?}");
}
