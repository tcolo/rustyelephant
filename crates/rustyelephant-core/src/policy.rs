//! Row-level security: CREATE, ALTER and DROP POLICY, a port of
//! commands/policy.c, and what the policies of a table add to a statement
//! (rewrite/rowsecurity.c, utils/misc/rls.c).
//!
//! The conditions on the rows that a statement reads become conditions of
//! the scan, which are evaluated before those of the statement that could
//! tell something about a hidden row (BExpr::Secure). The checks of new rows
//! are in the statement's target (rewrite.rs).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{CLASS_REL, PUBLIC};
use crate::analyze::{Binder, SessionInfo, contains_sublink};
use crate::ast::{Expr, PolicyCmd, PolicyStmt, SelectStmt, Statement};
use crate::catalog::{Catalog, Row, Table};
use crate::engine::ExecResult;
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::names;
use crate::pg_err;
use crate::pgcat::quote_identifier;
use crate::pgtype::{pack, unpack};
use crate::plan::BExpr;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::Datum;
use std::collections::BTreeSet;

pub const ALL: char = '*';
pub const SELECT: char = 'r';
pub const INSERT: char = 'a';
pub const UPDATE: char = 'w';
pub const DELETE: char = 'd';

/// An expression of a policy, and its text
#[derive(Debug, Clone, PartialEq)]
pub struct Clause {
    pub expr: Expr,
    pub sql: String,
    /// what it calls the table: its name when it was written
    pub called: String,
}

/// A row of pg_policy
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub oid: u32,
    /// the table
    pub rel: u32,
    pub name: String,
    pub permissive: bool,
    /// polcmd
    pub command: char,
    /// 0: PUBLIC
    pub roles: Vec<u32>,
    pub using: Option<Clause>,
    pub check: Option<Clause>,
    pub comment: Option<String>,
}

/// The policies of a table by name, and whether they are used
/// (relrowsecurity, relforcerowsecurity)
#[derive(Debug, Clone, Default)]
pub struct RowSecurity {
    pub enabled: bool,
    pub forced: bool,
    pub list: Vec<Policy>,
}

/// The policies of a table
pub fn of(cat: &Catalog, rel: u32) -> &[Policy] {
    cat.policies.get(&rel).map_or(&[], |r| r.list.as_slice())
}

/// relrowsecurity and relforcerowsecurity
pub fn flags(cat: &Catalog, rel: u32) -> (bool, bool) {
    cat.policies.get(&rel).map_or((false, false), |r| (r.enabled, r.forced))
}

/// All of them, by age
pub fn all(cat: &Catalog) -> impl Iterator<Item = &Policy> {
    let mut v: Vec<&Policy> = cat.policies.values().flat_map(|r| &r.list).collect();
    v.sort_by_key(|p| p.oid);
    v.into_iter()
}

// ----------------------------------------------------------------------
// How they are kept
// ----------------------------------------------------------------------

fn key(rel: u32, name: &str) -> Vec<Datum> {
    vec![Datum::Text(format!("\u{1}policy {rel} {name}"))]
}

fn parse_clause(sql: &str) -> Option<Expr> {
    let q = parse_query(&format!("SELECT {sql}"))?;
    match q.targets.into_iter().next() {
        Some(crate::ast::SelectItem::Expr { expr, .. }) => Some(expr),
        _ => None,
    }
}

fn parse_query(sql: &str) -> Option<SelectStmt> {
    match crate::parser::parse(sql).ok()?.into_iter().next() {
        Some(Statement::Select(q)) => Some(*q),
        _ => None,
    }
}

/// The expression as the only column of a query
fn as_query(c: &Clause) -> SelectStmt {
    SelectStmt { targets: vec![crate::ast::SelectItem::Expr { expr: c.expr.clone(), alias: None }], ..Default::default() }
}

impl Policy {
    fn clauses(&self) -> impl Iterator<Item = &Clause> {
        self.using.iter().chain(&self.check)
    }
    fn clauses_mut(&mut self) -> impl Iterator<Item = &mut Clause> {
        self.using.iter_mut().chain(&mut self.check)
    }

    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let clause = |c: &Option<Clause>| c.as_ref().map_or(String::new(), |c| format!("={} {}", crate::pgtype::pack(std::slice::from_ref(&c.called)), c.sql));
        for c in self.clauses() {
            if parse_clause(&c.sql).is_none() {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "the definition of policy \"{}\" cannot be stored", self.name);
            }
        }
        let roles = self.roles.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
        let text = pack(&[self.rel.to_string(), self.name.clone(), self.permissive.to_string(), self.command.to_string(), roles, clause(&self.using), clause(&self.check)]);
        let mut row = key(self.rel, &self.name);
        let at = row.clone();
        row.extend([Datum::Int8(self.oid as i64), Datum::Text(text), Datum::Text("policy".into())]);
        row.extend(self.comment.clone().map(Datum::Text));
        storage.write(txn, CATALOG_TREE, at, WriteMode::Insert, Some(row))?;
        Ok(())
    }

    fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.write(txn, CATALOG_TREE, key(self.rel, &self.name), WriteMode::Delete, None)?;
        Ok(())
    }

    /// Read a stored one
    pub fn load(row: &Row) -> Option<Policy> {
        let (Datum::Int8(oid), Datum::Text(text)) = (row.get(1)?, row.get(2)?) else { return None };
        let f = unpack(text)?;
        let [rel, name, permissive, command, roles, using, check] = f.as_slice() else { return None };
        let clause = |s: &str| match s.strip_prefix('=') {
            Some(s) => {
                let (n, rest) = s.split_once(':')?;
                let n: usize = n.parse().ok()?;
                let (called, sql) = (rest.get(..n)?.to_string(), rest.get(n + 1..)?);
                parse_clause(sql).map(|expr| Some(Clause { expr, sql: sql.to_string(), called }))
            }
            None => Some(None),
        };
        Some(Policy {
            oid: *oid as u32,
            rel: rel.parse().ok()?,
            name: name.clone(),
            permissive: permissive == "true",
            command: command.chars().next()?,
            roles: roles.split(' ').map(|r| r.parse().ok()).collect::<Option<_>>()?,
            using: clause(using)?,
            check: clause(check)?,
            comment: match row.get(4) {
                Some(Datum::Text(c)) => Some(c.clone()),
                _ => None,
            },
        })
    }

    /// "policy p on table t"
    pub fn describe(&self, cat: &Catalog) -> String {
        format!("policy {} on table {}", quote_identifier(&self.name), cat.table_by_oid(self.rel).map_or(String::new(), |t| names::shown(&t.name)))
    }

    /// pg_get_expr() of polqual or polwithcheck
    pub fn text(&self, cat: &Catalog, sess: &SessionInfo, check: bool, pretty: bool) -> Option<String> {
        let c = if check { self.check.as_ref() } else { self.using.as_ref() }?;
        let t = cat.table_by_oid(self.rel)?;
        Some(crate::viewdef::policy_condition(cat, sess, &c.called, names::bare(&t.name), &crate::conflict::columns(t), &c.expr, pretty).unwrap_or_else(|| c.sql.clone()))
    }

    /// The relations and columns that the subqueries read, in a query's form
    fn queries(&self) -> Vec<SelectStmt> {
        self.clauses().filter(|c| contains_sublink(&c.expr)).map(as_query).collect()
    }

    pub fn reads(&self, rel: &str) -> bool {
        self.queries().iter().any(|q| {
            let mut s = BTreeSet::new();
            crate::views::query_relations(q, &mut s);
            s.contains(rel)
        })
    }

    /// Does it use a column of its own table, or of `rel` in a subquery?
    fn uses_column(&self, own: bool, rel: &str, column: &str) -> bool {
        if own { self.clauses().any(|c| crate::views::query_uses_column(&as_query(c), column)) } else { self.reads(rel) && self.queries().iter().any(|q| crate::views::query_uses_column(q, column)) }
    }

    /// Does an expression name a type (by its token)?
    pub fn mentions(&self, token: &str) -> bool {
        self.clauses().any(|c| c.sql.contains(token))
    }

    /// The names in it change
    pub fn renamed(&self, change: &mut dyn FnMut(&mut Expr) -> bool, text: &mut dyn FnMut(&str) -> PgResult<Option<String>>) -> PgResult<Option<Policy>> {
        let mut new = self.clone();
        let mut changed = false;
        for c in new.clauses_mut() {
            if let Some(sql) = text(&format!("SELECT {}", c.sql))? {
                c.sql = sql["SELECT ".len()..].to_string();
                change(&mut c.expr);
                changed = true;
            }
        }
        Ok(changed.then_some(new))
    }

    pub fn replace(&self, storage: &Storage, txn: &Txn, new: &Policy) -> PgResult<()> {
        storage.mark_ddl(txn, self.rel)?;
        self.remove(storage, txn)?;
        new.store(storage, txn)
    }
}

/// ATExecSetRowSecurity() and ATExecForceNoForceRowSecurity()
pub fn set_flags(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32, enabled: Option<bool>, forced: Option<bool>) -> PgResult<()> {
    let now = flags(cat, rel);
    // (several actions of one ALTER TABLE)
    let k = vec![Datum::Text(format!("\u{1}rowsec {rel}"))];
    let now = match storage.get(txn, CATALOG_TREE, &k)? {
        Some(r) => load_flags(&r).unwrap_or(now),
        None => (false, false),
    };
    let new = (enabled.unwrap_or(now.0), forced.unwrap_or(now.1));
    if new == now {
        return Ok(());
    }
    if now != (false, false) {
        storage.write(txn, CATALOG_TREE, k.clone(), WriteMode::Delete, None)?;
    }
    if new != (false, false) {
        let letter = |b: bool| if b { 't' } else { 'f' };
        let row = vec![k[0].clone(), Datum::Int8(rel as i64), Datum::Text(format!("{}{}", letter(new.0), letter(new.1))), Datum::Text("rowsec".into())];
        storage.write(txn, CATALOG_TREE, k, WriteMode::Insert, Some(row))?;
    }
    Ok(())
}

pub fn load_flags(row: &Row) -> Option<(bool, bool)> {
    match row.get(2) {
        Some(Datum::Text(s)) => Some((s.starts_with('t'), s.ends_with('t'))),
        _ => None,
    }
}

/// The policies of a table that is dropped go with it
pub fn relation_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32) -> PgResult<()> {
    if cat.policies.contains_key(&rel) {
        set_flags(storage, txn, cat, rel, Some(false), Some(false))?;
        of(cat, rel).iter().try_for_each(|p| p.remove(storage, txn))?;
    }
    Ok(())
}

pub fn drop_all(storage: &Storage, txn: &Txn, list: &[&Policy]) -> PgResult<()> {
    list.iter().try_for_each(|p| {
        storage.mark_ddl(txn, p.rel)?;
        p.remove(storage, txn)
    })
}

/// The policies that need a column of a table: (its own, and others whose
/// subqueries read the table), by age
pub fn using_column<'c>(cat: &'c Catalog, t: &Table, column: &str) -> Vec<&'c Policy> {
    let mut v: Vec<&Policy> = all(cat).filter(|p| p.uses_column(p.rel == t.oid, &t.name, column)).collect();
    v.sort_by_key(|p| p.oid);
    v
}

/// The policies of other tables whose subqueries read one of these relations
pub fn reading<'c>(cat: &'c Catalog, rels: &[String]) -> Vec<(&'c Policy, &'c str)> {
    let mut v = Vec::new();
    for p in all(cat).filter(|p| !cat.table_by_oid(p.rel).is_some_and(|t| rels.contains(&t.name))) {
        if let Some(r) = rels.iter().find(|r| p.reads(r)) {
            v.push((p, cat.tables.get(r).map(|t| t.name.as_str()).or_else(|| cat.views.get(r).map(|v| v.name.as_str())).or_else(|| cat.sequences.get(r).map(|s| s.name.as_str())).unwrap_or("")));
        }
    }
    v.sort_by_key(|p| p.0.oid);
    v
}

/// A column of the table has a new name
pub fn rename_column(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, from: &str, to: &str) -> PgResult<()> {
    for p in using_column(cat, t, from) {
        let mut inside: BTreeSet<String> = BTreeSet::new();
        p.queries().iter().for_each(|q| crate::views::query_relations(q, &mut inside));
        if p.rel != t.oid || inside.contains(&t.name) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "renaming a column that a subquery of a policy uses is not implemented yet");
        }
        // may the name alone be a column of a table in a subquery?
        let there = inside.iter().any(|r| cat.tables.get(r).is_some_and(|t| t.column_index(from).is_some()) || cat.views.get(r).is_some_and(|v| v.columns.iter().any(|c| c.0 == from)));
        let mut new = p.clone();
        for c in new.clauses_mut() {
            let text = crate::resolve::rename_column(&format!("SELECT {}", c.sql), &c.called, from, to, !there)?;
            let Some(sql) = text else { continue };
            let sql = sql["SELECT ".len()..].to_string();
            let Some(expr) = parse_clause(&sql) else { return pg_err!(code::INTERNAL_ERROR, "the definition of policy \"{}\" cannot be read", p.name) };
            *c = Clause { expr, sql, called: c.called.clone() };
        }
        p.replace(storage, txn, &new)?;
    }
    Ok(())
}

/// The relations that a policy uses, with their columns by number (0: the
/// relation alone), for pg_depend
pub fn relations(cat: &Catalog, p: &Policy) -> Vec<(u32, Vec<usize>)> {
    let mut named: BTreeSet<String> = BTreeSet::new();
    let queries = p.queries();
    queries.iter().for_each(|q| crate::views::query_relations(q, &mut named));
    let used = |own: bool, columns: Vec<&String>| {
        let all = |c: &str| if own { p.clauses().any(|x| crate::views::query_uses_column(&as_query(x), c)) } else { queries.iter().any(|q| crate::views::query_uses_column(q, c)) };
        let mut v: Vec<usize> = columns.iter().enumerate().filter(|(_, c)| all(c)).map(|(i, _)| i + 1).collect();
        if v.is_empty() && !own {
            v.push(0);
        }
        v
    };
    let mut out = Vec::new();
    if let Some(t) = cat.table_by_oid(p.rel) {
        named.remove(&t.name);
        out.push((t.oid, used(true, t.columns.iter().map(|c| &c.name).collect())));
    }
    for n in named {
        if let Some(t) = cat.tables.get(&n) {
            out.push((t.oid, used(false, t.columns.iter().map(|c| &c.name).collect())));
        } else if let Some(v) = cat.views.get(&n) {
            out.push((v.oid, used(false, v.columns.iter().map(|c| &c.0).collect())));
        }
    }
    out
}

/// The functions that a policy calls
pub fn calls(cat: &Catalog, info: &SessionInfo, p: &Policy) -> BTreeSet<u32> {
    let Some(t) = cat.table_by_oid(p.rel) else { return BTreeSet::new() };
    let mut b = Binder::new(cat, info, &[]);
    b.secure = false;
    for c in p.clauses() {
        let _ = b.bind_policy(t, &c.called, &c.expr, None);
    }
    b.called
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// policy_role_list_to_array()
fn role_list(cat: &Catalog, info: &SessionInfo, roles: &[crate::ast::RoleSpec], r: &mut ExecResult) -> PgResult<Vec<u32>> {
    if roles.is_empty() {
        return Ok(vec![PUBLIC]);
    }
    if roles.iter().any(|r| r.role == crate::ast::RoleRef::Public) {
        if roles.len() > 1 {
            r.notices.push(("WARNING", "ignoring specified roles other than PUBLIC\u{1}\u{1}All roles are members of the PUBLIC role.\u{1}01000".into()));
        }
        return Ok(vec![PUBLIC]);
    }
    crate::roles::grantee_oids(cat, info, roles)
}

/// RangeVarCallbackForPolicy(), but for the owner (roles.rs)
fn open<'c>(cat: &'c Catalog, table: &str) -> PgResult<&'c Table> {
    if crate::syscat::lookup(table).is_some() {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "permission denied: \"{}\" is a system catalog", names::bare(table));
    }
    match cat.tables.get(table) {
        Some(t) => Ok(t),
        None if cat.relation_exists(table) => pg_err!(code::WRONG_OBJECT_TYPE, "\"{table}\" is not a table"),
        None => Err(cat.missing(table)),
    }
}

/// transformWhereClause(EXPR_KIND_POLICY)
fn clause(cat: &Catalog, info: &SessionInfo, t: &Table, c: &Option<Clause>) -> PgResult<Option<Clause>> {
    let Some(c) = c else { return Ok(None) };
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(t, None);
    b.set_expr_kind("policy expressions");
    // (CreatePolicy() has no text to point at)
    b.bind_bool(&c.expr, "POLICY").map_err(|e| PgError { position: None, ..e })?;
    let mut parameter = None;
    crate::analyze::walk_expr(&c.expr, &mut |x| if let Expr::Param(n, _) = x { parameter = Some(*n) });
    if let Some(n) = parameter {
        return pg_err!(code::UNDEFINED_PARAMETER, "there is no parameter ${n}");
    }
    Ok(Some(Clause { called: names::bare(&t.name).to_string(), ..c.clone() }))
}

pub fn run(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &PolicyStmt) -> PgResult<ExecResult> {
    let bad = |m: &str| Err(PgError::new(code::SYNTAX_ERROR, m));
    let (name, table) = (&s.name, &s.table);
    let find = |t: &Table, name: &str| of(cat, t.oid).iter().find(|p| p.name == name);
    let there = |t: &Table, name: &str| PgError::new("42710", format!("policy \"{name}\" for table \"{}\" already exists", names::bare(&t.name)));
    let missing = || PgError::new(code::UNDEFINED_OBJECT, format!("policy \"{name}\" for table \"{}\" does not exist", names::bare(table)));
    match &s.cmd {
        PolicyCmd::Create { permissive, command, roles, using, check } => {
            let mut r = ExecResult::command("CREATE POLICY");
            if matches!(*command, SELECT | DELETE) && check.is_some() {
                return bad("WITH CHECK cannot be applied to SELECT or DELETE");
            }
            if *command == INSERT && using.is_some() {
                return bad("only WITH CHECK expression allowed for INSERT");
            }
            let roles = role_list(cat, info, roles, &mut r)?;
            let t = open(cat, table)?;
            storage.mark_ddl(txn, t.oid)?;
            let (using, check) = (clause(cat, info, t, using)?, clause(cat, info, t, check)?);
            if find(t, name).is_some() {
                return Err(there(t, name));
            }
            Policy { oid: storage.alloc_oid(), rel: t.oid, name: name.clone(), permissive: *permissive, command: *command, roles, using, check, comment: None }.store(storage, txn)?;
            Ok(r)
        }
        PolicyCmd::Alter { roles, using, check } => {
            let mut r = ExecResult::command("ALTER POLICY");
            let roles = roles.as_ref().map(|l| role_list(cat, info, l, &mut r)).transpose()?;
            let t = open(cat, table)?;
            storage.mark_ddl(txn, t.oid)?;
            let (using, check) = (clause(cat, info, t, using)?, clause(cat, info, t, check)?);
            let old = find(t, name).ok_or_else(missing)?;
            if matches!(old.command, SELECT | DELETE) && check.is_some() {
                return bad("only USING expression allowed for SELECT, DELETE");
            }
            if old.command == INSERT && using.is_some() {
                return bad("only WITH CHECK expression allowed for INSERT");
            }
            let mut new = old.clone();
            if let Some(l) = roles {
                new.roles = l;
            }
            if using.is_some() {
                new.using = using;
            }
            if check.is_some() {
                new.check = check;
            }
            old.replace(storage, txn, &new)?;
            Ok(r)
        }
        PolicyCmd::Rename { to } => {
            let t = open(cat, table)?;
            if find(t, to).is_some() {
                return Err(there(t, to));
            }
            let old = find(t, name).ok_or_else(missing)?;
            old.replace(storage, txn, &Policy { name: to.clone(), ..old.clone() })?;
            Ok(ExecResult::command("ALTER POLICY"))
        }
        PolicyCmd::Drop { if_exists } => {
            let r = ExecResult::command("DROP POLICY");
            let rel = cat.tables.get(table);
            if *if_exists && rel.is_none() && !cat.relation_exists(table) {
                return Ok(r.with_notice(crate::engine::skipping(cat, "relation", table)));
            }
            let Some(p) = rel.and_then(|t| find(t, name)) else {
                if rel.is_none() && !cat.relation_exists(table) {
                    return Err(cat.missing(table));
                }
                if *if_exists {
                    return Ok(r.with_notice(format!("policy \"{name}\" for relation \"{}\" does not exist, skipping", names::bare(table))));
                }
                return Err(missing());
            };
            drop_all(storage, txn, &[p])?;
            Ok(r)
        }
    }
}

/// COMMENT ON POLICY
pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, table: &str, text: Option<&str>) -> PgResult<ExecResult> {
    let t = open(cat, table)?;
    let p = of(cat, t.oid).iter().find(|p| p.name == name).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("policy \"{name}\" for table \"{}\" does not exist", names::bare(table))))?;
    p.replace(storage, txn, &Policy { comment: text.map(String::from), ..p.clone() })?;
    Ok(ExecResult::command("COMMENT"))
}

/// RemoveRoleFromObjectPolicy(): a policy for no other role is dropped
pub fn forget_role(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, role: u32, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    for p in all(cat).filter(|p| p.roles.contains(&role)) {
        if !cat.sec.owns(info.me.role, CLASS_REL, p.rel) {
            let t = cat.table_by_oid(p.rel).map_or("", |t| names::bare(&t.name));
            notices.push(("WARNING", format!("role \"{}\" could not be removed from policy \"{}\" for table \"{t}\"\u{1}\u{1}\u{1}01006", cat.sec.role_name(role), p.name)));
            continue;
        }
        let roles: Vec<u32> = p.roles.iter().copied().filter(|r| *r != role).collect();
        if roles.is_empty() {
            drop_all(storage, txn, &[p])?;
        } else {
            p.replace(storage, txn, &Policy { roles, ..p.clone() })?;
        }
    }
    Ok(())
}

// ----------------------------------------------------------------------
// What applies to a statement
// ----------------------------------------------------------------------

/// check_enable_rls(): do the policies of the table hold for the role? (None:
/// the current one.) `quiet`: the setting row_security does not matter
pub fn enabled(cat: &Catalog, sess: &SessionInfo, role: Option<u32>, t: &Table, quiet: bool) -> PgResult<bool> {
    let (on, forced) = flags(cat, t.oid);
    if !on {
        return Ok(false);
    }
    let (sec, me) = (&cat.sec, role.unwrap_or(sess.me.role));
    // has_bypassrls_privilege()
    if sec.is_superuser(me) || sec.role(me).is_some_and(|r| r.bypassrls) {
        return Ok(false);
    }
    let owner = sec.owns(me, CLASS_REL, t.oid);
    if owner && !forced {
        return Ok(false);
    }
    if !quiet && sess.setting("row_security").is_some_and(|v| v == "off") {
        let e = PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("query would be affected by row-level security policy for table \"{}\"", names::bare(&t.name)));
        return Err(if owner { e.with_hint("To disable the policy for the table's owner, use ALTER TABLE NO FORCE ROW LEVEL SECURITY.") } else { e });
    }
    Ok(true)
}

/// The same for the current role, where that is no error
pub fn active(cat: &Catalog, sess: &SessionInfo, t: &Table) -> bool {
    enabled(cat, sess, None, t, true).unwrap_or(false)
}

/// get_policies_for_relation(): the permissive ones, and the restrictive
/// ones by name
fn chosen<'c>(cat: &'c Catalog, t: &Table, role: u32, command: char) -> (Vec<&'c Policy>, Vec<&'c Policy>) {
    let applies = |p: &&Policy| (p.command == ALL || p.command == command) && p.roles.iter().any(|r| *r == PUBLIC || cat.sec.has_privs_of(role, *r));
    let (mut permissive, restrictive): (Vec<&Policy>, Vec<&Policy>) = of(cat, t.oid).iter().filter(applies).partition(|p| p.permissive);
    // (as the relation cache has them)
    permissive.sort_by(|a, b| b.name.cmp(&a.name));
    (permissive, restrictive)
}

/// What the policies of a command say, each condition with the name of its
/// policy (None: the permissive ones together). No condition: nothing is
/// allowed
fn conditions<'c>(cat: &'c Catalog, t: &Table, role: u32, command: char, using: bool) -> Vec<(Option<&'c str>, Vec<(&'c str, &'c Expr)>)> {
    let (permissive, restrictive) = chosen(cat, t, role, command);
    // QUAL_FOR_WCO()
    let of = |p: &'c Policy| p.check.as_ref().filter(|_| !using).or(p.using.as_ref()).map(|c| (c.called.as_str(), &c.expr));
    let any: Vec<_> = permissive.into_iter().filter_map(of).collect();
    if any.is_empty() {
        return vec![];
    }
    std::iter::once((None, any)).chain(restrictive.into_iter().filter_map(|p| Some((Some(p.name.as_str()), vec![of(p)?])))).collect()
}

/// Analyze some conditions, all of which must know the table by the same name
/// to become one
fn bind(b: &mut Binder, t: &Table, role: Option<u32>, any: &[(&str, &Expr)]) -> PgResult<BExpr> {
    let one = |x: &(&str, &Expr)| x.1.clone();
    if any.iter().all(|x| x.0 == any[0].0) {
        let e = any.iter().map(one).reduce(|a, b| Expr::BinaryOp { op: "or".into(), left: Box::new(a), right: Box::new(b), loc: crate::ast::Loc::NONE }).expect("there is one");
        return b.bind_policy(t, any[0].0, &e, role);
    }
    let all = any.iter().map(|x| b.bind_policy(t, x.0, x.1, role)).collect::<PgResult<Vec<_>>>()?;
    Ok(all.into_iter().reduce(|a, b| BExpr::Or(Box::new(a), Box::new(b))).expect("there is one"))
}

fn has_sublinks(c: &[(Option<&str>, Vec<(&str, &Expr)>)]) -> bool {
    c.iter().flat_map(|c| &c.1).any(|x| contains_sublink(x.1))
}

/// add_security_quals() for each of the commands: conditions over the
/// table's row, in the order in which they are to be evaluated
pub fn quals(b: &mut Binder, t: &Table, role: Option<u32>, commands: &[char]) -> PgResult<Vec<BExpr>> {
    let (cat, me) = (b.catalog, role.unwrap_or(b.session.me.role));
    let mut out: Vec<BExpr> = Vec::new();
    for c in commands {
        let mut list = conditions(cat, t, me, *c, true);
        if list.is_empty() {
            out.push(BExpr::Const(Datum::Bool(false)));
            continue;
        }
        // the restrictive ones first
        list.rotate_left(1);
        for e in b.in_policy(t, has_sublinks(&list), |b| list.iter().map(|x| bind(b, t, role, &x.1)).collect::<PgResult<Vec<_>>>())? {
            if !out.contains(&e) {
                out.push(e);
            }
        }
    }
    Ok(out.into_iter().enumerate().map(|(i, e)| secure(i as u32, e)).collect())
}

/// A condition of security level `level`
pub fn secure(level: u32, e: BExpr) -> BExpr {
    match e {
        e @ BExpr::Const(_) => e,
        BExpr::And(a, b) => BExpr::And(Box::new(secure(level, *a)), Box::new(secure(level, *b))),
        e => BExpr::Secure { level, expr: Box::new(e) },
    }
}

/// WCOKind, but for those of views
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    /// a new row, or one after UPDATE
    New,
    /// the row that ON CONFLICT found
    Conflict,
    /// the row that MERGE updates or deletes
    Merge,
}

/// WithCheckOption
#[derive(Debug, Clone, PartialEq)]
pub struct Check {
    kind: Kind,
    policy: Option<String>,
    pub qual: BExpr,
}

/// add_with_check_options()
pub fn checks(b: &mut Binder, t: &Table, role: Option<u32>, kind: Kind, command: char, using: bool, out: &mut Vec<Check>) -> PgResult<()> {
    let (cat, me) = (b.catalog, role.unwrap_or(b.session.me.role));
    let list = conditions(cat, t, me, command, using);
    if list.is_empty() {
        out.push(Check { kind, policy: None, qual: BExpr::Const(Datum::Bool(false)) });
        return Ok(());
    }
    for (name, qual) in b.in_policy(t, has_sublinks(&list), |b| list.iter().map(|x| Ok((x.0, bind(b, t, role, &x.1)?))).collect::<PgResult<Vec<_>>>())? {
        let c = Check { kind, policy: name.map(String::from), qual };
        if !out.contains(&c) {
            out.push(c);
        }
    }
    Ok(())
}

/// ExecWithCheckOptions()
pub fn run_checks(list: &[Check], t: &Table, row: &Row, ctx: &ExecCtx) -> PgResult<()> {
    for c in list {
        if eval(&c.qual, row, ctx, None)? == Datum::Bool(true) {
            continue;
        }
        let (what, using) = match c.kind {
            Kind::New => ("new", ""),
            Kind::Conflict => ("new", "(USING expression) "),
            Kind::Merge => ("target", "(USING expression) "),
        };
        let policy = c.policy.as_ref().map_or(String::new(), |p| format!("\"{p}\" "));
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "{what} row violates row-level security policy {policy}{using}for table \"{}\"", names::bare(&t.name));
    }
    Ok(())
}

/// COPY table TO for a role that the policies hold for: a query
pub fn copy_query(t: &Table, columns: &[usize]) -> SelectStmt {
    use crate::ast::{FromItem, Loc, SelectItem};
    SelectStmt {
        targets: columns.iter().map(|&c| SelectItem::Expr { expr: Expr::ColumnRef(vec![t.columns[c].name.clone()], Loc::NONE), alias: None }).collect(),
        from: vec![FromItem::Table { name: t.name.clone(), alias: None, col_aliases: vec![], only: !t.partitioned(), loc: Loc::NONE }],
        ..Default::default()
    }
}

