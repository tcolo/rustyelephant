//! Triggers: CREATE, ALTER and DROP TRIGGER and the calls of BEFORE,
//! INSTEAD OF and AFTER triggers, a port of commands/trigger.c.
//!
//! BEFORE ROW and INSTEAD OF triggers run right before each row is
//! written. AFTER triggers run when the statement is done, after its
//! foreign key actions (ri.rs), or at COMMIT if they are deferred
//! constraint triggers.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::{CreateTriggerStmt, Expr, Statement, TriggerSet, TriggerTiming};
use crate::catalog::{Catalog, Row, Table, View};
use crate::engine::{ExecResult, TxnRows};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::pg_err;
use crate::plan::BExpr;
use crate::ri::Event;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::syscat::quote_ident;
use crate::types::{DataType, Datum, RowDesc};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

const SUPPRESS_REDUNDANT_UPDATES: u32 = 1291;
/// tsvector_update_trigger(), tsvector_update_trigger_column()
const UPDATE_VECTOR: u32 = 3752;
const UPDATE_VECTOR_BY_COLUMN: u32 = 3753;

/// A row of pg_trigger
#[derive(Debug, Clone)]
pub struct Trigger {
    pub oid: u32,
    /// the table or view
    pub rel: u32,
    pub func: u32,
    /// tgenabled: O, D, R or A
    pub enabled: char,
    /// tgconstrrelid
    pub from: u32,
    pub comment: Option<String>,
    /// as created; the names of the table and the function are not used
    pub def: CreateTriggerStmt,
    /// a partition's: the oid of the partitioned table's trigger that this
    /// is the copy of (tgparentid)
    pub inherited: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Op {
    Insert,
    Update,
    Delete,
    Truncate,
}

impl Op {
    pub fn name(self) -> &'static str {
        match self {
            Op::Insert => "INSERT",
            Op::Update => "UPDATE",
            Op::Delete => "DELETE",
            Op::Truncate => "TRUNCATE",
        }
    }
}

impl Trigger {
    pub fn on(&self, op: Op) -> bool {
        match op {
            Op::Insert => self.def.insert,
            Op::Update => self.def.update,
            Op::Delete => self.def.delete,
            Op::Truncate => self.def.truncate,
        }
    }

    /// tgtype
    pub fn tgtype(&self) -> i32 {
        let d = &self.def;
        d.row as i32
            | match d.timing {
                TriggerTiming::Before => 2,
                TriggerTiming::After => 0,
                TriggerTiming::InsteadOf => 64,
            }
            | (d.insert as i32) << 2
            | (d.delete as i32) << 3
            | (d.update as i32) << 4
            | (d.truncate as i32) << 5
    }

    fn transition(&self, new: bool) -> Option<&str> {
        self.def.referencing.iter().find(|r| r.0 == new).map(|r| r.2.as_str())
    }
    pub fn old_table(&self) -> Option<&str> {
        self.transition(false)
    }
    pub fn new_table(&self) -> Option<&str> {
        self.transition(true)
    }

    /// The definition with these names and this condition
    fn text(&self, table: &str, from: Option<&str>, func: &str, when: Option<String>) -> String {
        let d = &self.def;
        let mut events: Vec<String> = vec![];
        if d.insert {
            events.push("INSERT".into());
        }
        if d.delete {
            events.push("DELETE".into());
        }
        if d.update {
            let of = d.columns.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ");
            events.push(if of.is_empty() { "UPDATE".into() } else { format!("UPDATE OF {of}") });
        }
        if d.truncate {
            events.push("TRUNCATE".into());
        }
        let mut s = format!(
            "CREATE {}TRIGGER {} {} {} ON {table} ",
            if d.constraint { "CONSTRAINT " } else { "" },
            quote_ident(&d.name),
            match d.timing {
                TriggerTiming::Before => "BEFORE",
                TriggerTiming::After => "AFTER",
                TriggerTiming::InsteadOf => "INSTEAD OF",
            },
            events.join(" OR ")
        );
        if d.constraint {
            if let Some(f) = from {
                s += &format!("FROM {f} ");
            }
            s += if d.deferrable { "DEFERRABLE INITIALLY " } else { "NOT DEFERRABLE INITIALLY " };
            s += if d.deferred { "DEFERRED " } else { "IMMEDIATE " };
        }
        if !d.referencing.is_empty() {
            s += "REFERENCING ";
            for (what, name) in [("OLD", self.old_table()), ("NEW", self.new_table())] {
                if let Some(n) = name {
                    s += &format!("{what} TABLE AS {} ", quote_ident(n));
                }
            }
        }
        s += if d.row { "FOR EACH ROW " } else { "FOR EACH STATEMENT " };
        if let Some(w) = when {
            s += &format!("WHEN ({w}) ");
        }
        let args = d.args.iter().map(|a| crate::syscat::quote_literal(a)).collect::<Vec<_>>().join(", ");
        s + &format!("EXECUTE FUNCTION {func}({args})")
    }

    /// pg_get_triggerdef()
    pub fn definition(&self, cat: &Catalog, sess: &SessionInfo, pretty: bool) -> Option<String> {
        let (table, columns) = relation(cat, self.rel)?;
        let visible = true;
        let func = match cat.functions.get(&self.func) {
            Some(f) => crate::syscat::rel_name(&f.name, visible),
            None => crate::pgcat::proc_row(self.func)?.name.to_string(),
        };
        let from = relation(cat, self.from).map(|r| crate::syscat::rel_name(r.0, visible));
        let when = self.def.when.as_ref().map(|w| crate::viewdef::trigger_condition(cat, sess, &columns, w, pretty));
        Some(self.text(&crate::syscat::rel_name(table, pretty && visible), from.as_deref(), &func, when))
    }

    pub(crate) fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let sql = self.text("t", None, "f", self.def.when.as_ref().map(Expr::to_sql));
        let mut refs = format!("{} {} {} {}", self.rel, self.func, self.enabled, self.from);
        if self.inherited != 0 {
            refs.push_str(&format!(" {}", self.inherited));
        }
        let mut row = vec![Datum::Text(key(self.rel, &self.def.name)), Datum::Int8(self.oid as i64), Datum::Text(sql), Datum::Text("trigger".into()), Datum::Text(refs)];
        row.extend(self.comment.clone().map(Datum::Text));
        storage.write(txn, CATALOG_TREE, vec![row[0].clone()], WriteMode::Insert, Some(row))?;
        Ok(())
    }

    pub(crate) fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.write(txn, CATALOG_TREE, vec![Datum::Text(key(self.rel, &self.def.name))], WriteMode::Delete, None)?;
        Ok(())
    }

    /// Read a stored one
    pub fn load(row: &Row) -> Option<Trigger> {
        let text = |i: usize| match row.get(i) {
            Some(Datum::Text(t)) => Some(t.as_str()),
            _ => None,
        };
        let Some(Datum::Int8(oid)) = row.get(1) else { return None };
        let Some(Statement::CreateTrigger(def)) = crate::parser::parse(text(2)?).ok()?.into_iter().next() else { return None };
        let refs: Vec<&str> = text(4)?.split(' ').collect();
        let ([rel, func, enabled, from], rest) = refs.split_first_chunk()?;
        let inherited = rest.first().map_or(Some(0), |p| p.parse().ok())?;
        Some(Trigger { oid: *oid as u32, rel: rel.parse().ok()?, func: func.parse().ok()?, enabled: enabled.chars().next()?, from: from.parse().ok()?, comment: text(5).map(String::from), def: *def, inherited })
    }
}

/// CloneRowTriggersToPartition(): the row triggers that a partition has from
/// the partitioned tables above it. `own`: its own, among them those that say
/// that one of the others is enabled in another way here
pub fn from_ancestors(cat: &Catalog, t: &Table, own: &[Trigger], all: &HashMap<u32, Vec<Trigger>>) -> Vec<Trigger> {
    let mut out: Vec<Trigger> = Vec::new();
    let mut above: Vec<&Trigger> = Vec::new();
    for a in cat.ancestors(t) {
        above.extend(all.get(&a.oid).into_iter().flatten().filter(|g| g.def.row && g.inherited == 0));
    }
    for g in above {
        let mine = own.iter().find(|o| o.inherited == g.oid);
        out.push(Trigger { oid: 0x6800_0000 | (g.oid.wrapping_mul(8191) ^ t.oid) & 0x07FF_FFFF, rel: t.oid, enabled: mine.map_or(g.enabled, |m| m.enabled), comment: None, inherited: g.oid, ..g.clone() });
    }
    out
}

fn key(rel: u32, name: &str) -> String {
    format!("\u{1}trigger {rel} {name}")
}

/// Remove what is stored about the triggers that a partition has from tables
/// it does not belong to any more
pub fn forget_inherited(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32, gone: &dyn Fn(u32) -> bool) -> PgResult<()> {
    for g in of(cat, rel).iter().filter(|g| g.inherited != 0 && cat.trigger_rows.contains(&(rel, g.def.name.clone()))) {
        let from = cat.triggers.values().flat_map(|l| l.iter()).find(|o| o.oid == g.inherited).map_or(0, |o| o.rel);
        if gone(from) {
            storage.write(txn, CATALOG_TREE, vec![Datum::Text(key(rel, &g.def.name))], WriteMode::Delete, None)?;
        }
    }
    Ok(())
}

/// The name and columns of a table or view
pub fn relation(cat: &Catalog, oid: u32) -> Option<(&str, Vec<(String, DataType)>)> {
    if oid == 0 {
        return None;
    }
    if let Some(t) = cat.tables.values().find(|t| t.oid == oid) {
        return Some((&t.name, crate::conflict::columns(t)));
    }
    cat.views.values().find(|v| v.oid == oid).map(|v| (v.name.as_str(), v.columns.clone()))
}

/// Is there a constraint trigger of that name in the schema?
pub fn constraint_there(cat: &Catalog, schema: &str, name: &str) -> bool {
    cat.triggers.values().flat_map(|l| l.iter()).any(|t| t.def.constraint && t.def.name == name && relation(cat, t.rel).is_some_and(|r| crate::names::schema_of(r.0) == schema))
}

fn rel_oid(cat: &Catalog, name: &str) -> Option<u32> {
    cat.tables.get(name).map(|t| t.oid).or_else(|| cat.views.get(name).map(|v| v.oid))
}

/// The triggers of a relation, by name
pub fn of(cat: &Catalog, rel: u32) -> &[Trigger] {
    cat.triggers.get(&rel).map_or(&[], |v| v.as_slice())
}

/// A view as the target of its INSTEAD OF triggers
pub fn view_table(v: &View) -> Table {
    let column = |(name, ty): &(String, DataType)| crate::catalog::Column { collation: 0,
        name: name.clone(),
        ty: ty.clone(),
        not_null: false,
        default: v.defaults.get(name).cloned(),
        generated: None,
        serial: false,
        identity: None,
        seq: None,
        not_null_name: None,
        inh: Default::default(), large: Default::default(), tuning: Default::default(),
    };
    Table { name: v.name.clone(), oid: v.oid, columns: v.columns.iter().map(column).collect(), unique: vec![], indexes: vec![], checks: vec![], fkeys: vec![], comments: Default::default(), parents: vec![], of_type: 0, partition_by: None, bound: None, pk_invalid: false, options: vec![], replident: 'd', unlogged: false, tablespace: 0, foreign: None, matview: None }
}

/// The columns a condition refers to: is it NEW, the column's name (None:
/// the whole row), where
fn condition_columns(e: &Expr) -> Vec<(bool, Option<String>, crate::ast::Loc)> {
    let mut out = vec![];
    crate::analyze::walk_expr(e, &mut |x| {
        if let Expr::ColumnRef(parts, loc) = x
            && let Some(new) = parts.first().and_then(|p| match p.as_str() {
                "old" => Some(false),
                "new" => Some(true),
                _ => None,
            })
        {
            out.push((new, parts.get(1).filter(|c| *c != "*").cloned(), *loc));
        }
    });
    out
}

fn bind_condition(cat: &Catalog, info: &SessionInfo, rel: &crate::rewrite::TargetRel, e: &Expr) -> PgResult<BExpr> {
    let mut b = Binder::plain(cat, info);
    b.push_old_new(rel);
    b.set_expr_kind("trigger WHEN conditions");
    let e = b.bind_bool(e, "WHEN")?;
    b.check_calls()?;
    // virtual columns are not in the rows
    if let crate::rewrite::TargetRel::Table(t) = rel
        && let Some(own) = crate::generated::target_map(cat, info, t)?
    {
        let shift: Vec<BExpr> = (0..own.len()).map(|i| BExpr::Column(own.len() + i)).collect();
        let map: Vec<BExpr> = own.iter().cloned().chain(own.iter().map(|x| crate::rewrite::substitute(x, &shift))).collect();
        return Ok(crate::rewrite::substitute(&e, &map));
    }
    Ok(e)
}

fn invalid(m: &str) -> PgError {
    PgError::new("42P17", m)
}

/// CreateTrigger()
pub fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &CreateTriggerStmt) -> PgResult<ExecResult> {
    use crate::rewrite::TargetRel;
    let wrong = |detail: &str| PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is a {}", s.table, if cat.views.contains_key(&s.table) { "view" } else { "table" })).with_detail(detail);
    let not_yet = |m: &str| PgError::new(code::FEATURE_NOT_SUPPORTED, m);
    let system = crate::names::bare(&s.table);
    if crate::syscat::lookup(&s.table).is_some() {
        return pg_err!("42501", "permission denied: \"{system}\" is a system catalog");
    }
    if cat.sequences.contains_key(&s.table) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{}\" cannot have triggers", s.table)).with_detail("This operation is not supported for sequences."));
    }
    let rel = TargetRel::open(cat, &s.table)?;
    let instead = s.timing == TriggerTiming::InsteadOf;
    let oid = match rel {
        TargetRel::Table(t) => {
            if t.matview.is_some() {
                return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{}\" cannot have triggers", s.table)).with_detail("This operation is not supported for materialized views."));
            }
            if t.foreign.is_some() {
                let foreign = |d: &str| Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is a foreign table", crate::names::bare(&s.table))).with_detail(d));
                if instead {
                    return foreign("Foreign tables cannot have INSTEAD OF triggers.");
                }
                if s.constraint {
                    return foreign("Foreign tables cannot have constraint triggers.");
                }
                if !s.referencing.is_empty() {
                    return foreign("Triggers on foreign tables cannot have transition tables.");
                }
            }
            if instead {
                return Err(wrong("Tables cannot have INSTEAD OF triggers."));
            }
            t.oid
        }
        TargetRel::View(v) => {
            if !instead && s.row {
                return Err(wrong("Views cannot have row-level BEFORE or AFTER triggers."));
            }
            if s.truncate {
                return Err(wrong("Views cannot have TRUNCATE triggers."));
            }
            v.oid
        }
    };
    let from = match &s.from {
        Some(f) => rel_oid(cat, f).ok_or_else(|| cat.missing(f))?,
        None => 0,
    };
    if s.row && s.truncate {
        return Err(not_yet("TRUNCATE FOR EACH ROW triggers are not supported"));
    }
    if instead {
        if !s.row {
            return Err(not_yet("INSTEAD OF triggers must be FOR EACH ROW"));
        }
        if s.when.is_some() {
            return Err(not_yet("INSTEAD OF triggers cannot have WHEN conditions"));
        }
        if !s.columns.is_empty() {
            return Err(not_yet("INSTEAD OF triggers cannot have column lists"));
        }
    }
    let mut seen: [Option<&str>; 2] = [None, None];
    for (new, table, name) in &s.referencing {
        if !table {
            return Err(not_yet("ROW variable naming in the REFERENCING clause is not supported").with_hint("Use OLD TABLE or NEW TABLE for naming transition tables."));
        }
        if matches!(rel, TargetRel::View(_)) {
            return Err(wrong("Triggers on views cannot have transition tables."));
        }
        if s.timing != TriggerTiming::After {
            return Err(invalid("transition table name can only be specified for an AFTER trigger"));
        }
        if s.truncate {
            return Err(not_yet("TRUNCATE triggers with transition tables are not supported"));
        }
        if s.insert as u8 + s.update as u8 + s.delete as u8 != 1 {
            return Err(not_yet("transition tables cannot be specified for triggers with more than one event"));
        }
        if !s.columns.is_empty() {
            return Err(not_yet("transition tables cannot be specified for triggers with column lists"));
        }
        let (what, wanted, fits) = if *new { ("NEW", "an INSERT or UPDATE", !s.delete) } else { ("OLD", "a DELETE or UPDATE", !s.insert) };
        if !fits {
            return Err(invalid(&format!("{what} TABLE can only be specified for {wanted} trigger")));
        }
        if seen[*new as usize].replace(name).is_some() {
            return Err(invalid(&format!("{what} TABLE cannot be specified multiple times")));
        }
    }
    if seen[0].is_some() && seen[0] == seen[1] {
        return Err(invalid("OLD TABLE name and NEW TABLE name cannot be the same"));
    }
    if let Some(w) = &s.when {
        if let Some(loc) = crate::ri::first_sublink(w) {
            return Err(errpos(not_yet("cannot use subquery in trigger WHEN condition"), loc));
        }
        const SYSTEM: [&str; 6] = ["tableoid", "ctid", "xmin", "xmax", "cmin", "cmax"];
        for (new, column, loc) in condition_columns(w) {
            if let crate::rewrite::TargetRel::Table(t) = &rel
                && new
                && s.row
                && !s.delete
                && s.timing == TriggerTiming::Before
            {
                let made = |c: &crate::catalog::Column| c.generated.is_some();
                let detail = match &column {
                    None if t.columns.iter().any(made) => "A whole-row reference is used and the table contains generated columns.".to_string(),
                    Some(n) if t.columns.iter().any(|c| made(c) && c.name == *n) => crate::generated::detail(n),
                    _ => String::new(),
                };
                if !detail.is_empty() {
                    return Err(errpos(PgError::new("42P17", "BEFORE trigger's WHEN condition cannot reference NEW generated columns").with_detail(detail), loc.get()));
                }
            }
            if new && s.row && !s.delete && s.timing == TriggerTiming::Before && column.is_some_and(|c| SYSTEM.contains(&c.as_str())) {
                return Err(errpos(not_yet("BEFORE trigger's WHEN condition cannot reference NEW system columns"), loc.get()));
            }
        }
        bind_condition(cat, info, &rel, w)?;
        for (new, _, loc) in condition_columns(w) {
            let why = if !s.row {
                "statement trigger's WHEN condition cannot reference column values"
            } else if !new && s.insert {
                "INSERT trigger's WHEN condition cannot reference OLD values"
            } else if new && s.delete {
                "DELETE trigger's WHEN condition cannot reference NEW values"
            } else {
                continue;
            };
            return Err(errpos(invalid(why), loc.get()));
        }
    }
    let func = match cat.functions.values().find(|f| f.name == s.func && f.inputs().next().is_none()) {
        Some(f) if !f.is_trigger() || f.ret.oid != crate::pgcat::TRIGGEROID => return Err(invalid(&format!("function {} must return type trigger", s.func))),
        Some(f) => f.oid,
        None => {
            let name = if matches!(crate::names::explicit(&s.func), None | Some("pg_catalog" | crate::names::NOWHERE)) { crate::names::bare(&s.func) } else { "" };
            match crate::pgcat::procs_named(name).into_iter().find(|p| p.args.is_empty()) {
                None => return pg_err!("42883", "function {}() does not exist", crate::names::dotted(&s.func)),
                Some(p) if p.ret != crate::pgcat::TRIGGEROID => return Err(invalid(&format!("function {} must return type trigger", s.func))),
                Some(p) if matches!(p.oid, SUPPRESS_REDUNDANT_UPDATES | UPDATE_VECTOR | UPDATE_VECTOR_BY_COLUMN) => p.oid,
                Some(_) => return Err(not_yet(&format!("trigger function {name} is not implemented yet"))),
            }
        }
    };
    let old = of(cat, oid).iter().find(|t| t.def.name == s.name);
    if let TargetRel::Table(t) = rel {
        let bare = crate::names::bare(&t.name);
        let refuse = |detail: &str| Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("\"{bare}\" is a partitioned table")).with_detail(detail));
        if s.row && !s.referencing.is_empty() {
            if t.partitioned() {
                return refuse("ROW triggers with transition tables are not supported on partitioned tables.");
            }
            if t.bound.is_some() {
                return Err(not_yet("ROW triggers with transition tables are not supported on partitions"));
            }
            if !t.parents.is_empty() {
                return Err(not_yet("ROW triggers with transition tables are not supported on inheritance children"));
            }
        }
        if s.row && t.partitioned() {
            // (it goes to the partitions, which must not have one)
            for c in cat.inheritors(t).into_iter().skip(1) {
                if of(cat, c.oid).iter().any(|o| o.def.name == s.name && o.inherited == 0) && !s.or_replace {
                    return pg_err!("42710", "trigger \"{}\" for relation \"{}\" already exists", s.name, crate::names::bare(&c.name));
                }
                storage.mark_ddl_shared(txn, c.oid)?;
            }
        }
    }
    if let Some(o) = old {
        if !s.or_replace {
            return pg_err!("42710", "trigger \"{}\" for relation \"{}\" already exists", s.name, s.table);
        }
        if o.inherited != 0 {
            return pg_err!("42710", "trigger \"{}\" for relation \"{}\" is an internal or a child trigger", s.name, s.table);
        }
        if o.def.constraint {
            return pg_err!("42710", "trigger \"{}\" for relation \"{}\" is a constraint trigger", s.name, s.table);
        }
    }
    for (i, c) in s.columns.iter().enumerate() {
        if rel.column_index(c).is_none() {
            return Err(crate::engine::no_column(c, &s.table));
        }
        if s.columns[..i].contains(c) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{c}\" specified more than once");
        }
    }
    storage.mark_ddl_shared(txn, oid)?;
    if let Some(o) = old {
        o.remove(storage, txn)?;
    }
    let t = Trigger { oid: old.map_or_else(|| storage.alloc_oid(), |o| o.oid), rel: oid, func, enabled: 'O', from, comment: old.and_then(|o| o.comment.clone()), def: s.clone(), inherited: 0 };
    t.store(storage, txn)?;
    Ok(ExecResult::command("CREATE TRIGGER"))
}

/// A trigger named with its table; None if the table does not exist and
/// that is no error
fn find<'c>(cat: &'c Catalog, table: &str, name: &str) -> PgResult<&'c Trigger> {
    let Some(rel) = rel_oid(cat, table) else {
        if cat.sequences.contains_key(table) {
            return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{table}\" cannot have triggers")).with_detail("This operation is not supported for sequences."));
        }
        return Err(cat.missing(table));
    };
    of(cat, rel).iter().find(|t| t.def.name == name).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("trigger \"{name}\" for table \"{table}\" does not exist")))
}

fn change(storage: &Storage, txn: &Txn, old: &Trigger, new: Trigger) -> PgResult<()> {
    storage.mark_ddl_shared(txn, old.rel)?;
    if old.inherited == 0 || storage.get(txn, CATALOG_TREE, &[Datum::Text(key(old.rel, &old.def.name))])?.is_some() {
        old.remove(storage, txn)?;
    }
    new.store(storage, txn)
}

pub fn drop(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, if_exists: bool) -> PgResult<ExecResult> {
    let r = ExecResult::command("DROP TRIGGER");
    if if_exists && rel_oid(cat, table).is_none() {
        return Ok(r.with_notice(crate::engine::skipping(cat, "relation", table)));
    }
    match find(cat, table, name) {
        Ok(t) => {
            if t.inherited != 0 {
                let above = cat.triggers.values().flat_map(|l| l.iter()).find(|g| g.oid == t.inherited);
                let what = |g: &Trigger| format!("trigger {} on table {}", g.def.name, relation(cat, g.rel).map_or(String::new(), |r| crate::names::shown(r.0)));
                let up = above.map(what).unwrap_or_default();
                return Err(PgError::new("2BP01", format!("cannot drop {} because {up} requires it", what(t))).with_hint(format!("You can drop {up} instead.")));
            }
            storage.mark_ddl(txn, t.rel)?;
            t.remove(storage, txn)?;
            // what partitions say about it
            for g in cat.triggers.values().flat_map(|l| l.iter()).filter(|g| g.inherited == t.oid) {
                storage.mark_ddl(txn, g.rel)?;
                storage.write(txn, CATALOG_TREE, vec![Datum::Text(key(g.rel, &g.def.name))], WriteMode::Delete, None)?;
            }
            Ok(r)
        }
        Err(_) if if_exists => Ok(r.with_notice(format!("trigger \"{name}\" for relation \"{table}\" does not exist, skipping"))),
        Err(e) => Err(e),
    }
}

pub fn rename(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, to: &str) -> PgResult<ExecResult> {
    let t = find(cat, table, name)?;
    if t.inherited != 0 {
        let above = cat.triggers.values().flat_map(|l| l.iter()).find(|g| g.oid == t.inherited).and_then(|g| relation(cat, g.rel)).map_or(String::new(), |r| crate::names::bare(r.0).to_string());
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot rename trigger \"{name}\" on table \"{table}\"")).with_hint(format!("Rename the trigger on the partitioned table \"{above}\" instead.")));
    }
    if of(cat, t.rel).iter().any(|o| o.def.name == to) {
        return pg_err!("42710", "trigger \"{to}\" for relation \"{table}\" already exists");
    }
    // renametrig_partition(): the partitions have it too
    for g in cat.triggers.values().flat_map(|l| l.iter()).filter(|g| g.inherited == t.oid) {
        if of(cat, g.rel).iter().any(|o| o.def.name == to) {
            let rel = relation(cat, g.rel).map_or("", |r| crate::names::bare(r.0));
            return pg_err!("42710", "trigger \"{to}\" for relation \"{rel}\" already exists");
        }
    }
    let mut new = t.clone();
    new.def.name = to.to_string();
    storage.mark_ddl(txn, t.rel)?;
    change(storage, txn, t, new)?;
    Ok(ExecResult::command("ALTER TRIGGER"))
}

pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, text: Option<&str>) -> PgResult<ExecResult> {
    let t = find(cat, table, name)?;
    change(storage, txn, t, Trigger { comment: text.map(String::from), ..t.clone() })?;
    Ok(ExecResult::command("COMMENT"))
}

/// EnableDisableTrigger()
pub fn enable(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32, table: &str, which: &TriggerSet, state: char, only: bool) -> PgResult<()> {
    if let TriggerSet::Named(n) = which {
        find(cat, table, n)?;
    }
    for t in of(cat, rel) {
        if matches!(which, TriggerSet::Named(n) if *n != t.def.name) || t.enabled == state {
            continue;
        }
        if only {
            // those of the partitions stay as they are, which is written there
            for g in cat.triggers.values().flat_map(|l| l.iter()).filter(|g| g.inherited == t.oid && !cat.trigger_rows.contains(&(g.rel, g.def.name.clone()))) {
                g.store(storage, txn)?;
            }
        }
        change(storage, txn, t, Trigger { enabled: state, ..t.clone() })?;
    }
    if matches!(which, TriggerSet::All) {
        let mut keys = vec![];
        if state == 'D' {
            keys.extend(cat.tables[table].fkeys.iter().map(|f| (rel, f.name.clone())));
            keys.extend(cat.referencing(table).into_iter().filter(|(c, _)| c.oid != rel).map(|(c, f)| (c.oid, f.name.clone())));
        }
        store_keys(storage, txn, cat, rel, &keys)?;
    }
    Ok(())
}

/// The foreign keys whose triggers on a table are disabled: a catalog row
fn store_keys(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32, keys: &[(u32, String)]) -> PgResult<()> {
    let key = vec![Datum::Text(format!("\u{1}keys {rel}"))];
    if cat.keys_off.contains_key(&rel) {
        storage.write(txn, CATALOG_TREE, key.clone(), WriteMode::Delete, None)?;
    }
    if !keys.is_empty() {
        let list = keys.iter().map(|(c, n)| format!("{c} {n}")).collect::<Vec<_>>().join("\u{1}");
        storage.write(txn, CATALOG_TREE, key.clone(), WriteMode::Insert, Some(vec![key[0].clone(), Datum::Int8(rel as i64), Datum::Text(list), Datum::Text("keys".into())]))?;
    }
    Ok(())
}

pub fn load_keys(list: &str) -> Vec<(u32, String)> {
    list.split('\u{1}').filter_map(|k| k.split_once(' ')).filter_map(|(c, n)| Some((c.parse().ok()?, n.to_string()))).collect()
}

/// A foreign key is new, or has a new name: its triggers fire
pub fn key_added(storage: &Storage, txn: &Txn, cat: &Catalog, child: u32, name: &str) -> PgResult<()> {
    for (rel, keys) in cat.keys_off.iter().filter(|(rel, _)| cat.key_off(**rel, child, name)) {
        let rest: Vec<_> = keys.iter().filter(|(c, n)| *c != child || n != name).cloned().collect();
        store_keys(storage, txn, cat, *rel, &rest)?;
    }
    Ok(())
}

/// The triggers of a relation that is dropped go with it
pub fn relation_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32) -> PgResult<()> {
    store_keys(storage, txn, cat, rel, &[])?;
    of(cat, rel).iter().filter(|t| t.inherited == 0 || cat.trigger_rows.contains(&(rel, t.def.name.clone()))).try_for_each(|t| t.remove(storage, txn))
}

pub fn drop_all(storage: &Storage, txn: &Txn, list: &[&Trigger]) -> PgResult<()> {
    for t in list {
        storage.mark_ddl(txn, t.rel)?;
        t.remove(storage, txn)?;
    }
    Ok(())
}

/// The triggers that need a column: those with UPDATE OF it and those whose
/// condition uses it
pub fn using_column<'c>(cat: &'c Catalog, rel: u32, column: &str) -> Vec<&'c Trigger> {
    let mut v: Vec<&Trigger> = of(cat, rel).iter().filter(|t| t.def.columns.iter().any(|c| c == column) || t.def.when.iter().any(|w| condition_columns(w).iter().any(|c| c.1.as_deref() == Some(column)))).collect();
    v.sort_by_key(|t| t.oid);
    v
}

/// "trigger x on table y"
pub fn describe(cat: &Catalog, t: &Trigger) -> String {
    let table = relation(cat, t.rel).map_or("", |r| r.0);
    format!("trigger {} on {} {}", t.def.name, if cat.views.contains_key(table) { "view" } else { "table" }, crate::names::shown(table))
}

/// A column of the table has a new name
pub fn rename_column(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32, from: &str, to: &str) -> PgResult<()> {
    for t in using_column(cat, rel, from) {
        let mut new = t.clone();
        for c in new.def.columns.iter_mut().filter(|c| *c == from) {
            *c = to.to_string();
        }
        if let Some(w) = &mut new.def.when {
            crate::engine::rename_column_refs(w, from, to);
        }
        change(storage, txn, t, new)?;
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Calls
// ----------------------------------------------------------------------

thread_local! {
    /// MyTriggerDepth
    static DEPTH: Cell<i32> = const { Cell::new(0) };
    /// the tables whose statements have called a trigger that runs now
    static IN_USE: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

/// As long as it lives, the table cannot be altered
pub struct Using;

pub fn using(rel: u32) -> Using {
    IN_USE.with(|u| u.borrow_mut().push(rel));
    Using
}

impl Drop for Using {
    fn drop(&mut self) {
        IN_USE.with(|u| u.borrow_mut().pop());
    }
}

/// CheckTableNotInUse()
pub fn check_not_in_use(rel: u32, name: &str, what: &str, state: &crate::ri::RiState, cat: &Catalog) -> PgResult<()> {
    if IN_USE.with(|u| u.borrow().contains(&rel)) {
        return pg_err!("55006", "cannot {what} \"{name}\" because it is being used by active queries in this session");
    }
    if state.deferred.iter().any(|p| p.table(cat) == Some(name)) {
        return pg_err!("55006", "cannot {what} \"{name}\" because it has pending trigger events");
    }
    Ok(())
}

/// pg_trigger_depth()
pub fn depth() -> i32 {
    DEPTH.with(Cell::get)
}

/// A named set of rows that the SQL of a trigger function can read
/// (EphemeralNamedRelation)
#[derive(Debug, Clone)]
pub struct Transition {
    pub name: String,
    pub columns: RowDesc,
    pub rows: Arc<Vec<Row>>,
}

/// TriggerData, and Trigger
pub struct TriggerData<'a> {
    pub trigger: &'a Trigger,
    pub table: &'a str,
    pub op: Op,
    pub old: Option<&'a Row>,
    pub new: Option<&'a Row>,
    pub desc: &'a RowDesc,
    pub transitions: Vec<Transition>,
}

/// The rows a statement has changed, for transition tables
#[derive(Debug, Clone, Default)]
pub struct Changed {
    pub old: Arc<Vec<Row>>,
    pub new: Arc<Vec<Row>>,
}

/// The triggers of a table that a statement changes
pub struct Firing<'a> {
    storage: &'a Storage,
    txn: &'a Txn,
    cat: &'a Catalog,
    info: &'a SessionInfo,
    pub rel: u32,
    table: String,
    desc: RowDesc,
    /// the columns that UPDATE sets (ExecGetAllUpdatedCols)
    updated: Vec<String>,
    /// the generated columns, not known yet before the row is written; is it
    /// a virtual one?
    computed: Vec<(usize, bool)>,
    conditions: RefCell<HashMap<u32, Arc<BExpr>>>,
    /// the statement is done: what comes next sees everything
    after: bool,
}

impl<'a> Firing<'a> {
    /// None: the table has no triggers
    pub fn new(storage: &'a Storage, txn: &'a Txn, cat: &'a Catalog, info: &'a SessionInfo, t: &Table, updated: &[usize]) -> Option<Firing<'a>> {
        if of(cat, t.oid).is_empty() {
            return None;
        }
        Some(Firing {
            storage,
            txn,
            cat,
            info,
            rel: t.oid,
            table: t.name.clone(),
            desc: Arc::new(crate::conflict::columns(t)),
            updated: updated.iter().copied().chain(crate::generated::dependents(t, updated)).map(|c| t.columns[c].name.clone()).collect(),
            computed: t.columns.iter().enumerate().filter_map(|(i, c)| c.generated.map(|k| (i, k == crate::generated::VIRTUAL))).collect(),
            conditions: Default::default(),
            after: false,
        })
    }

    pub fn after(self) -> Firing<'a> {
        Firing { after: true, ..self }
    }

    pub fn triggers(&self) -> &'a [Trigger] {
        of(self.cat, self.rel)
    }

    /// Is there such a trigger that is enabled?
    pub fn any(&self, timing: TriggerTiming, row: bool, op: Op) -> bool {
        self.triggers().iter().any(|t| t.def.timing == timing && t.def.row == row && t.on(op) && self.enabled(t))
    }

    fn enabled(&self, t: &Trigger) -> bool {
        let replica = self.info.settings.get("session_replication_role").is_some_and(|r| r == "replica");
        !matches!((t.enabled, replica), ('D', _) | ('O', true) | ('R', false))
    }

    /// TriggerEnabled()
    pub fn fires(&self, t: &Trigger, timing: TriggerTiming, row: bool, op: Op, old: Option<&Row>, new: Option<&Row>) -> PgResult<bool> {
        if t.def.timing != timing || t.def.row != row || !t.on(op) || !self.enabled(t) {
            return Ok(false);
        }
        if op == Op::Update && !t.def.columns.is_empty() && !t.def.columns.iter().any(|c| self.updated.contains(c)) {
            return Ok(false);
        }
        let Some(w) = &t.def.when else { return Ok(true) };
        let known = self.conditions.borrow().get(&t.oid).cloned();
        let cond = match known {
            Some(c) => c,
            None => {
                let rel = crate::rewrite::TargetRel::open(self.cat, &self.table)?;
                let c = Arc::new(bind_condition(self.cat, self.info, &rel, w).map_err(|e| PgError { position: None, ..e })?);
                self.conditions.borrow_mut().insert(t.oid, c.clone());
                c
            }
        };
        let nulls = || vec![Datum::Null; self.desc.len()];
        let mut both = old.cloned().unwrap_or_else(nulls);
        both.extend(new.cloned().unwrap_or_else(nulls));
        let rows = TxnRows::new(self.storage, self.txn, self.cat);
        Ok(eval(&cond, &both, &ExecCtx::new(self.cat, &rows, &[], self.info), None)? == Datum::Bool(true))
    }

    /// ExecCallTriggerFunc()
    pub fn call(&self, t: &Trigger, op: Op, old: Option<&Row>, new: Option<&Row>, changed: &Changed) -> PgResult<Option<Row>> {
        let _counted = crate::observe::fire(crate::names::bare(&self.table), &t.def.name, t.def.constraint.then_some(t.def.name.as_str()), 1);
        if t.func == SUPPRESS_REDUNDANT_UPDATES {
            let wrong = if op != Op::Update {
                "on update"
            } else if t.def.timing != TriggerTiming::Before {
                "before update"
            } else if !t.def.row {
                "for each row"
            } else {
                ""
            };
            if !wrong.is_empty() {
                return pg_err!("39P01", "suppress_redundant_updates_trigger: must be called {wrong}");
            }
            return Ok(new.filter(|n| Some(*n) != old).cloned());
        }
        if matches!(t.func, UPDATE_VECTOR | UPDATE_VECTOR_BY_COLUMN) {
            let wrong = if !t.def.row {
                "row"
            } else if t.def.timing != TriggerTiming::Before {
                "BEFORE event"
            } else if !matches!(op, Op::Insert | Op::Update) {
                "INSERT or UPDATE"
            } else {
                ""
            };
            let Some(new) = new.filter(|_| wrong.is_empty()) else {
                return pg_err!(code::INTERNAL_ERROR, "tsvector_update_trigger: must be fired {}{wrong}", if wrong == "BEFORE event" { "" } else { "for " });
            };
            let updated = |c: &str| self.updated.iter().any(|u| u == c);
            let changed: Option<&dyn Fn(&str) -> bool> = if op == Op::Update { Some(&updated) } else { None };
            crate::names::enter(self.cat, self.info);
            return crate::tsearch::update_trigger(self.cat, &self.desc, &t.def.args, t.func == UPDATE_VECTOR_BY_COLUMN, new.clone(), changed).map(Some);
        }
        let Some(func) = self.cat.functions.get(&t.func) else { return pg_err!("42883", "function with OID {} does not exist", t.func) };
        crate::interrupt::check_for_interrupts()?;
        let transitions = [(t.old_table(), &changed.old), (t.new_table(), &changed.new)]
            .into_iter()
            .filter_map(|(n, rows)| Some(Transition { name: n?.to_string(), columns: self.desc.clone(), rows: rows.clone() }))
            .collect();
        let data = TriggerData { trigger: t, table: &self.table, op, old, new, desc: &self.desc, transitions };
        let rows = TxnRows::new(self.storage, self.txn, self.cat);
        let ctx = ExecCtx::new(self.cat, &rows, &[], self.info);
        let caller = (func.volatile == 'v').then(|| self.storage.enter_statement(self.txn));
        DEPTH.with(|d| d.set(d.get() + 1));
        IN_USE.with(|u| u.borrow_mut().push(self.rel));
        let r = crate::plpgsql::exec::call_trigger(func, &data, &ctx);
        DEPTH.with(|d| d.set(d.get() - 1));
        IN_USE.with(|u| u.borrow_mut().pop());
        if let Some(c) = caller {
            self.storage.leave_statement(self.txn, c);
            if self.after {
                self.storage.show_changes(self.txn);
            }
        }
        r
    }

    /// ExecBRInsertTriggers() and the like, or with INSTEAD OF
    /// ExecIRInsertTriggers(): the row to write, or None to skip it. For a
    /// DELETE it is the old one
    pub fn row(&self, timing: TriggerTiming, op: Op, old: Option<&Row>, new: Option<&Row>) -> PgResult<Option<Row>> {
        let mut row = if op == Op::Delete { old } else { new }.cloned().unwrap_or_default();
        for t in self.triggers() {
            if timing == TriggerTiming::Before && op != Op::Delete {
                // (in an INSERT, a stored one is what the trigger before said)
                self.computed.iter().filter(|c| c.1 || op == Op::Update).for_each(|c| row[c.0] = Datum::Null);
            }
            let new = if op == Op::Delete { None } else { Some(&row) };
            if !self.fires(t, timing, true, op, old, new)? {
                continue;
            }
            match self.call(t, op, old, new, &Changed::default())? {
                None => return Ok(None),
                Some(_) if op == Op::Delete => {}
                Some(r) => row = r,
            }
        }
        Ok(Some(row))
    }

    /// Does each row have to be written before the next one is looked at?
    pub fn by_row(&self, op: Op) -> bool {
        self.any(TriggerTiming::Before, true, op)
    }

    /// The AFTER ROW triggers to call for an event
    pub fn after_row(&self, ev: &Event) -> PgResult<Vec<&'a Trigger>> {
        let (op, old, new) = ev.parts();
        let mut out = vec![];
        for t in self.triggers() {
            if self.fires(t, TriggerTiming::After, true, op, old, new)? {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// The transition tables of an operation, if a trigger asks for them
    pub fn changed(&self, op: Op, events: &[Event]) -> Changed {
        if !self.triggers().iter().any(|t| t.on(op) && !t.def.referencing.is_empty() && self.enabled(t)) {
            return Changed::default();
        }
        let mut c = (vec![], vec![]);
        for (o, old, new) in events.iter().map(Event::parts) {
            if o == op {
                c.0.extend(old.cloned());
                c.1.extend(new.cloned());
            }
        }
        Changed { old: Arc::new(c.0), new: Arc::new(c.1) }
    }

    /// BEFORE and AFTER STATEMENT triggers
    pub fn statement(&self, timing: TriggerTiming, op: Op, changed: &Changed) -> PgResult<()> {
        for t in self.triggers() {
            if self.fires(t, timing, false, op, None, None)? {
                self.call(t, op, None, None, changed)?;
            }
        }
        Ok(())
    }
}
