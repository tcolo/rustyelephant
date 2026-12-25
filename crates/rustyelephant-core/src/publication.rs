//! Publications: CREATE, ALTER and DROP PUBLICATION, a port of
//! commands/publicationcmds.c and catalog/pg_publication.c, and what they ask
//! of a table that is updated (utils/cache/relcache.c
//! RelationBuildPublicationDesc(), executor/execReplication.c).
//!
//! They are objects of the catalog only: this server has no logical
//! decoding, so no changes are sent to anyone.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, CLASS_DATABASE, CLASS_PUBLICATION, CLASS_REL, CREATE, Kind, not_owner};
use crate::analyze::{Binder, SessionInfo, errpos};
use crate::ast::{DefElem, Expr, Loc, PubAction, PubObject, PubTable, PublicationCmd, PublicationObjects, PublicationStmt};
use crate::catalog::{Catalog, Row, Table};
use crate::engine::ExecResult;
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::nodes::{Node, expr_type};
use crate::operatorcmds::{def_bool, def_string};
use crate::pg_err;
use crate::pgcat::{self, FIRST_NORMAL_OID, quote_identifier};
use crate::pgtype::{pack, unpack};
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode};
use crate::types::Datum;

const INVALID: &str = "22023";
const NOT_READY: &str = "55000";
const VIA_ROOT: &str = "publish_via_partition_root";

/// A row of pg_publication_rel
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    pub oid: u32,
    pub rel: u32,
    pub except: bool,
    pub columns: Option<Vec<String>>,
    /// with columns as bare names
    pub filter: Option<Expr>,
}

/// A row of pg_publication, with those of pg_publication_rel and
/// pg_publication_namespace that belong to it
#[derive(Debug, Clone, PartialEq)]
pub struct Publication {
    pub oid: u32,
    pub name: String,
    pub all_tables: bool,
    pub all_sequences: bool,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub truncate: bool,
    pub via_root: bool,
    /// pubgencols: 'n' (none) or 's' (stored)
    pub gencols: char,
    pub tables: Vec<Member>,
    /// (oid of the row, schema)
    pub schemas: Vec<(u32, u32)>,
    pub comment: Option<String>,
}

pub fn by_name<'c>(cat: &'c Catalog, name: &str) -> Option<&'c Publication> {
    cat.publications.iter().find(|p| p.name == name)
}

/// The publication that a row of pg_publication_rel belongs to, and the row
pub fn member(cat: &Catalog, oid: u32) -> Option<(&Publication, &Member)> {
    cat.publications.iter().find_map(|p| Some((p, p.tables.iter().find(|m| m.oid == oid)?)))
}

fn missing(name: &str) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("publication \"{name}\" does not exist"))
}

// ----------------------------------------------------------------------
// How they are kept
// ----------------------------------------------------------------------

fn key(name: &str) -> Vec<Datum> {
    vec![Datum::Text(format!("\u{1}publication {name}"))]
}

impl Publication {
    fn store(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        let flags = [self.all_tables, self.all_sequences, self.insert, self.update, self.delete, self.truncate, self.via_root];
        let mut f = vec![self.name.clone(), flags.map(|b| if b { 't' } else { 'f' }).iter().collect(), self.gencols.to_string()];
        f.push(self.schemas.iter().map(|s| format!("{} {}", s.0, s.1)).collect::<Vec<_>>().join(","));
        for m in &self.tables {
            let columns = m.columns.as_ref().map_or(String::new(), |c| format!("={}", pack(c)));
            let filter = m.filter.as_ref().map_or(String::new(), |e| format!("={}", e.to_sql()));
            if m.filter.is_some() && crate::policy::parse_clause(&filter[1..]).is_none() {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "the definition of publication \"{}\" cannot be stored", self.name);
            }
            f.push(pack(&[m.oid.to_string(), m.rel.to_string(), m.except.to_string(), columns, filter]));
        }
        let mut row = key(&self.name);
        let at = row.clone();
        row.extend([Datum::Int8(self.oid as i64), Datum::Text(pack(&f)), Datum::Text("publication".into())]);
        row.extend(self.comment.clone().map(Datum::Text));
        storage.write(txn, CATALOG_TREE, at, WriteMode::Insert, Some(row))?;
        Ok(())
    }

    /// Read a stored one
    pub fn load(row: &Row) -> Option<Publication> {
        let (Datum::Int8(oid), Datum::Text(text)) = (row.get(1)?, row.get(2)?) else { return None };
        let f = unpack(text)?;
        let [name, flags, gencols, schemas, tables @ ..] = f.as_slice() else { return None };
        let flags: Vec<bool> = flags.chars().map(|c| c == 't').collect();
        let &[all_tables, all_sequences, insert, update, delete, truncate, via_root] = flags.as_slice() else { return None };
        let table = |s: &String| {
            let f = unpack(s)?;
            let [oid, rel, except, columns, filter] = f.as_slice() else { return None };
            Some(Member {
                oid: oid.parse().ok()?,
                rel: rel.parse().ok()?,
                except: except == "true",
                columns: columns.strip_prefix('=').map(unpack).map_or(Some(None), |c| c.map(Some))?,
                filter: filter.strip_prefix('=').map(crate::policy::parse_clause).map_or(Some(None), |c| c.map(Some))?,
            })
        };
        let schema = |s: &str| s.split_once(' ').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?)));
        Some(Publication {
            oid: *oid as u32,
            name: name.clone(),
            all_tables,
            all_sequences,
            insert,
            update,
            delete,
            truncate,
            via_root,
            gencols: gencols.chars().next()?,
            tables: tables.iter().map(table).collect::<Option<_>>()?,
            schemas: schemas.split(',').filter(|s| !s.is_empty()).map(schema).collect::<Option<_>>()?,
            comment: match row.get(4) {
                Some(Datum::Text(c)) => Some(c.clone()),
                _ => None,
            },
        })
    }

    /// Change it as it is now, also after other changes by the same command
    fn edit(&self, storage: &Storage, txn: &Txn, f: impl FnOnce(&mut Publication)) -> PgResult<()> {
        storage.mark_ddl(txn, self.oid)?;
        let Some(mut p) = storage.get(txn, CATALOG_TREE, &key(&self.name))?.as_ref().and_then(Publication::load) else { return Ok(()) };
        storage.write(txn, CATALOG_TREE, key(&self.name), WriteMode::Delete, None)?;
        f(&mut p);
        p.store(storage, txn)
    }

    /// RemovePublicationById()
    pub fn remove(&self, storage: &Storage, txn: &Txn) -> PgResult<()> {
        storage.mark_ddl(txn, self.oid)?;
        storage.write(txn, CATALOG_TREE, key(&self.name), WriteMode::Delete, None)?;
        crate::roles::remove_rights(storage, txn, CLASS_PUBLICATION, self.oid)
    }

    fn table(&self, rel: u32) -> Option<&Member> {
        self.tables.iter().find(|m| m.rel == rel)
    }

    /// is it a member by name (GetRelationIncludedPublications())?
    fn includes(&self, rel: u32) -> bool {
        self.table(rel).is_some_and(|m| !m.except)
    }

    fn has_schema_of(&self, cat: &Catalog, t: &Table) -> bool {
        cat.schemas.get(names::schema_of(&t.name)).is_some_and(|s| self.schemas.iter().any(|x| x.1 == s.oid))
    }

    /// GetTopMostAncestorInPublication()
    fn topmost<'c>(&self, cat: &Catalog, ancestors: &[&'c Table]) -> Option<&'c Table> {
        ancestors.iter().rev().find(|a| self.includes(a.oid) || self.has_schema_of(cat, a)).copied()
    }
}

impl Member {
    /// "publication of table t in publication p"
    pub fn describe(&self, cat: &Catalog, p: &Publication) -> String {
        let t = cat.table_by_oid(self.rel).map_or(String::new(), |t| names::shown(&t.name));
        if self.except { format!("exclusion of table {t} from publication {}", p.name) } else { format!("publication of table {t} in publication {}", p.name) }
    }

    /// pg_get_expr() of prqual
    pub fn filter_text(&self, cat: &Catalog, sess: &SessionInfo, pretty: bool) -> Option<String> {
        let (e, t) = (self.filter.as_ref()?, cat.table_by_oid(self.rel)?);
        let name = names::bare(&t.name);
        Some(crate::viewdef::policy_condition(cat, sess, name, name, &crate::conflict::columns(t), e, pretty).unwrap_or_else(|| e.to_sql()))
    }

    fn uses(&self, t: &Table, column: &str) -> bool {
        self.columns.as_ref().is_some_and(|c| c.iter().any(|c| c == column)) || self.filters_by(t, column)
    }

    fn filters_by(&self, t: &Table, column: &str) -> bool {
        self.filter.as_ref().is_some_and(|e| crate::ri::check_columns(t, e).iter().any(|c| c == column))
    }

    /// The columns by number, for pg_depend
    pub fn used(&self, t: &Table) -> Vec<usize> {
        (0..t.columns.len()).filter(|&i| self.uses(t, &t.columns[i].name)).collect()
    }
}

// ----------------------------------------------------------------------
// What happens to tables and schemas
// ----------------------------------------------------------------------

/// A table is dropped, and its rows of pg_publication_rel with it
pub fn relation_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, rel: u32) -> PgResult<()> {
    cat.publications.iter().filter(|p| p.table(rel).is_some()).try_for_each(|p| p.edit(storage, txn, |p| p.tables.retain(|m| m.rel != rel)))
}

pub fn schema_dropped(storage: &Storage, txn: &Txn, cat: &Catalog, schema: u32) -> PgResult<()> {
    cat.publications.iter().filter(|p| p.schemas.iter().any(|s| s.1 == schema)).try_for_each(|p| p.edit(storage, txn, |p| p.schemas.retain(|s| s.1 != schema)))
}

/// Take rows of pg_publication_rel away
pub fn drop_members(storage: &Storage, txn: &Txn, cat: &Catalog, oids: &[u32]) -> PgResult<()> {
    let has = |p: &&Publication| p.tables.iter().any(|m| oids.contains(&m.oid));
    cat.publications.iter().filter(has).try_for_each(|p| p.edit(storage, txn, |p| p.tables.retain(|m| !oids.contains(&m.oid))))
}

/// The memberships that name a column in a list or a WHERE clause, by age
pub fn using_column<'c>(cat: &'c Catalog, t: &Table, column: &str) -> Vec<(&'c Publication, &'c Member)> {
    let mut v: Vec<_> = cat.publications.iter().filter_map(|p| Some((p, p.table(t.oid).filter(|m| m.uses(t, column))?))).collect();
    v.sort_by_key(|x| x.1.oid);
    v
}

/// ALTER TABLE ... ALTER COLUMN TYPE: is the column in a WHERE clause?
pub fn filtering_by<'c>(cat: &'c Catalog, t: &Table, column: &str) -> Option<(&'c Publication, &'c Member)> {
    using_column(cat, t, column).into_iter().find(|x| x.1.filters_by(t, column))
}

pub fn column_renamed(storage: &Storage, txn: &Txn, cat: &Catalog, t: &Table, from: &str, to: &str) -> PgResult<()> {
    fn walk(e: &mut Expr, from: &str, to: &str) {
        if let Expr::ColumnRef(p, _) = e {
            p.last_mut().filter(|n| *n == from).into_iter().for_each(|n| *n = to.to_string());
        }
        e.for_each_child_mut(&mut |c| walk(c, from, to));
    }
    for (p, _) in using_column(cat, t, from) {
        p.edit(storage, txn, |p| {
            for m in p.tables.iter_mut().filter(|m| m.rel == t.oid) {
                m.columns.iter_mut().flatten().filter(|c| *c == from).for_each(|c| *c = to.to_string());
                m.filter.iter_mut().for_each(|e| walk(e, from, to));
            }
        })?;
    }
    Ok(())
}

/// Is the table named by a publication (GetRelationIncludedPublications())?
pub fn included(cat: &Catalog, rel: u32) -> bool {
    cat.publications.iter().any(|p| p.includes(rel))
}

/// ATExecAttachPartition(): a table that is excepted by name
pub fn check_attach(cat: &Catalog, t: &Table) -> PgResult<()> {
    let list: Vec<String> = cat.publications.iter().filter(|p| p.table(t.oid).is_some_and(|m| m.except)).map(|p| format!("\"{}\"", p.name)).collect();
    if list.is_empty() {
        return Ok(());
    }
    let s = if list.len() == 1 { "" } else { "s" };
    Err(PgError::new(NOT_READY, format!("cannot attach table \"{}\" as partition because it is referenced in publication{s} {} EXCEPT clause", names::bare(&t.name), list.join(", ")))
        .with_detail("The publication EXCEPT clause cannot contain tables that are partitions.")
        .with_hint("Change the publication's EXCEPT clause using ALTER PUBLICATION ... SET ALL TABLES."))
}

// ----------------------------------------------------------------------
// The tables of a publication
// ----------------------------------------------------------------------

/// is_publishable_class()
pub fn publishable(cat: &Catalog, oid: u32) -> bool {
    let name = match cat.table_by_oid(oid) {
        Some(t) if t.matview.is_none() && t.foreign.is_none() && !t.unlogged => &t.name,
        Some(_) => return false,
        None => match cat.sequences.values().find(|s| s.oid == oid) {
            Some(s) => &s.name,
            None => return false,
        },
    };
    !names::in_temp(name)
}

fn publishable_tables(cat: &Catalog) -> Vec<&Table> {
    let mut v: Vec<&Table> = cat.tables.values().filter(|t| publishable(cat, t.oid)).collect();
    v.sort_by_key(|t| t.oid);
    v
}

/// GetPubPartitionOptionRelations(PUBLICATION_PART_LEAF)
fn leaves<'c>(cat: &'c Catalog, t: &'c Table) -> Vec<&'c Table> {
    if t.partitioned() { cat.inheritors(t).into_iter().filter(|t| !t.partitioned()).collect() } else { vec![t] }
}

/// The tables whose changes a publication publishes
/// (GetAllPublicationRelations(), GetIncludedPublicationRelations(),
/// GetAllSchemaPublicationRelations())
fn relations<'c>(cat: &'c Catalog, p: &Publication) -> Vec<&'c Table> {
    let below = |t: &'c Table| if p.via_root { vec![t] } else { leaves(cat, t) };
    let named = |except: bool| p.tables.iter().filter(move |m| m.except == except).filter_map(|m| cat.table_by_oid(m.rel)).flat_map(below).collect::<Vec<_>>();
    if p.all_tables {
        let not = named(true);
        let mut v = publishable_tables(cat);
        v.retain(|t| if p.via_root { t.bound.is_none() } else { !t.partitioned() });
        v.retain(|t| !not.iter().any(|x| x.oid == t.oid));
        // (those that are partitioned come last)
        v.sort_by_key(|t| t.partitioned());
        return v;
    }
    let mut v = named(false);
    // GetSchemaPublicationRelations()
    let inside = |s: u32| move |t: &&Table| cat.schemas.get(names::schema_of(&t.name)).is_some_and(|x| x.oid == s);
    for (_, s) in &p.schemas {
        let all: Vec<&Table> = publishable_tables(cat).into_iter().filter(inside(*s)).collect();
        v.extend(all.iter().filter(|t| !t.partitioned()));
        v.extend(all.iter().filter(|t| t.partitioned()).flat_map(|t| below(t)));
    }
    let mut seen = std::collections::HashSet::new();
    v.retain(|t| seen.insert(t.oid));
    v
}

/// is_table_publishable_in_publication()
fn publishes(cat: &Catalog, p: &Publication, t: &Table) -> bool {
    if !p.via_root && t.partitioned() {
        return false;
    }
    let ancestors = cat.ancestors(t);
    if p.all_tables {
        return !(p.via_root && t.bound.is_some()) && p.table(ancestors.last().map_or(t.oid, |a| a.oid)).is_none();
    }
    if p.topmost(cat, &ancestors).is_some() {
        return !p.via_root;
    }
    p.table(t.oid).is_some() || p.has_schema_of(cat, t)
}

/// pg_get_publication_tables()
pub fn tables(cat: &Catalog, names: &[Datum], target: Option<u32>) -> PgResult<Vec<Row>> {
    let target = match target {
        Some(o) => match cat.table_by_oid(o).filter(|t| publishable(cat, t.oid)) {
            Some(t) => Some(t),
            None => return Ok(vec![]),
        },
        None => None,
    };
    let list: Vec<String> = match names {
        [Datum::Array(a), ..] => a.items.iter().filter_map(Datum::to_text).collect(),
        // (VARIADIC)
        list => list.iter().filter_map(Datum::to_text).collect(),
    };
    let mut found: Vec<(&Publication, &Table)> = Vec::new();
    let mut via_root = false;
    for n in &list {
        let Some(p) = by_name(cat, n) else {
            // (with a table given, one that is not there is passed over)
            if target.is_some() {
                continue;
            }
            return Err(missing(n));
        };
        match target {
            Some(t) => found.extend(publishes(cat, p, t).then_some((p, t))),
            None => found.extend(relations(cat, p).into_iter().map(|t| (p, t))),
        }
        via_root |= p.via_root;
    }
    if via_root {
        // filter_partitions()
        let there: Vec<u32> = found.iter().map(|x| x.1.oid).collect();
        found.retain(|x| !cat.ancestors(x.1).iter().any(|a| there.contains(&a.oid)));
    }
    let row = |(p, t): (&Publication, &Table)| {
        let own = if p.all_tables || p.has_schema_of(cat, t) { None } else { p.table(t.oid) };
        let attrs: Vec<usize> = match own.and_then(|m| m.columns.as_ref()) {
            Some(c) => numbers(t, c),
            None => (0..t.columns.len()).filter(|&i| t.columns[i].generated.is_none_or(|g| g == 's' && p.gencols == 's')).collect(),
        };
        let attrs = if attrs.is_empty() { Datum::Null } else { int2vector(&attrs) };
        let qual = own.filter(|m| m.filter.is_some()).map_or(Datum::Null, |m| Datum::Text(filter_ref(m.oid)));
        vec![Datum::Oid(p.oid), Datum::Oid(t.oid), attrs, qual]
    };
    Ok(found.into_iter().map(row).collect())
}

/// pg_get_publication_sequences()
pub fn sequences(cat: &Catalog, name: &str) -> PgResult<Vec<Row>> {
    let p = by_name(cat, name).ok_or_else(|| missing(name))?;
    let mut v: Vec<u32> = if p.all_sequences { cat.sequences.values().map(|s| s.oid).filter(|o| publishable(cat, *o)).collect() } else { vec![] };
    v.sort_unstable();
    Ok(v.into_iter().map(|o| vec![Datum::Oid(o)]).collect())
}

fn int2vector(columns: &[usize]) -> Datum {
    crate::syscat::int2vec(columns.iter().map(|i| *i as i64 + 1).collect())
}

/// Places of columns, in the order of the table
pub fn numbers(t: &Table, columns: &[String]) -> Vec<usize> {
    (0..t.columns.len()).filter(|&i| columns.contains(&t.columns[i].name)).collect()
}

/// prqual, as pg_get_expr() reads it
pub fn filter_ref(oid: u32) -> String {
    format!("{{PUBLICATIONREL :oid {oid}}}")
}

// ----------------------------------------------------------------------
// The commands
// ----------------------------------------------------------------------

/// PublicationRelInfo
struct Rel<'a> {
    t: &'a Table,
    of: &'a PubTable,
    filter: Option<Expr>,
}

#[derive(Default)]
struct Options {
    /// insert, update, delete, truncate
    publish: Option<[bool; 4]>,
    via_root: Option<bool>,
    gencols: Option<char>,
}

/// parse_publication_options()
fn parse_options(list: &[(DefElem, Loc)]) -> PgResult<Options> {
    let mut o = Options::default();
    for (d, loc) in list {
        let conflict = || Err(errpos(PgError::new(code::SYNTAX_ERROR, "conflicting or redundant options"), loc.get()));
        match d.name.as_str() {
            "publish" => {
                if o.publish.is_some() {
                    return conflict();
                }
                let text = def_string(d)?;
                let words = if text.trim().is_empty() { Some(vec![]) } else { names::split_identifiers(&text) };
                let Some(words) = words else {
                    return pg_err!(code::SYNTAX_ERROR, "invalid list syntax in parameter \"publish\"");
                };
                let mut on = [false; 4];
                for w in words {
                    match ["insert", "update", "delete", "truncate"].iter().position(|x| *x == w) {
                        Some(i) => on[i] = true,
                        None => return pg_err!(code::SYNTAX_ERROR, "unrecognized value for publication option \"publish\": \"{w}\""),
                    }
                }
                o.publish = Some(on);
            }
            VIA_ROOT => {
                if o.via_root.is_some() {
                    return conflict();
                }
                o.via_root = Some(def_bool(d)?);
            }
            "publish_generated_columns" => {
                if o.gencols.is_some() {
                    return conflict();
                }
                // defGetGeneratedColsOption()
                let v = if d.arg.is_some() { def_string(d)? } else { String::new() };
                o.gencols = match v.to_ascii_lowercase().as_str() {
                    "none" => Some('n'),
                    "stored" => Some('s'),
                    _ => {
                        return Err(PgError::new(code::SYNTAX_ERROR, format!("invalid value for publication parameter \"publish_generated_columns\": \"{v}\""))
                            .with_detail("Valid values are \"none\" and \"stored\"."));
                    }
                };
            }
            n => return pg_err!(code::SYNTAX_ERROR, "unrecognized publication parameter: \"{n}\""),
        }
    }
    Ok(o)
}

impl Options {
    fn set(&self, p: &mut Publication) {
        if let Some([i, u, d, t]) = self.publish {
            (p.insert, p.update, p.delete, p.truncate) = (i, u, d, t);
        }
        p.via_root = self.via_root.unwrap_or(p.via_root);
        p.gencols = self.gencols.unwrap_or(p.gencols);
    }
    fn ignored(&self, r: &mut ExecResult) {
        if self.publish.is_some() || self.via_root.is_some() || self.gencols.is_some() {
            r.notices.push(("NOTICE", "publication parameters are not applicable to sequence synchronization and will be ignored for sequences\u{1}\u{1}\u{1}55000".into()));
        }
    }
}

/// ObjectsInPublicationToOids(): the schemas
fn schema_oids(cat: &Catalog, o: &PublicationObjects) -> PgResult<Vec<(String, u32)>> {
    let mut out: Vec<(String, u32)> = Vec::new();
    for x in &o.objects {
        let name = match x {
            PubObject::Table(_) => continue,
            PubObject::Schema(n) => n.clone(),
            PubObject::CurrentSchema => match names::path().schemas.iter().find(|s| names::schema_exists(s)) {
                Some(s) => s.clone(),
                None => return pg_err!("3F000", "no schema has been selected for CURRENT_SCHEMA"),
            },
        };
        let oid = crate::syscat::namespaces(cat).into_iter().find(|n| n.1 == name).map(|n| n.0).ok_or_else(|| names::no_schema(&name))?;
        if !out.iter().any(|x| x.1 == oid) {
            out.push((name, oid));
        }
    }
    Ok(out)
}

/// table_openrv() and check_publication_add_relation()
fn open<'c>(cat: &'c Catalog, of: &PubTable) -> PgResult<Result<&'c Table, PgError>> {
    let key = &of.name;
    let refuse = |schema: &str, name: &str, why: &str| {
        let m = if of.except { format!("cannot specify relation \"{schema}.{name}\" in the publication EXCEPT clause") } else { format!("cannot add relation \"{name}\" to publication") };
        PgError::new(INVALID, m).with_detail(format!("This operation is not supported for {why}."))
    };
    if let Some(d) = crate::syscat::lookup(key) {
        let schema = if names::schema_of(key) == "information_schema" { "information_schema" } else { "pg_catalog" };
        return Ok(Err(refuse(schema, d.name, if d.kind == 'v' { "views" } else { "system tables" })));
    }
    let (schema, name) = (names::schema_of(key), names::bare(key));
    if let Some(t) = cat.tables.get(key) {
        return Ok(if of.except && t.bound.is_some() {
            Err(refuse(schema, name, "individual partitions"))
        } else if t.matview.is_some() {
            Err(refuse(schema, name, "materialized views"))
        } else if t.foreign.is_some() {
            Err(refuse(schema, name, "foreign tables"))
        } else if names::in_temp(key) {
            Err(refuse(schema, name, "temporary tables"))
        } else if t.unlogged {
            Err(refuse(schema, name, "unlogged tables"))
        } else {
            Ok(t)
        });
    }
    if cat.views.contains_key(key) {
        return Ok(Err(refuse(schema, name, "views")));
    }
    if cat.sequences.contains_key(key) {
        return Ok(Err(refuse(schema, name, "sequences")));
    }
    if cat.index_owner(key).is_some() {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot open relation \"{name}\"")).with_detail("This operation is not supported for indexes."));
    }
    Err(cat.missing(key))
}

/// OpenTableList(). `adding`: check also what kinds of relations they are
fn open_tables<'a>(cat: &'a Catalog, o: &'a PublicationObjects, adding: bool) -> PgResult<Vec<Rel<'a>>> {
    let mut out: Vec<Rel<'a>> = Vec::new();
    let mut late = None;
    for of in o.objects.iter().filter_map(|x| if let PubObject::Table(t) = x { Some(t) } else { None }) {
        let t = match open(cat, of)? {
            Ok(t) => t,
            Err(e) => {
                let gone = PgError::new(code::UNDEFINED_OBJECT, format!("relation \"{}\" is not part of the publication", names::bare(&of.name)));
                late.get_or_insert(if adding { e } else { gone });
                continue;
            }
        };
        let conflict = |out: &[Rel], x: &Table, shown: &Table| {
            let there = out.iter().find(|r| r.t.oid == x.oid)?;
            let twice = |what: &str| Some(PgError::new(code::DUPLICATE_OBJECT, format!("conflicting or redundant {what} for table \"{}\"", names::bare(&shown.name))));
            if of.filter.is_some() || there.of.filter.is_some() {
                return twice("WHERE clauses");
            }
            if of.columns.is_some() || there.of.columns.is_some() {
                return twice("column lists");
            }
            None
        };
        if out.iter().any(|r| r.t.oid == t.oid) {
            match conflict(&out, t, t) {
                Some(e) => return Err(e),
                None => continue,
            }
        }
        out.push(Rel { t, of, filter: None });
        if of.only || t.partitioned() {
            continue;
        }
        // (the message names the table that was opened last)
        let mut last = t;
        for c in cat.inheritors(t).into_iter().skip(1) {
            if out.iter().any(|r| r.t.oid == c.oid) {
                match conflict(&out, c, last) {
                    Some(e) => return Err(e),
                    None => continue,
                }
            }
            last = c;
            out.push(Rel { t: c, of, filter: None });
        }
    }
    match late {
        Some(e) => Err(e),
        None => Ok(out),
    }
}

/// TransformPubWhereClauses()
fn transform_filters(cat: &Catalog, info: &SessionInfo, rels: &mut [Rel], via_root: bool) -> PgResult<()> {
    for r in rels {
        let Some(e) = &r.of.filter else { continue };
        if !via_root && r.t.partitioned() {
            return Err(PgError::new(INVALID, format!("cannot use publication WHERE clause for relation \"{}\"", names::bare(&r.t.name)))
                .with_detail(format!("WHERE clause cannot be used for a partitioned table when {VIA_ROOT} is false.")));
        }
        check_simple(r.t, e)?;
        let mut b = Binder::plain(cat, info);
        b.push_table_scope(r.t, None);
        b.set_expr_kind("WHERE");
        b.bind_bool(e, "PUBLICATION WHERE")?;
        check_filter(cat, info, r.t, e, None)?;
        let mut e = e.clone();
        expand(r.t, &mut e);
        r.filter = Some(e);
    }
    Ok(())
}

fn not_simple(detail: &str, at: Option<usize>) -> PgError {
    errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "invalid publication WHERE expression").with_detail(detail), at)
}

const ONLY: &str = "Only columns, constants, built-in operators, built-in data types, built-in collations, and immutable built-in functions are allowed.";

/// check_simple_rowfilter_expr(): what the text alone tells
fn check_simple(t: &Table, e: &Expr) -> PgResult<()> {
    let mut bad = None;
    crate::analyze::walk_expr(e, &mut |x| {
        if let Expr::ColumnRef(p, loc) = x
            && let Some(n) = p.last()
            && matches!(n.as_str(), "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid")
            && t.column_index(n).is_none()
        {
            bad.get_or_insert(not_simple("System columns are not allowed.", loc.get()));
        }
    });
    bad.map_or(Ok(()), Err)
}

/// check_simple_rowfilter_expr_walker(). The nodes have no places here, so
/// each part of the text is looked at by itself
fn check_filter(cat: &Catalog, info: &SessionInfo, t: &Table, e: &Expr, at: Option<usize>) -> PgResult<()> {
    let columns = crate::conflict::columns(t);
    let node = |e: &Expr| crate::viewdef::table_expression(cat, info, names::bare(&t.name), &columns, e);
    let mut bad = None;
    crate::analyze::walk_expr(e, &mut |x| {
        if bad.is_some() {
            return;
        }
        let place = at.or_else(|| x.location());
        // (parts that mean nothing alone are part of the whole)
        if let Ok(n) = node(x)
            && let Some(d) = refused(&n)
        {
            bad = Some(not_simple(d, place));
        } else if let Expr::ColumnRef(p, _) = x
            && let Some(c) = p.last().and_then(|n| t.columns.iter().find(|c| c.name == *n))
            && c.generated == Some('v')
            && let Some(g) = &c.default
        {
            // expand_generated_columns_in_expr()
            bad = check_filter(cat, info, t, g, Some(usize::MAX)).err().map(|e| PgError { position: None, ..e });
        }
    });
    if let Some(e) = bad {
        return Err(e);
    }
    // the coercions
    let mut inner = None;
    node(e)?.map(&mut |n| {
        inner = inner.or_else(|| refused(n));
        None
    });
    inner.map_or(Ok(()), |d| Err(not_simple(d, at.or_else(|| e.location()))))
}

/// Why is the node not allowed?
fn refused(n: &Node) -> Option<&'static str> {
    const OPERATORS: &str = "User-defined operators are not allowed.";
    const FUNCTIONS: &str = "User-defined or built-in mutable functions are not allowed.";
    let mutable = |f: u32| f >= FIRST_NORMAL_OID || pgcat::proc_row(f).is_some_and(|p| p.volatile != 'i');
    let mut function = false;
    match n {
        Node::OpExpr { opno, .. } | Node::DistinctExpr { opno, .. } | Node::NullIfExpr { opno, .. } | Node::ScalarArrayOpExpr { opno, .. } => {
            if *opno >= FIRST_NORMAL_OID {
                return Some(OPERATORS);
            }
            function = pgcat::oper_row(*opno).is_some_and(|o| mutable(o.code));
        }
        Node::FuncExpr { funcid, .. } => function = mutable(*funcid),
        Node::RowCompare { ops, eqs, .. } => {
            if ops.iter().chain(eqs).any(|o| matches!(o, Node::OpExpr { opno, .. } if *opno >= FIRST_NORMAL_OID)) {
                return Some(OPERATORS);
            }
        }
        Node::Var { .. }
        | Node::Const { .. }
        | Node::BoolExpr { .. }
        | Node::RelabelType { .. }
        | Node::CollateExpr { .. }
        | Node::CaseExpr { .. }
        | Node::CaseTestExpr { .. }
        | Node::ArrayExpr { .. }
        | Node::RowExpr { .. }
        | Node::CoalesceExpr { .. }
        | Node::MinMaxExpr { .. }
        | Node::NullTest { .. }
        | Node::BooleanTest { .. } => {}
        _ => return Some(ONLY),
    }
    if expr_type(n) >= FIRST_NORMAL_OID {
        return Some("User-defined types are not allowed.");
    }
    function.then_some(FUNCTIONS)
}

/// Bare names of columns, and expand_generated_columns_in_expr() for
/// virtual ones
fn expand(t: &Table, e: &mut Expr) {
    if let Expr::ColumnRef(p, _) = e {
        let name = p.last().cloned().unwrap_or_default();
        match t.columns.iter().find(|c| c.name == name) {
            Some(c) if c.generated == Some('v') => {
                if let Some(g) = &c.default {
                    let mut g = g.clone();
                    expand(t, &mut g);
                    *e = g;
                }
            }
            Some(_) => *p = vec![name],
            None => {}
        }
        return;
    }
    e.for_each_child_mut(&mut |c| expand(t, c));
}

/// CheckPubRelationColumnList()
fn check_lists(pub_name: &str, rels: &[Rel], schemas: bool, via_root: bool) -> PgResult<()> {
    for r in rels.iter().filter(|r| r.of.columns.is_some()) {
        let bad = |d: String| Err(PgError::new(INVALID, format!("cannot use column list for relation \"{}.{}\" in publication \"{pub_name}\"", names::schema_of(&r.t.name), names::bare(&r.t.name))).with_detail(d));
        if schemas {
            return bad("Column lists cannot be specified in publications containing FOR TABLES IN SCHEMA elements.".into());
        }
        if !via_root && r.t.partitioned() {
            return bad(format!("Column lists cannot be specified for partitioned tables when {VIA_ROOT} is false."));
        }
    }
    Ok(())
}

/// pub_collist_validate(): in the order of the table
fn column_list(t: &Table, list: &Option<Vec<String>>) -> PgResult<Option<Vec<String>>> {
    let Some(list) = list else { return Ok(None) };
    let mut places: Vec<usize> = Vec::new();
    for c in list {
        let Some(i) = t.column_index(c) else {
            if matches!(c.as_str(), "ctid" | "xmin" | "xmax" | "cmin" | "cmax" | "tableoid") {
                return pg_err!("42P10", "cannot use system column \"{c}\" in publication column list");
            }
            return pg_err!(code::UNDEFINED_COLUMN, "column \"{c}\" of relation \"{}\" does not exist", names::bare(&t.name));
        };
        if t.columns[i].generated == Some('v') {
            return pg_err!("42P10", "cannot use virtual generated column \"{c}\" in publication column list");
        }
        if places.contains(&i) {
            return pg_err!(code::DUPLICATE_OBJECT, "duplicate column \"{c}\" in publication column list");
        }
        places.push(i);
    }
    places.sort_unstable();
    Ok(Some(places.into_iter().map(|i| t.columns[i].name.clone()).collect()))
}

/// PublicationAddTables(), publication_add_relation()
fn add_tables(storage: &Storage, cat: &Catalog, info: &SessionInfo, p: &mut Publication, rels: &[Rel], quiet: bool) -> PgResult<()> {
    for r in rels {
        let name = names::bare(&r.t.name);
        if !cat.sec.owns(info.me.role, CLASS_REL, r.t.oid) {
            return Err(not_owner(acl::table_kind(r.t), name));
        }
        if p.table(r.t.oid).is_some() {
            if quiet {
                continue;
            }
            return pg_err!(code::DUPLICATE_OBJECT, "relation \"{name}\" is already member of publication \"{}\"", p.name);
        }
        let columns = column_list(r.t, &r.of.columns)?;
        p.tables.push(Member { oid: storage.alloc_oid(), rel: r.t.oid, except: r.of.except, columns, filter: r.filter.clone() });
    }
    Ok(())
}

/// PublicationAddSchemas(), publication_add_schema()
fn add_schemas(storage: &Storage, p: &mut Publication, schemas: &[(String, u32)], quiet: bool) -> PgResult<()> {
    for (name, oid) in schemas {
        if p.schemas.iter().any(|s| s.1 == *oid) {
            if quiet {
                continue;
            }
            return pg_err!(code::DUPLICATE_OBJECT, "schema \"{name}\" is already member of publication \"{}\"", p.name);
        }
        let bad = |d: &str| Err(PgError::new(INVALID, format!("cannot add schema \"{name}\" to publication")).with_detail(d));
        if matches!(name.as_str(), "pg_catalog" | "pg_toast") {
            return bad("This operation is not supported for system schemas.");
        }
        if names::is_temp(name) {
            return bad("Temporary schemas cannot be replicated.");
        }
        p.schemas.push((storage.alloc_oid(), *oid));
    }
    Ok(())
}

fn may_create(cat: &Catalog, info: &SessionInfo, role: u32) -> PgResult<()> {
    if cat.sec.allows(Kind::Database, CLASS_DATABASE, crate::syscat::DATABASE_OID, role, CREATE) { Ok(()) } else { Err(acl::denied(Kind::Database, &info.database)) }
}

/// CreatePublication()
fn create(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, objects: &PublicationObjects, options: &[(DefElem, Loc)]) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("CREATE PUBLICATION");
    let me = info.me.role;
    may_create(cat, info, me)?;
    let all = objects.all_tables || objects.all_sequences;
    let superuser = cat.sec.is_superuser(me);
    if all && !superuser {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to create a FOR ALL TABLES or ALL SEQUENCES publication");
    }
    if by_name(cat, name).is_some() {
        return pg_err!(code::DUPLICATE_OBJECT, "publication \"{name}\" already exists");
    }
    let o = parse_options(options)?;
    if objects.all_sequences {
        o.ignored(&mut r);
    }
    let mut p = Publication {
        oid: storage.alloc_oid(),
        name: name.to_string(),
        all_tables: objects.all_tables,
        all_sequences: objects.all_sequences,
        insert: true,
        update: true,
        delete: true,
        truncate: true,
        via_root: false,
        gencols: 'n',
        tables: vec![],
        schemas: vec![],
        comment: None,
    };
    o.set(&mut p);
    let schemas = schema_oids(cat, objects)?;
    if !schemas.is_empty() && !superuser {
        return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to create FOR TABLES IN SCHEMA publication");
    }
    let mut rels = open_tables(cat, objects, true)?;
    transform_filters(cat, info, &mut rels, p.via_root)?;
    check_lists(name, &rels, !schemas.is_empty(), p.via_root)?;
    add_tables(storage, cat, info, &mut p, &rels, true)?;
    add_schemas(storage, &mut p, &schemas, true)?;
    p.store(storage, txn)?;
    crate::roles::own(storage, txn, cat, CLASS_PUBLICATION, p.oid, me)?;
    if info.settings.get("wal_level").is_some_and(|l| l == "minimal") {
        r.notices.push(("WARNING", "logical decoding must be enabled to publish logical changes\u{1}\u{1}Before creating subscriptions, ensure that \"wal_level\" is set to \"replica\" or higher.\u{1}55000".into()));
    }
    Ok(r)
}

/// AlterPublicationOptions()
fn set_options(cat: &Catalog, p: &mut Publication, options: &[(DefElem, Loc)], r: &mut ExecResult) -> PgResult<()> {
    let o = parse_options(options)?;
    if p.all_sequences {
        o.ignored(r);
    }
    if !p.all_tables && o.via_root == Some(false) {
        for m in p.tables.iter().filter(|m| !m.except && (m.filter.is_some() || m.columns.is_some())) {
            let Some(t) = cat.table_by_oid(m.rel).filter(|t| t.partitioned()) else { continue };
            let what = if m.filter.is_some() { "WHERE clause" } else { "column list" };
            return Err(PgError::new(INVALID, format!("cannot set parameter \"{VIA_ROOT}\" to false for publication \"{}\"", p.name))
                .with_detail(format!("The publication contains a {what} for partitioned table \"{}\", which is not allowed when \"{VIA_ROOT}\" is false.", names::bare(&t.name))));
        }
    }
    o.set(p);
    Ok(())
}

/// CheckAlterPublication()
fn check_alter(p: &Publication, superuser: bool, action: PubAction, o: &PublicationObjects, schemas: bool) -> PgResult<()> {
    let tables = o.objects.iter().any(|x| matches!(x, PubObject::Table(t) if !t.except));
    let refuse = |m: &str| Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, m));
    if action != PubAction::Drop && schemas && !superuser {
        return refuse("must be superuser to add or set schemas");
    }
    if o.all_tables && !superuser {
        return refuse("must be superuser to set ALL TABLES");
    }
    if o.all_sequences && !superuser {
        return refuse("must be superuser to set ALL SEQUENCES");
    }
    let whole = match (p.all_tables, p.all_sequences) {
        (true, true) => Some("ALL TABLES, ALL SEQUENCES"),
        (true, false) => Some("ALL TABLES"),
        (false, true) => Some("ALL SEQUENCES"),
        _ => None,
    };
    for (given, what) in [(schemas, "Schemas"), (tables, "Tables or sequences")] {
        if let Some(w) = whole.filter(|_| given) {
            return Err(PgError::new(NOT_READY, format!("publication \"{}\" is defined as FOR {w}", p.name)).with_detail(format!("{what} cannot be added to or dropped from FOR {w} publications.")));
        }
    }
    if (o.all_tables || o.all_sequences) && (p.tables.iter().any(|m| !m.except) || !p.schemas.is_empty()) {
        let what = if o.all_tables { "ALL TABLES" } else { "ALL SEQUENCES" };
        return Err(PgError::new(NOT_READY, format!("publication \"{}\" does not support {what} operations", p.name))
            .with_detail("This operation requires the publication to be defined as FOR ALL TABLES/SEQUENCES or to be empty."));
    }
    Ok(())
}

/// AlterPublicationTables(), AlterPublicationSchemas() and
/// AlterPublicationAllFlags()
fn alter_objects(storage: &Storage, cat: &Catalog, info: &SessionInfo, p: &mut Publication, action: PubAction, o: &PublicationObjects) -> PgResult<()> {
    let schemas = schema_oids(cat, o)?;
    check_alter(p, cat.sec.is_superuser(info.me.role), action, o, !schemas.is_empty())?;
    let mut rels = open_tables(cat, o, action != PubAction::Drop)?;
    let all = o.all_tables || o.all_sequences;
    match action {
        PubAction::Add => {
            transform_filters(cat, info, &mut rels, p.via_root)?;
            check_lists(&p.name, &rels, !schemas.is_empty() || !p.schemas.is_empty(), p.via_root)?;
            add_tables(storage, cat, info, p, &rels, false)?;
            if !schemas.is_empty() && p.tables.iter().any(|m| m.columns.is_some()) {
                return Err(PgError::new(INVALID, format!("cannot add schema to publication \"{}\"", p.name)).with_detail("Schemas cannot be added if any tables that specify a column list are already part of the publication."));
            }
            add_schemas(storage, p, &schemas, false)?;
        }
        PubAction::Drop => {
            // PublicationDropTables(), PublicationDropSchemas()
            for r in &rels {
                if r.of.columns.is_some() {
                    return pg_err!(code::SYNTAX_ERROR, "column list must not be specified in ALTER PUBLICATION ... DROP");
                }
                if p.table(r.t.oid).is_none() {
                    return pg_err!(code::UNDEFINED_OBJECT, "relation \"{}\" is not part of the publication", names::bare(&r.t.name));
                }
                if r.of.filter.is_some() {
                    return pg_err!(code::SYNTAX_ERROR, "cannot use a WHERE clause when removing a table from a publication");
                }
                p.tables.retain(|m| m.rel != r.t.oid);
            }
            for (name, oid) in &schemas {
                if !p.schemas.iter().any(|s| s.1 == *oid) {
                    return pg_err!(code::UNDEFINED_OBJECT, "tables from schema \"{name}\" are not part of the publication");
                }
                p.schemas.retain(|s| s.1 != *oid);
            }
        }
        PubAction::Set => {
            if !all {
                transform_filters(cat, info, &mut rels, p.via_root)?;
                check_lists(&p.name, &rels, !schemas.is_empty(), p.via_root)?;
            }
            let mut kept = Vec::new();
            for r in &rels {
                let columns = column_list(r.t, &r.of.columns)?;
                let sql = |e: &Option<Expr>| e.as_ref().map(Expr::to_sql);
                kept.extend(p.table(r.t.oid).filter(|m| m.columns == columns && sql(&m.filter) == sql(&r.filter)).map(|m| m.oid));
            }
            p.tables.retain(|m| kept.contains(&m.oid));
            add_tables(storage, cat, info, p, &rels, true)?;
            p.schemas.retain(|s| schemas.iter().any(|x| x.1 == s.1));
            add_schemas(storage, p, &schemas, true)?;
            if all {
                (p.all_tables, p.all_sequences) = (o.all_tables, o.all_sequences);
            }
        }
    }
    Ok(())
}

pub fn run(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, s: &PublicationStmt) -> PgResult<ExecResult> {
    names::enter(cat, info);
    let name = &s.name;
    if let PublicationCmd::Create { objects, options } = &s.cmd {
        return create(storage, txn, cat, info, name, objects, options);
    }
    let mut r = ExecResult::command("ALTER PUBLICATION");
    let p = by_name(cat, name).ok_or_else(|| missing(name))?;
    let (sec, me) = (&cat.sec, info.me.role);
    let owns = || if sec.owns(me, CLASS_PUBLICATION, p.oid) { Ok(()) } else { Err(not_owner(Kind::Publication, name)) };
    let mut new = p.clone();
    match &s.cmd {
        PublicationCmd::Create { .. } => unreachable!(),
        PublicationCmd::Options(o) => {
            owns()?;
            set_options(cat, &mut new, o, &mut r)?;
        }
        PublicationCmd::Objects(action, o) => {
            owns()?;
            alter_objects(storage, cat, info, &mut new, *action, o)?;
        }
        PublicationCmd::Rename(to) => {
            // AlterObjectRename_internal()
            if !sec.is_superuser(me) {
                owns()?;
                may_create(cat, info, me)?;
            }
            if by_name(cat, to).is_some() {
                return pg_err!(code::DUPLICATE_OBJECT, "publication \"{to}\" already exists");
            }
            new.name = to.clone();
        }
        PublicationCmd::Owner(to) => {
            // AlterPublicationOwner_internal()
            let to = crate::roles::role_oid(cat, info, to)?;
            if to == sec.owner(CLASS_PUBLICATION, p.oid) {
                return Ok(r);
            }
            if !sec.is_superuser(me) {
                owns()?;
                sec.check_can_set_role(me, to)?;
                may_create(cat, info, to)?;
                if !sec.is_superuser(to) && (p.all_tables || p.all_sequences || !p.schemas.is_empty()) {
                    return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to change owner of publication \"{name}\""))
                        .with_hint("The owner of a FOR ALL TABLES or ALL SEQUENCES or TABLES IN SCHEMA publication must be a superuser."));
                }
            }
            crate::roles::own(storage, txn, cat, CLASS_PUBLICATION, p.oid, to)?;
            return Ok(r);
        }
    }
    p.edit(storage, txn, |x| *x = new)?;
    Ok(r)
}

/// DROP PUBLICATION
pub fn drop(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, list: &[String], if_exists: bool) -> PgResult<ExecResult> {
    let mut r = ExecResult::command("DROP PUBLICATION");
    let mut gone: Vec<&Publication> = Vec::new();
    for n in list {
        match by_name(cat, n) {
            Some(p) if !cat.sec.owns(info.me.role, CLASS_PUBLICATION, p.oid) => return Err(not_owner(Kind::Publication, n)),
            Some(p) if gone.iter().any(|g| g.oid == p.oid) => {}
            Some(p) => gone.push(p),
            None if if_exists => r.notices.push(("NOTICE", format!("publication \"{n}\" does not exist, skipping"))),
            None => return Err(missing(n)),
        }
    }
    gone.iter().try_for_each(|p| p.remove(storage, txn))?;
    Ok(r)
}

/// COMMENT ON PUBLICATION
pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, name: &str, text: Option<String>) -> PgResult<ExecResult> {
    let p = by_name(cat, name).ok_or_else(|| missing(name))?;
    if !cat.sec.owns(info.me.role, CLASS_PUBLICATION, p.oid) {
        return Err(not_owner(Kind::Publication, name));
    }
    p.edit(storage, txn, |p| p.comment = text)?;
    Ok(ExecResult::command("COMMENT"))
}

// ----------------------------------------------------------------------
// UPDATE and DELETE of a table that is published
// ----------------------------------------------------------------------

/// The columns of the replica identity's index (INDEX_ATTR_BITMAP_IDENTITY_KEY)
/// None: there is no index
fn identity(t: &Table) -> Option<Vec<usize>> {
    match t.replident {
        'i' => t.indexes.iter().find(|i| i.more.as_ref().is_some_and(|m| m.replident)).map(|i| i.columns.clone()).or_else(|| {
            // (the index of a constraint)
            t.unique.iter().find(|u| u.more.as_ref().is_some_and(|m| m.replident)).map(|u| u.columns.clone())
        }),
        'd' => t.unique.iter().find(|u| u.primary && !u.deferrable).map(|u| u.columns.clone()),
        _ => None,
    }
}

/// CheckCmdReplicaIdentity()
pub fn check_identity(cat: &Catalog, t: &Table, update: bool) -> PgResult<()> {
    if cat.publications.is_empty() || t.partitioned() || !publishable(cat, t.oid) {
        return Ok(());
    }
    // RelationBuildPublicationDesc()
    let ancestors = cat.ancestors(t);
    let top = ancestors.last().map_or(t.oid, |a| a.oid);
    let mine = |p: &&Publication| {
        let named = |t: &Table| p.includes(t.oid) || p.has_schema_of(cat, t);
        named(t) || ancestors.iter().any(|a| named(a)) || p.all_tables && !p.table(top).is_some_and(|m| m.except)
    };
    let mut on = cat.publications.iter().filter(mine).filter(|p| if update { p.update } else { p.delete }).peekable();
    if on.peek().is_none() {
        return Ok(());
    }
    let (name, full, index) = (names::bare(&t.name), t.replident == 'f', identity(t));
    let key: Vec<&crate::catalog::Column> = index.iter().flatten().filter_map(|&i| t.columns.get(i)).collect();
    let (mut filter, mut list, mut gen_) = (false, false, false);
    for p in on {
        let of = if p.via_root && t.bound.is_some() { p.topmost(cat, &ancestors).unwrap_or(t) } else { t };
        let m = if p.all_tables { None } else { p.table(of.oid) };
        // pub_rf_contains_invalid_column()
        if !full && let Some(e) = m.and_then(|m| m.filter.as_ref()) {
            filter |= crate::ri::check_columns(of, e).iter().any(|c| !key.iter().any(|k| k.name == *c));
        }
        // pub_contains_invalid_column(): each publication's answer takes
        // the place of the one before
        let columns = m.and_then(|m| m.columns.as_ref());
        let (mut l, mut g) = (false, false);
        if full {
            l = columns.is_some();
            g = t.columns.iter().any(|c| c.generated == Some('v') || c.generated == Some('s') && p.gencols != 's');
        }
        for k in &key {
            match columns {
                None => g |= k.generated == Some('v') || k.generated == Some('s') && p.gencols != 's',
                Some(c) => l |= !c.contains(&k.name),
            }
        }
        if l || g {
            (list, gen_) = (l, g);
        }
    }
    let what = if update { "update" } else { "delete from" };
    let bad = |d: &str| Err(PgError::new("42P10", format!("cannot {what} table \"{name}\"")).with_detail(d));
    if filter {
        return bad("Column used in the publication WHERE expression is not part of the replica identity.");
    }
    if list {
        return bad("Column list used by the publication does not cover the replica identity.");
    }
    if gen_ {
        return bad("Replica identity must not contain unpublished generated columns.");
    }
    if index.is_some() || full {
        return Ok(());
    }
    let (publishes, doing) = if update { ("updates", "updating") } else { ("deletes", "deleting from") };
    Err(PgError::new(NOT_READY, format!("cannot {what} table \"{name}\" because it does not have a replica identity and publishes {publishes}"))
        .with_hint(format!("To enable {doing} the table, set REPLICA IDENTITY using ALTER TABLE.")))
}

/// getObjectDescription() for the classes here
pub fn describe(cat: &Catalog, class: u32, oid: u32) -> Option<String> {
    match class {
        6104 => cat.publications.iter().find(|p| p.oid == oid).map(|p| format!("publication {}", quote_identifier(&p.name))),
        6106 => member(cat, oid).map(|(p, m)| m.describe(cat, p)),
        6237 => cat.publications.iter().find_map(|p| {
            let s = p.schemas.iter().find(|s| s.0 == oid)?;
            Some(format!("publication of schema {} in publication {}", cat.schemas.iter().find(|x| x.1.oid == s.1)?.0, p.name))
        }),
        _ => None,
    }
}
