//! Automatic ANALYZE: a port of that part of postmaster/autovacuum.c. A
//! thread looks at the tables every autovacuum_naptime and analyzes those
//! of which many rows have changed since the last time. There is nothing to
//! vacuum in this storage.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::catalog::{Catalog, Row, Table};
use crate::engine::{Database, Session};
use crate::error::PgResult;
use crate::exec::ExecCtx;
use crate::guc;
use crate::interrupt::{Activity, Backend};
use crate::names;
use crate::types::Datum;
use std::sync::{Arc, Weak};
use std::time::Duration;

/// A number among the settings of the server, in its own unit
fn number(name: &str) -> f64 {
    guc::find(name).and_then(|g| g.default_number()).unwrap_or(0.0)
}

fn on(name: &str) -> bool {
    guc::default(name).is_some_and(|v| v == "on")
}

/// AutoVacuumingActive()
pub fn active() -> bool {
    on("autovacuum") && on("track_counts")
}

/// A storage parameter of the table (AutoVacOpts), or the server's
fn parameter(t: &Table, option: &str, setting: &str) -> f64 {
    let own = t.options.iter().find(|o| o.namespace.is_none() && o.name == option).and_then(|o| o.value.as_ref()?.trim().parse::<f64>().ok());
    own.unwrap_or_else(|| number(setting))
}

pub fn enabled(t: &Table) -> bool {
    !t.options.iter().any(|o| o.namespace.is_none() && o.name == "autovacuum_enabled" && o.value.as_deref().and_then(crate::roles::parse_bool) == Some(false))
}

/// Is it one of the tables that are looked at? (partitioned tables have no
/// rows, and temporary ones belong to a session)
fn mine(t: &Table) -> bool {
    !t.partitioned() && !names::is_temp(names::schema_of(&t.name))
}

/// relation_needs_vacanalyze(): should the table be analyzed, and how much
/// it needs that
pub fn needs_analyze(cat: &Catalog, t: &Table, changed: i64) -> (bool, f64) {
    let rows = cat.stats.get(&t.oid).map_or(0.0, |s| s.tuples.max(0.0));
    let base = parameter(t, "autovacuum_analyze_threshold", "autovacuum_analyze_threshold") as f32;
    let scale = parameter(t, "autovacuum_analyze_scale_factor", "autovacuum_analyze_scale_factor") as f32;
    let limit = base + scale * rows;
    let score = changed as f64 / f64::from(limit.max(1.0)) * number("autovacuum_analyze_score_weight");
    (active() && enabled(t) && changed as f32 > limit, score)
}

/// pg_stat_get_autovacuum_scores()
pub fn scores(ctx: &ExecCtx) -> Vec<Row> {
    let Some(db) = ctx.session.seq.as_ref().map(|s| &s.db) else { return vec![] };
    let mut out: Vec<Row> = Vec::new();
    for t in ctx.catalog.tables.values().filter(|t| mine(t)) {
        let changed = db.stats.changed(t.oid);
        let (yes, score) = changed.map_or((false, 0.0), |n| needs_analyze(ctx.catalog, t, n));
        let zero = Datum::Float8(0.0);
        out.push(vec![Datum::Oid(t.oid), Datum::Float8(score), zero.clone(), zero.clone(), zero.clone(), zero, Datum::Float8(score), Datum::Bool(false), Datum::Bool(yes), Datum::Bool(false)]);
    }
    out
}

/// pg_signal_autovacuum_worker lets a role stop these, too
pub fn may_signal(cat: &Catalog, role: u32) -> bool {
    const SIGNAL_AUTOVACUUM_WORKER: u32 = 6392;
    cat.sec.has_privs_of(role, SIGNAL_AUTOVACUUM_WORKER)
}

/// How much work the scan of a table may do before it pauses
/// (vacuum_delay_point())
#[derive(Debug, Clone, Copy, Default)]
pub struct Pace {
    /// milliseconds
    pub delay: f64,
    pub limit: f64,
    pub page: f64,
}

impl Pace {
    /// For ANALYZE by hand: vacuum_cost_delay
    pub fn by_hand(info: &crate::analyze::SessionInfo) -> Pace {
        let n = |name: &str| info.setting(name).and_then(|v| guc::find(name)?.number(&v)).unwrap_or(0.0);
        Pace { delay: n("vacuum_cost_delay"), limit: n("vacuum_cost_limit").max(1.0), page: n("vacuum_cost_page_hit") }
    }

    /// VacuumUpdateCosts(): of the worker, for a table
    fn of(t: &Table) -> Pace {
        let or = |v: f64, other: &str| if v < 0.0 || (other == "vacuum_cost_limit" && v == 0.0) { number(other) } else { v };
        Pace {
            delay: or(parameter(t, "autovacuum_vacuum_cost_delay", "autovacuum_vacuum_cost_delay"), "vacuum_cost_delay"),
            limit: or(parameter(t, "autovacuum_vacuum_cost_limit", "autovacuum_vacuum_cost_limit"), "vacuum_cost_limit").max(1.0),
            page: number("vacuum_cost_page_hit"),
        }
    }

    /// After so many more pages; `balance`: what has not been paid yet
    pub fn pause(&self, pages: i32, balance: &mut f64) -> PgResult<()> {
        *balance += f64::from(pages) * self.page;
        if self.delay > 0.0 && *balance >= self.limit {
            let ms = (self.delay * *balance / self.limit).min(self.delay * 4.0);
            *balance = 0.0;
            let _waits = crate::interrupt::waits("Timeout", "VacuumDelay");
            std::thread::sleep(Duration::from_micros((ms * 1000.0) as u64));
        }
        crate::interrupt::check_for_interrupts()
    }
}

/// StartupProcess of the launcher: it runs until the database is closed
/// (nothing in WebAssembly: there are no threads)
#[cfg(not(target_family = "wasm"))]
pub fn start(db: &Arc<Database>) {
    let db = Arc::downgrade(db);
    let started = std::thread::Builder::new().name("autovacuum launcher".into()).stack_size(crate::stack::SESSION_STACK).spawn(move || launcher(db));
    if let Err(e) = started {
        eprintln!("could not start the autovacuum launcher: {e}");
    }
}

#[cfg(target_family = "wasm")]
pub fn start(_: &Arc<Database>) {}

/// AutoVacLauncherMain()
fn launcher(db: Weak<Database>) {
    // (one that is terminated starts again)
    while active() && !crate::interrupt::shutting_down() && launch(&db) {}
}

/// false: the database is closed
fn launch(db: &Weak<Database>) -> bool {
    let me = Arc::new(Activity::background(crate::interrupt::free_pid(), "autovacuum launcher"));
    me.change(|a| (a.state, a.wait) = ("", Some(("Activity", "AutovacuumMain"))));
    let interrupt = crate::interrupt::Interrupt::default();
    let _backend = Backend::register(&interrupt, me);
    let nap = Duration::from_secs_f64(number("autovacuum_naptime").max(1.0));
    loop {
        // (in steps, so that a closed database is let go)
        let end = std::time::Instant::now() + nap;
        while let Some(left) = end.checked_duration_since(std::time::Instant::now()).filter(|d| !d.is_zero()) {
            std::thread::sleep(left.min(Duration::from_millis(100)));
            if db.strong_count() == 0 {
                return false;
            }
            if interrupt.is_terminated() {
                interrupt.reset();
                return true;
            }
            interrupt.clear();
        }
        let Some(db) = db.upgrade() else { return false };
        if crate::interrupt::shutting_down() {
            return false;
        }
        // a bug here must not end it
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(&db))).is_err() {
            db.storage.abort_lost();
        }
    }
}

/// do_autovacuum(): the tables that need it, the neediest first
fn worker(db: &Arc<Database>) {
    let changed = db.stats.all_changed();
    if changed.is_empty() {
        return;
    }
    let pid = crate::interrupt::free_pid();
    let activity = Arc::new(Activity::background(pid, "autovacuum worker"));
    let mut s = Session::new(db.clone(), "");
    s.info.pid = pid;
    s.info.activity = activity.clone();
    let mut todo: Vec<(f64, u32)> = match s.look(|cat| {
        let needs = |(oid, n): (u32, i64)| {
            let t = cat.table_by_oid(oid).filter(|t| mine(t))?;
            let (yes, score) = needs_analyze(cat, t, n);
            yes.then_some((score, oid))
        };
        changed.into_iter().filter_map(needs).collect()
    }) {
        Ok(v) => v,
        Err(e) => return eprintln!("ERROR:  {}\nCONTEXT:  automatic analyze", e.message),
    };
    if todo.is_empty() {
        return;
    }
    let _ = activity.number.set(s.number());
    let _backend = Backend::register(&s.interrupt, activity);
    todo.sort_by(|a, b| b.0.total_cmp(&a.0));
    for (_, oid) in todo {
        let start = std::time::Instant::now();
        let mut what = String::new();
        match s.auto_analyze(oid, &mut what) {
            Ok(false) => {}
            Ok(true) => {
                // log_autoanalyze_min_duration
                let limit = s.look(|cat| cat.table_by_oid(oid).map(|t| parameter(t, "log_autoanalyze_min_duration", "log_autoanalyze_min_duration"))).ok().flatten().unwrap_or(-1.0);
                let ms = start.elapsed().as_secs_f64() * 1000.0;
                if limit >= 0.0 && ms >= limit {
                    eprintln!("LOG:  automatic analyze of table \"{what}\"\n\telapsed: {:.2} s", ms / 1000.0);
                }
            }
            // somebody else has changed the statistics
            Err(e) if e.sqlstate == crate::storage::WAIT_SQLSTATE || e.sqlstate == crate::error::code::SERIALIZATION_FAILURE => {}
            Err(e) => {
                let m = if e.sqlstate == "57014" { "canceling autovacuum task" } else { &e.message };
                eprintln!("ERROR:  {m}\nCONTEXT:  automatic analyze of table \"{what}\"");
                if s.interrupt.is_terminated() {
                    return;
                }
            }
        }
    }
}

impl Session {
    /// Something about the catalog as it is now
    fn look<T>(&mut self, f: impl FnOnce(&Catalog) -> T) -> PgResult<T> {
        self.in_background(|db, txn, info| Ok(f(&*db.catalog(txn, info)?)))
    }

    /// autovacuum_do_vac_analyze(): false if there was no need any more, or
    /// if somebody has a lock on the table. `what`: its name
    fn auto_analyze(&mut self, oid: u32, what: &mut String) -> PgResult<bool> {
        self.interrupt.clear();
        let activity = self.info.activity.clone();
        let done = self.in_background(|db, txn, info| {
            // VACOPT_SKIP_LOCKED
            if db.storage.lock_table_now(txn, oid, crate::storage::LockMode::ShareUpdateExclusive, true)?.is_none() {
                return Ok(None);
            }
            db.storage.refresh(txn);
            let cat = db.catalog(txn, info)?;
            // table_recheck_autovac()
            let Some(t) = cat.table_by_oid(oid).filter(|t| mine(t)) else { return Ok(None) };
            let changed = db.stats.changed(oid).unwrap_or(0);
            if !needs_analyze(&cat, t, changed).0 {
                return Ok(None);
            }
            let name = format!("{}.{}", names::schema_of(&t.name), names::bare(&t.name));
            *what = format!("{}.{name}", info.database);
            activity.report("active", Some(&format!("autovacuum: ANALYZE {name}")));
            activity.change(|a| a.xact_start = a.query_start);
            let start = std::time::Instant::now();
            let rows = crate::statistics::analyze(&db.storage, txn, &cat, info, t, &[], Pace::of(t))?;
            crate::engine::summarize_new(&db.storage, txn, (&cat, info), t)?;
            Ok(Some((rows, start.elapsed())))
        })?;
        if let Some((rows, took)) = done {
            self.database().stats.ran(oid, crate::stats::Run::AutoAnalyze, took, rows, true);
        }
        Ok(done.is_some())
    }
}
