//! The functions under the system views (system_views.sql) that say what the
//! server and its sessions are doing: portalmem.c, prepare.c, guc_funcs.c,
//! pgstatfuncs.c and others. The views themselves run from PostgreSQL's own
//! definitions (pgcat/sysviews.rs).
//!
//! What this server has nothing of (replication, WAL archiving, shared
//! memory, prepared transactions ...) gives no rows, as in a PostgreSQL that
//! does not use it. What it has but does not count is NULL.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::READ_ALL_STATS;
use crate::analyze::SessionInfo;
use crate::catalog::Row;
use crate::error::PgResult;
use crate::exec::ExecCtx;
use crate::pg_err;
use crate::pgcat::{PgProc, data::PROCS};
use crate::syscat::DATABASE_OID;
use crate::types::{ArrayVal, DataType, Datum, RegKind, RegName};
use std::collections::HashMap;
use std::sync::{LazyLock, OnceLock};

/// The functions that return records, by prosrc
const RECORDS: &[&str] = &[
    "pg_available_extension_versions",
    "pg_available_extensions",
    "pg_config",
    "pg_cursor",
    "pg_event_trigger_ddl_commands",
    "pg_event_trigger_dropped_objects",
    "pg_get_aios",
    "pg_get_backend_memory_contexts",
    "pg_get_dsm_registry_allocations",
    "pg_get_object_address",
    "pg_get_publication_sequences",
    "pg_get_publication_tables_a",
    "pg_get_publication_tables_b",
    "pg_get_replication_slots",
    "pg_get_shmem_allocations",
    "pg_get_shmem_allocations_numa",
    "pg_get_wait_events",
    "pg_hba_file_rules",
    "pg_ident_file_mappings",
    "pg_identify_object",
    "pg_identify_object_as_address",
    "pg_listening_channels",
    "pg_prepared_statement",
    "pg_prepared_xact",
    "pg_show_replication_origin_status",
    "pg_snapshot_xip",
    "pg_stat_get_activity",
    "pg_stat_get_archiver",
    "pg_stat_get_autovacuum_scores",
    "pg_stat_get_backend_idset",
    "pg_stat_get_io",
    "pg_stat_get_lock",
    "pg_stat_get_progress_info",
    "pg_stat_get_recovery",
    "pg_stat_get_recovery_prefetch",
    "pg_stat_get_replication_slot",
    "pg_stat_get_slru",
    "pg_stat_get_subscription",
    "pg_stat_get_subscription_stats",
    "pg_stat_get_wal",
    "pg_stat_get_wal_receiver",
    "pg_stat_get_wal_senders",
    "pg_stats_ext_mcvlist_items",
    "pg_timezone_abbrevs_abbrevs",
    "pg_timezone_abbrevs_zone",
    "pg_timezone_names",
    "show_all_file_settings",
    "show_all_settings",
    "ts_parse_byid",
    "ts_parse_byname",
    "ts_stat1",
    "ts_stat2",
    "ts_token_type_byid",
    "ts_token_type_byname",
    "tsvector_unnest",
];

/// ts_debug(), a function in SQL with a source of its own
const TS_DEBUG: [u32; 2] = [6183, 6184];

/// The same for a function in SQL
pub fn sql_function(oid: u32) -> Option<u32> {
    TS_DEBUG.contains(&oid).then_some(oid)
}

/// Is it one of those? Its pg_proc oid
pub fn record_function(src: &str) -> Option<u32> {
    RECORDS.binary_search(&src).ok()?;
    PROCS.iter().find(|p| p.src == src).map(|p| p.oid)
}

pub fn proc(oid: u32) -> &'static PgProc {
    PROCS.iter().find(|p| p.oid == oid).expect("a built-in function")
}

/// The OUT columns of one of them (proallargtypes, proargmodes,
/// proargnames). None: it returns a single value
pub fn columns(oid: u32) -> Option<&'static [(&'static str, DataType)]> {
    static ALL: LazyLock<HashMap<u32, Vec<(&'static str, DataType)>>> = LazyLock::new(|| {
        let mut m = HashMap::new();
        for l in include_str!("pgcat/rows/pg_proc.tsv").lines() {
            let f: Vec<&'static str> = l.split('\t').collect();
            let Some(oid) = f[0].parse().ok().filter(|o| TS_DEBUG.contains(o) || RECORDS.binary_search(&proc_src(*o)).is_ok()) else { continue };
            // (these arrays have nothing that is quoted)
            let lists: Vec<&'static str> = f.iter().filter(|x| x.starts_with('{')).copied().collect();
            let list = |s: &'static str| s.trim_matches(['{', '}']).split(',').collect::<Vec<_>>();
            let [types, modes, names, ..] = lists[..] else { continue };
            let cols = list(types).into_iter().zip(list(modes)).zip(list(names)).filter(|((_, m), _)| *m == "o").map(|((t, _), n)| (n, column_type(t.parse().unwrap_or(25)))).collect::<Vec<_>>();
            if !cols.is_empty() {
                m.insert(oid, cols);
            }
        }
        m
    });
    ALL.get(&oid).map(Vec::as_slice)
}

fn proc_src(oid: u32) -> &'static str {
    static SRC: LazyLock<HashMap<u32, &'static str>> = LazyLock::new(|| PROCS.iter().map(|p| (p.oid, p.src)).collect());
    SRC.get(&oid).copied().unwrap_or_default()
}

/// xid is shown as a number here, and what has no type here as text
fn column_type(oid: u32) -> DataType {
    match oid {
        28 => DataType::Oid,
        oid => DataType::from_oid(oid).unwrap_or(DataType::Text),
    }
}

fn t(s: impl Into<String>) -> Datum {
    Datum::Text(s.into())
}

fn maybe(s: Option<impl Into<String>>) -> Datum {
    s.map_or(Datum::Null, |s| Datum::Text(s.into()))
}

fn time(us: i64) -> Datum {
    if us == 0 { Datum::Null } else { Datum::TimestampTz(us) }
}

fn regtypes(v: &[u32]) -> Datum {
    ArrayVal::new(v.iter().map(|o| Datum::Reg(*o, RegName::Of(RegKind::Type))).collect(), &DataType::Reg(RegKind::Type))
}

/// The lines of pg_hba.conf as pg_hba_file_rules shows them: the server
/// reads that file
pub static HBA_RULES: OnceLock<Box<dyn Fn() -> Vec<Row> + Send + Sync>> = OnceLock::new();

/// HAS_PGSTAT_PERMISSIONS()
fn may_see(ctx: &ExecCtx, role: u32) -> bool {
    let (sec, me) = (&ctx.catalog.sec, ctx.session.me.role);
    sec.has_privs_of(me, READ_ALL_STATS) || sec.has_privs_of(me, role)
}

/// The rows of a table that never changes
fn fixed(text: &'static str) -> Vec<Row> {
    text.lines().map(|l| l.split('\t').map(|f| if f == "\\N" { Datum::Null } else { t(f) }).collect()).collect()
}

/// The rows of a function that returns records
pub fn rows(oid: u32, args: &[Datum], ctx: &ExecCtx) -> PgResult<Vec<Row>> {
    let p = proc(oid);
    if p.strict && args.iter().any(Datum::is_null) {
        return Ok(vec![]);
    }
    let sess = ctx.session;
    let now = crate::datetime::now_usecs();
    Ok(match p.src {
        "pg_cursor" => {
            let mut v: Vec<Row> = Vec::new();
            for (name, c) in sess.cursors.lock().unwrap_or_else(|e| e.into_inner()).iter() {
                v.push(vec![t(name), t(&*c.text), Datum::Bool(c.hold), Datum::Bool(c.binary), Datum::Bool(c.scroll), Datum::TimestampTz(c.created)]);
            }
            // the client's portal that this query runs in
            if let Some(name) = &sess.portal {
                v.push(vec![t(name), t(&*sess.query), Datum::Bool(false), Datum::Bool(false), Datum::Bool(false), Datum::TimestampTz(crate::datetime::ctx().stmt_start)]);
            }
            v.sort_by_key(|r| r[5].as_i64());
            v
        }
        "pg_prepared_statement" => {
            let all = sess.prepared.lock().unwrap_or_else(|e| e.into_inner());
            let mut v: Vec<_> = all.iter().collect();
            v.sort_by_key(|(n, p)| (p.time, n.as_str()));
            v.into_iter()
                .map(|(name, p)| vec![t(name), t(&*p.text), Datum::TimestampTz(p.time), regtypes(&p.types.iter().map(DataType::oid).collect::<Vec<_>>()), p.result.as_ref().map_or(Datum::Null, |r| regtypes(r)), Datum::Bool(p.from_sql), Datum::Int8(p.generic), Datum::Int8(p.custom)])
                .collect()
        }
        "pg_listening_channels" => ctx.rows.transaction().map_or(vec![], |(s, _)| s.notifications.channels(sess.pid).into_iter().map(|c| vec![t(c)]).collect()),
        "pg_stats_ext_mcvlist_items" => crate::statext::mcv_items(&args[0])?,
        "ts_parse_byid" | "ts_parse_byname" | "ts_stat1" | "ts_stat2" | "ts_token_type_byid" | "ts_token_type_byname" | "tsvector_unnest" => crate::tsearch::rows(p.src, args, ctx)?,
        _ if TS_DEBUG.contains(&oid) => crate::tsearch::rows("ts_debug", args, ctx)?,
        "pg_get_publication_tables_a" => crate::publication::tables(&ctx.catalog, args, None)?,
        "pg_get_publication_tables_b" => crate::publication::tables(&ctx.catalog, &args[..1], args[1].as_oid())?,
        "pg_get_publication_sequences" => crate::publication::sequences(&ctx.catalog, &args[0].to_text().unwrap_or_default())?,
        "pg_event_trigger_ddl_commands" => crate::event_trigger::ddl_commands(&ctx.catalog, sess)?,
        "pg_event_trigger_dropped_objects" => crate::event_trigger::dropped_objects()?,
        "pg_get_object_address" => vec![crate::objectaddress::address(&*crate::large::shown_by(ctx, true, args)?, sess, args)?],
        "pg_identify_object" => vec![crate::objectaddress::identify(&*crate::large::shown_by(ctx, false, args)?, sess, args)?],
        "pg_identify_object_as_address" => vec![crate::objectaddress::as_address(&*crate::large::shown_by(ctx, false, args)?, sess, args)?],
        "pg_snapshot_xip" => crate::adt::basic::snapshot_xip(&args[0]),
        "show_all_settings" => crate::guc::settings(&ctx.catalog.sec, sess),
        "pg_get_wait_events" => fixed(include_str!("pgcat/rows/pg_wait_events.tsv")),
        "pg_available_extensions" => vec![vec![t("plpgsql"), t("1.0"), t("PL/pgSQL procedural language")]],
        "pg_available_extension_versions" => {
            vec![vec![t("plpgsql"), t("1.0"), Datum::Bool(true), Datum::Bool(true), Datum::Bool(false), t("pg_catalog"), Datum::Null, Datum::Null, t("PL/pgSQL procedural language")]]
        }
        "pg_config" => {
            let bin = std::env::current_exe().ok().and_then(|p| Some(p.parent()?.display().to_string()));
            let names = "BINDIR DOCDIR HTMLDIR INCLUDEDIR PKGINCLUDEDIR INCLUDEDIR-SERVER LIBDIR PKGLIBDIR LOCALEDIR MANDIR SHAREDIR SYSCONFDIR PGXS CONFIGURE CC CPPFLAGS CFLAGS CFLAGS_SL LDFLAGS LDFLAGS_EX LDFLAGS_SL LIBS VERSION";
            names
                .split(' ')
                .map(|n| {
                    vec![t(n), match n {
                        "BINDIR" => maybe(bin.as_ref()),
                        "VERSION" => t("PostgreSQL 19.0"),
                        _ => t("not recorded"),
                    }]
                })
                .collect()
        }
        "pg_hba_file_rules" => HBA_RULES.get().map(|f| f()).unwrap_or_default(),
        // the memory of the whole process: it is not divided into contexts
        "pg_get_backend_memory_contexts" => {
            let used = Datum::Int8(crate::memory::used().max(0) as i64);
            let one = Datum::Int8(1);
            vec![vec![t("TopMemoryContext"), Datum::Null, t("AllocSet"), Datum::Int4(1), ArrayVal::new(vec![Datum::Int4(1)], &DataType::Int4), used.clone(), one, Datum::Int8(0), Datum::Int8(0), used]]
        }
        "pg_timezone_names" => crate::datetime::all_zones()
            .into_iter()
            .map(|z| {
                let (off, abbrev, dst) = z.now(now);
                vec![t(z.name()), t(abbrev), interval(off), Datum::Bool(dst)]
            })
            .collect(),
        "pg_timezone_abbrevs_abbrevs" => crate::adt::datetime::zone_abbrevs(now).into_iter().map(|(a, off, dst)| vec![t(a.to_uppercase()), interval(off), Datum::Bool(dst)]).collect(),
        "pg_timezone_abbrevs_zone" => crate::datetime::session_tz().abbrevs().into_iter().map(|(a, off, dst)| vec![t(a), interval(off), Datum::Bool(dst)]).collect(),
        "pg_stat_get_activity" => activity(args, ctx, now),
        // (who waits is known, but not how often)
        "pg_stat_get_lock" => ["relation", "extend", "frozenid", "page", "tuple", "transactionid", "virtualxid", "spectoken", "object", "userlock", "advisory", "applytransaction"].iter().map(|n| vec![t(*n), Datum::Null, Datum::Null, Datum::Null, shared(sess, "lock").0]).collect(),
        "pg_stat_get_autovacuum_scores" => crate::autovacuum::scores(ctx),
        "pg_stat_get_backend_idset" => {
            let mut n: Vec<i32> = crate::interrupt::backends().iter().filter_map(|b| b.number.get().copied()).collect();
            n.sort();
            n.into_iter().map(|n| vec![Datum::Int4(n)]).collect()
        }
        "pg_stat_get_archiver" => vec![vec![Datum::Int8(0), Datum::Null, Datum::Null, Datum::Int8(0), Datum::Null, Datum::Null, shared(sess, "archiver").0]],
        "pg_stat_get_wal" => {
            let (since, [records, bytes, _]) = shared(sess, "wal");
            let n = |v: i64| Datum::Numeric(crate::numeric::Numeric::from_i64(v));
            vec![vec![Datum::Int8(records), Datum::Int8(0), n(bytes), n(0), Datum::Int8(0), since]]
        }
        "pg_stat_get_subscription_stats" => {
            let oid = args[0].as_oid().unwrap_or(0);
            let mut r = vec![Datum::Oid(oid)];
            r.extend(std::iter::repeat_n(Datum::Int8(0), 11));
            r.push(sess.seq.as_ref().and_then(|s| s.db.stats.subscription_reset(oid)).map_or(Datum::Null, time));
            vec![r]
        }
        // (one row without anything in it, which the view leaves out)
        "pg_stat_get_wal_receiver" | "pg_stat_get_recovery" | "pg_stat_get_replication_slot" => {
            vec![vec![Datum::Null; columns(oid).map_or(1, <[_]>::len)]]
        }
        "pg_stat_get_recovery_prefetch" => {
            let zero = Datum::Int8(0);
            let mut r = vec![shared(sess, "recovery_prefetch").0];
            r.extend(std::iter::repeat_n(zero, 6));
            r.extend(std::iter::repeat_n(Datum::Int4(0), 3));
            vec![r]
        }
        _ => vec![],
    })
}

fn interval(seconds: i32) -> Datum {
    Datum::Interval(crate::datetime::Interval { months: 0, days: 0, micros: seconds as i64 * 1_000_000 })
}

fn storage(sess: &SessionInfo) -> Option<crate::storage::Stats> {
    sess.seq.as_ref().map(|s| s.db.storage.stats())
}

/// pg_stat_get_activity()
fn activity(args: &[Datum], ctx: &ExecCtx, _now: i64) -> Vec<Row> {
    use crate::storage::LockTarget;
    let pid = args.first().and_then(Datum::as_i64);
    let store = ctx.session.seq.as_ref().map(|s| s.db.storage.clone());
    let locks = store.as_ref().map(|s| s.list_locks()).unwrap_or_default();
    let mut out = Vec::new();
    for a in crate::interrupt::backends() {
        if pid.is_some_and(|p| p != a.pid as i64) {
            continue;
        }
        let s = a.state();
        let mut r = vec![Datum::Null; 31];
        if a.in_database() {
            r[0] = Datum::Oid(DATABASE_OID);
        }
        r[1] = Datum::Int4(a.pid);
        if a.role != 0 {
            r[2] = Datum::Oid(a.role);
        }
        r[3] = t(&s.application);
        r[15] = s.xid.map_or(Datum::Null, |x| Datum::Oid(x as u32));
        if !may_see(ctx, a.role) {
            r[5] = t("<insufficient privilege>");
            out.push(r);
            continue;
        }
        if !s.state.is_empty() {
            r[4] = t(s.state);
        }
        r[5] = t(&s.query);
        // what it waits for
        let lock = locks.iter().find(|l| l.pid == a.pid && !l.granted);
        let wait = match lock {
            Some(l) => Some(("Lock", if matches!(l.target, LockTarget::Advisory(..)) { "advisory" } else { "relation" })),
            None if a.role != 0 && s.state != "active" => Some(("Client", "ClientRead")),
            None if store.as_ref().is_some_and(|x| !x.blocking_pids(a.pid).is_empty()) => Some(("Lock", "transactionid")),
            None if store.as_ref().is_some_and(|x| !x.safe_snapshot_blockers(a.pid).is_empty()) => Some(("IPC", "SafeSnapshot")),
            None => s.wait,
        };
        (r[6], r[7]) = (maybe(wait.map(|w| w.0)), maybe(wait.map(|w| w.1)));
        r[8] = time(s.xact_start);
        r[9] = time(s.query_start);
        r[10] = time(a.start);
        r[11] = if s.state.is_empty() { Datum::Null } else { time(s.state_change) };
        if let Some(addr) = a.address {
            r[12] = t(addr.ip().to_canonical().to_string());
            r[14] = Datum::Int4(addr.port() as i32);
        }
        r[17] = t(a.kind);
        r[18] = Datum::Bool(false);
        r[25] = Datum::Bool(false);
        r[27] = Datum::Bool(false);
        r[28] = Datum::Bool(false);
        out.push(r);
    }
    out
}

/// Is it one of the functions that return a number or a time, by prosrc?
/// Its name without the prefix
pub fn statistic(src: &str) -> Option<&'static str> {
    let p = PROCS.iter().find(|p| p.src == src && p.src.starts_with("pg_stat_get_") && !p.retset && p.ret != 2249)?;
    (p.args.len() <= 1).then(|| &p.src["pg_stat_get_".len()..])
}

/// Storage's own, since the server started
fn counters(sess: &SessionInfo) -> [i64; 3] {
    storage(sess).map_or([0; 3], |s| s.counters())
}

/// pg_stat_reset_shared()
pub fn reset_shared(sess: &SessionInfo, what: Option<String>) -> PgResult<()> {
    let Some(stats) = sess.seq.as_ref().map(|s| &s.db.stats) else { return Ok(()) };
    let now = counters(sess);
    let kinds: Vec<&'static str> = crate::stats::SHARED.into_iter().filter(|k| what.as_ref().is_none_or(|w| w == k)).collect();
    if kinds.is_empty() {
        return Err(crate::error::PgError::new(crate::error::code::INVALID_PARAMETER_VALUE, format!("unrecognized reset target: \"{}\"", what.unwrap_or_default()))
            .with_hint("Target must be \"archiver\", \"bgwriter\", \"checkpointer\", \"io\", \"lock\", \"recovery_prefetch\", \"slru\", or \"wal\"."));
    }
    kinds.into_iter().for_each(|k| stats.reset_shared(k, now));
    Ok(())
}

/// Since when one of the shared kinds counts, and its counters since then
fn shared(sess: &SessionInfo, kind: &str) -> (Datum, [i64; 3]) {
    let (at, then) = sess.seq.as_ref().map_or((0, [0; 3]), |s| s.db.stats.since(kind));
    let now = counters(sess);
    (time(at), std::array::from_fn(|i| now[i] - then[i]))
}

/// pg_stat_have_stats()
pub fn have_statistics(ctx: &ExecCtx, args: &[Datum]) -> PgResult<bool> {
    let kind = args[0].to_text().unwrap_or_default().to_lowercase();
    let (db, oid) = (args[1].as_oid().unwrap_or(0), args[2].as_i64().unwrap_or(0) as u32);
    Ok(match kind.as_str() {
        "archiver" | "bgwriter" | "checkpointer" | "io" | "lock" | "slru" | "wal" => true,
        "database" => (db == DATABASE_OID || db == 0) && oid == 0,
        "relation" | "function" => db == DATABASE_OID && crate::stats::exists(ctx.catalog, oid) && ctx.session.seq.as_ref().is_some_and(|s| s.db.stats.has(&kind, oid)),
        "replslot" | "subscription" | "backend" => false,
        _ => return pg_err!(crate::error::code::INVALID_PARAMETER_VALUE, "invalid statistics kind: \"{}\"", args[0].to_text().unwrap_or_default()),
    })
}

/// The value of one of them
pub fn statistic_value(what: &str, args: &[Datum], ctx: &ExecCtx) -> PgResult<Datum> {
    let sess = ctx.session;
    // of a session, by its number
    if let Some(w) = what.strip_prefix("backend_") {
        let n = args.first().and_then(Datum::as_i64).unwrap_or(-1);
        let found = crate::interrupt::backends().into_iter().find(|b| b.number.get().is_some_and(|x| i64::from(*x) == n));
        if w == "pid" {
            return Ok(found.map_or(Datum::Null, |a| Datum::Int4(a.pid)));
        }
        let Some(a) = found else {
            return Ok(if w == "activity" { t("<backend information not available>") } else { Datum::Null });
        };
        let Some(r) = activity(&[Datum::Int4(a.pid)], ctx, 0).pop() else { return Ok(Datum::Null) };
        let at = match w {
            "userid" => 2,
            "dbid" => 0,
            "activity" => 5,
            "wait_event_type" => 6,
            "wait_event" => 7,
            "xact_start" => 8,
            "activity_start" => 9,
            "start" => 10,
            "client_addr" => 12,
            "client_port" => 14,
            _ => return pg_err!(crate::error::code::FEATURE_NOT_SUPPORTED, "function pg_stat_get_{what}() is not implemented yet"),
        };
        return Ok(r[at].clone());
    }
    if let Some(w) = what.strip_prefix("checkpointer_") {
        let (since, [_, _, checkpoints]) = shared(sess, "checkpointer");
        return Ok(match w {
            // all of them are for the size of the WAL, or asked for
            "num_requested" | "num_performed" => Datum::Int8(checkpoints),
            "stat_reset_time" => since,
            "write_time" | "sync_time" | "buffers_written" => Datum::Null,
            _ => Datum::Int8(0),
        });
    }
    match what {
        // there is no background writer, and no buffers
        "bgwriter_buf_written_clean" | "bgwriter_maxwritten_clean" => return Ok(Datum::Int8(0)),
        "bgwriter_stat_reset_time" => return Ok(shared(sess, "bgwriter").0),
        "buf_alloc" => return Ok(Datum::Null),
        "snapshot_timestamp" => return Ok(Datum::Null),
        _ => {}
    }
    let oid = args.first().and_then(Datum::as_oid).unwrap_or(0);
    let Some(db) = sess.seq.as_ref().map(|s| &s.db) else { return Ok(Datum::Null) };
    let pending = sess.counted.lock().unwrap_or_else(|e| e.into_inner());
    match crate::stats::value(&db.stats, &pending, ctx.catalog, what, oid) {
        Some(d) => Ok(d),
        None => pg_err!(crate::error::code::FEATURE_NOT_SUPPORTED, "function pg_stat_get_{what}() is not implemented yet"),
    }
}

/// A record of one of these functions
pub fn record(oid: u32, mut r: Row) -> Datum {
    static DESCS: LazyLock<std::sync::Mutex<HashMap<u32, crate::types::RowDesc>>> = LazyLock::new(Default::default);
    let desc = DESCS.lock().unwrap_or_else(|e| e.into_inner()).entry(oid).or_insert_with(|| std::sync::Arc::new(columns(oid).unwrap_or_default().iter().map(|c| (c.0.to_string(), c.1.clone())).collect())).clone();
    r.resize(desc.len(), Datum::Null);
    crate::types::RecordVal::datum(r, desc)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_are_there() {
        assert!(RECORDS.is_sorted());
        for src in RECORDS {
            let oid = record_function(src).unwrap_or_else(|| panic!("{src}"));
            assert!(columns(oid).is_some() || matches!(*src, "pg_get_publication_sequences" | "pg_listening_channels" | "pg_snapshot_xip" | "pg_stat_get_backend_idset"), "{src}");
        }
        assert_eq!(columns(2084).map(<[_]>::len), Some(17));
        assert_eq!(columns(2022).map(<[_]>::len), Some(31));
    }
}
