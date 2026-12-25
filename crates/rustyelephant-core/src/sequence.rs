//! Sequences: commands/sequence.c (init_params(), nextval_internal(),
//! SetSequence(), ResetSequence(), currval(), lastval(), OWNED BY) and the
//! sequences of serial and identity columns (parse_utilcmd.c's
//! generateSerialSequence(), tablecmds.c's ATExecAddIdentity() and
//! friends).
//!
//! A sequence that a column owns (serial, identity, or OWNED BY) is part
//! of the owning table's stored definition, so renames, column drops and
//! DROP TABLE carry it along; any other sequence is a catalog row of its
//! own. Either way its state (last_value, log_cnt, is_called) lives in the
//! storage's sequence map, changed outside transactions and WAL-logged at
//! once, like the sequence relation's single tuple.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use crate::names;
use crate::analyze::SessionInfo;
use crate::ast::{AlterSeqAction, Expr, Literal, Loc, SeqOpt, SeqOption, TypeName};
use crate::catalog::{Catalog, OwnedSeq, SeqParams, Sequence, Table};
use crate::engine::ExecResult;
use crate::pg_err;
use crate::storage::Txn;
use crate::error::{code, PgError, PgResult};
use crate::storage::{SeqVal, Storage, WriteMode, CATALOG_TREE};
use crate::types::{DataType, Datum};

/// how many values nextval() logs ahead (sequence.c)
const SEQ_LOG_VALS: i64 = 32;

fn errpos(e: PgError, at: Loc) -> PgError {
    crate::analyze::errpos(e, at.get())
}

/// format_type_be() of a sequence type
pub fn type_name(ty: &DataType) -> &'static str {
    match ty {
        DataType::Int2 => "smallint",
        DataType::Int4 => "integer",
        _ => "bigint",
    }
}

/// defGetInt64(): an ICONST, or an FCONST read as bigint
fn def_int64(s: &str) -> PgResult<i64> {
    s.parse::<i64>().map_err(|_| {
        let digits = s.strip_prefix('-').unwrap_or(s);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("value \"{s}\" is out of range for type bigint"))
        } else {
            PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type bigint: \"{s}\""))
        }
    })
}

/// What init_params() reports besides the parameters
#[derive(Debug, Default)]
pub struct Init {
    /// the sequence's data must be rewritten (any option but OWNED BY)
    pub need_rewrite: bool,
    /// log_cnt starts over
    pub reset_state: bool,
    pub owned_by: Option<Vec<String>>,
    /// SEQUENCE NAME (identity columns only)
    pub seq_name: Option<Vec<String>>,
}

/// init_params(): apply the options of CREATE/ALTER SEQUENCE (or of an
/// identity column) to `p`; with `is_init`, unspecified options get their
/// defaults. `col_type` is the AS option generateSerialSequence() puts in
/// front of the user's options for a column's sequence.
#[allow(clippy::too_many_arguments)]
pub fn init_params(
    opts: &[SeqOption],
    for_identity: bool,
    is_init: bool,
    col_type: Option<&DataType>,
    p: &mut SeqParams,
    last_value: &mut i64,
    is_called: &mut bool,
) -> PgResult<Init> {
    let mut out = Init::default();
    let mut as_type: Option<Result<&TypeName, &DataType>> = col_type.map(Err);
    let (mut start, mut restart, mut increment, mut max, mut min, mut cache, mut cycle) = (None, None, None, None, None, None, None);
    let conflict = |o: &SeqOption| Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), o.loc));
    for o in opts {
        match &o.kind {
            SeqOpt::As(t) => {
                if as_type.is_some() {
                    return conflict(o);
                }
                as_type = Some(Ok(t));
                out.need_rewrite = true;
            }
            SeqOpt::Increment(v) => {
                if increment.is_some() {
                    return conflict(o);
                }
                increment = Some(v);
                out.need_rewrite = true;
            }
            SeqOpt::Start(v) => {
                if start.is_some() {
                    return conflict(o);
                }
                start = Some(v);
                out.need_rewrite = true;
            }
            SeqOpt::Restart(v) => {
                if restart.is_some() {
                    return conflict(o);
                }
                restart = Some(v);
                out.need_rewrite = true;
            }
            SeqOpt::MaxValue(v) => {
                if max.is_some() {
                    return conflict(o);
                }
                max = Some(v);
                out.need_rewrite = true;
            }
            SeqOpt::MinValue(v) => {
                if min.is_some() {
                    return conflict(o);
                }
                min = Some(v);
                out.need_rewrite = true;
            }
            SeqOpt::Cache(v) => {
                if cache.is_some() {
                    return conflict(o);
                }
                cache = Some(v);
                out.need_rewrite = true;
            }
            SeqOpt::Cycle(b) => {
                if cycle.is_some() {
                    return conflict(o);
                }
                cycle = Some(*b);
                out.need_rewrite = true;
            }
            SeqOpt::OwnedBy(names) => {
                if out.owned_by.is_some() {
                    return conflict(o);
                }
                out.owned_by = Some(names.clone());
            }
            SeqOpt::SequenceName(names) if for_identity => {
                if out.seq_name.is_some() {
                    return conflict(o);
                }
                out.seq_name = Some(names.clone());
            }
            SeqOpt::SequenceName(_) => {
                return Err(errpos(PgError::new(code::SYNTAX_ERROR, "invalid sequence option SEQUENCE NAME"), o.loc));
            }
            SeqOpt::Logged => return pg_err!(code::INTERNAL_ERROR, "option \"logged\" not recognized"),
            SeqOpt::Unlogged => return pg_err!(code::INTERNAL_ERROR, "option \"unlogged\" not recognized"),
        }
    }
    if is_init {
        out.reset_state = true;
    }

    // AS type
    let mut reset_max = false;
    let mut reset_min = false;
    if let Some(t) = as_type {
        let ty = match t {
            Ok(tn) => tn.resolve().map_err(|e| errpos(e, tn.loc))?,
            Err(ty) => ty.clone(),
        };
        if !matches!(ty, DataType::Int2 | DataType::Int4 | DataType::Int8) {
            return pg_err!(
                code::INVALID_PARAMETER_VALUE,
                "{}",
                if for_identity { "identity column type must be smallint, integer, or bigint" } else { "sequence type must be smallint, integer, or bigint" }
            );
        }
        if !is_init {
            // limits that were the old type's follow the new type
            let (lo, hi) = type_range(&p.ty);
            reset_max = p.max == hi;
            reset_min = p.min == lo;
        }
        p.ty = ty;
    } else if is_init {
        p.ty = DataType::Int8;
    }

    // INCREMENT BY
    if let Some(v) = increment {
        p.increment = def_int64(v)?;
        if p.increment == 0 {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "INCREMENT must not be zero");
        }
        out.reset_state = true;
    } else if is_init {
        p.increment = 1;
    }

    // CYCLE
    if let Some(b) = cycle {
        p.cycle = b;
        out.reset_state = true;
    } else if is_init {
        p.cycle = false;
    }

    let (lo, hi) = type_range(&p.ty);
    // MAXVALUE (NO MAXVALUE: the type's)
    if let Some(Some(v)) = max {
        p.max = def_int64(v)?;
        out.reset_state = true;
    } else if is_init || max.is_some() || reset_max {
        p.max = if p.increment > 0 || reset_max { hi } else { -1 };
        out.reset_state = true;
    }
    if p.max < lo || p.max > hi {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "MAXVALUE ({}) is out of range for sequence data type {}", p.max, type_name(&p.ty));
    }

    // MINVALUE
    if let Some(Some(v)) = min {
        p.min = def_int64(v)?;
        out.reset_state = true;
    } else if is_init || min.is_some() || reset_min {
        p.min = if p.increment < 0 || reset_min { lo } else { 1 };
        out.reset_state = true;
    }
    if p.min < lo || p.min > hi {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "MINVALUE ({}) is out of range for sequence data type {}", p.min, type_name(&p.ty));
    }
    if p.min >= p.max {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "MINVALUE ({}) must be less than MAXVALUE ({})", p.min, p.max);
    }

    // START WITH
    if let Some(v) = start {
        p.start = def_int64(v)?;
    } else if is_init {
        p.start = if p.increment > 0 { p.min } else { p.max };
    }
    if p.start < p.min {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "START value ({}) cannot be less than MINVALUE ({})", p.start, p.min);
    }
    if p.start > p.max {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "START value ({}) cannot be greater than MAXVALUE ({})", p.start, p.max);
    }

    // RESTART [WITH]
    if let Some(v) = restart {
        *last_value = match v {
            Some(v) => def_int64(v)?,
            None => p.start,
        };
        *is_called = false;
        out.reset_state = true;
    } else if is_init {
        *last_value = p.start;
        *is_called = false;
    }
    if *last_value < p.min {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "RESTART value ({}) cannot be less than MINVALUE ({})", *last_value, p.min);
    }
    if *last_value > p.max {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "RESTART value ({}) cannot be greater than MAXVALUE ({})", *last_value, p.max);
    }

    // CACHE
    if let Some(v) = cache {
        p.cache = def_int64(v)?;
        if p.cache <= 0 {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "CACHE ({}) must be greater than zero", p.cache);
        }
        out.reset_state = true;
    } else if is_init {
        p.cache = 1;
    }
    Ok(out)
}

fn type_range(ty: &DataType) -> (i64, i64) {
    match ty {
        DataType::Int2 => (i16::MIN as i64, i16::MAX as i64),
        DataType::Int4 => (i32::MIN as i64, i32::MAX as i64),
        _ => (i64::MIN, i64::MAX),
    }
}

/// The parameters as stored in a definition (every option written out)
pub fn params_sql(p: &SeqParams) -> String {
    format!(
        "AS {} INCREMENT {} MINVALUE {} MAXVALUE {} START {} CACHE {} {}",
        type_name(&p.ty),
        p.increment,
        p.min,
        p.max,
        p.start,
        p.cache,
        if p.cycle { "CYCLE" } else { "NO CYCLE" }
    )
}

/// Parameters from stored options
pub fn params_from(opts: &[SeqOption]) -> PgResult<SeqParams> {
    let mut p = SeqParams::ascending(DataType::Int8);
    let (mut lv, mut called) = (0, false);
    init_params(opts, false, true, None, &mut p, &mut lv, &mut called)?;
    Ok(p)
}

fn quote_ident(s: &str) -> String {
    names::stored(s)
}

/// The catalog row of a sequence that no column owns
pub fn create_sql(name: &str, p: &SeqParams, comment: Option<&str>) -> String {
    let mut s = format!("CREATE SEQUENCE {} {}", quote_ident(name), params_sql(p));
    if let Some(c) = comment {
        s.push_str(&format!(" COMMENT {}", quote_literal(c)));
    }
    s
}

pub fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

// ----------------------------------------------------------------------
// The sequence's data
// ----------------------------------------------------------------------

/// The state a sequence has before anything was logged for it
fn initial(storage: &Storage, s: &Sequence) -> SeqVal {
    if s.legacy {
        // an older version's serial counter: the last value handed out
        let v = storage.seq_value(s.key.0, s.key.1);
        if v != 0 {
            return SeqVal { last: v, log_cnt: 0, called: true };
        }
    }
    SeqVal { last: s.params.start, log_cnt: 0, called: false }
}

/// read_seq_tuple()
pub fn read_state(storage: &Storage, s: &Sequence) -> SeqVal {
    storage.seq_get(s.key.0, s.key.1).unwrap_or_else(|| initial(storage, s))
}

pub fn write_state(storage: &Storage, s: &Sequence, v: SeqVal) {
    let _ = storage.seq_update(s.key.0, s.key.1, |_| Ok((v, ())));
}

/// nextval_internal() without the session's cache (CACHE values are
/// handed out one at a time here, logged as PostgreSQL logs them)
fn nextval_internal(storage: &Storage, s: &Sequence) -> PgResult<i64> {
    let init = initial(storage, s);
    let p = &s.params;
    storage.seq_update(s.key.0, s.key.1, |cur| {
        let seq = cur.unwrap_or(init);
        let (incby, maxv, minv, cache, cycle) = (p.increment, p.max, p.min, p.cache, p.cycle);
        let mut last = seq.last;
        let mut next = seq.last;
        let mut result = seq.last;
        let mut fetch = cache;
        let mut log = seq.log_cnt;
        let mut rescnt = 0;
        if !seq.called {
            // return last_value if not is_called
            rescnt += 1;
            fetch -= 1;
        }
        if log < fetch || !seq.called {
            fetch += SEQ_LOG_VALS;
            log = fetch;
        }
        while fetch > 0 {
            if incby > 0 {
                if (maxv >= 0 && next > maxv - incby) || (maxv < 0 && next + incby > maxv) {
                    if rescnt > 0 {
                        break;
                    }
                    if !cycle {
                        return pg_err!(code::SEQUENCE_GENERATOR_LIMIT_EXCEEDED, "nextval: reached maximum value of sequence \"{}\" ({maxv})", s.name);
                    }
                    next = minv;
                } else {
                    next += incby;
                }
            } else if (minv < 0 && next < minv - incby) || (minv >= 0 && next + incby < minv) {
                if rescnt > 0 {
                    break;
                }
                if !cycle {
                    return pg_err!(code::SEQUENCE_GENERATOR_LIMIT_EXCEEDED, "nextval: reached minimum value of sequence \"{}\" ({minv})", s.name);
                }
                next = maxv;
            } else {
                next += incby;
            }
            fetch -= 1;
            if rescnt < cache {
                log -= 1;
                rescnt += 1;
                last = next;
                if rescnt == 1 {
                    result = next;
                }
            }
        }
        log -= fetch;
        Ok((SeqVal { last, log_cnt: log, called: true }, result))
    })
}

/// ResetSequence(): back to the start value (TRUNCATE ... RESTART IDENTITY)
pub fn reset(storage: &Storage, s: &Sequence) {
    write_state(storage, s, SeqVal { last: s.params.start, log_cnt: 0, called: false });
}

// ----------------------------------------------------------------------
// The session's view: currval() and lastval()
// ----------------------------------------------------------------------

/// The session's SeqTable hash and last_used_seq
pub struct SeqSession {
    pub db: Arc<crate::engine::Database>,
    state: Mutex<SessState>,
}

#[derive(Default)]
struct SessState {
    /// last value nextval() returned (or setval() set) per sequence oid
    last: HashMap<u32, i64>,
    last_used: Option<u32>,
}

impl std::fmt::Debug for SeqSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SeqSession")
    }
}

impl SeqSession {
    pub fn new(db: Arc<crate::engine::Database>) -> Self {
        SeqSession { db, state: Mutex::new(SessState::default()) }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, SessState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn session(info: &SessionInfo) -> PgResult<&SeqSession> {
    info.seq.as_deref().ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, "sequences are not available in this context"))
}

/// PreventCommandIfReadOnly(), but for a temporary sequence
fn not_read_only(info: &SessionInfo, s: &Sequence, what: &str) -> PgResult<()> {
    if !names::in_temp(&s.name) && info.settings.get("transaction_read_only").is_some_and(|v| v == "on") {
        return pg_err!("25006", "cannot execute {what} in a read-only transaction");
    }
    Ok(())
}

/// Has the role one of these privileges?
pub fn allowed(cat: &Catalog, info: &SessionInfo, s: &Sequence, mode: crate::acl::AclMode) -> PgResult<()> {
    use crate::acl::{CLASS_REL, Kind, denied};
    if cat.sec.allows(Kind::Sequence, CLASS_REL, s.oid, info.me.role, mode) { Ok(()) } else { Err(denied(Kind::Sequence, names::bare(&s.name))) }
}

/// nextval()
pub fn nextval(info: &SessionInfo, s: &Sequence) -> PgResult<i64> {
    not_read_only(info, s, "nextval()")?;
    let ss = session(info)?;
    let v = nextval_internal(&ss.db.storage, s)?;
    let mut st = ss.lock();
    st.last.insert(s.oid, v);
    st.last_used = Some(s.oid);
    Ok(v)
}

/// currval_oid()
pub fn currval(info: &SessionInfo, s: &Sequence) -> PgResult<i64> {
    let ss = session(info)?;
    match ss.lock().last.get(&s.oid) {
        Some(v) => Ok(*v),
        None => pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "currval of sequence \"{}\" is not yet defined in this session", s.name),
    }
}

/// lastval()
pub fn lastval(info: &SessionInfo, cat: &Catalog) -> PgResult<i64> {
    let ss = session(info)?;
    let st = ss.lock();
    let undefined = || PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "lastval is not yet defined in this session");
    let oid = st.last_used.ok_or_else(undefined)?;
    // someone may have dropped the sequence since the last nextval()
    if cat.sequence_by_oid(oid).is_none() {
        return Err(undefined());
    }
    let v = st.last.get(&oid).copied().ok_or_else(undefined)?;
    allowed(cat, info, cat.sequence_by_oid(oid).expect("just seen"), crate::acl::USAGE | crate::acl::SELECT)?;
    Ok(v)
}

/// SetSequence(): setval(seq, value[, is_called])
pub fn setval(info: &SessionInfo, s: &Sequence, next: i64, called: bool) -> PgResult<i64> {
    not_read_only(info, s, "setval()")?;
    let ss = session(info)?;
    if next < s.params.min || next > s.params.max {
        return pg_err!(
            code::NUMERIC_VALUE_OUT_OF_RANGE,
            "setval: value {next} is out of bounds for sequence \"{}\" ({}..{})",
            s.name,
            s.params.min,
            s.params.max
        );
    }
    if called {
        ss.lock().last.insert(s.oid, next);
    }
    write_state(&ss.db.storage, s, SeqVal { last: next, log_cnt: 0, called });
    Ok(next)
}

/// The sequence behind a regclass argument
pub fn by_oid<'c>(cat: &'c Catalog, oid: u32) -> PgResult<&'c Sequence> {
    if let Some(s) = cat.sequence_by_oid(oid) {
        return Ok(s);
    }
    if let Some(t) = cat.tables.values().find(|t| t.oid == oid) {
        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a sequence", t.name);
    }
    pg_err!(code::WRONG_OBJECT_TYPE, "\"{oid}\" is not a sequence")
}

// ----------------------------------------------------------------------
// Sequences of columns
// ----------------------------------------------------------------------

/// ChooseRelationName(): name1_name2_label, then label1, label2, ...
pub fn choose_relation_name(cat: &Catalog, name1: &str, name2: &str, label: &str, more: &[String]) -> String {
    let mut pass = 0;
    let make = |label: &str| names::beside(name1, &crate::engine::make_object_name(names::bare(name1), Some(name2), label));
    let mut name = make(label);
    while relation_taken(cat, &name) || more.contains(&name) {
        pass += 1;
        name = make(&format!("{label}{pass}"));
    }
    name
}

/// A relation (table, index, sequence) of this name exists
pub fn relation_taken(cat: &Catalog, name: &str) -> bool {
    cat.tables.contains_key(name) || cat.sequences.contains_key(name) || cat.views.contains_key(name)
        || cat.tables.values().any(|t| {
            names::schema_of(&t.name) == names::schema_of(name) && (t.indexes.iter().any(|i| i.name == names::bare(name)) || t.unique.iter().any(|u| !u.primary && u.name == names::bare(name)))
        })
}

/// generateSerialSequence(): the sequence of a new serial or identity
/// column, not yet given an oid. `taken`: names chosen for other columns
/// of the same statement.
pub fn column_sequence(cat: &Catalog, table: &str, col: &str, ty: &DataType, identity: bool, opts: &[SeqOption], taken: &[String]) -> PgResult<OwnedSeq> {
    let mut p = SeqParams::ascending(DataType::Int8);
    let (mut lv, mut called) = (0, false);
    let init = init_params(opts, identity, true, Some(ty), &mut p, &mut lv, &mut called)?;
    // an OWNED BY among the options is replaced by the column's own
    // ownership (process_owned_by() for the identity sequence)
    let name = match init.seq_name {
        Some(parts) => {
            let n = unqualify(&parts)?;
            // (a name alone is one beside the table)
            let n = if parts.len() == 1 && names::explicit(&n).is_none() { names::beside(table, &n) } else { n };
            if names::schema_of(&n) != names::schema_of(table) {
                return pg_err!("0A000", "sequence must be in same schema as table it is linked to");
            }
            if relation_taken(cat, &n) || taken.contains(&n) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{n}\" already exists");
            }
            n
        }
        None => choose_relation_name(cat, table, col, "seq", taken),
    };
    Ok(OwnedSeq { name, oid: None, params: p, comment: None })
}

/// makeRangeVarFromNameList(), to a key
fn unqualify(parts: &[String]) -> PgResult<String> {
    match parts {
        [n] => Ok(n.clone()),
        [s, n] => Ok(names::key(s, n)),
        _ => pg_err!(code::SYNTAX_ERROR, "improper relation name (too many dotted names): {}", parts.join(".")),
    }
}

/// Give the new sequences of `t` their oids and starting state
pub fn create_column_sequences(storage: &Storage, t: &mut Table) {
    for ci in 0..t.columns.len() {
        let Some(s) = t.columns[ci].seq.as_mut() else { continue };
        if s.oid.is_some() {
            continue;
        }
        s.oid = Some(storage.alloc_oid());
        let seq = Sequence::owned(t, ci).unwrap();
        reset(storage, &seq);
    }
}

/// Move the sequences that an older version kept under (table, column)
/// to oids of their own, before the table's columns can move
pub fn migrate_legacy(storage: &Storage, t: &mut Table) {
    for ci in 0..t.columns.len() {
        let Some(old) = Sequence::owned(t, ci).filter(|s| s.legacy) else { continue };
        let v = read_state(storage, &old);
        let oid = storage.alloc_oid();
        t.columns[ci].seq.as_mut().unwrap().oid = Some(oid);
        let new = Sequence::owned(t, ci).unwrap();
        write_state(storage, &new, v);
    }
}

/// A nextval('name') default of the column that owns sequence `seq`:
/// the column becomes serial-like (its default follows the sequence)
pub fn default_is_nextval_of(e: &Expr, seq: &str) -> bool {
    nextval_target(e).is_some_and(|n| n == seq)
}

/// The sequence named by nextval('name') / nextval('name'::regclass)
pub fn nextval_target(e: &Expr) -> Option<String> {
    let Expr::Func { name, args, .. } = e else { return None };
    if name != "nextval" && name != "pg_catalog.nextval" || args.len() != 1 {
        return None;
    }
    let lit = match &args[0] {
        Expr::Literal(Literal::String(s), _) => s,
        Expr::Cast { expr, type_name, .. } if type_name.name == "regclass" => match &**expr {
            Expr::Literal(Literal::String(s), _) => s,
            _ => return None,
        },
        _ => return None,
    };
    Some(names::settle(&names::from_text(lit).ok()?).to_string())
}

/// The sequences a default expression calls nextval() of
pub fn default_sequences(e: &Expr, out: &mut Vec<String>) {
    if let Some(n) = nextval_target(e) {
        out.push(n);
        return;
    }
    let mut e = e.clone();
    e.for_each_child_mut(&mut |c| default_sequences(c, out));
}

/// The columns whose defaults depend on sequence `name` (for DROP)
pub(crate) fn dependent_defaults(cat: &Catalog, name: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for t in cat.tables.values() {
        for (ci, c) in t.columns.iter().enumerate() {
            let owns = c.seq.as_ref().is_some_and(|s| s.name == name);
            let mut used = Vec::new();
            if let Some(d) = &c.default {
                default_sequences(d, &mut used);
            }
            if (c.serial && owns) || used.iter().any(|u| u == name) {
                out.push((t.name.clone(), ci));
            }
        }
    }
    out
}

// ----------------------------------------------------------------------
// DDL
// ----------------------------------------------------------------------

/// Tables changed by one statement, written at the end
struct Changed<'c> {
    cat: &'c Catalog,
    tables: BTreeMap<String, Table>,
}

impl<'c> Changed<'c> {
    fn new(cat: &'c Catalog) -> Self {
        Changed { cat, tables: BTreeMap::new() }
    }
    fn table(&mut self, storage: &Storage, name: &str) -> &mut Table {
        let cat = self.cat;
        self.tables.entry(name.to_string()).or_insert_with(|| {
            let mut t = cat.tables[name].clone();
            migrate_legacy(storage, &mut t);
            t
        })
    }
    fn write(self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        for t in self.tables.values() {
            storage.mark_ddl(txn, t.oid)?;
            crate::engine::write_table_def(storage, txn, t)?;
        }
        Ok(())
    }
}

fn delete_row(storage: &Storage, txn: &Txn, name: &str) -> PgResult<()> {
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(name.to_string())], WriteMode::Delete, None)?;
    Ok(())
}

/// DefineSequence()
pub fn create_sequence(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, if_not_exists: bool, opts: &[SeqOption]) -> PgResult<ExecResult> {
    if if_not_exists && relation_taken(cat, name) {
        return Ok(ExecResult::command("CREATE SEQUENCE").with_notice(format!("relation \"{name}\" already exists, skipping")));
    }
    let mut p = SeqParams::ascending(DataType::Int8);
    let (mut lv, mut called) = (0, false);
    let init = init_params(opts, false, true, None, &mut p, &mut lv, &mut called)?;
    if relation_taken(cat, name) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{name}\" already exists");
    }
    if names::bare(name).len() > 63 {
        return pg_err!(code::SYNTAX_ERROR, "identifier too long");
    }
    let oid = storage.alloc_oid();
    crate::engine::catalog_insert(storage, txn, name, oid, &create_sql(name, &p, None), "sequence")?;
    let seq = Sequence { name: name.to_string(), oid, params: p.clone(), key: (oid, 0), legacy: false, owner: None, comment: None };
    write_state(storage, &seq, SeqVal { last: lv, log_cnt: 0, called: false });
    if let Some(owned_by) = init.owned_by {
        let mut ch = Changed::new(cat);
        let mut standalone = true;
        process_owned_by(storage, &mut ch, &seq, &owned_by, &mut standalone)?;
        if !standalone {
            delete_row(storage, txn, name)?;
        }
        ch.write(storage, txn)?;
    }
    Ok(ExecResult::command("CREATE SEQUENCE"))
}

/// The sequence `name`, or the errors of RangeVarGetRelid() and
/// friends for something else
fn lookup<'c>(cat: &'c Catalog, name: &str) -> PgResult<Option<&'c Sequence>> {
    if let Some(s) = cat.sequences.get(name) {
        return Ok(Some(s));
    }
    if cat.tables.contains_key(name) {
        return pg_err!(code::WRONG_OBJECT_TYPE, "\"{name}\" is not a sequence");
    }
    Ok(None)
}

/// AlterSequence() and ALTER SEQUENCE ... RENAME / OWNER TO
pub fn alter_sequence(storage: &Storage, txn: &Txn, cat: &Catalog, _info: &SessionInfo, name: &str, if_exists: bool, action: &AlterSeqAction) -> PgResult<ExecResult> {
    let Some(seq) = lookup(cat, name)? else {
        if if_exists {
            return Ok(ExecResult::command("ALTER SEQUENCE").with_notice(format!("relation \"{name}\" does not exist, skipping")));
        }
        return Err(cat.missing(name));
    };
    match action {
        AlterSeqAction::Schema(s) => crate::schema::move_relation(storage, txn, cat, &seq.name, s).map(|()| ExecResult::command("ALTER SEQUENCE")),
        AlterSeqAction::Rename(to) => {
            crate::schema::rename_relation(storage, txn, cat, &seq.name, to)?;
            Ok(ExecResult::command("ALTER SEQUENCE"))
        }
        AlterSeqAction::OwnerTo(_) => {
            Ok(ExecResult::command("ALTER SEQUENCE"))
        }
        AlterSeqAction::Options(opts) => {
            alter_options(storage, txn, cat, seq, opts, false)?;
            Ok(ExecResult::command("ALTER SEQUENCE"))
        }
    }
}

/// The options part of AlterSequence(); also ALTER TABLE ... ALTER COLUMN
/// SET / RESTART on an identity column (`for_identity`)
fn alter_options(storage: &Storage, txn: &Txn, cat: &Catalog, seq: &Sequence, opts: &[SeqOption], for_identity: bool) -> PgResult<()> {
    let state = read_state(storage, seq);
    let mut p = seq.params.clone();
    let (mut lv, mut called) = (state.last, state.called);
    let init = init_params(opts, for_identity, false, None, &mut p, &mut lv, &mut called)?;
    let mut ch = Changed::new(cat);
    let mut seq = seq.clone();
    if p != seq.params {
        seq.params = p.clone();
        match &seq.owner {
            Some(o) => {
                let t = ch.table(storage, &o.table);
                t.columns[o.column].seq.as_mut().unwrap().params = p;
                seq = Sequence::owned(t, o.column).unwrap();
            }
            None => {
                delete_row(storage, txn, &seq.name)?;
                crate::engine::catalog_insert(storage, txn, &seq.name, seq.oid, &create_sql(&seq.name, &seq.params, seq.comment.as_deref()), "sequence")?;
            }
        }
    }
    if init.need_rewrite {
        let log_cnt = if init.reset_state { 0 } else { state.log_cnt };
        write_state(storage, &seq, SeqVal { last: lv, log_cnt, called });
    }
    if let Some(owned_by) = init.owned_by {
        let mut standalone = seq.owner.is_none();
        let was = standalone;
        process_owned_by(storage, &mut ch, &seq, &owned_by, &mut standalone)?;
        if was && !standalone {
            delete_row(storage, txn, &seq.name)?;
        } else if !was && standalone {
            crate::engine::catalog_insert(storage, txn, &seq.name, seq.oid, &create_sql(&seq.name, &seq.params, seq.comment.as_deref()), "sequence")?;
        }
    }
    ch.write(storage, txn)
}

/// process_owned_by(): move the sequence to its new owner (or out of its
/// owner's definition, for OWNED BY NONE). `standalone` tells whether the
/// sequence is (and ends up) a catalog row of its own.
fn process_owned_by(storage: &Storage, ch: &mut Changed, seq: &Sequence, owned_by: &[String], standalone: &mut bool) -> PgResult<()> {
    let target = if owned_by.len() == 1 {
        if owned_by[0] != "none" {
            return Err(PgError::new(code::SYNTAX_ERROR, "invalid OWNED BY option").with_hint("Specify OWNED BY table.column or OWNED BY NONE."));
        }
        None
    } else {
        let rel = unqualify(&owned_by[..owned_by.len() - 1])?;
        let att = &owned_by[owned_by.len() - 1];
        let cat = ch.cat;
        if cat.sequences.contains_key(&rel) {
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("sequence cannot be owned by relation \"{rel}\"")).with_detail("This operation is not supported for sequences."));
        }
        if !cat.tables.contains_key(&rel) {
            if relation_taken(cat, &rel) {
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("sequence cannot be owned by relation \"{rel}\"")).with_detail("This operation is not supported for indexes."));
            }
            return Err(cat.missing(&rel));
        }
        if names::schema_of(&rel) != names::schema_of(&seq.name) {
            return pg_err!("55000", "sequence must be in same schema as table it is linked to");
        }
        let ci = ch.table(storage, &rel).column_index(att).ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{att}\" of relation \"{rel}\" does not exist")))?;
        Some((rel, ci))
    };
    if let Some(o) = seq.owner.as_ref().filter(|o| o.identity) {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot change ownership of identity sequence")
            .with_detail(format!("Sequence \"{}\" is linked to table \"{}\".", seq.name, o.table)));
    }
    let def = OwnedSeq { name: seq.name.clone(), oid: Some(seq.oid), params: seq.params.clone(), comment: seq.comment.clone() };
    // detach from the current owner
    if let Some(o) = &seq.owner {
        if target.as_ref().is_some_and(|(t, c)| *t == o.table && *c == o.column) {
            return Ok(());
        }
        let t = ch.table(storage, &o.table);
        let c = &mut t.columns[o.column];
        c.seq = None;
        if c.serial {
            // the default stays, naming the sequence
            c.serial = false;
            c.default = Some(nextval_expr(&seq.name));
        }
    }
    match target {
        None => *standalone = true,
        Some((rel, ci)) => {
            let t = ch.table(storage, &rel);
            let c = &mut t.columns[ci];
            if c.seq.is_some() {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "column \"{}\" of relation \"{rel}\" already owns a sequence; a column owning more than one sequence is not implemented yet", c.name);
            }
            c.seq = Some(def);
            if c.default.as_ref().is_some_and(|d| default_is_nextval_of(d, &seq.name)) {
                c.serial = true;
                c.default = None;
            }
            *standalone = false;
        }
    }
    Ok(())
}

/// nextval('name'::regclass)
pub fn nextval_expr(seq: &str) -> Expr {
    let lit = Expr::Literal(Literal::String(names::full(seq)), Loc::NONE);
    let arg = Expr::Cast { expr: Box::new(lit), type_name: TypeName { name: "regclass".into(), typmod: None, scale: None, loc: Loc::NONE }, loc: Loc::NONE };
    Expr::Func { name: "nextval".into(), args: vec![arg], star: false, distinct: false, filter: None, order_by: vec![], sql_syntax: false, within: false, loc: Loc::NONE }
}

/// COMMENT ON SEQUENCE
pub fn set_comment(storage: &Storage, txn: &Txn, cat: &Catalog, seq: &Sequence, text: Option<String>) -> PgResult<()> {
    let mut ch = Changed::new(cat);
    match &seq.owner {
        Some(o) => ch.table(storage, &o.table).columns[o.column].seq.as_mut().unwrap().comment = text,
        None => {
            delete_row(storage, txn, &seq.name)?;
            crate::engine::catalog_insert(storage, txn, &seq.name, seq.oid, &create_sql(&seq.name, &seq.params, text.as_deref()), "sequence")?;
        }
    }
    ch.write(storage, txn)
}

/// The row of a sequence that no column owns, under another name
pub fn move_row(storage: &Storage, txn: &Txn, seq: &Sequence, to: &str) -> PgResult<()> {
    delete_row(storage, txn, &seq.name)?;
    crate::engine::catalog_insert(storage, txn, to, seq.oid, &create_sql(to, &seq.params, seq.comment.as_deref()), "sequence")
}

/// RemoveRelations() for DROP SEQUENCE
pub fn drop_sequences(storage: &Storage, txn: &Txn, cat: &Catalog, names: &[String], if_exists: bool, cascade: bool) -> PgResult<ExecResult> {
    let mut notices = Vec::new();
    let mut found: Vec<&Sequence> = Vec::new();
    for n in names {
        match cat.sequences.get(n) {
            Some(s) => found.push(s),
            None if cat.tables.contains_key(n) || cat.views.contains_key(n) => {
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{n}\" is not a sequence")).with_hint(crate::engine::drop_hint(cat, n)));
            }
            None if if_exists => notices.push(("NOTICE", crate::engine::skipping(cat, "sequence", n))),
            None => return pg_err!(code::UNDEFINED_TABLE, "sequence \"{n}\" does not exist"),
        }
    }
    // an identity column's sequence goes only with the column
    for s in &found {
        if let Some(o) = s.owner.as_ref().filter(|o| o.identity) {
            let col = &cat.tables[&o.table].columns[o.column].name;
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop sequence {} because column {col} of table {} requires it", names::shown(&s.name), names::shown(&o.table)))
                .with_hint(format!("You can drop column {col} of table {} instead.", names::shown(&o.table))));
        }
    }
    let mut deps: Vec<(String, usize, String)> = Vec::new();
    for s in &found {
        for (t, ci) in dependent_defaults(cat, &s.name) {
            deps.push((t, ci, s.name.clone()));
        }
    }
    let describe = |(t, ci, _): &(String, usize, String)| format!("default value for column {} of table {}", cat.tables[t].columns[*ci].name, names::shown(t));
    if !deps.is_empty() {
        if !cascade {
            let msg = if found.len() == 1 {
                format!("cannot drop sequence {} because other objects depend on it", names::shown(&found[0].name))
            } else {
                "cannot drop desired object(s) because other objects depend on them".to_string()
            };
            let lines: Vec<String> = deps.iter().map(|d| format!("{} depends on sequence {}", describe(d), names::shown(&d.2))).collect();
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, msg).with_detail(lines.join("\n")).with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        notices.push(("NOTICE", crate::engine::cascade_notice(&deps.iter().map(describe).collect::<Vec<_>>())));
    }
    let mut ch = Changed::new(cat);
    for (t, ci, _) in &deps {
        let c = &mut ch.table(storage, t).columns[*ci];
        c.default = None;
        c.serial = false;
    }
    for s in &found {
        match &s.owner {
            Some(o) => ch.table(storage, &o.table).columns[o.column].seq = None,
            None => delete_row(storage, txn, &s.name)?,
        }
    }
    ch.write(storage, txn)?;
    let mut r = ExecResult::command("DROP SEQUENCE");
    r.notices = notices;
    Ok(r)
}

// ----------------------------------------------------------------------
// Identity columns (ALTER TABLE ... ALTER COLUMN)
// ----------------------------------------------------------------------

fn not_identity(t: &Table, ci: usize) -> PgError {
    PgError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("column \"{}\" of relation \"{}\" is not an identity column", t.columns[ci].name, t.name))
}

/// ATExecAddIdentity(); the sequence gets its oid when the table is
/// written (create_column_sequences)
pub fn add_identity(cat: &Catalog, t: &mut Table, ci: usize, always: bool, opts: &[SeqOption]) -> PgResult<()> {
    let c = &t.columns[ci];
    // the sequence is set up first (transformAlterTableStmt)
    let seq = column_sequence(cat, &t.name, &c.name, &c.ty, true, opts, &[])?;
    if !c.not_null {
        return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "column \"{}\" of relation \"{}\" must be declared NOT NULL before identity can be added", c.name, t.name);
    }
    if c.inh.not_valid {
        return Err(crate::inherit::not_valid(t, c));
    }
    if c.identity.is_some() {
        return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "column \"{}\" of relation \"{}\" is already an identity column", c.name, t.name);
    }
    if c.serial || c.default.is_some() {
        return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "column \"{}\" of relation \"{}\" already has a default value", c.name, t.name);
    }
    if c.seq.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "column \"{}\" of relation \"{}\" already owns a sequence; a column owning more than one sequence is not implemented yet", c.name, t.name);
    }
    let c = &mut t.columns[ci];
    c.identity = Some(if always { 'a' } else { 'd' });
    c.seq = Some(seq);
    Ok(())
}

/// ATExecSetIdentity() and the sequence options of ALTER COLUMN SET /
/// RESTART (AlterSequence() with for_identity)
pub fn set_identity(storage: &Storage, t: &mut Table, ci: usize, always: Option<bool>, opts: &[SeqOption]) -> PgResult<()> {
    if t.columns[ci].identity.is_none() {
        return Err(not_identity(t, ci));
    }
    if !opts.is_empty() {
        let seq = Sequence::owned(t, ci).unwrap();
        let state = read_state(storage, &seq);
        let mut p = seq.params.clone();
        let (mut lv, mut called) = (state.last, state.called);
        let init = init_params(opts, true, false, None, &mut p, &mut lv, &mut called)?;
        if let Some(n) = init.seq_name {
            let _ = n;
            return pg_err!(code::SYNTAX_ERROR, "invalid sequence option SEQUENCE NAME");
        }
        t.columns[ci].seq.as_mut().unwrap().params = p;
        if init.need_rewrite {
            let seq = Sequence::owned(t, ci).unwrap();
            let log_cnt = if init.reset_state { 0 } else { state.log_cnt };
            write_state(storage, &seq, SeqVal { last: lv, log_cnt, called });
        }
    }
    if let Some(a) = always {
        t.columns[ci].identity = Some(if a { 'a' } else { 'd' });
    }
    Ok(())
}

/// ATExecDropIdentity(): Ok(false) for IF EXISTS on a column without one
pub fn drop_identity(t: &mut Table, ci: usize, if_exists: bool) -> PgResult<bool> {
    if t.columns[ci].identity.is_none() {
        if if_exists {
            return Ok(false);
        }
        return Err(not_identity(t, ci));
    }
    let c = &mut t.columns[ci];
    c.identity = None;
    c.seq = None;
    Ok(true)
}

/// ALTER TABLE on a sequence: RENAME TO
pub fn alter_table_on_sequence(storage: &Storage, txn: &Txn, cat: &Catalog, seq: &Sequence, actions: &[crate::ast::AlterAction]) -> PgResult<ExecResult> {
    match actions {
        [crate::ast::AlterAction::RenameTable { to }] => {
            crate::schema::rename_relation(storage, txn, cat, &seq.name, to)?;
            Ok(ExecResult::command("ALTER TABLE"))
        }
        [crate::ast::AlterAction::OwnerTo { .. }] => Ok(ExecResult::command("ALTER TABLE")),
        _ => pg_err!(code::WRONG_OBJECT_TYPE, "\"{}\" is not a table", seq.name),
    }
}

/// TRUNCATE ... RESTART IDENTITY: the sequences the tables' columns own
pub fn restart_owned(storage: &Storage, t: &Table) {
    for ci in 0..t.columns.len() {
        if let Some(s) = Sequence::owned(t, ci) {
            reset(storage, &s);
        }
    }
}

/// The pg_sequences / SELECT * FROM seq view of the data
pub fn data_row(storage: &Storage, s: &Sequence) -> Vec<Datum> {
    let v = read_state(storage, s);
    vec![Datum::Int8(v.last), Datum::Int8(v.log_cnt), Datum::Bool(v.called)]
}

/// nextval() for a column's default
pub fn column_nextval(info: &SessionInfo, t: &Table, ci: usize) -> PgResult<Datum> {
    let s = Sequence::owned(t, ci).ok_or_else(|| PgError::new(code::INTERNAL_ERROR, "column has no sequence"))?;
    let v = nextval(info, &s)?;
    crate::exec::make_int(v, &t.columns[ci].ty)
}
