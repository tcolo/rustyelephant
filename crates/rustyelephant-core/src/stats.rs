//! The cumulative statistics (utils/activity/pgstat*.c, pgstatfuncs.c): what
//! was read from and done to each table, index and function. A statement
//! counts on its own thread; the session adds that to its transaction's
//! counts, and the transaction's go to the server's when it ends. They are
//! kept in memory only: they start at zero with the server.

use crate::catalog::Catalog;
use crate::datetime::now_usecs;
use crate::types::Datum;
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// PgStat_TableCounts, for a table or an index
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Counts {
    pub scans: i64,
    pub returned: i64,
    pub fetched: i64,
    pub inserted: i64,
    pub updated: i64,
    pub deleted: i64,
    pub truncated: bool,
    /// what the transaction has done to the number of rows, and how many it
    /// has changed, without what it has undone
    live: i64,
    changed: i64,
}

/// PgStat_FunctionCounts
#[derive(Debug, Default, Clone, Copy)]
pub struct Calls {
    pub calls: i64,
    pub total: Duration,
    pub own: Duration,
}

/// What a statement or a transaction has counted so far
#[derive(Debug, Default)]
pub struct Pending {
    pub rels: HashMap<u32, Counts>,
    pub funcs: HashMap<u32, Calls>,
    pub temp_files: i64,
    pub temp_bytes: i64,
}

/// A table's `live` and `changed` at a savepoint
pub type Kept = HashMap<u32, (i64, i64)>;

thread_local! {
    static HERE: RefCell<Pending> = RefCell::default();
    /// the time spent in the functions that the running one has called
    static INNER: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

/// Count something about a relation
pub fn count(rel: u32, f: impl FnOnce(&mut Counts)) {
    if rel != 0 {
        HERE.with_borrow_mut(|h| f(h.rels.entry(rel).or_default()));
    }
}

/// A temporary file is gone
pub fn temp_file(bytes: u64) {
    HERE.with_borrow_mut(|h| {
        h.temp_files += 1;
        h.temp_bytes += bytes as i64;
    });
}

/// A scan of a table from start to end, or of an index, that read so many
/// rows
pub fn scanned(rel: u32, rows: usize) {
    count(rel, |c| {
        c.scans += 1;
        c.returned += rows as i64;
    });
}

/// Rows of a table that were found by an index
pub fn by_index(index: u32, rows: usize) {
    count(index, |c| {
        c.scans += 1;
        c.returned += rows as i64;
        c.fetched += rows as i64;
    });
}

/// pgstat_init_function_usage(): a function's call, until it is dropped
pub struct InFunction(u32, std::time::Instant, Duration);

impl InFunction {
    pub fn new(oid: u32) -> InFunction {
        InFunction(oid, std::time::Instant::now(), INNER.replace(Duration::ZERO))
    }
}

impl Drop for InFunction {
    fn drop(&mut self) {
        let all = self.1.elapsed();
        let own = all.saturating_sub(INNER.get());
        INNER.set(self.2 + all);
        HERE.with_borrow_mut(|h| {
            let c = h.funcs.entry(self.0).or_default();
            c.calls += 1;
            c.total += all;
            c.own += own;
        });
    }
}

impl Pending {
    /// Take over what the running thread has counted
    pub fn take_statement(&mut self) {
        let here = HERE.take();
        for (k, c) in here.rels {
            let t = self.rels.entry(k).or_default();
            if c.truncated {
                (t.live, t.changed) = (0, 0);
            }
            t.live += c.inserted - c.deleted;
            t.changed += c.inserted + c.updated + c.deleted;
            t.scans += c.scans;
            t.returned += c.returned;
            t.fetched += c.fetched;
            t.inserted += c.inserted;
            t.updated += c.updated;
            t.deleted += c.deleted;
            t.truncated |= c.truncated;
        }
        self.temp_files += here.temp_files;
        self.temp_bytes += here.temp_bytes;
        for (k, c) in here.funcs {
            let t = self.funcs.entry(k).or_default();
            t.calls += c.calls;
            t.total += c.total;
            t.own += c.own;
        }
    }
}

impl Pending {
    pub fn keep(&self) -> Kept {
        self.rels.iter().map(|(k, c)| (*k, (c.live, c.changed))).collect()
    }

    /// ROLLBACK TO: the rows are as they were
    pub fn undo_to(&mut self, kept: &Kept) {
        for (k, c) in &mut self.rels {
            (c.live, c.changed) = kept.get(k).copied().unwrap_or_default();
        }
    }
}

/// PgStat_StatTabEntry
#[derive(Debug, Default, Clone)]
struct Rel {
    counts: Counts,
    /// since the last ANALYZE, or the server's start
    live: i64,
    dead: i64,
    /// `live` counts all rows
    known: bool,
    changed: i64,
    inserted: i64,
    last_scan: i64,
    vacuum: Runs,
    analyze: Runs,
    auto_analyze: Runs,
    reset: i64,
}

/// What has been run on a table
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Run {
    Vacuum,
    Analyze,
    AutoAnalyze,
}

#[derive(Debug, Default, Clone)]
struct Runs {
    count: i64,
    last: i64,
    time: Duration,
}

/// PgStat_StatDBEntry, as far as something here counts it
#[derive(Debug, Default, Clone)]
pub struct Db {
    pub commits: i64,
    pub rollbacks: i64,
    pub returned: i64,
    pub fetched: i64,
    pub inserted: i64,
    pub updated: i64,
    pub deleted: i64,
    pub deadlocks: i64,
    pub temp_files: i64,
    pub temp_bytes: i64,
    pub sessions: i64,
    pub killed: i64,
    pub session_time: Duration,
    pub active_time: Duration,
    pub idle_in_transaction: Duration,
    pub reset: i64,
}

#[derive(Debug, Default)]
struct All {
    /// when the counts of one kind, which are not kept here, started again,
    /// and what they were then
    since: HashMap<&'static str, (i64, [i64; 3])>,
    /// the size at which dropped relations are looked for again
    full: usize,
    rels: HashMap<u32, Rel>,
    funcs: HashMap<u32, (Calls, i64)>,
    db: Db,
}

/// The server's counts
#[derive(Debug, Default)]
pub struct Stats(Mutex<All>);

impl Stats {
    fn all(&self) -> std::sync::MutexGuard<'_, All> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn db(&self, f: impl FnOnce(&mut Db)) {
        f(&mut self.all().db);
    }

    /// pgstat_report_stat(): a transaction is over (`None`: the session's
    /// counts so far, outside of any)
    pub fn flush(&self, p: &mut Pending, committed: Option<bool>) {
        let mut a = self.all();
        match committed {
            Some(true) => a.db.commits += 1,
            Some(false) => a.db.rollbacks += 1,
            None => {}
        }
        let now = if p.rels.values().any(|c| c.scans > 0) { now_usecs() } else { 0 };
        for (oid, c) in p.rels.drain() {
            let a = &mut *a;
            let r = a.rels.entry(oid).or_default();
            r.counts.scans += c.scans;
            r.counts.returned += c.returned;
            r.counts.fetched += c.fetched;
            r.counts.inserted += c.inserted;
            r.counts.updated += c.updated;
            r.counts.deleted += c.deleted;
            if c.scans > 0 {
                r.last_scan = now;
            }
            if committed != Some(false) {
                if c.truncated {
                    (r.live, r.dead, r.inserted, r.known) = (0, 0, 0, true);
                }
                // (old versions go with the undo log: none stay in the table)
                r.live += c.live;
                r.changed += c.changed;
            }
            r.inserted += c.inserted;
            a.db.returned += c.returned;
            a.db.fetched += c.fetched;
            a.db.inserted += c.inserted;
            a.db.updated += c.updated;
            a.db.deleted += c.deleted;
        }
        a.db.temp_files += std::mem::take(&mut p.temp_files);
        a.db.temp_bytes += std::mem::take(&mut p.temp_bytes);
        for (oid, c) in p.funcs.drain() {
            let f = &mut a.funcs.entry(oid).or_default().0;
            f.calls += c.calls;
            f.total += c.total;
            f.own += c.own;
        }
    }

    /// How many rows have changed since the last ANALYZE. None: nothing is
    /// known of the table
    pub fn changed(&self, rel: u32) -> Option<i64> {
        self.all().rels.get(&rel).map(|r| r.changed)
    }

    /// The same for all relations where some have
    pub fn all_changed(&self) -> Vec<(u32, i64)> {
        self.all().rels.iter().filter(|r| r.1.changed > 0).map(|(k, r)| (*k, r.changed)).collect()
    }

    /// pgstat_report_vacuum(), pgstat_report_analyze(). `whole`: not only
    /// some of the columns
    pub fn ran(&self, rel: u32, run: Run, took: Duration, live: Option<i64>, whole: bool) {
        let mut a = self.all();
        let r = a.rels.entry(rel).or_default();
        let runs = match run {
            Run::Vacuum => &mut r.vacuum,
            Run::Analyze => &mut r.analyze,
            Run::AutoAnalyze => &mut r.auto_analyze,
        };
        runs.count += 1;
        runs.last = now_usecs();
        runs.time += took;
        if let Some(n) = live {
            (r.live, r.known) = (n, true);
        }
        match run {
            Run::Vacuum => r.inserted = 0,
            _ if whole => r.changed = 0,
            _ => {}
        }
    }

    /// Something was dropped
    pub fn forget(&self, there: impl Fn(u32) -> bool) {
        let mut a = self.all();
        a.rels.retain(|k, _| there(*k));
        a.funcs.retain(|k, _| there(*k));
        a.full = a.rels.len() + a.funcs.len();
    }

    pub fn reset(&self) {
        let mut a = self.all();
        a.rels.clear();
        a.funcs.clear();
        a.db = Db { reset: now_usecs(), ..Db::default() };
    }

    pub fn reset_relation(&self, oid: u32) {
        let mut a = self.all();
        a.rels.insert(oid, Rel { reset: now_usecs(), ..Rel::default() });
        a.db.reset = now_usecs();
    }

    pub fn reset_function(&self, oid: u32) {
        let mut a = self.all();
        a.funcs.insert(oid, (Calls::default(), now_usecs()));
        a.db.reset = now_usecs();
    }
}

/// The kinds that pg_stat_reset_shared() can reset
pub const SHARED: [&str; 8] = ["archiver", "bgwriter", "checkpointer", "io", "lock", "recovery_prefetch", "slru", "wal"];

static STARTED: std::sync::LazyLock<i64> = std::sync::LazyLock::new(now_usecs);

impl Stats {
    pub fn reset_shared(&self, kind: &'static str, now: [i64; 3]) {
        self.all().since.insert(kind, (now_usecs(), now));
    }

    /// Since when a kind counts, and what the counters were at that time
    pub fn since(&self, kind: &str) -> (i64, [i64; 3]) {
        self.all().since.get(kind).copied().unwrap_or((*STARTED, [0; 3]))
    }

    /// Is there an entry?
    pub fn has(&self, kind: &str, oid: u32) -> bool {
        let a = self.all();
        if kind == "function" { a.funcs.contains_key(&oid) } else { a.rels.contains_key(&oid) }
    }

    /// Have so many entries come that some may be of what is gone?
    pub fn crowded(&self) -> bool {
        let mut a = self.all();
        let n = a.rels.len() + a.funcs.len();
        let yes = n > a.full + 1000;
        if yes {
            a.full = n;
        }
        yes
    }
}

/// Is the relation or function still there?
pub fn exists(cat: &Catalog, oid: u32) -> bool {
    cat.table_by_oid(oid).is_some() || cat.functions.contains_key(&oid) || crate::syscat::by_oid(oid).is_some() || cat.sequences.values().any(|s| s.oid == oid) || crate::syscat::is_index(cat, oid)
}

/// What is NULL when it has not happened
fn when(t: i64) -> Datum {
    if t == 0 { Datum::Null } else { Datum::TimestampTz(t) }
}

fn ms(d: Duration) -> Datum {
    Datum::Float8(d.as_micros() as f64 / 1000.0)
}

/// pg_stat_get_xact_*(oid)
fn of_transaction(p: &Pending, what: &str, oid: u32) -> Option<Datum> {
    if let Some(f) = what.strip_prefix("function_") {
        let c = p.funcs.get(&oid);
        return Some(match f {
            "calls" => c.map_or(Datum::Null, |c| Datum::Int8(c.calls)),
            "total_time" => c.map_or(Datum::Null, |c| ms(c.total)),
            _ => c.map_or(Datum::Null, |c| ms(c.own)),
        });
    }
    let c = p.rels.get(&oid).copied().unwrap_or_default();
    Some(Datum::Int8(counter(&c, what)?))
}

fn counter(c: &Counts, what: &str) -> Option<i64> {
    Some(match what {
        "numscans" => c.scans,
        "tuples_returned" => c.returned,
        "tuples_fetched" => c.fetched,
        "tuples_inserted" => c.inserted,
        "tuples_updated" => c.updated,
        "tuples_deleted" => c.deleted,
        // every update is in place: a row keeps its entries in the indexes
        // whose columns did not change
        "tuples_hot_updated" => c.updated,
        "tuples_newpage_updated" => 0,
        _ => return None,
    })
}

/// pg_stat_get_*(), by prosrc without that prefix
pub fn value(s: &Stats, p: &Pending, cat: &Catalog, what: &str, oid: u32) -> Option<Datum> {
    let oid = if what.starts_with("db_") || exists(cat, oid) { oid } else { 0 };
    if let Some(w) = what.strip_prefix("xact_") {
        return of_transaction(p, w, oid);
    }
    let a = s.all();
    if let Some(w) = what.strip_prefix("db_") {
        // (the row without a database is for shared relations: nothing
        // counts them apart)
        let none = Db::default();
        let d = if oid == crate::syscat::DATABASE_OID { &a.db } else { &none };
        return Some(match w {
            "xact_commit" => Datum::Int8(d.commits),
            "xact_rollback" => Datum::Int8(d.rollbacks),
            "tuples_returned" => Datum::Int8(d.returned),
            "tuples_fetched" => Datum::Int8(d.fetched),
            "tuples_inserted" => Datum::Int8(d.inserted),
            "tuples_updated" => Datum::Int8(d.updated),
            "tuples_deleted" => Datum::Int8(d.deleted),
            "deadlocks" => Datum::Int8(d.deadlocks),
            "temp_files" => Datum::Int8(d.temp_files),
            "temp_bytes" => Datum::Int8(d.temp_bytes),
            "sessions" => Datum::Int8(d.sessions),
            "sessions_killed" => Datum::Int8(d.killed),
            "session_time" => ms(d.session_time),
            "active_time" => ms(d.active_time),
            "idle_in_transaction_time" => ms(d.idle_in_transaction),
            "stat_reset_time" => when(d.reset),
            "numbackends" => Datum::Int4(if oid == crate::syscat::DATABASE_OID { crate::interrupt::backends().iter().filter(|a| a.in_database()).count() as i32 } else { 0 }),
            // there is no cache of blocks whose hits could be counted
            "blocks_fetched" | "blocks_hit" | "blk_read_time" | "blk_write_time" => Datum::Null,
            "checksum_last_failure" => Datum::Null,
            "sessions_abandoned" | "sessions_fatal" => Datum::Null,
            // (no recovery conflicts and no parallel workers)
            _ => Datum::Int8(0),
        });
    }
    if let Some(w) = what.strip_prefix("function_") {
        let f = a.funcs.get(&oid);
        return Some(match (w, f) {
            ("calls", Some(f)) if f.0.calls > 0 || f.1 != 0 => Datum::Int8(f.0.calls),
            ("total_time", Some(f)) => ms(f.0.total),
            ("self_time", Some(f)) => ms(f.0.own),
            ("stat_reset_time", Some(f)) => when(f.1),
            _ => Datum::Null,
        });
    }
    let none = Rel::default();
    let r = a.rels.get(&oid).unwrap_or(&none);
    if let Some(n) = counter(&r.counts, what) {
        return Some(Datum::Int8(n));
    }
    Some(match what {
        "live_tuples" => {
            let before = if r.known { 0 } else { cat.stats.get(&oid).map_or(0, |s| s.tuples.max(0.0) as i64) };
            Datum::Int8((before + r.live).max(0))
        }
        "dead_tuples" => Datum::Int8(r.dead),
        "mod_since_analyze" => Datum::Int8(r.changed),
        "ins_since_vacuum" => Datum::Int8(r.inserted),
        "lastscan" => when(r.last_scan),
        "stat_reset_time" => when(r.reset),
        "last_vacuum_time" => when(r.vacuum.last),
        "vacuum_count" => Datum::Int8(r.vacuum.count),
        "total_vacuum_time" => ms(r.vacuum.time),
        "last_analyze_time" => when(r.analyze.last),
        "analyze_count" => Datum::Int8(r.analyze.count),
        "total_analyze_time" => ms(r.analyze.time),
        "last_autoanalyze_time" => when(r.auto_analyze.last),
        "autoanalyze_count" => Datum::Int8(r.auto_analyze.count),
        "total_autoanalyze_time" => ms(r.auto_analyze.time),
        // there is nothing to vacuum
        "last_autovacuum_time" => Datum::Null,
        "autovacuum_count" => Datum::Int8(0),
        "total_autovacuum_time" => ms(Duration::ZERO),
        "blocks_fetched" | "blocks_hit" => Datum::Null,
        _ => return None,
    })
}
