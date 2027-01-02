use super::*;
use crate::types::Datum;
use std::sync::Arc;

fn k(i: i64) -> Key {
    vec![Datum::Int8(i)]
}
fn row(i: i64, s: &str) -> Row {
    vec![Datum::Int8(i), Datum::Text(s.into())]
}
fn tmpdir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("re-storage-{}-{}", name, std::process::id()));
    let _ = fs::remove_dir_all(&d);
    d
}
fn mem() -> Storage {
    Storage::open(None, Options::default()).unwrap()
}
fn setup(s: &Storage, tree: TreeId) {
    let mut t = s.begin();
    s.create_tree(&t, tree).unwrap();
    s.commit(t).unwrap();
}
fn values(s: &Storage, txn: &Txn, tree: TreeId) -> Vec<(i64, String)> {
    s.scan(txn, tree)
        .unwrap()
        .into_iter()
        .map(|(_, r)| (r[0].as_i64().unwrap(), r[1].to_text().unwrap()))
        .collect()
}

#[test]
fn snapshot_isolation_and_undo_chain() {
    let s = mem();
    setup(&s, 100);
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "v1"))).unwrap();
    s.commit(w).unwrap();

    let reader = s.begin(); // sees v1
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Update, Some(row(1, "v2"))).unwrap();
    s.write(&w, 100, k(2), WriteMode::Insert, Some(row(2, "new"))).unwrap();
    // uncommitted changes are invisible to others, visible to the writer
    assert_eq!(values(&s, &reader, 100), vec![(1, "v1".into())]);
    assert_eq!(values(&s, &w, 100), vec![(1, "v2".into()), (2, "new".into())]);
    s.commit(w).unwrap();
    // the old snapshot still reads v1 through the undo chain
    assert_eq!(values(&s, &reader, 100), vec![(1, "v1".into())]);
    s.commit(reader).unwrap();
    let fresh = s.begin();
    assert_eq!(values(&s, &fresh, 100), vec![(1, "v2".into()), (2, "new".into())]);
    s.commit(fresh).unwrap();
    // undo is reclaimed once no snapshot needs it
    assert_eq!(s.stats().undo_records, 0);
}

#[test]
fn rollback_and_savepoint() {
    let s = mem();
    setup(&s, 100);
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "a"))).unwrap();
    s.commit(w).unwrap();
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Update, Some(row(1, "b"))).unwrap();
    let m = s.mark(&w);
    s.write(&w, 100, k(1), WriteMode::Delete, None).unwrap();
    s.write(&w, 100, k(5), WriteMode::Insert, Some(row(5, "x"))).unwrap();
    s.rollback_to(&w, m).unwrap();
    assert_eq!(values(&s, &w, 100), vec![(1, "b".into())]);
    s.abort(w).unwrap();
    let r = s.begin();
    assert_eq!(values(&s, &r, 100), vec![(1, "a".into())]);
}

#[test]
fn duplicate_and_not_found() {
    let s = mem();
    setup(&s, 100);
    let mut w = s.begin();
    assert_eq!(s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "a"))).unwrap(), Write::Done);
    assert_eq!(s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "a"))).unwrap(), Write::Duplicate);
    assert_eq!(s.write(&w, 100, k(9), WriteMode::Update, Some(row(9, "a"))).unwrap(), Write::NotFound);
    s.write(&w, 100, k(1), WriteMode::Delete, None).unwrap();
    // re-insert after own delete
    assert_eq!(s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "again"))).unwrap(), Write::Done);
    s.commit(w).unwrap();
}

#[test]
fn row_lock_wait_then_serialization_failure() {
    let s = Arc::new(mem());
    setup(&s, 100);
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "a"))).unwrap();
    s.commit(w).unwrap();

    let mut a = s.begin();
    let mut b = s.begin();
    s.write(&mut a, 100, k(1), WriteMode::Update, Some(row(1, "A"))).unwrap();
    let e = s.write(&mut b, 100, k(1), WriteMode::Update, Some(row(1, "B"))).unwrap_err();
    assert_eq!(e.sqlstate, WAIT_SQLSTATE);
    let s2 = s.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(50));
        s2.commit(a).unwrap();
    });
    s.wait(&mut b).unwrap(); // blocks until A commits
    h.join().unwrap();
    let e = s.write(&mut b, 100, k(1), WriteMode::Update, Some(row(1, "B"))).unwrap_err();
    assert_eq!(e.sqlstate, "40001");
    s.abort(b).unwrap();
}

#[test]
fn wait_then_success_when_holder_aborts() {
    let s = Arc::new(mem());
    setup(&s, 100);
    let mut a = s.begin();
    let mut b = s.begin();
    s.write(&mut a, 100, k(7), WriteMode::Insert, Some(row(7, "A"))).unwrap();
    assert!(s.write(&mut b, 100, k(7), WriteMode::Insert, Some(row(7, "B"))).is_err());
    let s2 = s.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(30));
        s2.abort(a).unwrap();
    });
    s.wait(&mut b).unwrap();
    h.join().unwrap();
    assert_eq!(s.write(&mut b, 100, k(7), WriteMode::Insert, Some(row(7, "B"))).unwrap(), Write::Done);
    s.commit(b).unwrap();
}

#[test]
fn deadlock_detected() {
    let s = Arc::new(mem());
    setup(&s, 100);
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "a"))).unwrap();
    s.write(&w, 100, k(2), WriteMode::Insert, Some(row(2, "b"))).unwrap();
    s.commit(w).unwrap();
    let mut a = s.begin();
    let mut b = s.begin();
    s.write(&mut a, 100, k(1), WriteMode::Update, Some(row(1, "a2"))).unwrap();
    s.write(&mut b, 100, k(2), WriteMode::Update, Some(row(2, "b2"))).unwrap();
    assert!(s.write(&mut a, 100, k(2), WriteMode::Update, Some(row(2, "x"))).is_err());
    let s2 = s.clone();
    let h = std::thread::spawn(move || {
        let r = s2.wait(&mut a); // a waits for b
        (r, a)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(s.write(&mut b, 100, k(1), WriteMode::Update, Some(row(1, "y"))).is_err());
    let e = s.wait(&mut b).unwrap_err(); // b would wait for a: cycle
    assert_eq!(e.sqlstate, "40P01");
    s.abort(b).unwrap();
    let (r, a) = h.join().unwrap();
    r.unwrap();
    s.commit(a).unwrap();
}

#[test]
fn recovery_from_wal_without_checkpoint() {
    let dir = tmpdir("wal");
    {
        let s = Storage::open(Some(&dir), Options::default()).unwrap();
        setup(&s, 200);
        let mut w = s.begin();
        for i in 0..500 {
            s.write(&w, 200, k(i), WriteMode::Insert, Some(row(i, &format!("row{i}")))).unwrap();
        }
        s.commit(w).unwrap();
        let mut w = s.begin();
        s.write(&w, 200, k(3), WriteMode::Delete, None).unwrap();
        s.write(&w, 200, k(4), WriteMode::Update, Some(row(4, "changed"))).unwrap();
        s.commit(w).unwrap();
        // uncommitted work must not survive
        let mut w = s.begin();
        s.write(&w, 200, k(1000), WriteMode::Insert, Some(row(1000, "lost"))).unwrap();
        std::mem::forget(w);
        assert_eq!(s.nextval(200, 0), 1);
        assert_eq!(s.nextval(200, 0), 2);
        // sequence objects: the last state set wins, also when it goes down
        s.seq_update(300, 0, |_| Ok((SeqVal { last: 50, log_cnt: 32, called: true }, ()))).unwrap();
        s.seq_update(300, 0, |cur| Ok((SeqVal { last: cur.unwrap().last - 40, log_cnt: 0, called: false }, ()))).unwrap();
        // simulated crash: no checkpoint, no clean shutdown
    }
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    let r = s.begin();
    let v = values(&s, &r, 200);
    assert_eq!(v.len(), 499);
    assert!(v.iter().all(|(i, _)| *i != 3 && *i != 1000));
    assert_eq!(v.iter().find(|(i, _)| *i == 4).unwrap().1, "changed");
    s.commit(r).unwrap();
    assert_eq!(s.nextval(200, 0), 3, "sequence survives a crash");
    assert_eq!(s.seq_get(300, 0), Some(SeqVal { last: 10, log_cnt: 0, called: false }), "sequence state survives a crash");
    s.checkpoint().unwrap();
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    assert_eq!(s.seq_get(300, 0), Some(SeqVal { last: 10, log_cnt: 0, called: false }), "sequence state survives a checkpoint");
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn checkpoint_copy_on_write_and_reload() {
    let dir = tmpdir("cow");
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    setup(&s, 300);
    let mut w = s.begin();
    for i in 0..3000 {
        s.write(&w, 300, k(i), WriteMode::Insert, Some(row(i, &"p".repeat(40)))).unwrap();
    }
    s.commit(w).unwrap();
    s.checkpoint().unwrap();
    let used1 = s.lock().bt.trees[&300].file.used.clone();
    assert!(used1.len() > 10);

    // modify a few rows; the next image must not overwrite blocks of the current one
    let mut w = s.begin();
    for i in [5, 1500, 2999] {
        s.write(&w, 300, k(i), WriteMode::Update, Some(row(i, "updated"))).unwrap();
    }
    s.commit(w).unwrap();
    let in_progress = {
        let mut t = s.begin();
        s.write(&t, 300, k(10), WriteMode::Update, Some(row(10, "uncommitted"))).unwrap();
        t
    };
    s.checkpoint().unwrap();
    let (allocated, used2) = {
        let g = s.lock();
        let f = &g.bt.trees[&300].file;
        (f.used.difference(&used1).copied().collect::<Vec<_>>(), f.used.clone())
    };
    assert!(!allocated.is_empty());
    assert!(allocated.iter().all(|b| !used1.contains(b)), "copy-on-write: new blocks only");
    assert!(used2.len() as f64 <= used1.len() as f64 * 1.1, "unchanged pages keep their blocks");
    s.abort(in_progress).unwrap();
    drop(s);

    // the image holds committed data only, and loads lazily via dual pointers
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    assert!(s.stats().pages_in_memory < 5, "pages load on demand");
    let r = s.begin();
    assert_eq!(s.get(&r, 300, &k(1500)).unwrap().unwrap()[1], Datum::Text("updated".into()));
    assert_eq!(s.get(&r, 300, &k(10)).unwrap().unwrap()[1], Datum::Text("p".repeat(40)));
    assert_eq!(s.scan(&r, 300).unwrap().len(), 3000);
    s.commit(r).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn eviction_keeps_memory_bounded() {
    let dir = tmpdir("evict");
    let opts = Options { max_pages: 20, ..Options::default() };
    let s = Storage::open(Some(&dir), opts).unwrap();
    setup(&s, 400);
    for batch in 0..10 {
        let mut w = s.begin();
        for i in 0..1000 {
            let key = batch * 1000 + i;
            s.write(&w, 400, k(key), WriteMode::Insert, Some(row(key, &"e".repeat(60)))).unwrap();
        }
        s.commit(w).unwrap();
    }
    s.checkpoint().unwrap();
    assert!(s.stats().pages_in_memory <= 40, "clean pages evicted, got {}", s.stats().pages_in_memory);
    let r = s.begin();
    assert_eq!(s.get(&r, 400, &k(4321)).unwrap().unwrap()[0], Datum::Int8(4321));
    assert_eq!(s.scan(&r, 400).unwrap().len(), 10000);
    s.commit(r).unwrap();
    assert!(s.stats().pages_loaded > 0);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn drop_tree_is_transactional() {
    let dir = tmpdir("drop");
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    setup(&s, 500);
    let mut t = s.begin();
    s.drop_tree(&t, 500);
    s.abort(t).unwrap();
    assert!(s.lock().bt.has_tree(500));
    let mut t = s.begin();
    s.drop_tree(&t, 500);
    s.commit(t).unwrap();
    s.checkpoint().unwrap();
    assert!(!s.lock().bt.has_tree(500));
    assert!(!dir.join("trees").join("500.data").exists());
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    assert!(!s.lock().bt.has_tree(500));
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn randomized_against_model_with_restarts() {
    let dir = tmpdir("random");
    let mut model: std::collections::BTreeMap<i64, String> = Default::default();
    let mut x: u64 = 42;
    let mut rnd = || {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        x
    };
    {
        let s = Storage::open(Some(&dir), Options { max_pages: 30, ..Options::default() }).unwrap();
        setup(&s, 600);
    }
    for round in 0..6 {
        let s = Storage::open(Some(&dir), Options { max_pages: 30, ..Options::default() }).unwrap();
        for _ in 0..20 {
            let mut t = s.begin();
            let mut local = model.clone();
            for _ in 0..100 {
                let key = (rnd() % 3000) as i64;
                let v = format!("{round}-{}", rnd() % 1000);
                match rnd() % 3 {
                    0 => {
                        if s.write(&t, 600, k(key), WriteMode::Insert, Some(row(key, &v))).unwrap() == Write::Done {
                            local.insert(key, v);
                        }
                    }
                    1 => {
                        if s.write(&t, 600, k(key), WriteMode::Update, Some(row(key, &v))).unwrap() == Write::Done {
                            local.insert(key, v);
                        }
                    }
                    _ => {
                        if s.write(&t, 600, k(key), WriteMode::Delete, None).unwrap() == Write::Done {
                            local.remove(&key);
                        }
                    }
                }
            }
            if rnd() % 4 == 0 {
                s.abort(t).unwrap();
            } else {
                s.commit(t).unwrap();
                model = local;
            }
            if rnd() % 7 == 0 {
                s.checkpoint().unwrap();
            }
        }
        let r = s.begin();
        let got: Vec<(i64, String)> = values(&s, &r, 600);
        let want: Vec<(i64, String)> = model.iter().map(|(a, b)| (*a, b.clone())).collect();
        assert_eq!(got, want, "round {round}");
        s.commit(r).unwrap();
        // crash: drop without checkpoint every other round
        if round % 2 == 0 {
            s.checkpoint().unwrap();
        }
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn range_scan_prunes_and_respects_mvcc() {
    let dir = tmpdir("range");
    let s = Storage::open(Some(&dir), Options { max_pages: 10, ..Options::default() }).unwrap();
    setup(&s, 700);
    let mut w = s.begin();
    for i in 0..20000 {
        s.write(&w, 700, k(i), WriteMode::Insert, Some(row(i, &"r".repeat(50)))).unwrap();
    }
    s.commit(w).unwrap();
    s.checkpoint().unwrap();
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    let r = s.begin();
    let range = KeyRange { lo: Some((k(100), true)), hi: Some((k(110), false)), ..Default::default() };
    let got: Vec<i64> = s.scan_range(&r, 700, &range).unwrap().iter().map(|(key, _)| key[0].as_i64().unwrap()).collect();
    assert_eq!(got, (100..110).collect::<Vec<_>>());
    assert!(s.stats().pages_loaded < 10, "only the path to the range is loaded, got {}", s.stats().pages_loaded);
    let mut w = s.begin();
    s.write(&w, 700, k(105), WriteMode::Delete, None).unwrap();
    assert_eq!(s.scan_range(&w, 700, &range).unwrap().len(), 9);
    assert_eq!(s.scan_range(&r, 700, &range).unwrap().len(), 10, "old snapshot still sees the row");
    s.commit(w).unwrap();
    s.commit(r).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn blocking_pids_names_the_holder() {
    let s = Arc::new(mem());
    setup(&s, 100);
    let mut w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, "a"))).unwrap();
    s.commit(w).unwrap();
    let mut a = s.begin_for(11);
    let mut b = s.begin_for(22);
    s.write(&mut a, 100, k(1), WriteMode::Update, Some(row(1, "a2"))).unwrap();
    assert!(s.write(&mut b, 100, k(1), WriteMode::Update, Some(row(1, "b2"))).is_err());
    assert_eq!(s.blocking_pids(22), vec![]); // not waiting yet
    let s2 = s.clone();
    let h = std::thread::spawn(move || {
        let r = s2.wait(&mut b);
        (r, b)
    });
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(s.blocking_pids(22), vec![11]);
    assert_eq!(s.blocking_pids(11), vec![]);
    s.commit(a).unwrap();
    let (r, b) = h.join().unwrap();
    r.unwrap();
    assert_eq!(s.blocking_pids(22), vec![]);
    s.abort(b).unwrap();
}

/// A drop redone by recovery keeps the tree's file until the next
/// checkpoint: the current image still names it, and a second crash
/// before that checkpoint must be able to load the image again.
#[test]
fn drop_redone_by_recovery_survives_a_second_crash() {
    let dir = tmpdir("drop-twice");
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    setup(&s, 600);
    let mut w = s.begin();
    for i in 0..500 {
        s.write(&w, 600, k(i), WriteMode::Insert, Some(row(i, "x"))).unwrap();
    }
    s.commit(w).unwrap();
    s.checkpoint().unwrap();
    // replaying this write reads the tree's checkpointed blocks
    let mut w = s.begin();
    s.write(&w, 600, k(1000), WriteMode::Insert, Some(row(1000, "y"))).unwrap();
    s.commit(w).unwrap();
    let mut t = s.begin();
    s.drop_tree(&t, 600);
    s.commit(t).unwrap();
    drop(s);
    // recovery redoes the drop; crash again before any checkpoint
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    assert!(!s.lock().bt.has_tree(600));
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    assert!(!s.lock().bt.has_tree(600));
    s.checkpoint().unwrap();
    assert!(!dir.join("trees").join("600.data").exists());
    drop(s);
    fs::remove_dir_all(&dir).unwrap();
}

/// The parts of a statement with data-modifying WITH queries
#[test]
fn hidden_changes_are_written_but_not_seen() {
    let s = Storage::open(None, Options::default()).unwrap();
    setup(&s, 700);
    let mut w = s.begin();
    for i in 0..3 {
        s.write(&w, 700, k(i), WriteMode::Insert, Some(row(i, "old"))).unwrap();
    }
    s.commit(w).unwrap();
    let mut t = s.begin();
    // a change of an earlier statement stays visible
    s.write(&t, 700, k(0), WriteMode::Update, Some(row(0, "mine"))).unwrap();
    s.hide_changes(&t);
    s.write(&t, 700, k(0), WriteMode::Update, Some(row(0, "new"))).unwrap();
    s.write(&t, 700, k(1), WriteMode::Delete, None).unwrap();
    s.write(&t, 700, k(9), WriteMode::Insert, Some(row(9, "new"))).unwrap();
    let rows = |t: &Txn| s.scan(t, 700).unwrap().into_iter().map(|(_, r)| r).collect::<Vec<_>>();
    assert_eq!(rows(&t), vec![row(0, "mine"), row(1, "old"), row(2, "old")]);
    assert_eq!(s.hidden_change(&t, 700, &k(0)).unwrap(), Some(Some(row(0, "new"))));
    assert_eq!(s.hidden_change(&t, 700, &k(1)).unwrap(), Some(None));
    assert_eq!(s.hidden_change(&t, 700, &k(2)).unwrap(), None);
    assert!(matches!(s.write(&t, 700, k(9), WriteMode::Insert, Some(row(9, "again"))), Ok(Write::Duplicate)));
    s.show_changes(&t);
    assert_eq!(rows(&t), vec![row(0, "new"), row(2, "old"), row(9, "new")]);
    assert_eq!(s.hidden_change(&t, 700, &k(0)).unwrap(), None);
}

/// The entries of a GiST index are found by the unions of its pages, also
/// after splits, eviction, a crash and deletions
#[test]
fn gist_search_finds_what_matches() {
    use crate::adt::rangetypes::{Bound, RangeOp, range};
    use crate::gist::{Search, Strategy, matches};
    let dir = tmpdir("gist");
    let small = || Options { max_pages: 12, ..Options::default() };
    let mut s = Storage::open(Some(&dir), small()).unwrap();
    setup(&s, 701);
    let mut seed = 7u64;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 33) % n) as i32
    };
    let bound = |v: Option<i32>, inc: bool| Bound { val: v.map(Datum::Int4), inc: inc && v.is_some() };
    let mut value = |far: i32| match next(40) {
        0 => Datum::Null,
        1 => range(3904, None),
        2 => range(3904, Some((bound(None, false), bound(Some(next(20000)), false)))),
        3 => range(3904, Some((bound(Some(next(20000)), true), bound(None, false)))),
        _ => {
            let a = next(20000);
            range(3904, Some((bound(Some(a), true), bound(Some(a + 1 + next(far as u64)), false))))
        }
    };
    let ops = [RangeOp::Overlaps, RangeOp::Contains, RangeOp::ContainedBy, RangeOp::Before, RangeOp::After, RangeOp::Overleft, RangeOp::Overright, RangeOp::Adjacent];
    let mut all: Vec<Vec<Datum>> = Vec::new();
    for round in 0..6 {
        let w = s.begin();
        for i in 0..1500 {
            let key = vec![value(if i % 50 == 0 { 5000 } else { 20 }), Datum::Int4(round * 10000 + i)];
            s.write(&w, 701, key.clone(), WriteMode::Insert, Some(vec![])).unwrap();
            all.push(key);
        }
        for _ in 0..200 {
            let gone = all.swap_remove((round as usize * 7919 + all.len() / 3) % all.len());
            s.write(&w, 701, gone, WriteMode::Delete, None).unwrap();
        }
        s.commit(w).unwrap();
        // what is rolled back is not found
        let w = s.begin();
        s.write(&w, 701, vec![range(3904, None), Datum::Int4(-1)], WriteMode::Insert, Some(vec![])).unwrap();
        s.abort(w).unwrap();
        if round % 2 == 0 {
            s.checkpoint().unwrap();
        }
        if round == 3 {
            drop(s);
            s = Storage::open(Some(&dir), small()).unwrap();
        }
        let r = s.begin();
        for n in 0..60 {
            let strategy = if n % 9 == 8 { Strategy::Equal } else { Strategy::Op(ops[n % 9]) };
            let wanted = if n == 17 { Strategy::Null } else { strategy };
            let v = loop {
                let v = value(300);
                if !v.is_null() {
                    break v;
                }
            };
            let search = vec![Search { column: 0, strategy: wanted, value: v }];
            let mut want: Vec<i32> = all.iter().filter(|k| matches(k, &search)).map(|k| k[1].as_i64().unwrap() as i32).collect();
            let range = KeyRange { search, ..Default::default() };
            let mut got: Vec<i32> = s.scan_range(&r, 701, &range).unwrap().iter().map(|(k, _)| k[1].as_i64().unwrap() as i32).collect();
            want.sort();
            got.sort();
            assert_eq!(got, want, "round {round}, {:?}", range.search);
        }
        s.commit(r).unwrap();
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// Points are found by box and by distance with few pages in memory, and a
/// search by distance can go on where it stopped
#[test]
fn points_come_in_the_order_of_their_distances() {
    use crate::adt::geo::{Geo, Point, call, datum, find};
    use crate::gist::{Search, Strategy, matches, ranks};
    let dir = tmpdir("near");
    let small = || Options { max_pages: 12, ..Options::default() };
    let mut s = Storage::open(Some(&dir), small()).unwrap();
    setup(&s, 702);
    let mut seed = 11u64;
    let mut next = |n: u64| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((seed >> 33) % n) as f64
    };
    let point = |x: f64, y: f64| datum(Geo::Point(Point { x, y }));
    let mut all: Vec<Vec<Datum>> = Vec::new();
    let w = s.begin();
    for i in 0..4000 {
        // (some at the same place, some without one)
        let p = match i % 100 {
            0 => Datum::Null,
            1 => point(f64::NAN, 1.0),
            2 => point(f64::INFINITY, next(9)),
            _ => point(next(300) - 150.0, next(300) - 150.0),
        };
        let key = vec![p, Datum::Int4(i)];
        s.write(&w, 702, key.clone(), WriteMode::Insert, Some(vec![])).unwrap();
        all.push(key);
    }
    s.commit(w).unwrap();
    drop(s);
    s = Storage::open(Some(&dir), small()).unwrap();
    let (on, distance) = (find("on_pb").unwrap(), find("point_distance").unwrap());
    for i in 0..12 {
        let center = point(next(300) - 150.0, next(300) - 150.0);
        let mut search = vec![Search { column: 0, strategy: Strategy::Near(distance), value: center.clone() }];
        if i % 2 == 0 {
            let square = call(find("points_box").unwrap(), &[center, point(next(300) - 150.0, next(300) - 150.0)]).unwrap();
            search.push(Search { column: 0, strategy: Strategy::Geo(on), value: square });
        }
        let r = s.begin();
        let mut range = KeyRange { search: search.clone(), ..Default::default() };
        let mut found: Vec<Vec<Datum>> = Vec::new();
        loop {
            let (rows, last) = s.scan_some(&r, 702, &range, false, 700, None).unwrap();
            found.extend(rows.into_iter().map(|r| r.0));
            let Some(k) = last else { break };
            range.after = Some((ranks(&k, &search), k));
        }
        s.commit(r).unwrap();
        let mut want: Vec<_> = all.iter().filter(|k| matches(k, &search)).cloned().collect();
        want.sort_by(|a, b| crate::gist::cmp_ranks(&ranks(a, &search), &ranks(b, &search)).then_with(|| super::codec::cmp_keys(a, b)));
        assert_eq!(format!("{found:?}"), format!("{want:?}"));
    }
    fs::remove_dir_all(&dir).unwrap();
}

// ----------------------------------------------------------------------
// Large values
// ----------------------------------------------------------------------

/// Text that does not compress, the same for the same seed
fn noise(seed: u64, n: usize) -> String {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            char::from(33 + (x % 90) as u8)
        })
        .collect()
}

/// How many chunks there are, counting those that are deleted
fn chunks(s: &Storage, tree: TreeId) -> usize {
    let mut n = 0;
    let mut g = s.lock();
    if g.bt.has_tree(tree | toast::TOAST) {
        g.bt.for_each(tree | toast::TOAST, &mut |_| n += 1).unwrap();
    }
    n
}

/// The chunks that the rows of a tree need
fn needed(s: &Storage, tree: TreeId) -> usize {
    let mut n = 0;
    s.lock()
        .bt
        .for_each(tree, &mut |t| {
            for d in t.row.iter().filter(|_| !t.hdr.deleted) {
                if let Datum::Stored(v) = d
                    && let toast::Place::Chunks { size, .. } = v.at
                {
                    n += (size as usize).div_ceil(1980);
                }
            }
        })
        .unwrap();
    n
}

#[test]
fn large_values_have_versions() {
    let s = mem();
    setup(&s, 100);
    let (a, b) = (noise(1, 50_000), noise(2, 70_000));
    let w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, &a))).unwrap();
    s.commit(w).unwrap();
    let old = s.begin();
    let w = s.begin();
    s.write(&w, 100, k(1), WriteMode::Update, Some(row(1, &b))).unwrap();
    // several versions in one transaction, and back
    let m = s.mark(&w);
    s.write(&w, 100, k(1), WriteMode::Update, Some(row(1, &noise(3, 9_000)))).unwrap();
    s.write(&w, 100, k(1), WriteMode::Delete, None).unwrap();
    s.write(&w, 100, k(1), WriteMode::Insert, Some(row(1, &noise(4, 9_000)))).unwrap();
    assert_eq!(values(&s, &w, 100), vec![(1, noise(4, 9_000))]);
    s.rollback_to(&w, m).unwrap();
    assert_eq!(values(&s, &w, 100), vec![(1, b.clone())]);
    assert_eq!(values(&s, &old, 100), vec![(1, a.clone())]);
    s.commit(w).unwrap();
    assert_eq!(values(&s, &old, 100), vec![(1, a)]);
    s.commit(old).unwrap();
    // an update that leaves the value alone writes no chunks
    let before = chunks(&s, 100);
    let w = s.begin();
    let mut r = row(1, &b);
    r[0] = Datum::Int8(7);
    s.write(&w, 100, k(1), WriteMode::Update, Some(r)).unwrap();
    assert_eq!(w.done.borrow().ops.len(), 1);
    s.commit(w).unwrap();
    assert_eq!(chunks(&s, 100), before);
}

/// Transactions with large values against a model of them, with old
/// snapshots, savepoints, rollbacks, checkpoints and crashes
#[test]
fn large_values_against_a_model() {
    type Model = BTreeMap<i64, String>;
    for seed in 1..=6u64 {
        let dir = tmpdir(&format!("toast{seed}"));
        let open = || Storage::open(Some(&dir), Options { max_pages: 40, ..Options::default() }).unwrap();
        let mut s = open();
        setup(&s, 100);
        let mut model: Model = BTreeMap::new();
        let mut x = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
        let mut next = |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 8) % n
        };
        let mut readers: Vec<(Txn, Model)> = vec![];
        for step in 0..150 {
            let w = s.begin();
            let mut now = model.clone();
            let mut saved: Option<(Mark, Model)> = None;
            for _ in 0..next(8) {
                let id = next(12) as i64;
                let text = match next(5) {
                    0 => "small".into(),
                    1 => "abc".repeat(next(60_000) as usize),
                    2 => noise(next(1 << 40), 1500 + next(1500) as usize),
                    _ => noise(next(1 << 40), next(60_000) as usize),
                };
                match (next(10), now.contains_key(&id)) {
                    (0, _) => saved = Some((s.mark(&w), now.clone())),
                    (1, _) => {
                        if let Some((m, old)) = saved.take() {
                            s.rollback_to(&w, m).unwrap();
                            now = old;
                        }
                    }
                    (2 | 3, true) => {
                        s.write(&w, 100, k(id), WriteMode::Delete, None).unwrap();
                        now.remove(&id);
                    }
                    (_, there) => {
                        s.write(&w, 100, k(id), if there { WriteMode::Update } else { WriteMode::Insert }, Some(row(id, &text))).unwrap();
                        now.insert(id, text);
                    }
                }
            }
            let all = |m: &Model| m.iter().map(|(k, v)| (*k, v.clone())).collect::<Vec<_>>();
            assert_eq!(values(&s, &w, 100), all(&now), "seed {seed}, step {step}");
            for (r, m) in &readers {
                assert_eq!(values(&s, r, 100), all(m), "seed {seed}, step {step}");
            }
            if next(3) == 0 {
                s.abort(w).unwrap();
            } else {
                s.commit(w).unwrap();
                model = now;
            }
            match next(12) {
                0 | 1 => readers.push((s.begin(), model.clone())),
                2 | 3 if !readers.is_empty() => s.commit(readers.remove(next(readers.len() as u64) as usize).0).unwrap(),
                4 => s.checkpoint().unwrap(),
                5 => {
                    // a crash: running transactions are lost
                    for (r, _) in readers.drain(..) {
                        r.ended.set(true);
                    }
                    drop(s);
                    s = open();
                    let r = s.begin();
                    assert_eq!(values(&s, &r, 100), all(&model), "seed {seed}, step {step}, after a crash");
                    s.commit(r).unwrap();
                }
                _ => {}
            }
        }
        for (r, _) in readers.drain(..) {
            s.commit(r).unwrap();
        }
        // nothing is left behind (what a page keeps for others goes with the
        // next change of the page or checkpoint)
        s.checkpoint().unwrap();
        assert_eq!(chunks(&s, 100), needed(&s, 100), "seed {seed}");
        let t = s.begin();
        s.drop_tree(&t, 100);
        s.commit(t).unwrap();
        s.checkpoint().unwrap();
        assert!(!Btrees::tree_path(&dir, 100 | toast::TOAST).exists());
        drop(s);
        let _ = fs::remove_dir_all(&dir);
    }
}

/// Two reads are in the trees at the same time
#[test]
fn reads_run_side_by_side() {
    let s = mem();
    setup(&s, 100);
    let both = std::sync::Barrier::new(2);
    std::thread::scope(|t| {
        for _ in 0..2 {
            t.spawn(|| {
                s.look(|_, _, _| {
                    both.wait();
                    Ok(())
                })
            });
        }
    });
}

/// Readers with few pages in memory, while others write, roll back, and
/// make checkpoints that throw pages out: each sees one state, in which the
/// sum of the numbers is what it always is, whichever way it reads
#[test]
fn readers_against_writers_with_few_pages() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    const ROWS: i64 = 3000;
    let dir = tmpdir("side-by-side");
    let s = Storage::open(Some(&dir), Options { max_pages: 25, sync_commit: false, ..Options::default() }).unwrap();
    setup(&s, 100);
    // (now and then a value that is too large for its row)
    let text = |i: i64, v: i64| if i % 100 == 0 { noise((i * 7 + v) as u64, 9000) } else { "x".repeat(60) };
    let new = |i: i64, v: i64| vec![Datum::Int8(i), Datum::Text(text(i, v).as_str().into()), Datum::Int8(v)];
    let w = s.begin();
    for i in 0..ROWS {
        s.write(&w, 100, k(i), WriteMode::Insert, Some(new(i, 10))).unwrap();
    }
    s.commit(w).unwrap();
    s.checkpoint().unwrap();
    let (stop, reads) = (AtomicBool::new(false), AtomicU64::new(0));
    let random = |seed: &mut u64, n: i64| {
        *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        ((*seed >> 33) % n as u64) as i64
    };
    std::thread::scope(|t| {
        let writers: Vec<_> = (0..2u64)
            .map(|n| {
                let (s, new) = (&s, &new);
                t.spawn(move || {
                    let mut seed = 100 + n;
                    for round in 0..250 {
                        // move something from one row to another
                        let (a, b) = (random(&mut seed, ROWS), random(&mut seed, ROWS));
                        let w = s.begin();
                        let step = |i: i64, by: i64| -> PgResult<()> {
                            let v = s.get(&w, 100, &k(i))?.unwrap()[2].as_i64().unwrap() + by;
                            s.write(&w, 100, k(i), WriteMode::Update, Some(new(i, v))).map(drop)
                        };
                        let done = a != b && step(a, 1).and_then(|_| step(b, -1)).is_ok();
                        if done && round % 5 != 0 { s.commit(w).unwrap() } else { s.abort(w).unwrap() }
                        if round % 20 == 0 {
                            s.checkpoint().unwrap();
                        }
                    }
                })
            })
            .collect();
        for n in 0..3 {
            let (s, stop, reads) = (&s, &stop, &reads);
            t.spawn(move || {
                let mut round = n;
                while !stop.load(SeqCst) || round < 9 {
                    let r = s.begin();
                    let mut rows: Vec<Row> = Vec::new();
                    match round % 3 {
                        0 => rows = s.scan(&r, 100).unwrap().into_iter().map(|x| x.1).collect(),
                        1 => {
                            let mut after = None;
                            loop {
                                let (some, last) = s.scan_first(&r, 100, after, 700, None).unwrap();
                                rows.extend(some);
                                after = last;
                                if after.is_none() {
                                    break;
                                }
                            }
                        }
                        _ => {
                            let mut range = KeyRange::default();
                            loop {
                                let (some, last) = s.scan_some(&r, 100, &range, true, 500, None).unwrap();
                                rows.extend(some.into_iter().map(|x| x.1));
                                let Some(k) = last else { break };
                                range.hi = Some((k, false));
                            }
                            rows.reverse();
                        }
                    }
                    assert_eq!(rows.len() as i64, ROWS);
                    assert_eq!(rows.iter().map(|r| r[2].as_i64().unwrap()).sum::<i64>(), ROWS * 10);
                    for (i, row) in rows.iter().enumerate() {
                        assert_eq!(row[0].as_i64(), Some(i as i64));
                        assert_eq!(row[1].to_text().unwrap(), text(i as i64, row[2].as_i64().unwrap()));
                    }
                    for i in [0, 100, 1234, 2999] {
                        assert_eq!(s.get(&r, 100, &k(i)).unwrap().as_ref(), Some(&rows[i as usize]));
                    }
                    s.commit(r).unwrap();
                    reads.fetch_add(1, SeqCst);
                    round += 1;
                }
            });
        }
        let ends: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
        stop.store(true, SeqCst);
        ends.into_iter().for_each(|e| e.unwrap());
    });
    assert!(reads.load(SeqCst) >= 9);
    // pages were read from disk again and again
    assert!(s.stats().pages_loaded > 1000, "{} pages loaded", s.stats().pages_loaded);
    drop(s);
    fs::remove_dir_all(&dir).unwrap();
}

/// A transaction that deletes rows of a table, or writes some, after it has
/// dropped it (a deferred check does), or has dropped it and made it again
#[test]
fn recovery_of_changes_after_a_drop() {
    let dir = tmpdir("after-drop");
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    setup(&s, 610);
    setup(&s, 611);
    let w = s.begin();
    for t in [610, 611] {
        for i in 0..50 {
            s.write(&w, t, k(i), WriteMode::Insert, Some(row(i, &noise(i as u64, 9000)))).unwrap();
        }
    }
    s.commit(w).unwrap();
    let w = s.begin();
    s.drop_tree(&w, 610);
    s.write(&w, 610, k(1), WriteMode::Delete, None).unwrap();
    s.write(&w, 610, k(2), WriteMode::Update, Some(row(2, "y"))).unwrap();
    s.write(&w, 611, k(1), WriteMode::Delete, None).unwrap();
    s.commit(w).unwrap();
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    assert!(!s.lock().bt.has_tree(610));
    let r = s.begin();
    assert_eq!(values(&s, &r, 611).len(), 49);
    s.commit(r).unwrap();
    drop(s);
    fs::remove_dir_all(&dir).unwrap();
}

/// What is wrong with a tree: keys out of order or outside the bounds of their
/// page, pages that are too full, leaves at different depths, blocks that are
/// used twice or that the map has wrong
fn check_tree(s: &Storage, tree: TreeId) -> usize {
    fn go(g: &mut Inner, tree: TreeId, pid: btree::PageId, lo: Option<Key>, hi: Option<Key>, blocks: &mut Vec<BlockNo>) -> (u16, usize) {
        blocks.extend(g.bt.page(pid).block);
        match g.bt.body(pid) {
            Body::Leaf(items) => {
                assert!(items.is_sorted_by(|a, b| codec::cmp_keys(&a.key, &b.key).is_lt()));
                assert!(items.iter().all(|t| lo.as_ref().is_none_or(|k| codec::cmp_keys(k, &t.key).is_le()) && hi.as_ref().is_none_or(|k| codec::cmp_keys(&t.key, k).is_lt())));
                assert!(!g.bt.overfull(pid));
                (0, 1)
            }
            Body::Inner { level, keys, children } => {
                let (level, keys, n) = (*level, keys.clone(), children.len());
                assert_eq!(n, keys.len() + 1);
                let mut leaves = 0;
                for i in 0..n {
                    let c = g.bt.child(tree, pid, i).unwrap();
                    let (l, m) = go(g, tree, c, if i == 0 { lo.clone() } else { Some(keys[i - 1].clone()) }, keys.get(i).cloned().or(hi.clone()), blocks);
                    assert_eq!(l + 1, level);
                    leaves += m;
                }
                (level, leaves)
            }
        }
    }
    let mut g = s.lock();
    let root = g.bt.root_page(tree).unwrap();
    let mut blocks = vec![];
    let (_, leaves) = go(&mut g, tree, root, None, None, &mut blocks);
    let n = blocks.len();
    let blocks: BTreeSet<BlockNo> = blocks.into_iter().collect();
    assert_eq!(blocks.len(), n, "two pages have the same block");
    let f = &g.bt.trees[&tree].file;
    let used: BTreeSet<BlockNo> = f.used.iter().chain(&f.allocated).copied().filter(|b| !f.released.contains(b)).collect();
    assert_eq!(blocks, used, "the blocks of the pages, and those that are used");
    leaves
}

fn fill(s: &Storage, tree: TreeId, keys: impl Iterator<Item = i64>) {
    let w = s.begin();
    for i in keys {
        assert_eq!(s.write(&w, tree, k(i), WriteMode::Insert, Some(row(i, &"f".repeat(80)))).unwrap(), Write::Done);
    }
    s.commit(w).unwrap();
}

fn delete(s: &Storage, tree: TreeId, keys: impl Iterator<Item = i64>) {
    let w = s.begin();
    for i in keys {
        assert_eq!(s.write(&w, tree, k(i), WriteMode::Delete, None).unwrap(), Write::Done);
    }
    s.commit(w).unwrap();
}

fn tuples(s: &Storage, tree: TreeId) -> usize {
    let mut n = 0;
    s.lock().bt.for_each(tree, &mut |_| n += 1).unwrap();
    n
}

#[test]
fn deleted_rows_leave_without_vacuum() {
    let s = mem();
    setup(&s, 700);
    fill(&s, 700, 0..20000);
    let full = check_tree(&s, 700);
    // an old snapshot keeps them
    let old = s.begin();
    delete(&s, 700, (0..20000).filter(|i| i % 50 != 0));
    assert_eq!(tuples(&s, 700), 20000);
    assert_eq!(s.scan(&old, 700).unwrap().len(), 20000);
    s.commit(old).unwrap();
    // they go with it
    assert_eq!(tuples(&s, 700), 400);
    assert!(check_tree(&s, 700) * 20 < full);
    delete(&s, 700, (0..20000).filter(|i| i % 50 == 0));
    assert_eq!((tuples(&s, 700), check_tree(&s, 700), s.stats().undo_records), (0, 1, 0));
    // (the catalog, this table and the two of large objects)
    assert_eq!(s.lock().bt.page_count(), 4, "one page for each tree");
}

#[test]
fn rolled_back_over_a_deleted_row() {
    let s = mem();
    setup(&s, 701);
    fill(&s, 701, 0..3);
    let old = s.begin();
    delete(&s, 701, 0..3);
    // the rows have their turn while others hide them
    let (a, b) = (s.begin(), s.begin());
    s.write(&a, 701, k(0), WriteMode::Insert, Some(row(0, "a"))).unwrap();
    s.write(&b, 701, k(1), WriteMode::Insert, Some(row(1, "b"))).unwrap();
    s.commit(old).unwrap();
    s.abort(a).unwrap();
    s.commit(b).unwrap();
    assert_eq!(tuples(&s, 701), 1);
    let r = s.begin();
    assert_eq!(values(&s, &r, 701), vec![(1, "b".into())]);
    s.commit(r).unwrap();
}

#[test]
fn rolled_back_inserts_leave_no_pages() {
    let s = mem();
    setup(&s, 702);
    fill(&s, 702, 0..10);
    let w = s.begin();
    for i in 10..10000 {
        s.write(&w, 702, k(i), WriteMode::Insert, Some(row(i, "x"))).unwrap();
    }
    s.abort(w).unwrap();
    assert_eq!((tuples(&s, 702), check_tree(&s, 702)), (10, 1));
}

#[test]
fn files_shrink_and_survive() {
    let dir = tmpdir("shrink");
    let open = || Storage::open(Some(&dir), Options { max_pages: 50, ..Options::default() }).unwrap();
    let length = || fs::metadata(dir.join("trees/703.data")).unwrap().len() / btree::BLCKSZ as u64;
    let s = open();
    setup(&s, 703);
    fill(&s, 703, 0..60000);
    s.checkpoint().unwrap();
    let full = length();
    delete(&s, 703, (0..60000).filter(|i| i % 100 != 99));
    for _ in 0..3 {
        s.checkpoint().unwrap();
    }
    assert!(length() * 10 < full, "{} of {full} blocks are left", length());
    check_tree(&s, 703);
    drop(s);
    let s = open();
    let r = s.begin();
    assert_eq!(s.scan(&r, 703).unwrap().len(), 600);
    s.commit(r).unwrap();
    // from the WAL, too
    fill(&s, 703, 100000..110000);
    delete(&s, 703, 100000..110000);
    drop(s);
    let s = open();
    assert!(check_tree(&s, 703) < 30);
    assert_eq!(tuples(&s, 703), 600);
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn vacuum_full_fills_the_pages() {
    let dir = tmpdir("full");
    let s = Storage::open(Some(&dir), Options { max_pages: 50, ..Options::default() }).unwrap();
    setup(&s, 704);
    fill(&s, 704, 0..40000);
    // half of every page: too much left to be merged
    delete(&s, 704, (0..40000).filter(|i| i % 2 == 0));
    s.checkpoint().unwrap();
    let before = check_tree(&s, 704);
    s.compact(&[704]).unwrap();
    let after = check_tree(&s, 704);
    assert!(after * 3 < before * 2, "{after} of {before} leaves");
    let blocks = fs::metadata(dir.join("trees/704.data")).unwrap().len() / btree::BLCKSZ as u64;
    assert!(blocks as usize <= after + after / 20 + 10, "{blocks} blocks for {after} leaves");
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    let r = s.begin();
    assert_eq!(s.scan(&r, 704).unwrap().len(), 20000);
    s.commit(r).unwrap();
    fs::remove_dir_all(&dir).unwrap();
}

/// Waves of inserts and deletes, rollbacks, old snapshots, checkpoints (some
/// fail half-way), VACUUM FULL and crashes, with few pages in memory
#[test]
fn churn_against_a_model() {
    for seed in 1..=6u64 {
        let dir = tmpdir(&format!("churn{seed}"));
        let mut x = seed * 7919;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let open = || Storage::open(Some(&dir), Options { max_pages: 25, sync_commit: false, ..Options::default() }).unwrap();
        let mut s = open();
        setup(&s, 705);
        let mut model: BTreeMap<i64, String> = BTreeMap::new();
        let mut old: Option<(Txn, Vec<(i64, String)>)> = None;
        for step in 0..250 {
            match rnd(12) {
                0 => s.checkpoint().unwrap(),
                1 => {
                    // no more blocks can be written from some point on
                    FAIL_AFTER.set(Some(rnd(12) as u32));
                    let r = s.checkpoint();
                    let hit = FAIL_AFTER.take() == Some(u32::MAX);
                    assert!(hit || r.is_ok());
                }
                2 => s.compact(&[705]).unwrap(),
                3 if old.is_none() => old = Some((s.begin(), model.clone().into_iter().collect())),
                4 | 5 if old.is_some() => {
                    let (t, seen) = old.take().unwrap();
                    assert_eq!(values(&s, &t, 705), seen);
                    s.commit(t).unwrap();
                }
                6 if step % 3 == 0 => {
                    // (a crash)
                    if let Some((t, _)) = old.take() {
                        s.abort(t).unwrap();
                    }
                    drop(s);
                    s = open();
                }
                _ => {
                    let t = s.begin();
                    let mut local = model.clone();
                    let (from, n, kind) = (rnd(20000) as i64, rnd(1500) as i64, rnd(4));
                    for i in from..from + n {
                        let (mode, v) = match kind {
                            0 | 1 => (WriteMode::Delete, None),
                            2 => (WriteMode::Insert, Some(format!("{step}{}", "i".repeat(rnd(200) as usize)))),
                            _ => (WriteMode::Update, Some("u".repeat(rnd(300) as usize))),
                        };
                        if s.write(&t, 705, k(i), mode, v.as_ref().map(|v| row(i, v))).unwrap() == Write::Done {
                            if let Some(v) = v { local.insert(i, v) } else { local.remove(&i) };
                        }
                    }
                    if rnd(4) == 0 {
                        s.abort(t).unwrap();
                    } else {
                        s.commit(t).unwrap();
                        model = local;
                    }
                }
            }
            check_tree(&s, 705);
            let r = s.begin();
            assert!(values(&s, &r, 705).into_iter().eq(model.clone()), "seed {seed}, step {step}");
            s.commit(r).unwrap();
            if old.is_none() {
                assert_eq!(tuples(&s, 705), model.len(), "seed {seed}, step {step}");
            }
        }
        drop(old.take().map(|(t, _)| s.abort(t)));
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Small limits: a transaction is larger than all of them
fn tight() -> Options {
    Options { max_pages: 24, sync_commit: false, ..Options::default() }
}

#[test]
fn a_transaction_larger_than_memory() {
    let dir = tmpdir("large");
    let s = Storage::open(Some(&dir), tight()).unwrap();
    setup(&s, 710);
    fill(&s, 710, 0..30000);
    let old = s.begin();
    let w = s.begin();
    for i in 0..30000 {
        let mode = if i % 3 == 0 { WriteMode::Delete } else { WriteMode::Update };
        let new = (mode == WriteMode::Update).then(|| row(i, &"n".repeat(90)));
        assert_eq!(s.write(&w, 710, k(i), mode, new).unwrap(), Write::Done);
        if i % 5000 == 0 {
            s.checkpoint().unwrap();
        }
    }
    {
        let g = s.lock();
        assert!(g.undo.filed() >= 5, "{} segments in files", g.undo.filed());
        assert!(g.bt.page_count() < 100, "{} pages in memory", g.bt.page_count());
    }
    // everybody sees what he should, from files
    let seen = s.scan(&old, 710).unwrap();
    assert!(seen.len() == 30000 && seen.iter().all(|r| matches!(&r.1[1], Datum::Text(t) if t.starts_with('f'))));
    assert_eq!(s.scan(&w, 710).unwrap().len(), 20000);
    // a checkpoint has nothing of it, and a second one nothing to do for it
    s.checkpoint().unwrap();
    s.checkpoint().unwrap();
    let blocks = s.lock().bt.trees[&710].file.used.clone();
    s.checkpoint().unwrap();
    assert_eq!(s.lock().bt.trees[&710].file.used, blocks);
    s.commit(w).unwrap();
    assert_eq!(s.scan(&old, 710).unwrap().len(), 30000);
    s.commit(old).unwrap();
    assert_eq!((tuples(&s, 710), s.stats().undo_records), (20000, 0));
    check_tree(&s, 710);
    // from the log
    drop(s);
    let s = Storage::open(Some(&dir), tight()).unwrap();
    assert!(s.lock().bt.page_count() < 100);
    let r = s.begin();
    let seen = s.scan(&r, 710).unwrap();
    assert!(seen.len() == 20000 && seen.iter().all(|r| matches!(&r.1[1], Datum::Text(t) if t.starts_with('n'))));
    s.commit(r).unwrap();
    // and back
    let w = s.begin();
    for i in 0..60000 {
        s.write(&w, 710, k(i), WriteMode::Delete, None).unwrap();
        s.write(&w, 710, k(i), WriteMode::Insert, Some(row(i, "again"))).unwrap();
    }
    s.abort(w).unwrap();
    let r = s.begin();
    assert!(s.scan(&r, 710).unwrap() == seen);
    s.commit(r).unwrap();
    assert_eq!(tuples(&s, 710), 20000);
    check_tree(&s, 710);
    drop(s);
    fs::remove_dir_all(&dir).unwrap();
}

/// Several transactions at once, each larger than memory, with savepoints,
/// old snapshots, checkpoints, no space left now and then, and crashes
#[test]
fn large_transactions_against_a_model() {
    type Rows = BTreeMap<i64, String>;
    for seed in 1..=5u64 {
        let dir = tmpdir(&format!("largemodel{seed}"));
        let mut x = seed * 104729;
        let mut rnd = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let mut s = Storage::open(Some(&dir), tight()).unwrap();
        setup(&s, 711);
        let mut now: Rows = BTreeMap::new();
        // (each has keys of its own; what it sees, and what it has changed)
        let mut running: Vec<Option<(Txn, Rows, Rows)>> = (0..3).map(|_| None).collect();
        let mine = |who: usize, rows: &Rows| -> Rows { rows.iter().filter(|(i, _)| *i % 3 == who as i64).map(|(i, v)| (*i, v.clone())).collect() };
        for step in 0..150 {
            let who = rnd(3) as usize;
            match rnd(12) {
                0 => s.checkpoint().unwrap(),
                1 => {
                    FAIL_AFTER.set(Some(rnd(20) as u32));
                    let r = s.checkpoint();
                    // (a leaf that cannot go stays, and that is no error)
                    let hit = FAIL_AFTER.take() == Some(u32::MAX);
                    assert!(hit || r.is_ok());
                }
                2 if step % 4 == 0 => {
                    for (t, ..) in running.iter_mut().filter_map(Option::take) {
                        std::mem::forget(t);
                    }
                    drop(s);
                    s = Storage::open(Some(&dir), tight()).unwrap();
                }
                3 | 4 if running[who].is_some() => {
                    let (t, seen, own) = running[who].take().unwrap();
                    assert!(values(&s, &t, 711).into_iter().eq(merged(&seen, &own, who)), "seed {seed}, step {step}");
                    s.commit(t).unwrap();
                    now.retain(|i, _| *i % 3 != who as i64);
                    now.extend(own);
                }
                5 if running[who].is_some() => s.abort(running[who].take().unwrap().0).unwrap(),
                _ => {
                    let (t, _, own) = running[who].get_or_insert_with(|| (s.begin(), now.clone(), mine(who, &now)));
                    let (mark, before) = (s.mark(t), own.clone());
                    let (from, n, kind) = (rnd(6000) as i64, rnd(3000) as i64, rnd(5));
                    for i in (from..from + n).map(|i| i * 3 + who as i64) {
                        let (mode, v) = match kind {
                            0 => (WriteMode::Delete, None),
                            1 | 2 => (WriteMode::Insert, Some(format!("{step}{}", "i".repeat(rnd(200) as usize)))),
                            _ => (WriteMode::Update, Some("u".repeat(rnd(300) as usize))),
                        };
                        if s.write(t, 711, k(i), mode, v.as_ref().map(|v| row(i, v))).unwrap() == Write::Done {
                            if let Some(v) = v { own.insert(i, v) } else { own.remove(&i) };
                        }
                    }
                    if rnd(4) == 0 {
                        s.rollback_to(t, mark).unwrap();
                        *own = before;
                    }
                }
            }
            if step % 5 == 0 {
                check_tree(&s, 711);
            }
            for (who, r) in running.iter().enumerate() {
                if let Some((t, seen, own)) = r {
                    assert!(values(&s, t, 711).into_iter().eq(merged(seen, own, who)), "seed {seed}, step {step}");
                }
            }
            let r = s.begin();
            assert!(values(&s, &r, 711).into_iter().eq(now.clone()), "seed {seed}, step {step}");
            s.commit(r).unwrap();
            if running.iter().all(Option::is_none) {
                assert_eq!((tuples(&s, 711), s.stats().undo_records), (now.len(), 0), "seed {seed}, step {step}");
            }
        }
        for (t, ..) in running.into_iter().flatten() {
            s.abort(t).unwrap();
        }
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn merged(seen: &Rows, own: &Rows, who: usize) -> Rows {
        seen.iter().filter(|(i, _)| *i % 3 != who as i64).chain(own).map(|(i, v)| (*i, v.clone())).collect()
    }
}

/// The image on disk, and the files of the log
fn logs(dir: &std::path::Path) -> usize {
    fs::read_dir(dir.join("wal")).unwrap().count()
}

/// A checkpoint that fails once its pages are written: the log goes on in
/// another file, and a crash needs both
#[test]
fn two_files_of_the_log() {
    // (what is synced is written ahead: zeros are no record that is broken)
    for sync_commit in [false, true] {
        two_files(sync_commit);
    }
}

fn two_files(sync_commit: bool) {
    let dir = tmpdir("twologs");
    let open = || Storage::open(Some(&dir), Options { sync_commit, ..Options::default() }).unwrap();
    let mut s = open();
    setup(&s, 720);
    fill(&s, 720, 0..3000);
    s.checkpoint().unwrap();
    assert_eq!(logs(&dir), 1);
    let mut from = 3000;
    for round in 1..4 {
        fill(&s, 720, from..from + 1000);
        // (the last write is that of the control file)
        let writes = (0..).find(|n| {
            FAIL_AFTER.set(Some(*n));
            let ok = s.checkpoint().is_ok();
            FAIL_AFTER.set(None);
            fill(&s, 720, from + 1000 + *n as i64..from + 1001 + *n as i64);
            ok
        });
        let writes = writes.unwrap() as i64;
        assert!(writes > 2, "round {round}: {writes}");
        assert_eq!(logs(&dir), 1);
        from += 1001 + writes;
        // and now it stays like that, with two files
        fill(&s, 720, from..from + 500);
        let mut n = 0;
        while logs(&dir) < 2 {
            FAIL_AFTER.set(Some(n));
            n = if s.checkpoint().is_ok() { 0 } else { n + 1 };
            FAIL_AFTER.set(None);
            fill(&s, 720, from + 500..from + 501);
            from += 1;
        }
        delete(&s, 720, from..from + 250);
        fill(&s, 720, from..from + 250);
        from += 500;
        check_tree(&s, 720);
        drop(s);
        // (a broken record is one, if there is another file after it)
        let mut files: Vec<PathBuf> = fs::read_dir(dir.join("wal")).unwrap().map(|f| f.unwrap().path()).collect();
        files.sort_by_key(|f| f.file_stem().unwrap().to_str().unwrap().parse::<u64>().unwrap());
        assert_eq!(files.len(), 2);
        let mut bytes = fs::read(&files[0]).unwrap();
        let end = wal::valid_end(&files[0]).unwrap() as usize;
        assert_eq!(bytes.len() > end, sync_commit);
        bytes[end - 1] ^= 1;
        fs::write(&files[0], &bytes).unwrap();
        assert_eq!(Storage::open(Some(&dir), Options::default()).err().expect("the log is damaged").sqlstate, "XX001");
        bytes[end - 1] ^= 1;
        fs::write(&files[0], &bytes).unwrap();
        s = open();
        let r = s.begin();
        let keys: Vec<i64> = values(&s, &r, 720).into_iter().map(|v| v.0).collect();
        assert!(keys.iter().copied().eq(0..from), "round {round}: {} rows of {from}", keys.len());
        s.commit(r).unwrap();
        check_tree(&s, 720);
    }
    drop(s);
    fs::remove_dir_all(&dir).unwrap();
}

/// Nothing is written for trees that have not changed, and a tree that is
/// dropped leaves nothing behind
#[test]
fn maps_of_unchanged_trees_stay() {
    let dir = tmpdir("maps");
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    for t in 730..735 {
        setup(&s, t);
        fill(&s, t, 0..100);
    }
    s.checkpoint().unwrap();
    let maps = || -> BTreeSet<String> { fs::read_dir(dir.join("trees")).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).filter(|f| f.ends_with(".map")).collect() };
    let before = maps();
    fill(&s, 731, 100..200);
    s.checkpoint().unwrap();
    let after = maps();
    assert_eq!((before.difference(&after).count(), after.difference(&before).count()), (1, 1), "{before:?} {after:?}");
    let w = s.begin();
    s.drop_tree(&w, 732);
    s.commit(w).unwrap();
    s.checkpoint().unwrap();
    assert!(!maps().iter().any(|m| m.starts_with("732")) && !dir.join("trees/732.data").exists());
    s.checkpoint().unwrap();
    drop(s);
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    for t in [730, 731, 733, 734] {
        assert_eq!(tuples(&s, t), if t == 731 { 200 } else { 100 });
        check_tree(&s, t);
    }
    fs::remove_dir_all(&dir).unwrap();
}

/// Checkpoints while several sessions write, in little memory: each sees what
/// it has done, and so does who starts after a crash
#[test]
fn checkpoints_beside_writers() {
    for seed in 1..=3u64 {
        let dir = tmpdir(&format!("beside{seed}"));
        let open = || Storage::open(Some(&dir), Options { max_pages: 60, sync_commit: false, checkpoint_wal_bytes: 1 << 20 }).unwrap();
        let mut s = open();
        setup(&s, 740);
        let mut models: Vec<BTreeMap<i64, String>> = vec![BTreeMap::new(); 4];
        for round in 0..6 {
            let stop = std::sync::atomic::AtomicBool::new(false);
            std::thread::scope(|scope| {
                let (s, stop) = (&s, &stop);
                let many = scope.spawn(move || {
                    let mut n = 0;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        if n % 7 == 6 { s.compact(&[740]).unwrap() } else { s.checkpoint().unwrap() }
                        n += 1;
                    }
                    n
                });
                let writers: Vec<_> = models
                    .iter_mut()
                    .enumerate()
                    .map(|(who, model)| {
                        scope.spawn(move || {
                            let mut x = seed * 1000 + round * 10 + who as u64 + 1;
                            let mut rnd = move |n: u64| {
                                x ^= x << 13;
                                x ^= x >> 7;
                                x ^= x << 17;
                                x % n
                            };
                            for step in 0..60 {
                                let t = s.begin();
                                let mut local = model.clone();
                                let (from, kind) = (rnd(3000) as i64, rnd(3));
                                for i in (from..from + rnd(300) as i64).map(|i| i * 4 + who as i64) {
                                    let (mode, v) = match kind {
                                        0 => (WriteMode::Delete, None),
                                        1 => (WriteMode::Insert, Some(format!("{step} {}", "i".repeat(rnd(150) as usize)))),
                                        _ => (WriteMode::Update, Some("u".repeat(rnd(250) as usize))),
                                    };
                                    if s.write(&t, 740, k(i), mode, v.as_ref().map(|v| row(i, v))).unwrap() == Write::Done {
                                        if let Some(v) = v { local.insert(i, v) } else { local.remove(&i) };
                                    }
                                }
                                if rnd(5) == 0 {
                                    s.abort(t).unwrap();
                                } else {
                                    s.commit(t).unwrap();
                                    *model = local;
                                }
                                let r = s.begin();
                                assert!(values(s, &r, 740).into_iter().filter(|v| v.0 % 4 == who as i64).eq(model.clone()), "seed {seed}, round {round}, step {step}");
                                s.commit(r).unwrap();
                            }
                        })
                    })
                    .collect();
                let done: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                assert!(many.join().unwrap() > 1);
                done.into_iter().for_each(|d| d.unwrap());
            });
            check_tree(&s, 740);
            drop(s);
            s = open();
            let r = s.begin();
            let all: BTreeMap<i64, String> = models.iter().flatten().map(|(i, v)| (*i, v.clone())).collect();
            assert!(values(&s, &r, 740).into_iter().eq(all), "seed {seed}, round {round}");
            s.commit(r).unwrap();
            check_tree(&s, 740);
        }
        drop(s);
        fs::remove_dir_all(&dir).unwrap();
    }
}

/// Trees of numbers, an index over all of them, and a journal: each
/// transaction writes there what it has added to which number
struct Ledger {
    s: Storage,
}

/// Sets a flag when its thread ends by a panic: the others need not go on
struct Alarm<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Alarm<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

/// What is there, by tree and key; 0 is no row
type Numbers = BTreeMap<(TreeId, i64), i64>;

const NUMBERS: std::ops::Range<TreeId> = 751..756;
/// (this one has no entries: who writes an old number would find out there)
const PLAIN: TreeId = 755;
const ENTRIES: TreeId = 756;
const JOURNAL: TreeId = 757;

impl Ledger {
    fn entry(tree: TreeId, key: i64, v: i64) -> Key {
        vec![Datum::Int8(v), Datum::Int8(tree as i64), Datum::Int8(key)]
    }

    /// Add to a number, with its entry in the index
    fn add(&self, t: &Txn, tree: TreeId, key: i64, by: i64, pad: usize) -> PgResult<()> {
        let old = self.s.get_some(t, tree, &k(key), None)?.map_or(0, |r| r[1].as_i64().unwrap());
        let new = old + by;
        let (mode, row) = match (old, new) {
            (0, 0) => return Ok(()),
            (_, 0) => (WriteMode::Delete, None),
            _ => (if old == 0 { WriteMode::Insert } else { WriteMode::Update }, Some(vec![Datum::Int8(key), Datum::Int8(new), Datum::Text("p".repeat(pad))])),
        };
        // (somebody else was first: as if he had committed since)
        let done = |w: Write| if w == Write::Done { Ok(()) } else { Err(PgError::new("40001", format!("{w:?}"))) };
        done(self.s.write(t, tree, k(key), mode, row)?)?;
        if old != 0 && tree != PLAIN {
            done(self.s.write(t, ENTRIES, Self::entry(tree, key, old), WriteMode::Delete, None)?)?;
        }
        if new != 0 && tree != PLAIN {
            done(self.s.write(t, ENTRIES, Self::entry(tree, key, new), WriteMode::Insert, Some(vec![]))?)?;
        }
        Ok(())
    }

    /// The numbers in a snapshot are what the journal in it says, and so are
    /// the entries of the index
    fn check(&self, t: &Txn) -> usize {
        let mut numbers = Numbers::new();
        for tree in NUMBERS {
            numbers.extend(self.s.scan(t, tree).unwrap().into_iter().map(|(_, r)| ((tree, r[0].as_i64().unwrap()), r[1].as_i64().unwrap())));
        }
        let (mut said, mut n) = (Numbers::new(), 0);
        for (_, r) in self.s.scan(t, JOURNAL).unwrap() {
            n += 1;
            for change in r[0].to_text().unwrap().split_terminator(';') {
                let [tree, key, by] = change.split(' ').map(|x| x.parse::<i64>().unwrap()).collect::<Vec<_>>()[..] else { panic!("{change}") };
                *said.entry((tree as TreeId, key)).or_default() += by;
            }
        }
        said.retain(|_, v| *v != 0);
        assert!(said == numbers, "{n} transactions; wrong: {:?}", said.iter().filter(|(k, v)| numbers.get(*k) != Some(*v)).chain(numbers.iter().filter(|(k, _)| !said.contains_key(*k))).take(5).collect::<Vec<_>>());
        let entries: BTreeSet<(TreeId, i64, i64)> = self.s.scan(t, ENTRIES).unwrap().into_iter().map(|(k, _)| (k[1].as_i64().unwrap() as TreeId, k[2].as_i64().unwrap(), k[0].as_i64().unwrap())).collect();
        assert!(entries.into_iter().eq(numbers.iter().filter(|n| n.0.0 != PLAIN).map(|((t, k), v)| (*t, *k, *v))), "the entries of the index");
        n
    }
}

/// Many sessions write the same rows of several trees, in any order, READ
/// COMMITTED and REPEATABLE READ, with savepoints, waits, deadlocks and
/// rollbacks, while others look, and there are checkpoints, VACUUM FULL and
/// little memory: no update is lost, no transaction is there by half, in no
/// snapshot, nor after a crash
#[test]
fn many_writers_against_their_journal() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    let (waits, deadlocks, newer) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let rounds = std::env::var("STRESS_ROUNDS").ok().and_then(|r| r.parse().ok()).unwrap_or(4u64);
    for round in 0..rounds {
        let dir = tmpdir(&format!("journal{round}"));
        let open = || Ledger { s: Storage::open(Some(&dir), Options { max_pages: 80, sync_commit: false, checkpoint_wal_bytes: 1 << 20 }).unwrap() };
        let mut l = open();
        for t in NUMBERS.chain([ENTRIES, JOURNAL]) {
            setup(&l.s, t);
        }
        let mut committed = 0;
        for part in 0..3u64 {
            let (stop, here) = (AtomicBool::new(false), AtomicUsize::new(0));
            std::thread::scope(|scope| {
                let (l, stop, here) = (&l, &stop, &here);
                let (waits, deadlocks, newer) = (&waits, &deadlocks, &newer);
                let writers: Vec<_> = (0..8u64)
                    .map(|who| {
                        scope.spawn(move || {
                            let _a = Alarm(stop);
                            let mut x = (round * 64 + part * 16 + who + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                            let mut rnd = move |n: u64| {
                                x ^= x << 13;
                                x ^= x >> 7;
                                x ^= x << 17;
                                x % n
                            };
                            'next: for i in 0..200 {
                                let t = l.s.begin_for(who as i32 + 1);
                                // (nobody gives back what a thread that has failed holds)
                                t.lock_timeout.set(20_000);
                                let (follows, mut said) = (rnd(4) != 0, String::new());
                                // (a few rows are wanted by all, most by few)
                                for _ in 0..1 + rnd(6) {
                                    let keys = if rnd(3) == 0 { 5 } else { 2000 };
                                    let (tree, key, by, pad) = (NUMBERS.start + rnd(5) as TreeId, rnd(keys) as i64, rnd(3) as i64 - 1, rnd(300) as usize);
                                    // (now and then, all of it goes: the row, too)
                                    let m = l.s.mark(&t);
                                    let mut tries = 0;
                                    loop {
                                        assert!(!stop.load(Relaxed), "another one has failed");
                                        tries += 1;
                                        assert!(tries < 5000, "{tree} {key} {by}: never done");
                                        let by = if by == 0 { -l.s.get_some(&t, tree, &k(key), None).unwrap().map_or(0, |r| r[1].as_i64().unwrap()) } else { by };
                                        let e = match l.add(&t, tree, key, by, pad) {
                                            Ok(()) => {
                                                if rnd(8) == 0 {
                                                    l.s.rollback_to(&t, m).unwrap();
                                                } else {
                                                    said += &format!("{tree} {key} {by};");
                                                }
                                                break;
                                            }
                                            Err(e) => e,
                                        };
                                        l.s.rollback_to(&t, m).unwrap();
                                        match e.sqlstate.as_ref() {
                                            WAIT_SQLSTATE => {
                                                waits.fetch_add(1, Relaxed);
                                                if let Err(e) = l.s.wait(&t) {
                                                    assert_eq!(e.sqlstate, "40P01", "{e:?}");
                                                    deadlocks.fetch_add(1, Relaxed);
                                                    l.s.abort(t).unwrap();
                                                    continue 'next;
                                                }
                                            }
                                            "40001" if !follows => {
                                                newer.fetch_add(1, Relaxed);
                                                l.s.abort(t).unwrap();
                                                continue 'next;
                                            }
                                            "40001" => {}
                                            _ => panic!("{e:?}"),
                                        }
                                        if follows {
                                            l.s.refresh(&t);
                                        }
                                    }
                                }
                                let id = vec![Datum::Int8((part * 8 + who) as i64), Datum::Int8(i)];
                                assert_eq!(l.s.write(&t, JOURNAL, id, WriteMode::Insert, Some(vec![Datum::Text(said)])).unwrap(), Write::Done);
                                if rnd(10) == 0 {
                                    l.s.abort(t).unwrap();
                                } else {
                                    l.s.commit(t).unwrap();
                                    here.fetch_add(1, Relaxed);
                                }
                            }
                        })
                    })
                    .collect();
                let others = [
                    scope.spawn(move || {
                        let _a = Alarm(stop);
                        let mut n = 0;
                        while !stop.load(Relaxed) {
                            n += 1;
                            if n % 5 == 0 { l.s.compact(&[NUMBERS.start, ENTRIES]).unwrap() } else { l.s.checkpoint().unwrap() }
                        }
                    }),
                    scope.spawn(move || {
                        let _a = Alarm(stop);
                        while !stop.load(Relaxed) {
                            let before = here.load(Relaxed);
                            let t = l.s.begin_for(20);
                            let n = l.check(&t);
                            assert!(n >= committed + before, "{n} transactions, and {committed} + {before} had committed");
                            // the same again, whatever has happened since
                            assert_eq!(l.check(&t), n);
                            l.s.commit(t).unwrap();
                        }
                    }),
                ];
                let done: Vec<_> = writers.into_iter().map(|w| w.join()).collect();
                stop.store(true, Relaxed);
                others.into_iter().for_each(|o| o.join().unwrap());
                done.into_iter().for_each(|d| d.unwrap());
            });
            committed += here.into_inner();
            for crashed in [false, true] {
                if crashed {
                    drop(l);
                    l = open();
                }
                let t = l.s.begin();
                assert_eq!(l.check(&t), committed);
                l.s.commit(t).unwrap();
                for t in NUMBERS.chain([ENTRIES, JOURNAL]) {
                    check_tree(&l.s, t);
                }
                assert_eq!(l.s.stats().undo_records, 0);
            }
        }
        drop(l);
        fs::remove_dir_all(&dir).unwrap();
    }
    let n = [waits, deadlocks, newer].map(|n| n.into_inner());
    assert!(n.iter().all(|n| *n > 0), "waits, deadlocks, newer versions: {n:?}");
    println!("waits, deadlocks, newer versions: {n:?}");
}

/// The entries of a row that was not there are not written, whatever the
/// batch they are in, and nothing after what stops it
#[test]
fn writes_in_batches() {
    let s = mem();
    setup(&s, 760);
    setup(&s, 761);
    fill(&s, 760, 0..10);
    let op = |tree, i, mode, entry, stops| Op { tree, key: k(i), mode, row: (mode != WriteMode::Delete).then(|| row(i, "b")), large: Some(None), unless: None, entry, stops };
    let change = |i| [op(760, i, WriteMode::Update, false, false), op(761, i, WriteMode::Insert, true, false), op(761, i + 100, WriteMode::Insert, true, false)];
    for size in 1..8 {
        let t = s.begin();
        let (mut live, mut out) = (true, vec![]);
        let mut ops: VecDeque<Op> = [3, 50, 7, 51, 9].into_iter().flat_map(change).collect();
        while !ops.is_empty() {
            let n = size.min(ops.len());
            out.extend(s.write_all(&t, &mut live, ops.drain(..n)).unwrap());
        }
        let want: Vec<Outcome> = [true, false, true, false, true].iter().flat_map(|there| if *there { [Write::Done, Write::Done, Write::Done].map(Outcome::Is) } else { [Outcome::Is(Write::NotFound), Outcome::Skipped, Outcome::Skipped] }).collect();
        assert_eq!(out, want, "{size} at a time");
        let entries: Vec<i64> = values(&s, &t, 761).into_iter().map(|v| v.0).collect();
        assert_eq!(entries, [3, 7, 9, 103, 107, 109]);
        // a row that is there already
        let mut live = true;
        let out = s.write_all(&t, &mut live, [op(760, 20, WriteMode::Insert, false, true), op(760, 3, WriteMode::Insert, false, true), op(760, 21, WriteMode::Insert, false, true)]).unwrap();
        assert_eq!(out, [Outcome::Is(Write::Done), Outcome::Is(Write::Duplicate)]);
        // somebody is in the range
        let range = KeyRange { lo: Some((k(100), true)), hi: Some((k(105), true)), ..Default::default() };
        let out = s.write_all(&t, &mut live, [Op { unless: Some(range), ..op(761, 104, WriteMode::Insert, true, true) }]);
        assert_eq!(out.unwrap(), [Outcome::Skipped]);
        live = true;
        let range = KeyRange { lo: Some((k(100), true)), hi: Some((k(105), true)), ..Default::default() };
        let out = s.write_all(&t, &mut live, [Op { unless: Some(range), ..op(761, 104, WriteMode::Insert, true, true) }]);
        assert_eq!(out.unwrap(), [Outcome::Other(k(103), None)]);
        s.abort(t).unwrap();
    }
}

/// synchronous_commit = off: if the power fails, the log may end before the
/// last commits, but it never has one without those before it
#[test]
fn commits_that_do_not_wait() {
    let dir = tmpdir("relaxed");
    let s = Storage::open(Some(&dir), Options::default()).unwrap();
    setup(&s, 780);
    let put = |i: i64, relaxed: bool| {
        let t = s.begin();
        t.relaxed.set(relaxed);
        s.write(&t, 780, k(i), WriteMode::Insert, Some(row(i, "r"))).unwrap();
        s.commit(t).unwrap();
    };
    let synced = || s.share().synced.behind().is_none();
    let file = || fs::read_dir(dir.join("wal")).unwrap().map(|f| f.unwrap().path()).next().unwrap();
    // how many rows there are if the file ends at `end`
    let after = |end: u64| {
        let other = tmpdir("relaxed-after");
        fs::create_dir_all(other.join("wal")).unwrap();
        fs::create_dir_all(other.join("trees")).unwrap();
        for d in ["", "trees"] {
            for f in fs::read_dir(dir.join(d)).unwrap().map(|f| f.unwrap().path()).filter(|f| f.is_file()) {
                fs::copy(&f, other.join(d).join(f.file_name().unwrap())).unwrap();
            }
        }
        let bytes = fs::read(file()).unwrap();
        fs::write(other.join("wal").join(file().file_name().unwrap()), &bytes[..end as usize]).unwrap();
        let o = Storage::open(Some(&other), Options::default()).unwrap();
        let t = o.begin();
        let v: Vec<i64> = values(&o, &t, 780).into_iter().map(|v| v.0).collect();
        drop(t);
        drop(o);
        fs::remove_dir_all(&other).unwrap();
        v
    };
    let end = || wal::valid_end(&file()).unwrap();
    put(0, false);
    assert!(synced());
    let first = end();
    put(1, true);
    put(2, true);
    assert!(!synced());
    // others see it at once
    let r = s.begin();
    assert_eq!(values(&s, &r, 780).len(), 3);
    s.commit(r).unwrap();
    assert_eq!(after(first), [0]);
    for cut in first..end() {
        let v = after(cut);
        assert!(v == [0] || v == [0, 1], "{v:?}");
    }
    assert_eq!(after(end()), [0, 1, 2]);
    s.sync_log().unwrap();
    assert!(synced());
    // one that waits takes those before it along
    put(3, true);
    assert!(!synced());
    put(4, false);
    assert!(synced());
    // to drop a table is never done without the log
    let t = s.begin();
    t.relaxed.set(true);
    s.drop_tree(&t, 780);
    s.commit(t).unwrap();
    assert!(synced());
    drop(s);
    fs::remove_dir_all(&dir).unwrap();
}
