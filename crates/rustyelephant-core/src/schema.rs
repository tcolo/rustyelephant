//! Port of src/backend/commands/schemacmds.c (PostgreSQL 19.0): CREATE,
//! ALTER and DROP SCHEMA; with it SET SCHEMA of the objects in them
//! (alter.c, tablecmds.c) and what follows when something gets another name
//! or schema: here definitions are kept as text, which has to be rewritten.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::tsearch::objects::Class as TsClass;
use crate::analyze::SessionInfo;
use crate::ast::*;
use crate::catalog::{Catalog, Table};
use crate::engine::{Database, ExecResult, cascade_notice, catalog_insert, index_sql, table_sql, utility_inside};
use crate::error::{PgError, PgResult, code};
use crate::functions::{Body, Dependent, Function};
use crate::names::{self, Schema};
use crate::pg_err;
use crate::resolve::{Names, Walk, rewrite};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::Datum;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

const DUPLICATE_SCHEMA: &str = "42P06";
/// In place of the comment in a schema's row: it has none; it (public) is
/// not there
const NO_COMMENT: &str = "\u{0}";
const DROPPED: &str = "\u{2}";

fn row_key(name: &str) -> String {
    format!("\u{0}schema {name}")
}

/// The schemas, from their rows (key, oid, text)
pub fn load(rows: &[(String, u32, String)]) -> Arc<BTreeMap<String, Schema>> {
    let mut all = (*Catalog::new().schemas).clone();
    for (key, oid, text) in rows {
        let Some(name) = key.strip_prefix(&row_key("")) else { continue };
        if text == DROPPED {
            all.remove(name);
            continue;
        }
        let comment = Some(if text == NO_COMMENT { None } else { Some(text.clone()) });
        all.insert(name.to_string(), Schema { oid: *oid, comment });
    }
    Arc::new(all)
}

fn write_row(storage: &Storage, txn: &Txn, name: &str, oid: u32, text: &str) -> PgResult<()> {
    let key = row_key(name);
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(key.clone())], WriteMode::Delete, None)?;
    catalog_insert(storage, txn, &key, oid, text, "schema")
}

fn remove_row(storage: &Storage, txn: &Txn, name: &str) -> PgResult<()> {
    if name == names::PUBLIC {
        return write_row(storage, txn, name, 0, DROPPED);
    }
    storage.write(txn, CATALOG_TREE, vec![Datum::Text(row_key(name))], WriteMode::Delete, None)?;
    Ok(())
}

fn existing<'c>(cat: &'c Catalog, name: &str) -> PgResult<&'c Schema> {
    cat.schemas.get(name).ok_or_else(|| match name {
        "pg_catalog" | "information_schema" | "pg_toast" => PgError::new(code::FEATURE_NOT_SUPPORTED, format!("changing the schema {name} is not implemented")),
        _ => names::no_schema(name),
    })
}

fn check_new_name(cat: &Catalog, name: &str) -> PgResult<()> {
    if name.starts_with("pg_") {
        return Err(PgError::new("42939", format!("unacceptable schema name \"{name}\"")).with_detail("The prefix \"pg_\" is reserved for system schemas."));
    }
    if cat.schemas.contains_key(name) || name == "information_schema" {
        return Err(PgError::new(DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists")));
    }
    Ok(())
}

/// CreateSchemaCommand()
pub fn create(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, stmt: &Statement, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let Statement::CreateSchema { name, owner, if_not_exists, elements } = stmt else { unreachable!() };
    let name = match (name, owner) {
        (Some(n), _) => n.clone(),
        (None, Some(o)) => cat.sec.role_name(crate::roles::role_oid(cat, info, o)?),
        _ => info.user.clone(),
    };
    let r = ExecResult::command("CREATE SCHEMA");
    if name.starts_with("pg_") {
        check_new_name(cat, &name)?;
    }
    if *if_not_exists && cat.schemas.contains_key(&name) {
        return Ok(r.with_notice(format!("schema \"{name}\" already exists, skipping")));
    }
    check_new_name(cat, &name)?;
    let oid = db.storage.alloc_oid();
    write_row(&db.storage, txn, &name, oid, NO_COMMENT)?;
    let role = match owner {
        Some(o) => crate::roles::role_oid(cat, info, o)?,
        None => info.me.role,
    };
    crate::roles::own_schema(db, txn, info, oid, role)?;
    crate::event_trigger::collected("CREATE SCHEMA", crate::acl::CLASS_SCHEMA, oid);
    if elements.is_empty() {
        return Ok(r);
    }
    // the elements see the schema at the front of the search path
    let mut inside = info.clone();
    // and belong to its owner
    (inside.me.role, inside.user) = (role, cat.sec.role_name(role));
    let mut settings = (*info.settings).clone();
    let path = settings.get("search_path").cloned().unwrap_or_default();
    let quoted = crate::pgcat::quote_identifier(&name);
    settings.insert("search_path".into(), if path.trim().is_empty() { quoted } else { format!("{quoted}, {path}") });
    inside.settings = Arc::new(settings);
    let mut r = r;
    for e in schema_elements(elements, &name)? {
        let cat = db.catalog(txn, &inside)?;
        let e = crate::resolve::ready(&cat, &inside, &e)?;
        let done = crate::event_trigger::observed(db, txn, &cat, &inside, ri, &e, &mut |cat, ri| crate::engine::command(db, txn, cat, &inside, &e, &[], &[], ri).expect("a command that defines something"))?;
        r.notices.extend(done.notices);
    }
    Ok(r)
}

/// transformCreateSchemaStmtElements(): one kind after the other, and
/// foreign keys once all tables are there
fn schema_elements(elements: &[(Statement, Loc)], name: &str) -> PgResult<Vec<Statement>> {
    let mut out: Vec<(u8, Statement)> = Vec::new();
    for (e, loc) in elements {
        let (kind, target) = match e {
            Statement::CreateSequence { name, .. } => (0, name),
            Statement::CreateTable(c) => (1, &c.name),
            Statement::CreateView(c) => (2, &c.name),
            Statement::CreateIndex(c) => (3, &c.table),
            Statement::CreateTrigger(c) => (4, &c.table),
            // (whatever it names is found on the path)
            Statement::Grant(_) => {
                out.push((6, e.clone()));
                continue;
            }
            _ => return pg_err!(code::INTERNAL_ERROR, "unrecognized schema element"),
        };
        // setSchemaName()
        if let Some(s) = names::explicit(target).filter(|s| *s != name) {
            if s == names::TEMP || names::is_temp(s) {
                return Err(crate::analyze::errpos(PgError::new("42P16", "cannot create temporary relation in non-temporary schema"), loc.get()));
            }
            let e = PgError::new("42P15", format!("CREATE specifies a schema ({s}) different from the one being created ({name})"));
            return Err(crate::analyze::errpos(e, loc.get()));
        }
        let mut e = e.clone();
        if let Statement::CreateTable(c) = &mut e {
            let mut keys: Vec<TableConstraint> = Vec::new();
            for list in c.columns.iter_mut().map(|c| &mut c.constraints).chain([&mut c.constraints]) {
                keys.extend(list.iter().filter(|t| t.fk.is_some()).cloned());
                list.retain(|t| t.fk.is_none());
            }
            for k in keys {
                out.push((5, Statement::AlterTable(AlterTableStmt { view: false, foreign: false, matview: false, only: false, table: c.name.clone(), if_exists: false, actions: vec![AlterAction::AddConstraint(k)] })));
            }
            // it is not what the text says any more
            c.source.clear();
        }
        out.push((kind, e));
    }
    out.sort_by_key(|e| e.0);
    Ok(out.into_iter().map(|e| e.1).collect())
}

/// InitTempTableNamespace(): the session's schema for temporary relations
pub fn create_temp(storage: &Storage, txn: &Txn, info: &SessionInfo) -> PgResult<()> {
    info.temp.used.store(true, std::sync::atomic::Ordering::Relaxed);
    write_row(storage, txn, &info.temp.schema, storage.alloc_oid(), NO_COMMENT)
}

/// COMMENT ON SCHEMA
pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, name: &str, text: Option<&str>) -> PgResult<ExecResult> {
    let s = existing(cat, name)?;
    write_row(storage, txn, name, s.oid, text.unwrap_or(NO_COMMENT))?;
    Ok(ExecResult::command("COMMENT"))
}

/// RenameSchema() and AlterSchemaOwner()
pub fn alter(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, rename: Option<&str>) -> PgResult<ExecResult> {
    let s = existing(cat, name)?;
    let _ = info;
    if let Some(to) = rename {
        if cat.schemas.contains_key(to) {
            return Err(PgError::new(DUPLICATE_SCHEMA, format!("schema \"{to}\" already exists")));
        }
        check_new_name(cat, to)?;
        storage.mark_ddl(txn, s.oid)?;
        remove_row(storage, txn, name)?;
        let text = match &s.comment {
            Some(Some(c)) => c.as_str(),
            None if s.oid == crate::syscat::NS_PUBLIC => "standard public schema",
            _ => NO_COMMENT,
        };
        write_row(storage, txn, to, s.oid, text)?;
        let mut new = Renames::default();
        let inside = |k: &&String| names::schema_of(k) == name;
        for k in cat.tables.keys().chain(cat.views.keys()).chain(cat.sequences.keys()).filter(inside) {
            new.relations.insert(k.clone(), names::key(to, names::bare(k)));
        }
        for f in cat.functions.values().filter(|f| inside(&&f.name)) {
            new.function(f, names::key(to, names::bare(&f.name)));
        }
        new.schema = Some((name.to_string(), to.to_string()));
        crate::operatorcmds::schema_renamed(storage, txn, cat, name, to)?;
        crate::opclasscmds::schema_renamed(storage, txn, cat, name, to)?;
        crate::statext::schema_renamed(storage, txn, cat, name, to)?;
        crate::tsearch::commands::schema_renamed(storage, txn, cat, name, to)?;
        new.apply(storage, txn, cat)?;
    }
    Ok(ExecResult::command("ALTER SCHEMA"))
}

// ----------------------------------------------------------------------
// DROP SCHEMA
// ----------------------------------------------------------------------

/// Something that a schema's end may take with it
#[derive(Clone, PartialEq, Debug)]
pub enum Object {
    Schema(String),
    Table(String),
    View(String),
    Sequence(String),
    Function(u32),
    Type(u32),
    Operator(u32),
    Cast(u32),
    OpClass(u32),
    OpFamily(u32),
    Statistics(u32),
    Publication(u32),
    EventTrigger(u32),
    /// a foreign-data wrapper, a server and a user mapping
    Wrapper(u32),
    Server(u32),
    Mapping(u32),
    /// a table of a publication (pg_publication_rel), and its table
    Published(u32, String),
    TextSearch(TsClass, u32),
    /// an operator or function of a family
    OpMember(u32),
    /// a table's column
    Column(String, String),
    /// an attribute of a composite type
    Attribute(u32, String),
    /// a table's default or constraint that depends on a type
    Default(String, String),
    Constraint(String, String),
    /// a table's index with an expression that uses a type or function
    Index(String, String),
    /// a policy of a table
    Policy(String, String),
    /// a rule of a table or view
    Rule(String, String),
    /// a constraint, default or trigger: its description and its table
    Part(String, Option<String>),
}

/// The description of a table or view
pub fn relation_described(cat: &Catalog, key: &str) -> String {
    crate::views::described(cat, key)
}

/// A view or a materialized view among what depends on something
fn rule_object(cat: &Catalog, key: String) -> (u32, Object) {
    match cat.tables.get(&key) {
        Some(t) => (t.oid, Object::Table(key)),
        None => (cat.views.get(&key).map_or(0, |v| v.oid), Object::View(key)),
    }
}

struct Found<'a> {
    cat: &'a Catalog,
    info: &'a SessionInfo,
    seen: Vec<Object>,
    /// each with what it depends on, its own dependents before it
    out: Vec<(Object, String)>,
}

impl Found<'_> {
    fn describe(&self, o: &Object) -> String {
        match o {
            Object::Schema(s) => format!("schema {}", s),
            Object::Table(k) => relation_described(self.cat, k),
            Object::View(k) => format!("view {}", names::shown(k)),
            Object::Sequence(k) => format!("sequence {}", names::shown(k)),
            Object::Function(o) => self.cat.functions.get(o).map_or(String::new(), |f| format!("function {}", f.signature())),
            Object::Type(o) => format!("type {}", crate::pgcat::format_type_be(*o)),
            Object::OpClass(o) | Object::OpFamily(o) => crate::opclasscmds::describe(self.cat, matches!(o, x if self.cat.opclasses.classes.iter().any(|c| c.oid == *x)), *o).unwrap_or_default(),
            Object::OpMember(_) => String::new(),
            Object::TextSearch(c, o) => crate::tsearch::objects::describe(self.cat, *c, *o).unwrap_or_default(),
            Object::Wrapper(o) => crate::foreign::describe(self.cat, 2328, *o).unwrap_or_default(),
            Object::Server(o) => crate::foreign::describe(self.cat, 1417, *o).unwrap_or_default(),
            Object::Mapping(o) => crate::foreign::describe(self.cat, 1418, *o).unwrap_or_default(),
            Object::Publication(o) => crate::publication::describe(self.cat, 6104, *o).unwrap_or_default(),
            Object::Published(o, _) => crate::publication::describe(self.cat, 6106, *o).unwrap_or_default(),
            Object::Statistics(o) => crate::statext::by_oid(self.cat, *o).map_or(String::new(), |s| s.describe()),
            Object::EventTrigger(o) => self.cat.event_triggers.iter().find(|t| t.oid == *o).map_or(String::new(), |t| format!("event trigger {}", t.name)),
            Object::Cast(o) => self.cat.casts.iter().find(|c| c.oid == *o).map(crate::castcmds::describe).unwrap_or_default(),
            Object::Operator(o) => format!("operator {}", crate::operatorcmds::format(*o).unwrap_or_default()),
            Object::Column(t, c) => format!("column {} of {}", c, relation_described(self.cat, t)),
            Object::Attribute(o, c) => format!("column {} of composite type {}", c, crate::pgcat::format_type_be(*o)),
            Object::Default(t, c) => format!("default value for column {} of {}", c, relation_described(self.cat, t)),
            Object::Constraint(t, c) => format!("constraint {} on table {}", c, names::shown(t)),
            Object::Index(t, i) => format!("index {}", names::shown(&names::beside(t, i))),
            Object::Policy(t, p) => format!("policy {} on table {}", p, names::shown(t)),
            Object::Rule(t, r) => format!("rule {r} on {}", relation_described(self.cat, t)),
            Object::Part(d, _) => d.clone(),
        }
    }

    /// What an operator, function or type takes along: a class whose member
    /// belongs to it, or the member alone
    fn member(m: &crate::opclasscmds::Member) -> (u32, Object) {
        if m.class != 0 { (m.class, Object::OpClass(m.class)) } else { (m.oid, Object::OpMember(m.oid)) }
    }

    /// What is defined with a type
    fn users_of_type(&self, oid: u32) -> Vec<(u32, Object)> {
        let cat = self.cat;
        let token = format!("\"{}\"", crate::pgtype::token(oid));
        let uses = |t: &crate::types::DataType| crate::pgtype::mentions(t, oid);
        let in_expr = |e: &Expr| e.to_sql().contains(&token);
        // (or it is a collation)
        let has = |c: &crate::catalog::Column| uses(&c.ty) || c.collation() == oid;
        let mut v = Vec::new();
        for t in cat.tables.values() {
            for c in &t.columns {
                if has(c) && crate::inherit::in_key(t, &c.name).is_some() {
                    v.push((t.oid, Object::Table(t.name.clone())));
                } else if has(c) {
                    v.push((t.oid, Object::Column(t.name.clone(), c.name.clone())));
                } else if c.default.as_ref().is_some_and(in_expr) {
                    v.push((t.oid, Object::Default(t.name.clone(), c.name.clone())));
                }
            }
            // (what goes with a column that is in the list is not)
            let own = |e: &Expr| in_expr(e) && !crate::ri::check_columns(t, e).iter().any(|n| t.columns.iter().any(|c| c.name == *n && has(c)));
            let goes = |i: &crate::catalog::Index| (0..t.columns.len()).any(|c| has(&t.columns[c]) && i.uses(t, c));
            v.extend(t.checks.iter().filter(|c| own(&c.expr)).map(|c| (t.oid, Object::Constraint(t.name.clone(), c.name.clone()))));
            v.extend(t.indexes.iter().filter(|i| i.exprs().any(in_expr) && !goes(i)).map(|i| (i.oid, Object::Index(t.name.clone(), i.name.clone()))));
        }
        v.extend(cat.tables.values().filter(|t| t.of_type == oid).map(|t| (t.oid, Object::Table(t.name.clone()))));
        for w in cat.rules() {
            if w.query_sql.contains(&token) || w.columns.iter().any(|c| uses(&c.1)) && w.oid != crate::pgtype::relation_of(oid).unwrap_or(0) {
                v.push(rule_object(cat, w.name.clone()));
            }
        }
        v.extend(cat.functions.values().filter(|f| crate::functions::uses_type(f, oid)).map(|f| (f.oid, Object::Function(f.oid))));
        let array = crate::pgtype::array_oid(oid);
        let takes = |t: u32| t != 0 && (t == oid || t == array);
        v.extend(cat.casts.iter().filter(|c| takes(c.row.source) || takes(c.row.target)).map(|c| (c.oid, Object::Cast(c.oid))));
        v.extend(cat.operators.iter().filter(|o| takes(o.row.left) || takes(o.row.right) || takes(o.row.result)).map(|o| (o.row.oid, Object::Operator(o.row.oid))));
        v.extend(cat.opclasses.classes.iter().filter(|c| takes(c.input) || takes(c.stored)).map(|c| (c.oid, Object::OpClass(c.oid))));
        let needs = |m: &&crate::opclasscmds::Member| [m.left, m.right].into_iter().any(|t| takes(t) && crate::opclasscmds::type_needed(m, t));
        v.extend(cat.opclasses.members.iter().filter(needs).map(Self::member));
        v.extend(cat.statexts.iter().filter(|s| s.exprs().iter().any(in_expr)).map(|s| (s.oid, Object::Statistics(s.oid))));
        v.extend(crate::policy::all(cat).filter(|p| p.mentions(&token)).filter_map(|p| Some((p.oid, Object::Policy(cat.table_by_oid(p.rel)?.name.clone(), p.name.clone())))));
        v.extend(crate::rules::all(cat).filter(|r| r.def.sql.contains(&token)).filter_map(|r| Some((r.oid, Object::Rule(crate::rules::relation_name(cat, r.rel)?.to_string(), r.def.name.clone())))));
        for t in cat.types.list().into_iter().filter(|t| t.own() && t.oid != oid) {
            match &t.kind {
                crate::pgtype::Kind::Domain(d) if uses(&d.base) || d.checks.iter().any(|c| in_expr(&c.expr)) => v.push((t.oid, Object::Type(t.oid))),
                crate::pgtype::Kind::Range(r) if uses(&r.subtype) => v.push((t.oid, Object::Type(t.oid))),
                crate::pgtype::Kind::Composite(c) => v.extend(c.desc.iter().filter(|c| uses(&c.1)).map(|c| (t.oid, Object::Attribute(t.oid, c.0.clone())))),
                _ => {}
            }
        }
        v
    }

    /// What depends on it, with their oids
    fn dependents(&self, o: &Object) -> Vec<(u32, Object)> {
        let cat = self.cat;
        let mut v: Vec<(u32, Object)> = Vec::new();
        let functions = |rel: &str| crate::functions::functions_using(cat, rel).into_iter().map(|f| (f.oid, Object::Function(f.oid))).collect::<Vec<_>>();
        let views = |rel: &str| crate::views::dependent_views(cat, rel).into_iter().map(|n| rule_object(cat, n)).collect::<Vec<_>>();
        let defaults = |seq: &str| {
            let of = |(t, ci): (String, usize)| {
                let tb = &cat.tables[&t];
                (tb.oid, Object::Part(format!("default value for column {} of table {}", &tb.columns[ci].name, names::shown(&t)), Some(t)))
            };
            crate::sequence::dependent_defaults(cat, seq).into_iter().map(of).collect::<Vec<_>>()
        };
        match o {
            Object::EventTrigger(_) => {}
            Object::Schema(s) => {
                let here = |k: &str| names::schema_of(k) == s;
                v.extend(cat.tables.values().filter(|t| here(&t.name)).map(|t| (t.oid, Object::Table(t.name.clone()))));
                v.extend(cat.broken.iter().filter(|b| here(b.0)).map(|(k, b)| (b.oid, if b.view { Object::View(k.clone()) } else { Object::Table(k.clone()) })));
                v.extend(cat.views.values().filter(|t| here(&t.name)).map(|t| (t.oid, Object::View(t.name.clone()))));
                v.extend(cat.sequences.values().filter(|t| here(&t.name) && t.owner.is_none()).map(|t| (t.oid, Object::Sequence(t.name.clone()))));
                v.extend(cat.functions.values().filter(|f| here(&f.name)).map(|f| (f.oid, Object::Function(f.oid))));
                v.extend(cat.types.list().into_iter().filter(|t| t.own() && here(&t.key)).map(|t| (t.oid, Object::Type(t.oid))));
                v.extend(cat.operators.iter().filter(|o| here(&o.key)).map(|o| (o.row.oid, Object::Operator(o.row.oid))));
                v.extend(cat.opclasses.classes.iter().filter(|o| here(&o.key)).map(|o| (o.oid, Object::OpClass(o.oid))));
                v.extend(cat.opclasses.families.iter().filter(|o| here(&o.key)).map(|o| (o.oid, Object::OpFamily(o.oid))));
                v.extend(cat.statexts.iter().filter(|o| here(&o.key)).map(|o| (o.oid, Object::Statistics(o.oid))));
                v.extend(cat.tsearch.iter().filter(|o| here(&o.key)).map(|o| (o.oid, Object::TextSearch(o.class(), o.oid))));
            }
            Object::Type(o) => {
                v.extend(self.users_of_type(*o));
                // the multirange type goes with it
                let m = crate::pgcat::get_range_multirange(*o);
                if m >= crate::pgcat::FIRST_NORMAL_OID {
                    v.push((m, Object::Type(m)));
                }
            }
            Object::Column(t, c) => {
                v.extend(crate::views::views_using_column(cat, self.info, t, c).into_iter().map(|n| rule_object(cat, n)));
                v.extend(crate::colrefs::functions_using(cat, self.info, t, c).into_iter().map(|f| (f.oid, Object::Function(f.oid))));
            }
            Object::Table(k) => {
                v.extend(cat.tables.get(k).into_iter().flat_map(|t| cat.children_of(t.oid)).map(|c| (c.oid, Object::Table(c.name.clone()))));
                v.extend(views(k));
                v.extend(functions(k));
                // (a foreign key depends on the partitions of the table it references)
                let up: Vec<&str> = cat.tables.get(k).map_or(vec![k.as_str()], |t| std::iter::once(t).chain(cat.ancestors(t)).map(|t| t.name.as_str()).collect());
                for (c, fk) in up.into_iter().flat_map(|n| cat.referencing(n)).filter(|(c, f)| c.name != *k && f.from == 0) {
                    v.push((c.oid, Object::Part(format!("constraint {} on table {}", &fk.name, names::shown(&c.name)), Some(c.name.clone()))));
                }
                let own = cat.tables.get(k).into_iter().flat_map(|t| &t.columns).filter_map(|c| c.seq.as_ref());
                own.for_each(|s| v.extend(defaults(&s.name)));
            }
            Object::View(k) => {
                v.extend(views(k));
                v.extend(functions(k));
            }
            Object::Sequence(k) => {
                v.extend(views(k));
                v.extend(defaults(k));
            }
            Object::OpFamily(o) => {
                let of = &cat.opclasses;
                v.extend(of.classes.iter().filter(|c| c.family == *o).map(|c| (c.oid, Object::OpClass(c.oid))));
                v.extend(of.members.iter().filter(|m| m.family == *o && m.class == 0).map(|m| (m.oid, Object::OpMember(m.oid))));
                v.extend(of.members.iter().filter(|m| m.sort == *o).map(Self::member));
            }
            Object::OpClass(o) => {
                v.extend(cat.opclasses.members.iter().filter(|m| m.class == *o).map(|m| (m.oid, Object::OpMember(m.oid))));
                let named = |c: &Option<String>| c.as_deref().and_then(crate::opclasscmds::referenced) == Some(*o);
                for t in cat.tables.values() {
                    if t.partition_by.as_ref().is_some_and(|p| p.keys.iter().any(|k| named(&k.opclass))) {
                        v.push((t.oid, Object::Table(t.name.clone())));
                    }
                    let of = |i: &&crate::catalog::Index| i.more.as_ref().is_some_and(|m| m.options.iter().any(|o| named(&o.opclass)));
                    v.extend(t.indexes.iter().filter(of).map(|i| (i.oid, Object::Index(t.name.clone(), i.name.clone()))));
                }
            }
            Object::Cast(_) | Object::OpMember(_) | Object::Statistics(_) | Object::Publication(_) | Object::Published(..) | Object::Wrapper(_) | Object::Server(_) | Object::Mapping(_) => {}
            Object::TextSearch(TsClass::Collation, o) => {
                v.extend(self.users_of_type(*o));
                let is = |n: &str| crate::collate::oid_of(n) == *o;
                for t in cat.tables.values() {
                    if t.partition_by.as_ref().is_some_and(|p| p.keys.iter().any(|k| k.collation.as_deref().is_some_and(is))) {
                        v.push((t.oid, Object::Table(t.name.clone())));
                    }
                    let of = |i: &&crate::catalog::Index| i.more.as_ref().is_some_and(|m| m.options.iter().any(|x| x.collation.as_deref().is_some_and(is))) && !i.exprs().any(|e| crate::pgtype::named_in(&e.to_sql()).contains(o)) && !(0..t.columns.len()).any(|c| t.columns[c].collation == *o && i.uses(t, c));
                    v.extend(t.indexes.iter().filter(of).map(|i| (i.oid, Object::Index(t.name.clone(), i.name.clone()))));
                }
                for t in cat.types.list().into_iter().filter(|t| t.own()) {
                    match &t.kind {
                        crate::pgtype::Kind::Domain(d) if d.collation == *o => v.push((t.oid, Object::Type(t.oid))),
                        crate::pgtype::Kind::Range(r) if r.collation == *o => v.push((t.oid, Object::Type(t.oid))),
                        crate::pgtype::Kind::Composite(c) => v.extend(c.collations.iter().filter(|c| c.1 == *o).map(|c| (t.oid, Object::Attribute(t.oid, c.0.clone())))),
                        _ => {}
                    }
                }
            }
            Object::TextSearch(c, o) => v.extend(cat.tsearch.iter().filter(|x| x.needs().contains(&(*c, *o))).map(|x| (x.oid, Object::TextSearch(x.class(), x.oid)))),
            Object::Function(o) | Object::Operator(o) => {
                let func = matches!(self.cat.functions.get(o), Some(_));
                v.extend(cat.opclasses.members.iter().filter(|m| m.object == *o && m.func == func).map(Self::member));
                let of = |a: &crate::aggregatecmds::Agg| a.functions().contains(o) || a.sortop == *o;
                v.extend(cat.functions.values().filter(|f| f.agg.as_ref().is_some_and(|a| of(a))).map(|f| (f.oid, Object::Function(f.oid))));
                let io = |t: &crate::pgtype::UserType| func && t.base().is_some_and(|b| b.oids[..6].contains(o));
                v.extend(cat.types.list().into_iter().filter(|t| io(t)).map(|t| (t.oid, Object::Type(t.oid))));
                v.extend(cat.casts.iter().filter(|c| c.row.func == *o).map(|c| (c.oid, Object::Cast(c.oid))));
                v.extend(cat.event_triggers.iter().filter(|t| t.func == *o).map(|t| (t.oid, Object::EventTrigger(t.oid))));
                v.extend(cat.operators.iter().filter(|x| [x.row.code, x.rest, x.join].contains(o)).map(|x| (x.row.oid, Object::Operator(x.row.oid))));
                for d in crate::functions::dependents(cat, self.info, *o) {
                    v.push(match d {
                        Dependent::View(n) => rule_object(cat, n),
                        Dependent::Function(f) => (f.oid, Object::Function(f.oid)),
                        Dependent::Relation(t) => (cat.tables.get(&t).map_or(0, |t| t.oid), Object::Table(t)),
                        Dependent::Index(t, i) => (cat.tables.get(&t).and_then(|t| t.indexes.iter().find(|x| x.name == i)).map_or(0, |i| i.oid), Object::Index(t, i)),
                        Dependent::Table(d, t) => (cat.tables.get(&t).map_or(0, |t| t.oid), Object::Part(d, Some(t))),
                        Dependent::Rule(t, r, oid) => (oid, Object::Rule(t, r)),
                        Dependent::Policy(t, p, oid) => (oid, Object::Policy(t, p)),
                        Dependent::Statistics(_, oid) => (oid, Object::Statistics(oid)),
                        Dependent::Trigger(d, oid) => {
                            let rel = cat.triggers.iter().find(|(_, l)| l.iter().any(|t| t.oid == oid)).and_then(|(r, _)| crate::trigger::relation(cat, *r));
                            (oid, Object::Part(d, rel.map(|r| r.0.to_string())))
                        }
                    });
                }
            }
            Object::Index(..) | Object::Policy(..) | Object::Rule(..) | Object::Part(..) | Object::Attribute(..) | Object::Default(..) | Object::Constraint(..) => {}
        }
        v.extend(crate::foreign::dependents(cat, o));
        if let Object::Table(k) | Object::View(k) | Object::Sequence(k) = o {
            v.extend(crate::rules::reading(cat, k).into_iter().map(|(t, r)| (r.oid, Object::Rule(t.to_string(), r.def.name.clone()))));
            for (p, _) in crate::policy::reading(cat, std::slice::from_ref(k)) {
                if let Some(t) = cat.table_by_oid(p.rel) {
                    v.push((p.oid, Object::Policy(t.name.clone(), p.name.clone())));
                }
            }
        }
        if let Object::Column(t, c) = o {
            v.extend(crate::colrefs::rules_using(cat, self.info, t, c).into_iter().map(|(t, r)| (r.oid, Object::Rule(t.to_string(), r.def.name.clone()))));
        }
        if let Object::Column(t, c) = o
            && let Some(t) = cat.tables.get(t)
        {
            v.extend(crate::publication::using_column(cat, t, c).into_iter().map(|(_, m)| (m.oid, Object::Published(m.oid, t.name.clone()))));
            v.extend(crate::policy::using_column(cat, t, c).into_iter().filter_map(|p| Some((p.oid, Object::Policy(cat.table_by_oid(p.rel)?.name.clone(), p.name.clone())))));
        }
        if let Object::Table(k) | Object::View(k) = o
            && let Some(rel) = cat.tables.get(k).map(|t| t.oid).or_else(|| cat.views.get(k).map(|v| v.oid))
        {
            for (oid, d) in self.users_of_type(crate::pgtype::row_type(rel)) {
                if !v.iter().any(|x| x.1 == d) && !matches!(&d, Object::Column(t, _) if t == k) {
                    v.push((oid, d));
                }
            }
        }
        // what uses a type's arrays depends on the array type, which is
        // about as old as the type itself
        if let Object::Type(o) = o {
            v.sort_by_key(|x| std::cmp::Reverse(x.0));
            let array = crate::pgtype::array_oid(*o);
            v.iter_mut().filter(|(_, d)| matches!(self.type_used(d), Some(crate::types::DataType::Array(_)))).for_each(|x| x.0 = array);
        }
        // the newest first (object_address_comparator())
        v.sort_by_key(|x| std::cmp::Reverse(x.0));
        v
    }

    /// The type of a column or attribute
    fn type_used(&self, d: &Object) -> Option<crate::types::DataType> {
        match d {
            Object::Column(t, c) => self.cat.tables.get(t).and_then(|t| t.columns.iter().find(|x| x.name == *c)).map(|c| c.ty.clone()),
            Object::Attribute(t, c) => crate::pgtype::row_desc(*t).and_then(|d| d.iter().find(|x| x.0 == *c).map(|c| c.1.clone())),
            _ => None,
        }
    }

    /// findDependentObjects()
    fn visit(&mut self, o: Object, on: String) {
        if self.seen.contains(&o) {
            return;
        }
        self.seen.push(o.clone());
        let me = self.describe(&o);
        for (_, d) in self.dependents(&o) {
            // through the array type, which goes with it
            let on = if matches!((&o, self.type_used(&d)), (Object::Type(_), Some(crate::types::DataType::Array(_)))) { format!("{me}[]") } else { me.clone() };
            self.visit(d, on);
        }
        self.out.push((o, on));
    }
}

/// Is there something that the row types of these relations are used for?
pub fn row_types_used(cat: &Catalog, info: &SessionInfo, list: &[String]) -> bool {
    let found = Found { cat, info, seen: vec![], out: vec![] };
    list.iter().filter_map(|k| Some((k, cat.tables.get(k).map(|t| t.oid).or_else(|| cat.views.get(k).map(|v| v.oid))?))).any(|(k, rel)| {
        found.users_of_type(crate::pgtype::row_type(rel)).iter().any(|(_, o)| !matches!(o, Object::Column(t, _) if t == k) && !matches!(o, Object::View(_) | Object::Function(_)))
    })
}

/// Are operators or aggregates among what depends on these objects?
pub fn reaches_operators(cat: &Catalog, info: &SessionInfo, roots: &[Object]) -> bool {
    if cat.operators.is_empty() && cat.opclasses.members.is_empty() && cat.functions.values().all(|f| f.agg.is_none()) && cat.casts.is_empty() && !cat.types.list().iter().any(|t| t.base().is_some()) {
        return false;
    }
    let mut found = Found { cat, info, seen: vec![], out: vec![] };
    roots.iter().for_each(|o| found.visit(o.clone(), String::new()));
    found.seen.iter().any(|o| match o {
        Object::Operator(_) | Object::OpClass(_) | Object::OpMember(_) | Object::Cast(_) | Object::Type(_) => true,
        Object::Function(f) => !roots.contains(o) && cat.functions.get(f).is_some_and(|f| f.agg.is_some()),
        _ => false,
    })
}

/// performMultipleDeletions(): these objects, and with `cascade` what
/// depends on them
#[allow(clippy::too_many_arguments)]
pub fn drop_objects(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, roots: &[Object], cascade: bool, ri: &mut crate::ri::RiState, notices: &mut Vec<(&'static str, String)>) -> PgResult<()> {
    let mut found = Found { cat, info, seen: vec![], out: vec![] };
    for o in roots {
        found.visit(o.clone(), String::new());
    }
    // (shared objects do not go with others)
    let kept = found.seen.iter().find_map(|o| match o {
        Object::Server(s) => crate::subscription::uses_server(cat, *s).map(|s| (o, format!("subscription {}", &s.name))),
        _ => None,
    });
    if let Some((o, s)) = kept {
        return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {} because {s} depends on it", found.describe(o))).with_hint(format!("Drop {s} first.")));
    }
    let goes = |o: &Object| match o {
        // a multirange type goes with its range type
        Object::Type(t) => cat.types.get(*t).and_then(|t| t.range_of()).is_some_and(|r| found.seen.contains(&Object::Type(r))),
        // a partition goes with its table
        Object::Table(t) => cat.tables.get(t).filter(|t| t.bound.is_some()).and_then(|t| cat.table_by_oid(*t.parents.first()?)).is_some_and(|p| found.seen.contains(&Object::Table(p.name.clone()))),
        Object::Column(t, _) | Object::Default(t, _) | Object::Constraint(t, _) | Object::Index(t, _) | Object::Policy(t, _) | Object::Published(_, t) | Object::Part(_, Some(t)) => found.seen.contains(&Object::Table(t.clone())),
        Object::Rule(t, _) => found.seen.contains(&Object::Table(t.clone())) || found.seen.contains(&Object::View(t.clone())),
        Object::Statistics(o) => crate::statext::by_oid(cat, *o).and_then(|s| cat.table_by_oid(s.rel)).is_some_and(|t| found.seen.contains(&Object::Table(t.name.clone()))),
        Object::Attribute(t, _) => found.seen.contains(&Object::Type(*t)),
        // a class goes with its family, and members without a word
        Object::OpClass(c) => cat.opclasses.classes.iter().any(|x| x.oid == *c && found.seen.contains(&Object::OpFamily(x.family))),
        Object::OpMember(_) => true,
        _ => false,
    };
    let extra: Vec<&(Object, String)> = found.out.iter().rev().filter(|(o, _)| !roots.contains(o) && !goes(o)).collect();
    if !extra.is_empty() {
        if !cascade {
            let what = match roots {
                [o] => format!("cannot drop {} because other objects depend on it", found.describe(o)),
                _ => "cannot drop desired object(s) because other objects depend on them".to_string(),
            };
            let lines: Vec<String> = extra.iter().map(|(o, on)| format!("{} depends on {on}", found.describe(o))).collect();
            return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, what).with_detail(crate::engine::first_hundred(lines)).with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        notices.push(("NOTICE", cascade_notice(&extra.iter().map(|(o, _)| found.describe(o)).collect::<Vec<_>>())));
    }
    use crate::ast::{AlterAction, AlterTableStmt};
    // (an inherited column goes with its parent's; what is left of one that
    // was there before, goes then)
    let first_cat = db.catalog(txn, info)?;
    let inherited = |o: &Object| matches!(o, Object::Column(t, c) if first_cat.tables.get(t).is_some_and(|t| t.columns.iter().any(|x| x.name == *c && x.inh.column.count > 0)));
    let (late, early): (Vec<_>, Vec<_>) = found.out.iter().partition(|(o, _)| inherited(o));
    for (o, _) in early.into_iter().chain(late) {
        if goes(o) && !matches!(o, Object::Table(_) | Object::Type(_) | Object::OpClass(_) | Object::OpMember(_)) {
            continue;
        }
        let cat = db.catalog(txn, info)?;
        let (if_exists, cascade) = (true, true);
        let table = |t: &String, a: AlterAction| Statement::AlterTable(AlterTableStmt { view: false, foreign: false, matview: false, only: false, table: t.clone(), if_exists, actions: vec![a] });
        let s = match o {
            Object::View(k) if cat.views.contains_key(k) => Statement::DropView { names: vec![k.clone()], if_exists, cascade },
            Object::Table(k) if cat.is_matview(k) => Statement::DropMatView { names: vec![k.clone()], if_exists, cascade },
            Object::Table(k) if cat.tables.contains_key(k) => Statement::DropTable { names: vec![k.clone()], if_exists, cascade, foreign: false },
            Object::Sequence(k) if cat.sequences.contains_key(k) => Statement::DropSequence { names: vec![k.clone()], if_exists, cascade },
            Object::Function(f) => {
                if cat.functions.contains_key(f) {
                    crate::functions::drop_oids(&db.storage, txn, &cat, info, &[*f])?;
                }
                continue;
            }
            Object::OpClass(o) | Object::OpFamily(o) | Object::OpMember(o) => {
                crate::opclasscmds::delete(&db.storage, txn, *o)?;
                continue;
            }
            Object::TextSearch(_, o) => {
                crate::tsearch::objects::delete(&db.storage, txn, *o)?;
                continue;
            }
            Object::Statistics(o) => {
                if let Some(s) = crate::statext::by_oid(&cat, *o) {
                    crate::statext::delete(&db.storage, txn, s)?;
                }
                continue;
            }
            Object::EventTrigger(o) => {
                if let Some(t) = cat.event_triggers.iter().find(|t| t.oid == *o) {
                    crate::event_trigger::drop(&db.storage, txn, t)?;
                }
                continue;
            }
            Object::Wrapper(_) | Object::Server(_) | Object::Mapping(_) => {
                crate::foreign::delete(&db.storage, txn, &cat, o)?;
                continue;
            }
            Object::Publication(o) => {
                if let Some(p) = cat.publications.iter().find(|p| p.oid == *o) {
                    p.remove(&db.storage, txn)?;
                }
                continue;
            }
            Object::Published(o, _) => {
                crate::publication::drop_members(&db.storage, txn, &cat, &[*o])?;
                continue;
            }
            Object::Cast(o) => {
                crate::castcmds::remove(&db.storage, txn, *o)?;
                continue;
            }
            Object::Operator(o) => {
                crate::operatorcmds::remove(&db.storage, txn, &cat, info, *o)?;
                continue;
            }
            Object::Column(t, c) if cat.tables.get(t).is_some_and(|t| t.columns.iter().any(|x| x.name == *c)) => table(t, AlterAction::DropColumn { name: c.clone(), if_exists, cascade }),
            Object::Default(t, c) if cat.tables.contains_key(t) => table(t, AlterAction::SetDefault { column: c.clone(), default: None }),
            Object::Constraint(t, c) if cat.tables.contains_key(t) => table(t, AlterAction::DropConstraint { name: c.clone(), if_exists, cascade }),
            Object::Index(t, i) if cat.tables.get(t).is_some_and(|t| t.indexes.iter().any(|x| x.name == *i)) => Statement::DropIndex { names: vec![names::beside(t, i)], if_exists },
            Object::Rule(t, r) => Statement::DropRule { name: r.clone(), table: t.clone(), if_exists },
            Object::Policy(t, p) if cat.tables.contains_key(t) => Statement::Policy(Box::new(crate::ast::PolicyStmt { name: p.clone(), table: t.clone(), cmd: crate::ast::PolicyCmd::Drop { if_exists } })),
            Object::Attribute(t, c) => {
                if let Some(ty) = cat.types.get(*t) {
                    let name = crate::ast::TypeName { name: crate::pgtype::token(ty.oid), typmod: None, scale: None, loc: crate::ast::Loc::NONE };
                    let cmd = crate::ast::AttrCmd::Drop { name: c.clone(), if_exists, cascade };
                    crate::typecmds::alter(db, txn, &cat, info, false, &name, &crate::ast::AlterTypeAction::Attributes(vec![cmd]), ri)?;
                }
                continue;
            }
            Object::Type(t) => {
                db.storage.mark_ddl(txn, *t)?;
                crate::typecmds::delete(&db.storage, txn, *t)?;
                continue;
            }
            _ => continue,
        };
        utility_inside(db, txn, &cat, info, &s, &[], &[], ri).expect("a command that defines something")?;
    }
    Ok(())
}


/// CheckSetNamespace()
pub fn check_move(from: &str, to: &str) -> PgResult<()> {
    if names::is_temp(from) || names::is_temp(to) || to == names::TEMP {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of temporary schemas");
    }
    Ok(())
}

/// RemoveObjects() for DROP SCHEMA
pub fn drop(db: &Database, txn: &Txn, cat: &Catalog, info: &SessionInfo, list: &[String], if_exists: bool, cascade: bool, ri: &mut crate::ri::RiState) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("DROP SCHEMA");
    let mut gone: Vec<&String> = Vec::new();
    for n in list {
        if matches!(n.as_str(), "pg_catalog" | "pg_toast") {
            return pg_err!(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop schema {n} because it is required by the database system");
        }
        if !cat.schemas.contains_key(n) && n != "information_schema" {
            if !if_exists {
                return Err(names::no_schema(n));
            }
            r.notices.push(("NOTICE", format!("schema \"{n}\" does not exist, skipping")));
            continue;
        }
        existing(cat, n)?;
        if !gone.contains(&n) {
            gone.push(n);
        }
    }
    let mut found = Found { cat, info, seen: vec![], out: vec![] };
    for n in &gone {
        found.visit(Object::Schema((*n).clone()), String::new());
    }
    // reportDependentObjects(): not those that go with their table anyway
    let table_goes = |t: &String| found.seen.contains(&Object::Table(t.clone())) || found.seen.contains(&Object::View(t.clone()));
    let goes = |o: &Object| match o {
        // a partition goes with its table
        Object::Table(t) => cat.tables.get(t).filter(|t| t.bound.is_some()).and_then(|t| cat.table_by_oid(*t.parents.first()?)).is_some_and(|p| found.seen.contains(&Object::Table(p.name.clone()))),
        Object::Column(t, _) | Object::Default(t, _) | Object::Constraint(t, _) | Object::Index(t, _) | Object::Policy(t, _) | Object::Published(_, t) | Object::Rule(t, _) | Object::Part(_, Some(t)) => table_goes(t),
        Object::Statistics(o) => crate::statext::by_oid(cat, *o).and_then(|s| cat.table_by_oid(s.rel)).is_some_and(|t| found.seen.contains(&Object::Table(t.name.clone()))),
        Object::Attribute(t, _) => found.seen.contains(&Object::Type(*t)),
        Object::OpClass(c) => cat.opclasses.classes.iter().any(|x| x.oid == *c && found.seen.contains(&Object::OpFamily(x.family))),
        Object::OpMember(_) => true,
        Object::Type(t) => cat.types.get(*t).and_then(|t| t.range_of()).is_some_and(|r| found.seen.contains(&Object::Type(r))),
        _ => false,
    };
    let extra: Vec<&(Object, String)> = found.out.iter().rev().filter(|(o, _)| !matches!(o, Object::Schema(_)) && !goes(o)).collect();
    if !extra.is_empty() && !cascade {
        let what = match gone.as_slice() {
            [n] => format!("cannot drop schema {} because other objects depend on it", n),
            _ => "cannot drop desired object(s) because other objects depend on them".to_string(),
        };
        let lines: Vec<String> = extra.iter().map(|(o, on)| format!("{} depends on {on}", found.describe(o))).collect();
        return Err(PgError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, what).with_detail(crate::engine::first_hundred(lines)).with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
    }
    if !extra.is_empty() {
        r.notices.push(("NOTICE", cascade_notice(&extra.iter().map(|(o, _)| found.describe(o)).collect::<Vec<_>>())));
    }
    for n in &gone {
        db.storage.mark_ddl(txn, cat.schemas[*n].oid)?;
    }
    // each kind takes what depends on it along
    let here = |k: &String| gone.iter().any(|g| names::schema_of(k) == *g);
    for step in [0, 6, 1, 2, 3, 4, 5] {
        let cat = db.catalog(txn, info)?;
        let (if_exists, cascade) = (false, true);
        let views = cat.views.keys().chain(cat.broken.iter().filter(|b| b.1.view).map(|b| b.0));
        let s = match step {
            0 => Statement::DropView { names: views.filter(|k| here(k)).cloned().collect(), if_exists, cascade },
            6 => Statement::DropMatView { names: cat.tables.values().filter(|t| t.matview.is_some() && here(&t.name)).map(|t| t.name.clone()).collect(), if_exists, cascade },
            1 => Statement::DropTable { names: cat.tables.keys().chain(cat.broken.iter().filter(|b| !b.1.view).map(|b| b.0)).filter(|k| here(k)).cloned().collect(), if_exists, cascade, foreign: false },
            2 => Statement::DropSequence { names: cat.sequences.keys().filter(|k| here(k)).cloned().collect(), if_exists, cascade },
            3 => {
                let of = &cat.opclasses;
                let classes = of.families.iter().filter(|o| here(&o.key)).map(|o| Object::OpFamily(o.oid)).chain(of.classes.iter().filter(|o| here(&o.key)).map(|o| Object::OpClass(o.oid)));
                let own: Vec<Object> = cat.statexts.iter().filter(|s| here(&s.key)).map(|s| Object::Statistics(s.oid)).chain(cat.tsearch.iter().filter(|o| here(&o.key)).map(|o| Object::TextSearch(o.class(), o.oid))).chain(classes).chain(cat.operators.iter().filter(|o| here(&o.key)).map(|o| Object::Operator(o.row.oid))).collect();
                drop_objects(db, txn, &cat, info, &own, true, ri, &mut vec![])?;
                continue;
            }
            5 => {
                let own: Vec<Object> = cat.types.list().into_iter().filter(|t| t.own() && here(&t.key)).map(|t| Object::Type(t.oid)).collect();
                drop_objects(db, txn, &cat, info, &own, true, ri, &mut vec![])?;
                continue;
            }
            _ => {
                let oids: Vec<u32> = cat.functions.values().filter(|f| here(&f.name)).map(|f| f.oid).collect();
                let roots: Vec<Object> = oids.iter().map(|o| Object::Function(*o)).collect();
                if reaches_operators(&cat, info, &roots) {
                    drop_objects(db, txn, &cat, info, &roots, true, ri, &mut vec![])?;
                    continue;
                }
                crate::functions::drop_oids(&db.storage, txn, &cat, info, &oids)?;
                continue;
            }
        };
        if matches!(&s, Statement::DropView { names, .. } | Statement::DropMatView { names, .. } | Statement::DropTable { names, .. } | Statement::DropSequence { names, .. } if names.is_empty()) {
            continue;
        }
        utility_inside(db, txn, &cat, info, &s, &[], &[], ri).expect("a command that defines something")?;
    }
    for n in gone {
        if let Some(s) = cat.schemas.get(n) {
            crate::publication::schema_dropped(&db.storage, txn, &*db.catalog(txn, info)?, s.oid)?;
        }
        remove_row(&db.storage, txn, n)?;
    }
    Ok(r)
}

// ----------------------------------------------------------------------
// SET SCHEMA, and what follows a new name
// ----------------------------------------------------------------------

/// Relations and functions that get other names
#[derive(Default)]
pub struct Renames {
    pub relations: BTreeMap<String, String>,
    functions: BTreeMap<u32, String>,
    /// the functions, as calls name them
    calls: BTreeMap<String, String>,
    /// a schema with another name
    schema: Option<(String, String)>,
    /// an operator that moves: its name, from where, and to where
    pub operator: Option<(String, String, String)>,
}

impl Names for &Renames {
    fn relation(&mut self, name: &mut String, shadowed: bool) {
        if let Some(n) = self.relations.get(names::settle(name)).filter(|_| !shadowed || names::explicit(name).is_some()) {
            *name = n.clone();
        }
    }
    fn function(&mut self, name: &mut String) {
        let k = match names::of_call(name) {
            (Some(s), n) => names::key(s, n),
            (None, n) => n.to_string(),
        };
        if let Some(n) = self.calls.get(&k) {
            *name = n.clone();
        }
    }
    fn operator(&mut self, name: &mut String) {
        use crate::pgcat::namespace::EITHER;
        let Some(places) = names::explicit(name) else { return };
        if let Some((op, from, to)) = &self.operator {
            // (others of its name may still be where it was)
            if names::bare(name) == op && places.split(EITHER).any(|s| s == from) && !places.split(EITHER).any(|s| s == to) {
                let new: Vec<&str> = places.split(EITHER).flat_map(|s| if s == from { vec![s, to.as_str()] } else { vec![s] }).collect();
                *name = names::qualified(&new.join(&EITHER.to_string()), op);
            }
        } else if let Some((from, to)) = &self.schema {
            let new: Vec<&str> = places.split(EITHER).map(|s| if s == from { to.as_str() } else { s }).collect();
            *name = names::qualified(&new.join(&EITHER.to_string()), names::bare(name));
        }
    }
    fn regclass(&mut self, text: &mut String) {
        if let Ok(n) = names::from_text(text)
            && let Some(to) = self.relations.get(names::settle(&n))
        {
            *text = names::full(to);
        }
    }
}

impl Renames {
    pub fn function(&mut self, f: &Function, to: String) {
        // (a bare name that is also a built-in function's is that)
        let call = match names::explicit(&to) {
            None if !crate::pgcat::builtins_named(&to).is_empty() => format!("public.{to}"),
            _ => names::call_name(&to),
        };
        self.calls.insert(f.name.clone(), call);
        self.functions.insert(f.oid, to);
    }

    fn expr(&self, e: &mut Expr) -> bool {
        let old = e.clone();
        Walk::new(&mut { self }).expr(e);
        *e != old
    }

    /// Write every definition that has one of the names
    pub fn apply(&self, storage: &Storage, txn: &Txn, cat: &Catalog) -> PgResult<()> {
        let rename = |n: &mut String| self.relations.get(n).map(|to| *n = to.clone()).is_some();
        for old in cat.tables.values() {
            let mut t = old.clone();
            let mut changed = false;
            if let Some(to) = self.relations.get(&old.name) {
                if names::bare(to) != names::bare(&old.name) {
                    crate::engine::freeze_seq_names(&mut t);
                }
                t.name = to.clone();
                changed = true;
            }
            for f in &mut t.fkeys {
                changed |= rename(&mut f.ref_table);
            }
            for c in &mut t.columns {
                changed |= c.default.as_mut().is_some_and(|d| self.expr(d));
                changed |= c.seq.as_mut().is_some_and(|s| rename(&mut s.name));
            }
            for c in &mut t.checks {
                changed |= self.expr(&mut c.expr);
            }
            for m in t.indexes.iter_mut().filter_map(|i| i.more.as_mut()) {
                changed |= std::sync::Arc::make_mut(m).each_expr_mut().map(|e| self.expr(e)).fold(false, |a, b| a | b);
            }
            if let Some(m) = &t.matview
                && let Some(sql) = rewrite(&m.view.query_sql, false, &mut { self })?
            {
                let mut m = (**m).clone();
                m.view.query_sql = sql;
                t.matview = Some(Arc::new(m));
                changed = true;
            }
            if changed {
                storage.mark_ddl(txn, t.oid)?;
                crate::sequence::migrate_legacy(storage, &mut t);
                rewrite_table(storage, txn, old, &t)?;
            }
        }
        for old in cat.views.values() {
            let mut v = old.clone();
            let mut changed = rename(&mut v.name);
            if let Some(sql) = rewrite(&v.query_sql, false, &mut { self })? {
                if let Some(Statement::Select(q)) = crate::parser::parse(&sql)?.into_iter().next() {
                    v.query = *q;
                }
                v.query_sql = sql;
                changed = true;
            }
            for d in v.defaults.values_mut() {
                changed |= self.expr(d);
            }
            if changed {
                storage.mark_ddl(txn, v.oid)?;
                crate::views::delete_row(storage, txn, &old.name)?;
                crate::views::store(storage, txn, &v)?;
            }
        }
        for s in cat.sequences.values().filter(|s| s.owner.is_none()) {
            if let Some(to) = self.relations.get(&s.name) {
                crate::sequence::move_row(storage, txn, s, to)?;
            }
        }
        for old in cat.functions.values() {
            let mut f = (**old).clone();
            let mut changed = false;
            if let Some(to) = self.functions.get(&f.oid) {
                f.name = to.clone();
                changed = true;
            }
            for p in &mut f.params {
                changed |= p.default.as_mut().is_some_and(|d| self.expr(d));
            }
            match &mut f.body {
                Body::Text(_) => {}
                Body::Return(e, sql) => {
                    if let Some(new) = rewrite(&format!("SELECT {sql}"), false, &mut { self })? {
                        *sql = new["SELECT ".len()..].to_string();
                        self.expr(e);
                        changed = true;
                    }
                }
                Body::Atomic(list) => {
                    for (s, sql) in list {
                        if let Some(new) = rewrite(sql, false, &mut { self })? {
                            if let Some(n) = crate::parser::parse(&new)?.into_iter().next() {
                                *s = n;
                            }
                            *sql = new;
                            changed = true;
                        }
                    }
                }
            }
            if changed {
                crate::functions::replace(storage, txn, old, f)?;
            }
        }
        crate::statext::renamed(storage, txn, cat, &|e| self.expr(e))?;
        for p in crate::policy::all(cat) {
            let new = p.renamed(&mut |e| self.expr(e), &mut |sql| rewrite(sql, false, &mut { self }))?;
            if let Some(new) = new {
                p.replace(storage, txn, &new)?;
            }
        }
        for r in crate::rules::all(cat) {
            if let Some(sql) = rewrite(&r.def.sql, false, &mut { self })? {
                r.set_sql(storage, txn, sql)?;
            }
        }
        for t in cat.triggers.values().flat_map(|l| l.iter()) {
            let mut new = t.clone();
            if new.def.when.as_mut().is_some_and(|w| self.expr(w)) {
                t.remove(storage, txn)?;
                new.store(storage, txn)?;
            }
        }
        Ok(())
    }
}

/// Write the rows of a table and its indexes in place of the old ones
pub(crate) fn rewrite_table(storage: &Storage, txn: &Txn, old: &Table, t: &Table) -> PgResult<()> {
    let delete = |k: String| storage.write(txn, CATALOG_TREE, vec![Datum::Text(k)], WriteMode::Delete, None);
    delete(old.name.clone())?;
    for i in &old.indexes {
        delete(names::beside(&old.name, &i.name))?;
    }
    catalog_insert(storage, txn, &t.name, t.oid, &table_sql(t), "table")?;
    for i in &t.indexes {
        catalog_insert(storage, txn, &names::beside(&t.name, &i.name), i.oid, &index_sql(t, i), if i.constraint { "constraint" } else { "index" })?;
    }
    Ok(())
}

/// ALTER ... RENAME TO of a table, view or sequence. `to` is a key
pub fn rename_relation(storage: &Storage, txn: &Txn, cat: &Catalog, from: &str, to: &str) -> PgResult<()> {
    if from == to || names::relation_there(cat, to) {
        return pg_err!(code::DUPLICATE_TABLE, "relation \"{to}\" already exists");
    }
    Renames { relations: BTreeMap::from([(from.to_string(), to.to_string())]), ..Default::default() }.apply(storage, txn, cat)
}

/// The oid of a schema that something moves to
fn target<'c>(cat: &'c Catalog, schema: &str) -> PgResult<&'c Schema> {
    match schema {
        "pg_catalog" | "information_schema" => pg_err!("42501", "permission denied for schema {schema}"),
        "pg_toast" => pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of TOAST schema"),
        s if s == names::TEMP || names::is_temp(s) => pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of temporary schemas"),
        s => cat.schemas.get(s).ok_or_else(|| names::no_schema(s)),
    }
}

/// AlterTableNamespace()
pub fn move_relation(storage: &Storage, txn: &Txn, cat: &Catalog, from: &str, schema: &str) -> PgResult<()> {
    if let Some(s) = cat.sequences.get(from)
        && let Some(o) = &s.owner
    {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot move an owned sequence into another schema").with_detail(format!("Sequence \"{}\" is linked to table \"{}\".", s.name, o.table)));
    }
    let new = target(cat, schema)?;
    if names::in_temp(from) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of temporary schemas");
    }
    if names::schema_of(from) == schema {
        return Ok(());
    }
    storage.mark_ddl_use(txn, new.oid)?;
    let mut moving = BTreeMap::from([(from.to_string(), names::key(schema, names::bare(from)))]);
    let mut indexes: BTreeSet<String> = BTreeSet::new();
    if let Some(t) = cat.tables.get(from) {
        for s in t.columns.iter().filter_map(|c| c.seq.as_ref()) {
            moving.insert(s.name.clone(), names::key(schema, names::bare(&s.name)));
        }
        indexes.extend(crate::syscat::table_indexes(t).into_iter().map(|i| names::key(schema, &i.name)));
    }
    for k in moving.values().chain(&indexes) {
        if names::relation_there(cat, k) {
            return pg_err!(code::DUPLICATE_TABLE, "relation \"{k}\" already exists in schema \"{schema}\"");
        }
    }
    Renames { relations: moving, ..Default::default() }.apply(storage, txn, cat)
}

/// AlterObjectNamespace_oid() and AlterObjectRename_internal() for a
/// function; `to`: its key
pub fn rename_function(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, f: &Function, to: String) -> PgResult<()> {
    let schema = names::schema_of(&to).to_string();
    if names::in_temp(&f.name) != names::is_temp(&schema) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot move objects into or out of temporary schemas");
    }
    let Some(new) = cat.schemas.get(&schema) else { target(cat, &schema)?; unreachable!() };
    if !names::is_temp(&schema) {
        target(cat, &schema)?;
    }
    if cat.functions.values().any(|o| o.name == to && o.input_types() == f.input_types()) {
        let types = f.inputs().map(|p| p.ty.format()).collect::<Vec<_>>().join(", ");
        return pg_err!("42723", "function {}({types}) already exists in schema \"{schema}\"", names::bare(&to));
    }
    storage.mark_ddl_use(txn, new.oid)?;
    // the stored calls of functions with its name cannot be told apart
    let twins = cat.functions.values().any(|o| o.oid != f.oid && o.name == f.name);
    if twins && let Some(d) = crate::functions::dependents(cat, info, f.oid).iter().find(|d| !matches!(d, Dependent::Trigger(..))) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "renaming one of several functions named \"{}\" that {} uses is not implemented yet", f.name, d.describe(cat));
    }
    let mut r = Renames::default();
    r.function(f, to);
    if twins {
        r.calls.clear();
    }
    r.apply(storage, txn, cat)
}
