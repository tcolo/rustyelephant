//! Secondary indexes: maintenance, uniqueness, planner use, and agreement
//! with sequential scans after random workloads.

use rustyelephant_core::{Database, Datum, Session};

fn run(s: &mut Session, sql: &str) -> Result<Vec<Vec<Datum>>, String> {
    let mut last = Ok(vec![]);
    for r in s.execute_sql(sql) {
        last = r.map(|x| x.rows).map_err(|e| e.message);
    }
    last
}

fn ok(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    run(s, sql).unwrap_or_else(|e| panic!("{sql}: {e}"))
}

fn plan(s: &mut Session, sql: &str) -> String {
    ok(s, &format!("EXPLAIN {sql}")).into_iter().map(|r| r[0].to_text().unwrap()).collect::<Vec<_>>().join("\n")
}

fn sorted(v: Vec<Vec<Datum>>) -> Vec<String> {
    let mut o: Vec<String> = v.into_iter().map(|r| format!("{r:?}")).collect();
    o.sort();
    o
}

fn session() -> Session {
    Session::new(Database::new("postgres"), "postgres")
}

/// Read tables only through indexes where that is possible, or never
fn force(s: &mut Session, index: bool) {
    let (on, off) = if index { ("on", "off") } else { ("off", "on") };
    ok(s, &format!("SET enable_indexscan = {on}; SET enable_bitmapscan = off; SET enable_seqscan = {off}"));
}

#[test]
fn unique_constraints_use_their_index() {
    let mut s = session();
    ok(&mut s, "CREATE TABLE u (id int PRIMARY KEY, email text UNIQUE, a int, b int, UNIQUE (a, b))");
    assert!(plan(&mut s, "SELECT * FROM u WHERE email = 'x'").starts_with("Index Scan using u_email_key on u"));
    ok(&mut s, "INSERT INTO u VALUES (1, 'a@x', 1, 1), (2, 'b@x', 1, 2), (3, NULL, NULL, 1), (4, NULL, NULL, 1)");
    assert_eq!(run(&mut s, "INSERT INTO u VALUES (5, 'a@x', 9, 9)").unwrap_err(), "duplicate key value violates unique constraint \"u_email_key\"");
    assert_eq!(run(&mut s, "INSERT INTO u VALUES (5, 'c@x', 1, 2)").unwrap_err(), "duplicate key value violates unique constraint \"u_a_b_key\"");
    assert!(run(&mut s, "UPDATE u SET email = 'a@x' WHERE id = 2").is_err());
    ok(&mut s, "UPDATE u SET email = email WHERE id = 1"); // unchanged value is fine
    ok(&mut s, "UPDATE u SET email = upper(email)"); // all rows change at once
    ok(&mut s, "DELETE FROM u WHERE id = 1");
    ok(&mut s, "INSERT INTO u VALUES (6, 'A@X', 1, 1)"); // freed by the delete
    assert_eq!(ok(&mut s, "SELECT id FROM u WHERE email = 'A@X'"), vec![vec![Datum::Int4(6)]]);
    // same transaction: delete then re-insert the same value
    ok(&mut s, "BEGIN; DELETE FROM u WHERE id = 6; INSERT INTO u VALUES (7, 'A@X', 1, 1); COMMIT");
    assert_eq!(ok(&mut s, "SELECT id FROM u WHERE email = 'A@X'"), vec![vec![Datum::Int4(7)]]);
    // rolled-back changes leave no entries behind
    ok(&mut s, "BEGIN; INSERT INTO u VALUES (8, 'gone@x', 5, 5); ROLLBACK");
    ok(&mut s, "INSERT INTO u VALUES (9, 'gone@x', 5, 5)");
    assert_eq!(
        run(&mut s, "DROP INDEX u_email_key").unwrap_err(),
        "cannot drop index u_email_key because constraint u_email_key on table u requires it"
    );
}

#[test]
fn create_and_drop_index() {
    let mut s = session();
    ok(&mut s, "CREATE TABLE p (id serial PRIMARY KEY, city text, age int, name text)");
    for i in 0..300 {
        ok(&mut s, &format!("INSERT INTO p (city, age, name) VALUES ('c{}', {}, 'n{i}')", i % 10, i % 50));
    }
    ok(&mut s, "CREATE INDEX ON p (city)");
    ok(&mut s, "CREATE INDEX p_age_city ON p (age, city)");
    // (small tables: the planner would often just read them)
    force(&mut s, true);
    assert!(plan(&mut s, "SELECT * FROM p WHERE city = 'c3'").starts_with("Index Scan using p_city_idx on p"));
    assert!(plan(&mut s, "SELECT * FROM p WHERE age = 7 AND city = 'c7'").starts_with("Index Scan using p_age_city"));
    assert!(plan(&mut s, "SELECT * FROM p WHERE age BETWEEN 3 AND 5").contains("p_age_city"));
    assert!(plan(&mut s, "SELECT * FROM p WHERE id = 3 AND city = 'c3'").starts_with("Index Scan using p_pkey"), "unique match wins");
    ok(&mut s, "CREATE INDEX ON p (city)");
    assert!(plan(&mut s, "SELECT 1 FROM p WHERE false").len() > 0);
    assert_eq!(ok(&mut s, "SELECT count(*) FROM p WHERE city = 'c3'"), vec![vec![Datum::Int8(30)]]);
    assert!(run(&mut s, "CREATE UNIQUE INDEX ON p (city)").unwrap_err().starts_with("could not create unique index"));
    assert!(run(&mut s, "CREATE INDEX p_age_city ON p (name)").is_err());
    ok(&mut s, "CREATE INDEX IF NOT EXISTS p_age_city ON p (name)");
    ok(&mut s, "CREATE UNIQUE INDEX p_name_key2 ON p (name)");
    assert!(run(&mut s, "INSERT INTO p (city, age, name) VALUES ('x', 1, 'n5')").is_err());
    ok(&mut s, "DROP INDEX p_name_key2, p_city_idx");
    assert!(plan(&mut s, "SELECT * FROM p WHERE city = 'c3'").contains("p_city_idx1"), "the second index on city remains");
    ok(&mut s, "DROP INDEX p_city_idx1");
    // (the second column of an index can be looked up, too: a skip scan)
    assert!(plan(&mut s, "SELECT * FROM p WHERE city = 'c3'").contains("p_age_city"));
    assert_eq!(ok(&mut s, "SELECT count(*) FROM p WHERE city = 'c3'"), vec![vec![Datum::Int8(30)]]);
    ok(&mut s, "INSERT INTO p (city, age, name) VALUES ('x', 1, 'n5')");
    // a CREATE INDEX that is rolled back leaves nothing behind
    ok(&mut s, "BEGIN; CREATE INDEX tmp_idx ON p (name); ROLLBACK");
    ok(&mut s, "CREATE INDEX tmp_idx ON p (name)");
    ok(&mut s, "DROP TABLE p");
    ok(&mut s, "CREATE TABLE tmp_idx (a int)"); // the index name was freed with the table
}

#[test]
fn joins_through_secondary_indexes() {
    let mut s = session();
    ok(&mut s, "CREATE TABLE cust (id int PRIMARY KEY, region text); CREATE TABLE ord (id int PRIMARY KEY, cust int, note text)");
    ok(&mut s, "CREATE INDEX ord_cust ON ord (cust)");
    for i in 0..50 {
        ok(&mut s, &format!("INSERT INTO cust VALUES ({i}, 'r{}')", i % 3));
    }
    for i in 0..400 {
        ok(&mut s, &format!("INSERT INTO ord VALUES ({i}, {}, 'o{i}')", (i * 7) % 60));
    }
    force(&mut s, true);
    ok(&mut s, "SET enable_hashjoin = off; SET enable_mergejoin = off");
    let q = "SELECT c.id, o.id FROM cust c JOIN ord o ON o.cust = c.id";
    let p = plan(&mut s, q);
    assert!(p.contains("Index Scan using ord_cust on ord"), "{p}");
    let lq = "SELECT c.id, o.id FROM cust c LEFT JOIN ord o ON o.cust = c.id AND o.id < 100";
    assert!(plan(&mut s, lq).contains("ord_cust"));
    for q in [q, lq, "SELECT count(*) FROM cust c WHERE EXISTS (SELECT 1 FROM ord o WHERE o.cust = c.id)"] {
        let on = sorted(ok(&mut s, q));
        force(&mut s, false);
        let off = sorted(ok(&mut s, q));
        force(&mut s, true);
        assert_eq!(on, off, "{q}");
    }
}

#[test]
fn random_workload_keeps_indexes_consistent() {
    let mut s = session();
    ok(&mut s, "CREATE TABLE w (id int PRIMARY KEY, a int, b text, c int UNIQUE)");
    ok(&mut s, "CREATE INDEX w_a ON w (a); CREATE INDEX w_ba ON w (b, a)");
    ok(&mut s, "CREATE TABLE nk (a int, b int)"); // no primary key: entries carry the ctid
    ok(&mut s, "CREATE INDEX nk_a ON nk (a)");
    let mut x: u64 = 7;
    let mut rnd = |m: u64| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x % m
    };
    for step in 0..1500 {
        let id = rnd(200);
        let a = rnd(20);
        let c = rnd(400);
        let b = if rnd(5) == 0 { "NULL".to_string() } else { format!("'b{}'", rnd(8)) };
        let sql = match rnd(10) {
            0..=3 => format!("INSERT INTO w VALUES ({id}, {a}, {b}, {c})"),
            4..=5 => format!("UPDATE w SET a = {a}, b = {b} WHERE id = {id}"),
            6 => format!("UPDATE w SET c = {c} WHERE a = {a}"),
            7 => format!("DELETE FROM w WHERE a = {a} AND id < {id}"),
            8 => format!("UPDATE w SET id = id + 1000 WHERE id = {id}"),
            _ => format!("INSERT INTO nk VALUES ({a}, {id}); DELETE FROM nk WHERE b = {}", rnd(200)),
        };
        let wrap = rnd(6) == 0;
        let sql = if wrap { format!("BEGIN; {sql}; {}", if rnd(2) == 0 { "ROLLBACK" } else { "COMMIT" }) } else { sql };
        let _ = run(&mut s, &sql); // unique violations are expected
        if run(&mut s, "SELECT 1").is_err() {
            ok(&mut s, "ROLLBACK");
        }
        if step % 250 == 249 {
            for q in [
                "SELECT * FROM w WHERE a = 3".to_string(),
                format!("SELECT * FROM w WHERE a = {}", rnd(20)),
                format!("SELECT * FROM w WHERE b = 'b{}'", rnd(8)),
                format!("SELECT * FROM w WHERE b = 'b{}' AND a > {}", rnd(8), rnd(20)),
                format!("SELECT * FROM w WHERE c = {}", rnd(400)),
                "SELECT * FROM w WHERE c IN (1, 2, 3, 50, 100)".to_string(),
                "SELECT count(*), sum(a) FROM w WHERE a >= 10".to_string(),
                format!("SELECT * FROM nk WHERE a = {}", rnd(20)),
                "SELECT x.id, y.id FROM w x JOIN w y ON y.a = x.c".to_string(),
            ] {
                let on = sorted(ok(&mut s, &q));
                force(&mut s, false);
                let off = sorted(ok(&mut s, &q));
                force(&mut s, true);
                assert_eq!(on, off, "step {step}: {q}");
            }
            // the unique index agrees with the data
            let dup = ok(&mut s, "SELECT c, count(*) FROM w GROUP BY c HAVING count(*) > 1");
            assert!(dup.is_empty(), "duplicate c values: {dup:?}");
        }
    }
}
