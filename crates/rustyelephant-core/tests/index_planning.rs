//! Index plans must never change results: run generated queries with
//! through indexes and without them, and compare. Also checks EXPLAIN shapes.

use rustyelephant_core::{Database, Datum, Session};

fn run(s: &mut Session, sql: &str) -> Result<Vec<Vec<Datum>>, String> {
    let mut last = Ok(vec![]);
    for r in s.execute_sql(sql) {
        last = r.map(|x| x.rows).map_err(|e| format!("{} ({})", e.message, e.sqlstate));
    }
    last
}

/// Read tables only through indexes where that is possible, or never
fn force(s: &mut Session, index: bool) {
    let (on, off) = if index { ("on", "off") } else { ("off", "on") };
    run(s, &format!("SET enable_indexscan = {on}; SET enable_bitmapscan = off; SET enable_seqscan = {off}")).unwrap();
}

fn sorted(mut v: Vec<Vec<Datum>>) -> Vec<String> {
    let mut out: Vec<String> = v.drain(..).map(|r| format!("{r:?}")).collect();
    out.sort();
    out
}

fn plan(s: &mut Session, sql: &str) -> String {
    run(s, &format!("EXPLAIN {sql}"))
        .unwrap()
        .into_iter()
        .map(|r| r[0].to_text().unwrap())
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup() -> Session {
    let db = Database::new("postgres");
    let mut s = Session::new(db, "postgres");
    let ddl = "
        CREATE TABLE a (id int PRIMARY KEY, g int, name text);
        CREATE TABLE b (x int, y int, v text, PRIMARY KEY (x, y));
        CREATE TABLE c (k varchar(10) PRIMARY KEY, n int);
        CREATE TABLE h (n int, s text);";
    for r in s.execute_sql(ddl) {
        r.unwrap();
    }
    let mut ins = String::new();
    for i in 0..400 {
        ins.push_str(&format!("INSERT INTO a VALUES ({i}, {}, 'n{}');", i % 7, i % 13));
    }
    for x in 0..30 {
        for y in 0..20 {
            ins.push_str(&format!("INSERT INTO b VALUES ({x}, {y}, 'v{}');", (x * y) % 5));
        }
    }
    for i in 0..100 {
        ins.push_str(&format!("INSERT INTO c VALUES ('k{i:03}', {i}); INSERT INTO h VALUES ({i}, 's{i}');"));
    }
    ins.push_str("INSERT INTO a VALUES (1000, NULL, NULL);");
    for r in s.execute_sql(&ins) {
        r.unwrap();
    }
    s
}

#[test]
fn explain_uses_the_primary_key() {
    let mut s = setup();
    assert!(plan(&mut s, "SELECT * FROM b WHERE y = 3").starts_with("Seq Scan on b"), "y alone is not a key prefix");
    assert!(plan(&mut s, "SELECT * FROM a WHERE g = 3").starts_with("Seq Scan"));
    assert!(plan(&mut s, "SELECT * FROM h WHERE n = 3").starts_with("Seq Scan"), "no primary key");
    // (the tables are small: an index is not always the cheapest way)
    force(&mut s, true);
    run(&mut s, "SET enable_hashjoin = off; SET enable_mergejoin = off").unwrap();
    assert!(plan(&mut s, "SELECT * FROM a WHERE id = 5").starts_with("Index Scan using a_pkey on a"));
    assert!(plan(&mut s, "SELECT * FROM a WHERE id BETWEEN 5 AND 9").contains("Index Cond: ((id >= 5) AND (id <= 9))"));
    assert!(plan(&mut s, "SELECT * FROM a WHERE id IN (1, 2, 3)").contains("Index Cond: (id = ANY ('{1,2,3}'::integer[]))"));
    assert!(plan(&mut s, "SELECT * FROM b WHERE x = 3").contains("Index Scan using b_pkey"));
    assert!(plan(&mut s, "SELECT * FROM b WHERE x = 3 AND y > 4").contains("Index Cond: ((x = 3) AND (y > 4))"));
    assert!(plan(&mut s, "SELECT * FROM c WHERE k = 'k010'").starts_with("Index Scan using c_pkey"));
    let j = plan(&mut s, "SELECT * FROM b JOIN a ON a.id = b.x");
    assert!(j.starts_with("Nested Loop") && j.contains("Index Scan using a_pkey on a"), "{j}");
    let j = plan(&mut s, "SELECT * FROM h, a WHERE a.id = h.n");
    assert!(j.contains("Index Scan using a_pkey on a"), "WHERE join condition pushed into the join: {j}");
    let j = plan(&mut s, "SELECT * FROM h LEFT JOIN b ON b.x = h.n AND b.y = h.n");
    assert!(j.starts_with("Nested Loop Left Join") && j.contains("b_pkey"), "{j}");
    assert!(plan(&mut s, "SELECT * FROM b JOIN a ON a.id = b.x + 1").contains("a_pkey"), "expression of the outer row");
    force(&mut s, false);
    assert!(plan(&mut s, "SELECT * FROM a WHERE id = 5").starts_with("Seq Scan"));
}

#[test]
fn index_plans_return_the_same_rows() {
    let mut s = setup();
    let consts = ["-1", "0", "3", "7", "19", "29", "399", "400", "1000", "NULL", "2.5", "'5'"];
    let ops = ["=", "<", "<=", ">", ">=", "<>"];
    let mut queries: Vec<String> = Vec::new();
    for c in consts {
        for op in ops {
            queries.push(format!("SELECT * FROM a WHERE id {op} {c}"));
            queries.push(format!("SELECT * FROM a WHERE {c} {op} id AND g IS NOT NULL"));
            queries.push(format!("SELECT * FROM b WHERE x = 3 AND y {op} {c}"));
            queries.push(format!("SELECT * FROM b WHERE x {op} {c} AND y = 1"));
            queries.push(format!("SELECT count(*) FROM b WHERE x {op} {c}"));
        }
        queries.push(format!("SELECT * FROM a WHERE id IN ({c}, 5, 5, 390, {c})"));
        queries.push(format!("SELECT * FROM a WHERE id NOT IN ({c}, 5)"));
        queries.push(format!("SELECT * FROM b WHERE x = {c} AND y IN (1, 2, {c})"));
        queries.push(format!("SELECT * FROM a WHERE id BETWEEN {c} AND {c} + 10"));
        queries.push(format!("SELECT * FROM a WHERE id > {c} AND id < {c} + 5 AND id >= 2"));
        queries.push(format!("SELECT * FROM a WHERE id = {c} OR id = 4"));
    }
    for (l, r) in [("0", "5"), ("10", "3"), ("'k010'", "'k020'")] {
        queries.push(format!("SELECT * FROM c WHERE k >= {l} AND k < {r}"));
    }
    queries.extend(
        [
            "SELECT * FROM c WHERE k = 'k010'",
            "SELECT * FROM c WHERE k = 'k010 '",
            "SELECT * FROM c WHERE k > 'k09'",
            "SELECT * FROM c WHERE k IN ('k001', 'k050', 'zzz')",
            "SELECT a.id, b.v FROM b JOIN a ON a.id = b.x",
            "SELECT a.id, b.v FROM b JOIN a ON a.id = b.x AND a.g > 2",
            "SELECT * FROM h LEFT JOIN a ON a.id = h.n * 4",
            "SELECT * FROM h LEFT JOIN a ON a.id = h.n AND a.g = 1",
            "SELECT * FROM h LEFT JOIN b ON b.x = h.n AND b.y = h.n",
            "SELECT * FROM h, a WHERE a.id = h.n AND h.n < 50",
            "SELECT * FROM h JOIN b ON b.x = h.n WHERE b.y = 2",
            "SELECT h.n, (SELECT name FROM a WHERE a.id = h.n) FROM h",
            "SELECT * FROM h WHERE EXISTS (SELECT 1 FROM b WHERE b.x = h.n AND b.y = 0)",
            "SELECT * FROM h WHERE n IN (SELECT id FROM a WHERE id < 20)",
            "SELECT count(*) FROM a x JOIN a y ON y.id = x.g",
            "SELECT * FROM (SELECT * FROM a WHERE id < 10) s JOIN b ON b.x = s.id AND b.y = s.g",
            "SELECT g, count(*) FROM a WHERE id < 100 GROUP BY g",
            "SELECT * FROM a WHERE id = 5 UNION SELECT * FROM a WHERE id = 6",
            "SELECT * FROM a WHERE id = $1",
        ]
        .map(String::from),
    );
    let mut compared = 0;
    for q in &queries {
        if q.contains("$1") {
            continue;
        }
        force(&mut s, true);
        let on = run(&mut s, q).map(sorted);
        force(&mut s, false);
        let off = run(&mut s, q).map(sorted);
        assert_eq!(on, off, "different results for: {q}");
        compared += 1;
    }
    assert!(compared > 400, "compared {compared}");
}

#[test]
fn update_and_delete_by_key() {
    let mut s = setup();
    for q in [
        "UPDATE a SET name = 'changed' WHERE id = 7",
        "UPDATE a SET g = g + 1 WHERE id IN (1, 2, 2, 999)",
        "UPDATE b SET v = 'w' WHERE x = 4 AND y >= 18",
        "DELETE FROM a WHERE id BETWEEN 300 AND 309",
        "DELETE FROM b WHERE x = 29",
        "UPDATE a SET id = id + 10000 WHERE id = 11",
        "UPDATE c SET n = -1 WHERE k = 'k005'",
    ] {
        run(&mut s, q).unwrap();
    }
    let check = |s: &mut Session, q: &str| sorted(run(s, q).unwrap());
    force(&mut s, false);
    assert_eq!(check(&mut s, "SELECT name FROM a WHERE id = 7"), vec!["[Text(\"changed\")]"]);
    assert_eq!(check(&mut s, "SELECT count(*) FROM a"), vec!["[Int8(391)]"]);
    assert_eq!(check(&mut s, "SELECT count(*) FROM b WHERE v = 'w'"), vec!["[Int8(2)]"]);
    assert_eq!(check(&mut s, "SELECT count(*) FROM b"), vec!["[Int8(580)]"]);
    assert_eq!(check(&mut s, "SELECT g FROM a WHERE id IN (1, 2)"), vec!["[Int4(2)]", "[Int4(3)]"]);
    assert_eq!(check(&mut s, "SELECT id FROM a WHERE id > 9000"), vec!["[Int4(10011)]"]);
    assert_eq!(check(&mut s, "SELECT n FROM c WHERE k = 'k005'"), vec!["[Int4(-1)]"]);
}
