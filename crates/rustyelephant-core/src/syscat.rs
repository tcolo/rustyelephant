//! System catalogs: pg_catalog and information_schema relations computed
//! from the engine's catalog for each statement, the reg* types' name
//! lookups, and the catalog functions clients rely on (format_type,
//! pg_get_indexdef, pg_get_constraintdef, pg_get_expr, ...).
//!
//! PostgreSQL keeps these as real heap tables; rustyelephant keeps one
//! catalog tree (tree 1) with the CREATE statements, so the familiar
//! relations are views over it, with the same names, column names, types
//! and object ids as in PostgreSQL 19. That is what psql's `\d` family,
//! drivers and ORMs read.
//!
//! Objects PostgreSQL has but the engine models implicitly get derived oids:
//! the primary key index (the table tree itself is index-organized), the
//! sequence behind a serial column, constraints and column defaults.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::names;
use crate::analyze::SessionInfo;
use crate::ast;
use crate::catalog::{Catalog, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::ExecCtx;
use crate::pg_err;
use crate::types::{ArrayVal, DataType, Datum, RegKind, RegName, datum_from_text};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

pub const NS_PG_CATALOG: u32 = 11;
pub const NS_PG_TOAST: u32 = 99;
pub const NS_PUBLIC: u32 = 2200;
pub const NS_INFORMATION_SCHEMA: u32 = 13314;
/// bootstrap superuser oid; every session runs as it
pub const ROLE_OID: u32 = 10;
pub const DATABASE_OID: u32 = 5;
/// owner of the public schema since PostgreSQL 15
pub const ROLE_DATABASE_OWNER: u32 = 6171;
/// table access method of every user table (default_table_access_method)
/// tables report the heap access method, so that pg_dump output restores
/// into PostgreSQL as it is (the storage underneath is OrioleDB-style)
pub const AM_HEAP: u32 = 2;
pub const COLL_DEFAULT: u32 = 100;

// ----------------------------------------------------------------------
// Derived object ids
// ----------------------------------------------------------------------

pub fn pk_index_oid(t: &Table) -> u32 {
    0x4000_0000 | t.oid
}
pub fn seq_oid(t: &Table, attnum: usize) -> u32 {
    0x5000_0000 | ((t.oid << 6) | attnum as u32)
}
/// pg_constraint oids of CHECK and FOREIGN KEY constraints
pub fn check_oid(t: &Table, k: usize) -> u32 {
    0x2000_0000 | ((t.oid & 0x7F_FFFF) << 6) | k as u32
}
pub fn fkey_oid(t: &Table, k: usize) -> u32 {
    0x2800_0000 | ((t.oid & 0x7F_FFFF) << 6) | k as u32
}

/// The CHECK expression as pg_get_constraintdef() prints it
pub fn check_expr_sql(t: &Table, e: &ast::Expr, pretty: bool) -> String {
    let cols: Vec<(String, DataType)> = t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    match crate::parse_expr::cook_check(e, &t.name, &cols) {
        Ok(n) => {
            let names: Vec<String> = cols.into_iter().map(|(n, _)| n).collect();
            crate::ruleutils::deparse_expression_cols(&n, crate::ruleutils::pretty_flags(pretty), false, &names)
        }
        Err(_) => e.to_sql(),
    }
}

/// The expression of a generated column, coerced to its type
fn generated_expr_sql(t: &Table, i: usize, pretty: bool) -> String {
    let c = &t.columns[i];
    let e = c.default.as_ref().expect("a generated column has an expression");
    let cols: Vec<(String, DataType)> = t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    match crate::parse_expr::cook_assigned(e, &t.name, &cols, &c.ty) {
        Ok(n) => {
            let names: Vec<String> = cols.into_iter().map(|(n, _)| n).collect();
            crate::ruleutils::deparse_expression_cols(&n, crate::ruleutils::pretty_flags(pretty), false, &names)
        }
        Err(_) => e.to_sql(),
    }
}

/// The types that CREATE TYPE ... AS (...) made
fn composites(cat: &Catalog) -> Vec<(&crate::pgtype::UserType, &crate::pgtype::Composite)> {
    cat.types.list().into_iter().filter_map(|t| Some((&**t, t.composite().filter(|c| c.alone)?))).collect()
}

/// The CHECK expression of a domain
pub fn domain_check_sql(base: &DataType, e: &ast::Expr, pretty: bool) -> String {
    match crate::parse_expr::cook_check(e, "", &[("value".to_string(), base.clone())]) {
        Ok(n) => crate::ruleutils::deparse_expression_cols(&n, crate::ruleutils::pretty_flags(pretty), false, &[]),
        Err(_) => e.to_sql(),
    }
}

fn domain_check_def(base: &DataType, c: &crate::pgtype::DomainCheck, pretty: bool) -> String {
    format!("CHECK ({}){}", domain_check_sql(base, &c.expr, pretty), if c.valid { "" } else { " NOT VALID" })
}

/// pg_type.typdefault
fn domain_default(base: &DataType, e: &ast::Expr) -> String {
    deparse_default(e, base, false, true)
}

/// pg_get_constraintdef() of a CHECK constraint (pg_get_constraintdef_worker)
pub fn check_def(t: &Table, c: &crate::catalog::CheckConstraint, pretty: bool) -> String {
    let mut s = format!("CHECK ({}){}", check_expr_sql(t, &c.expr, pretty), if c.no_inherit { " NO INHERIT" } else { "" });
    if !c.enforced {
        s.push_str(" NOT ENFORCED");
    } else if c.not_valid {
        s.push_str(" NOT VALID");
    }
    s
}

/// A relation name as generate_relation_name() prints it; always with its
/// schema unless `visible`
pub fn rel_name(name: &str, visible: bool) -> String {
    names::deparsed(name, visible)
}

/// pg_get_constraintdef() of a FOREIGN KEY constraint
pub fn fkey_def(t: &Table, f: &crate::catalog::ForeignKey, visible: bool) -> String {
    use ast::FkAction;
    let mut cols: Vec<String> = f.columns.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
    let mut rcols: Vec<String> = f.ref_columns.iter().map(|c| quote_ident(c)).collect();
    if f.period {
        for c in [cols.last_mut(), rcols.last_mut()].into_iter().flatten() {
            c.insert_str(0, "PERIOD ");
        }
    }
    let mut s = format!("FOREIGN KEY ({}) REFERENCES {}({})", cols.join(", "), rel_name(&f.ref_table, visible), rcols.join(", "));
    if f.match_full {
        s.push_str(" MATCH FULL");
    }
    if f.on_update != FkAction::NoAction {
        s.push_str(&format!(" ON UPDATE {}", f.on_update.sql()));
    }
    if f.on_delete != FkAction::NoAction {
        s.push_str(&format!(" ON DELETE {}", f.on_delete.sql()));
    }
    if let Some(dc) = &f.del_set_cols {
        let v: Vec<String> = dc.iter().map(|&i| quote_ident(&t.columns[i].name)).collect();
        s.push_str(&format!(" ({})", v.join(", ")));
    }
    if f.deferrable {
        s.push_str(" DEFERRABLE");
    }
    if f.deferred {
        s.push_str(" INITIALLY DEFERRED");
    }
    if !f.enforced {
        s.push_str(" NOT ENFORCED");
    } else if f.not_valid {
        s.push_str(" NOT VALID");
    }
    s
}

/// The column numbers a CHECK expression uses (pull_varattnos), ascending
pub fn check_conkey(t: &Table, e: &ast::Expr) -> Vec<i64> {
    let mut v: Vec<i64> = crate::ri::check_columns(t, e).iter().filter_map(|n| t.column_index(n)).map(|i| i as i64 + 1).collect();
    v.sort();
    v
}

/// The referenced table and the index that backs a foreign key's
/// referenced columns
fn fkey_target(cat: &Catalog, f: &crate::catalog::ForeignKey) -> Option<(u32, Vec<i64>, u32)> {
    let p = cat.tables.get(&f.ref_table)?;
    let cols: Vec<usize> = f.ref_columns.iter().map(|n| p.column_index(n)).collect::<Option<Vec<_>>>()?;
    let set: std::collections::BTreeSet<usize> = cols.iter().copied().collect();
    let index = table_indexes(p).into_iter().find(|ix| ix.unique && ix.more.as_ref().is_none_or(|m| m.pred.is_none()) && ix.columns.iter().copied().collect::<std::collections::BTreeSet<_>>() == set).map(|ix| ix.oid).unwrap_or(0);
    Some((p.oid, cols.iter().map(|&c| c as i64 + 1).collect(), index))
}

pub fn constraint_oid(index_oid: u32) -> u32 {
    0x6000_0000 | (index_oid & 0x1FFF_FFFF)
}
pub fn attrdef_oid(t: &Table, attnum: usize) -> u32 {
    rel_attrdef_oid(t.oid, attnum)
}

fn rel_attrdef_oid(rel: u32, attnum: usize) -> u32 {
    0x7000_0000 | ((rel << 6) | attnum as u32)
}

/// Name of a column's NOT NULL constraint (PostgreSQL 18+ keeps these in
/// pg_constraint): given, fixed by a rename, or <table>_<column>_not_null.
pub fn not_null_name(t: &Table, col: &crate::catalog::Column) -> String {
    col.not_null_name.clone().unwrap_or_else(|| {
        let mut n = format!("{}_{}_not_null", names::bare(&t.name), col.name);
        while n.len() > 63 {
            n.pop();
        }
        n
    })
}

/// The oid of a view's _RETURN rule
pub fn rule_oid(view_oid: u32) -> u32 {
    0x3C00_0000 | (view_oid & 0x3FF_FFFF)
}

/// The oids of NOT NULL constraints start here
pub const NOT_NULLS: u32 = 0x3000_0000;

pub fn not_null_oid(t: &Table, attnum: usize) -> u32 {
    NOT_NULLS | ((t.oid << 6) | attnum as u32)
}

/// Name of the sequence a column owns
pub fn seq_name(col: &crate::catalog::Column) -> String {
    col.seq.as_ref().map(|s| s.name.clone()).unwrap_or_default()
}

fn seq_type_oid(ty: &DataType) -> u32 {
    match ty {
        DataType::Int2 => 21,
        DataType::Int4 => 23,
        _ => 20,
    }
}

/// The sequence's data, as the session sees it
fn seq_data(sess: &SessionInfo, s: &crate::catalog::Sequence) -> Option<crate::storage::SeqVal> {
    sess.seq.as_ref().map(|ss| crate::sequence::read_state(&ss.db.storage, s))
}

/// quote_ident() / quote_identifier() (ruleutils.c)
pub fn quote_ident(s: &str) -> String {
    crate::pgcat::quote_identifier(s)
}

/// quote_literal(): backslashes force the E'' form
pub fn quote_literal_e(s: &str) -> String {
    if s.contains('\\') {
        format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''"))
    } else {
        quote_literal(s)
    }
}

pub fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl IndexInfo {
    /// with those of INCLUDE
    pub fn all(&self) -> Vec<usize> {
        crate::indexing::all_columns(&self.columns, self.more.as_deref())
    }
}

/// An index as the catalogs show it: the primary key (the table tree) or
/// a secondary index.
pub struct IndexInfo {
    pub oid: u32,
    pub name: String,
    pub columns: Vec<usize>,
    pub unique: bool,
    pub primary: bool,
    /// see UniqueConstraint::parent
    pub parent: u32,
    pub more: Option<std::sync::Arc<crate::catalog::IndexMore>>,
    /// backing a constraint: (constraint oid, contype)
    pub constraint: Option<(u32, char)>,
}

impl IndexInfo {
    /// The access method
    fn method(&self) -> u32 {
        self.more.as_ref().map_or(0, |m| m.method).max(crate::opclasscmds::BTREE)
    }
}

/// The partitioned table's constraint that a partition's foreign key is
fn parent_fkey(cat: &Catalog, t: &Table, f: &crate::catalog::ForeignKey) -> u32 {
    if f.from == 0 {
        return 0;
    }
    // that of the table right above
    let Some(p) = t.parents.first().and_then(|o| cat.table_by_oid(*o)) else { return 0 };
    let cols: Vec<&String> = f.columns.iter().map(|&i| &t.columns[i].name).collect();
    let hit = p.fkeys.iter().position(|x| x.ref_table == f.ref_table && x.columns.iter().map(|&i| &p.columns[i].name).eq(cols.iter().copied()) && (x.from == f.from || p.oid == f.from));
    hit.map_or(0, |k| fkey_oid(p, k))
}

pub fn table_indexes(t: &Table) -> Vec<IndexInfo> {
    let mut out = Vec::new();
    if let Some(pk) = t.unique.iter().find(|u| u.primary) {
        let oid = pk_index_oid(t);
        out.push(IndexInfo {
            oid,
            name: pk.name.clone(),
            columns: pk.columns.clone(),
            unique: true,
            primary: true,
            parent: pk.parent,
            more: pk.more.clone(),
            constraint: Some((constraint_oid(oid), 'p')),
        });
    }
    for i in &t.indexes {
        out.push(IndexInfo {
            oid: i.oid,
            name: i.name.clone(),
            columns: i.columns.clone(),
            unique: i.unique,
            primary: false,
            parent: i.parent,
            more: i.more.clone(),
            constraint: if i.constraint { Some((constraint_oid(i.oid), if t.unique.iter().any(|u| u.exclude && u.name == i.name) { 'x' } else { 'u' })) } else { None },
        });
    }
    out
}

// ----------------------------------------------------------------------
// Relation definitions (column lists as in PostgreSQL 19, taken from its
// pg_attribute; xid, aclitem[], anyarray and information_schema's domains
// map to the nearest types this server has)
// ----------------------------------------------------------------------

pub struct RelDef {
    pub schema: &'static str,
    pub name: &'static str,
    pub oid: u32,
    /// pg_class.relkind: 'r' table, 'v' view
    pub kind: char,
    pub(crate) spec: &'static str,
    /// a view that is run from its definition: PostgreSQL's
    pub sql: &'static str,
}

macro_rules! rel {
    ($schema:expr, $name:expr, $oid:expr, $kind:expr, $spec:expr) => {
        RelDef { schema: $schema, name: $name, oid: $oid, kind: $kind, spec: $spec, sql: "" }
    };
}

const PC: &str = "pg_catalog";
const IS: &str = "information_schema";

/// The relations whose rows are made here; pgcat/sysviews.rs has the others
static OWN: &[RelDef] = &[
    rel!(PC, "pg_namespace", 2615, 'r', "oid oid, nspname name, nspowner oid, nspacl aclitem[]"),
    rel!(PC, "pg_class", 1259, 'r', "oid oid, relname name, relnamespace oid, reltype oid, reloftype oid, relowner oid, relam oid, relfilenode oid, reltablespace oid, relpages integer, reltuples real, relallvisible integer, relallfrozen integer, reltoastrelid oid, relhasindex boolean, relisshared boolean, relpersistence \"char\", relkind \"char\", relnatts smallint, relchecks smallint, relhasrules boolean, relhastriggers boolean, relhassubclass boolean, relrowsecurity boolean, relforcerowsecurity boolean, relispopulated boolean, relreplident \"char\", relispartition boolean, relrewrite oid, relfrozenxid xid, relminmxid xid, relacl aclitem[], reloptions text[], relpartbound pg_node_tree"),
    rel!(PC, "pg_attribute", 1249, 'r', "attrelid oid, attname name, atttypid oid, attlen smallint, attnum smallint, atttypmod integer, attndims smallint, attbyval boolean, attalign \"char\", attstorage \"char\", attcompression \"char\", attnotnull boolean, atthasdef boolean, atthasmissing boolean, attidentity \"char\", attgenerated \"char\", attisdropped boolean, attislocal boolean, attinhcount smallint, attcollation oid, attstattarget smallint, attacl aclitem[], attoptions text[], attfdwoptions text[], attmissingval text[]"),
    rel!(PC, "pg_type", 1247, 'r', "oid oid, typname name, typnamespace oid, typowner oid, typlen smallint, typbyval boolean, typtype \"char\", typcategory \"char\", typispreferred boolean, typisdefined boolean, typdelim \"char\", typrelid oid, typsubscript regproc, typelem oid, typarray oid, typinput regproc, typoutput regproc, typreceive regproc, typsend regproc, typmodin regproc, typmodout regproc, typanalyze regproc, typalign \"char\", typstorage \"char\", typnotnull boolean, typbasetype oid, typtypmod integer, typndims integer, typcollation oid, typdefaultbin pg_node_tree, typdefault text, typacl aclitem[]"),
    rel!(PC, "pg_index", 2610, 'r', "indexrelid oid, indrelid oid, indnatts smallint, indnkeyatts smallint, indisunique boolean, indnullsnotdistinct boolean, indisprimary boolean, indisexclusion boolean, indimmediate boolean, indisclustered boolean, indisvalid boolean, indcheckxmin boolean, indisready boolean, indislive boolean, indisreplident boolean, indkey int2vector, indcollation oidvector, indclass oidvector, indoption int2vector, indexprs pg_node_tree, indpred pg_node_tree"),
    rel!(PC, "pg_constraint", 2606, 'r', "oid oid, conname name, connamespace oid, contype \"char\", condeferrable boolean, condeferred boolean, conenforced boolean, convalidated boolean, conrelid oid, contypid oid, conindid oid, conparentid oid, confrelid oid, confupdtype \"char\", confdeltype \"char\", confmatchtype \"char\", conislocal boolean, coninhcount smallint, connoinherit boolean, conperiod boolean, conkey smallint[], confkey smallint[], conpfeqop oid[], conppeqop oid[], conffeqop oid[], confdelsetcols smallint[], conexclop oid[], conbin pg_node_tree"),
    rel!(PC, "pg_opclass", 2616, 'r', "oid oid, opcmethod oid, opcname name, opcnamespace oid, opcowner oid, opcfamily oid, opcintype oid, opcdefault boolean, opckeytype oid"),
    rel!(PC, "pg_attrdef", 2604, 'r', "oid oid, adrelid oid, adnum smallint, adbin pg_node_tree"),
    rel!(PC, "pg_am", 2601, 'r', "oid oid, amname name, amhandler regproc, amtype \"char\""),
    rel!(PC, "pg_collation", 3456, 'r', "oid oid, collname name, collnamespace oid, collowner oid, collprovider \"char\", collisdeterministic boolean, collencoding integer, collcollate text, collctype text, colllocale text, collicurules text, collversion text"),
    rel!(PC, "pg_database", 1262, 'r', "oid oid, datname name, datdba oid, encoding integer, datlocprovider \"char\", datistemplate boolean, datallowconn boolean, dathasloginevt boolean, datconnlimit integer, datfrozenxid xid, datminmxid xid, dattablespace oid, datcollate text, datctype text, datlocale text, daticurules text, datcollversion text, datacl aclitem[]"),
    rel!(PC, "pg_authid", 1260, 'r', "oid oid, rolname name, rolsuper boolean, rolinherit boolean, rolcreaterole boolean, rolcreatedb boolean, rolcanlogin boolean, rolreplication boolean, rolbypassrls boolean, rolconnlimit integer, rolpassword text, rolvaliduntil timestamp with time zone"),
    rel!(PC, "pg_auth_members", 1261, 'r', "oid oid, roleid oid, member oid, grantor oid, admin_option boolean, inherit_option boolean, set_option boolean"),
    rel!(PC, "pg_roles", 12000, 'v', "rolname name, rolsuper boolean, rolinherit boolean, rolcreaterole boolean, rolcreatedb boolean, rolcanlogin boolean, rolreplication boolean, rolconnlimit integer, rolpassword text, rolvaliduntil timestamp with time zone, rolbypassrls boolean, rolconfig text[], oid oid"),
    rel!(PC, "pg_shadow", 12005, 'v', "usename name, usesysid oid, usecreatedb boolean, usesuper boolean, userepl boolean, usebypassrls boolean, passwd text, valuntil timestamp with time zone, useconfig text[]"),
    rel!(PC, "pg_group", 12010, 'v', "groname name, grosysid oid, grolist oid[]"),
    rel!(PC, "pg_user", 12014, 'v', "usename name, usesysid oid, usecreatedb boolean, usesuper boolean, userepl boolean, usebypassrls boolean, passwd text, valuntil timestamp with time zone, useconfig text[]"),
    rel!(PC, "pg_tablespace", 1213, 'r', "oid oid, spcname name, spcowner oid, spcacl aclitem[], spcoptions text[]"),
    rel!(PC, "pg_description", 2609, 'r', "objoid oid, classoid oid, objsubid integer, description text"),
    rel!(PC, "pg_shdescription", 2396, 'r', "objoid oid, classoid oid, description text"),
    rel!(PC, "pg_policy", 3256, 'r', "oid oid, polname name, polrelid oid, polcmd \"char\", polpermissive boolean, polroles oid[], polqual pg_node_tree, polwithcheck pg_node_tree"),
    rel!(PC, "pg_statistic_ext", 3381, 'r', "oid oid, stxrelid oid, stxname name, stxnamespace oid, stxowner oid, stxkeys int2vector, stxstattarget smallint, stxkind \"char\"[], stxexprs pg_node_tree"),
    rel!(PC, "pg_publication", 6104, 'r', "oid oid, pubname name, pubowner oid, puballtables boolean, puballsequences boolean, pubinsert boolean, pubupdate boolean, pubdelete boolean, pubtruncate boolean, pubviaroot boolean, pubgencols \"char\""),
    rel!(PC, "pg_publication_namespace", 6237, 'r', "oid oid, pnpubid oid, pnnspid oid"),
    rel!(PC, "pg_publication_rel", 6106, 'r', "oid oid, prpubid oid, prrelid oid, prexcept boolean, prqual pg_node_tree, prattrs int2vector"),
    rel!(PC, "pg_inherits", 2611, 'r', "inhrelid oid, inhparent oid, inhseqno integer, inhdetachpending boolean"),
    rel!(PC, "pg_partitioned_table", 3350, 'r', "partrelid oid, partstrat \"char\", partnatts smallint, partdefid oid, partattrs int2vector, partclass oidvector, partcollation oidvector, partexprs pg_node_tree"),
    rel!(PC, "pg_trigger", 2620, 'r', "oid oid, tgrelid oid, tgparentid oid, tgname name, tgfoid oid, tgtype smallint, tgenabled \"char\", tgisinternal boolean, tgconstrrelid oid, tgconstrindid oid, tgconstraint oid, tgdeferrable boolean, tginitdeferred boolean, tgnargs smallint, tgattr int2vector, tgargs bytea, tgqual pg_node_tree, tgoldtable name, tgnewtable name"),
    rel!(PC, "pg_rewrite", 2618, 'r', "oid oid, rulename name, ev_class oid, ev_type \"char\", ev_enabled \"char\", is_instead boolean, ev_qual pg_node_tree, ev_action pg_node_tree"),
    rel!(PC, "pg_sequence", 2224, 'r', "seqrelid oid, seqtypid oid, seqstart bigint, seqincrement bigint, seqmax bigint, seqmin bigint, seqcache bigint, seqcycle boolean"),
    rel!(PC, "pg_proc", 1255, 'r', "oid oid, proname name, pronamespace oid, proowner oid, prolang oid, procost real, prorows real, provariadic oid, prosupport regproc, prokind \"char\", prosecdef boolean, proleakproof boolean, proisstrict boolean, proretset boolean, provolatile \"char\", proparallel \"char\", pronargs smallint, pronargdefaults smallint, prorettype oid, proargtypes oidvector, proallargtypes oid[], proargmodes \"char\"[], proargnames text[], proargdefaults pg_node_tree, protrftypes oid[], prosrc text, probin text, prosqlbody pg_node_tree, proconfig text[], proacl aclitem[]"),
    rel!(PC, "pg_init_privs", 3394, 'r', "objoid oid, classoid oid, objsubid integer, privtype \"char\", initprivs aclitem[]"),
    rel!(PC, "pg_ts_template", 3764, 'r', "oid oid, tmplname name, tmplnamespace oid, tmplinit regproc, tmpllexize regproc"),
    rel!(PC, "pg_ts_parser", 3601, 'r', "oid oid, prsname name, prsnamespace oid, prsstart regproc, prstoken regproc, prsend regproc, prsheadline regproc, prslextype regproc"),
    rel!(PC, "pg_ts_dict", 3600, 'r', "oid oid, dictname name, dictnamespace oid, dictowner oid, dicttemplate oid, dictinitoption text"),
    rel!(PC, "pg_ts_config", 3602, 'r', "oid oid, cfgname name, cfgnamespace oid, cfgowner oid, cfgparser oid"),
    rel!(PC, "pg_transform", 3576, 'r', "oid oid, trftype oid, trflang oid, trffromsql regproc, trftosql regproc"),
    rel!(PC, "pg_subscription", 6100, 'r', "oid oid, subdbid oid, subskiplsn pg_lsn, subname name, subowner oid, subenabled boolean, subbinary boolean, substream \"char\", subtwophasestate \"char\", subdisableonerr boolean, subpasswordrequired boolean, subrunasowner boolean, subfailover boolean, subretaindeadtuples boolean, submaxretention integer, subretentionactive boolean, subserver oid, subconninfo text, subslotname name, subsynccommit text, subwalrcvtimeout text, subpublications text[], suborigin text"),
    rel!(PC, "pg_opfamily", 2753, 'r', "oid oid, opfmethod oid, opfname name, opfnamespace oid, opfowner oid"),
    rel!(PC, "pg_operator", 2617, 'r', "oid oid, oprname name, oprnamespace oid, oprowner oid, oprkind \"char\", oprcanmerge boolean, oprcanhash boolean, oprleft oid, oprright oid, oprresult oid, oprcom oid, oprnegate oid, oprcode regproc, oprrest regproc, oprjoin regproc"),
    rel!(PC, "pg_largeobject_metadata", 2995, 'r', "oid oid, lomowner oid, lomacl aclitem[]"),
    rel!(PC, "pg_language", 2612, 'r', "oid oid, lanname name, lanowner oid, lanispl boolean, lanpltrusted boolean, lanplcallfoid oid, laninline oid, lanvalidator oid, lanacl aclitem[]"),
    rel!(PC, "pg_foreign_server", 1417, 'r', "oid oid, srvname name, srvowner oid, srvfdw oid, srvtype text, srvversion text, srvacl aclitem[], srvoptions text[]"),
    rel!(PC, "pg_foreign_data_wrapper", 2328, 'r', "oid oid, fdwname name, fdwowner oid, fdwhandler oid, fdwvalidator oid, fdwconnection oid, fdwacl aclitem[], fdwoptions text[]"),
    rel!(PC, "pg_default_acl", 826, 'r', "oid oid, defaclrole oid, defaclnamespace oid, defaclobjtype \"char\", defaclacl aclitem[]"),
    rel!(PC, "pg_conversion", 2607, 'r', "oid oid, conname name, connamespace oid, conowner oid, conforencoding integer, contoencoding integer, conproc regproc, condefault boolean"),
    rel!(PC, "pg_seclabels", 12105, 'v', "objoid oid, classoid oid, objsubid integer, objtype text, objnamespace oid, objname text, provider text, label text"),
    rel!(PC, "pg_cast", 2605, 'r', "oid oid, castsource oid, casttarget oid, castfunc oid, castcontext \"char\", castmethod \"char\""),
    rel!(PC, "pg_amop", 2602, 'r', "oid oid, amopfamily oid, amoplefttype oid, amoprighttype oid, amopstrategy smallint, amoppurpose \"char\", amopopr oid, amopmethod oid, amopsortfamily oid"),
    rel!(PC, "pg_amproc", 2603, 'r', "oid oid, amprocfamily oid, amproclefttype oid, amprocrighttype oid, amprocnum smallint, amproc regproc"),
    rel!(PC, "pg_user_mapping", 1418, 'r', "oid oid, umuser oid, umserver oid, umoptions text[]"),
    rel!(PC, "pg_ts_config_map", 3603, 'r', "mapcfg oid, maptokentype integer, mapseqno integer, mapdict oid"),
    rel!(PC, "pg_aggregate", 2600, 'r', "aggfnoid regproc, aggkind \"char\", aggnumdirectargs smallint, aggtransfn regproc, aggfinalfn regproc, aggcombinefn regproc, aggserialfn regproc, aggdeserialfn regproc, aggmtransfn regproc, aggminvtransfn regproc, aggmfinalfn regproc, aggfinalextra boolean, aggmfinalextra boolean, aggfinalmodify \"char\", aggmfinalmodify \"char\", aggsortop oid, aggtranstype oid, aggtransspace integer, aggmtranstype oid, aggmtransspace integer, agginitval text, aggminitval text"),
    rel!(PC, "pg_shseclabel", 3592, 'r', "objoid oid, classoid oid, provider text, label text"),
    rel!(PC, "pg_shdepend", 1214, 'r', "dbid oid, classid oid, objid oid, objsubid integer, refclassid oid, refobjid oid, deptype \"char\""),
    rel!(PC, "pg_db_role_setting", 2964, 'r', "setdatabase oid, setrole oid, setconfig text[]"),
    rel!(PC, "pg_seclabel", 3596, 'r', "objoid oid, classoid oid, objsubid integer, provider text, label text"),
    rel!(PC, "pg_parameter_acl", 6243, 'r', "oid oid, parname text, paracl aclitem[]"),
    rel!(PC, "pg_extension", 3079, 'r', "oid oid, extname name, extowner oid, extnamespace oid, extrelocatable boolean, extversion text, extconfig oid[], extcondition text[]"),
    rel!(PC, "pg_enum", 3501, 'r', "oid oid, enumtypid oid, enumsortorder real, enumlabel name"),
    rel!(PC, "pg_range", 3541, 'r', "rngtypid oid, rngsubtype oid, rngmultitypid oid, rngcollation oid, rngsubopc oid, rngconstruct2 regproc, rngconstruct3 regproc, rngmltconstruct0 regproc, rngmltconstruct1 regproc, rngmltconstruct2 regproc, rngcanonical regproc, rngsubdiff regproc"),
    rel!(PC, "pg_depend", 2608, 'r', "classid oid, objid oid, objsubid integer, refclassid oid, refobjid oid, refobjsubid integer, deptype \"char\""),
    rel!(PC, "pg_foreign_table", 3118, 'r', "ftrelid oid, ftserver oid, ftoptions text[]"),
    rel!(PC, "pg_event_trigger", 3466, 'r', "oid oid, evtname name, evtevent name, evtowner oid, evtfoid oid, evtenabled \"char\", evttags text[]"),
    rel!(PC, "pg_statistic", 2619, 'r', "starelid oid, staattnum smallint, stainherit boolean, stanullfrac real, stawidth integer, stadistinct real, stakind1 smallint, stakind2 smallint, stakind3 smallint, stakind4 smallint, stakind5 smallint, staop1 oid, staop2 oid, staop3 oid, staop4 oid, staop5 oid, stacoll1 oid, stacoll2 oid, stacoll3 oid, stacoll4 oid, stacoll5 oid, stanumbers1 real[], stanumbers2 real[], stanumbers3 real[], stanumbers4 real[], stanumbers5 real[], stavalues1 text, stavalues2 text, stavalues3 text, stavalues4 text, stavalues5 text"),
    rel!(PC, "pg_stats", 12053, 'v', "schemaname name, tablename name, tableid oid, attname name, attnum smallint, inherited boolean, null_frac real, avg_width integer, n_distinct real, most_common_vals text, most_common_freqs real[], histogram_bounds text, correlation real, most_common_elems text, most_common_elem_freqs real[], elem_count_histogram real[], range_length_histogram text, range_empty_frac real, range_bounds_histogram text"),
    rel!(PC, "pg_policies", 12018, 'v', "schemaname name, tablename name, policyname name, permissive text, roles name[], cmd text, qual text, with_check text"),
    rel!(PC, "pg_tables", 12033, 'v', "schemaname name, tablename name, tableowner name, tablespace name, hasindexes boolean, hasrules boolean, hastriggers boolean, rowsecurity boolean"),
    rel!(PC, "pg_indexes", 12043, 'v', "schemaname name, tablename name, indexname name, tablespace name, indexdef text"),
    rel!(PC, "pg_locks", 12078, 'v', "locktype text, database oid, relation oid, page integer, tuple smallint, virtualxid text, transactionid xid, classid oid, objid oid, objsubid smallint, virtualtransaction text, pid integer, mode text, granted boolean, fastpath boolean, waitstart timestamp with time zone"),
    rel!(PC, "pg_views", 12028, 'v', "schemaname name, viewname name, viewowner name, definition text"),
    rel!(PC, "pg_matviews", 12038, 'v', "schemaname name, matviewname name, matviewowner name, tablespace name, hasindexes boolean, ispopulated boolean, definition text"),
    rel!(PC, "pg_sequences", 12048, 'v', "schemaname name, sequencename name, sequenceowner name, data_type regtype, start_value bigint, min_value bigint, max_value bigint, increment_by bigint, cycle boolean, cache_size bigint, last_value bigint"),
    rel!(IS, "applicable_roles", 13343, 'v', "grantee name, role_name name, is_grantable varchar"),
    rel!(IS, "administrable_role_authorizations", 13348, 'v', "grantee name, role_name name, is_grantable varchar"),
    rel!(IS, "column_column_usage", 13382, 'v', "table_catalog name, table_schema name, table_name name, column_name name, dependent_column name"),
    rel!(IS, "enabled_roles", 13432, 'v', "role_name name"),
    rel!(IS, "column_privileges", 13392, 'v', "grantor name, grantee name, table_catalog name, table_schema name, table_name name, column_name name, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "role_column_grants", 13451, 'v', "grantor name, grantee name, table_catalog name, table_schema name, table_name name, column_name name, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "routine_privileges", 13460, 'v', "grantor name, grantee name, specific_catalog name, specific_schema name, specific_name name, routine_catalog name, routine_schema name, routine_name name, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "role_routine_grants", 13465, 'v', "grantor name, grantee name, specific_catalog name, specific_schema name, specific_name name, routine_catalog name, routine_schema name, routine_name name, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "table_privileges", 13524, 'v', "grantor name, grantee name, table_catalog name, table_schema name, table_name name, privilege_type varchar, is_grantable varchar, with_hierarchy varchar"),
    rel!(IS, "role_table_grants", 13529, 'v', "grantor name, grantee name, table_catalog name, table_schema name, table_name name, privilege_type varchar, is_grantable varchar, with_hierarchy varchar"),
    rel!(IS, "udt_privileges", 13553, 'v', "grantor name, grantee name, udt_catalog name, udt_schema name, udt_name name, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "role_udt_grants", 13558, 'v', "grantor name, grantee name, udt_catalog name, udt_schema name, udt_name name, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "usage_privileges", 13562, 'v', "grantor name, grantee name, object_catalog name, object_schema name, object_name name, object_type varchar, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "role_usage_grants", 13567, 'v', "grantor name, grantee name, object_catalog name, object_schema name, object_name name, object_type varchar, privilege_type varchar, is_grantable varchar"),
    rel!(IS, "schemata", 13489, 'v', "catalog_name name, schema_name name, schema_owner name, default_character_set_catalog name, default_character_set_schema name, default_character_set_name name, sql_path varchar"),
    rel!(IS, "tables", 13533, 'v', "table_catalog name, table_schema name, table_name name, table_type varchar, self_referencing_column_name name, reference_generation varchar, user_defined_type_catalog name, user_defined_type_schema name, user_defined_type_name name, is_insertable_into varchar, is_typed varchar, commit_action varchar"),
    rel!(IS, "columns", 13402, 'v', "table_catalog name, table_schema name, table_name name, column_name name, ordinal_position int4, column_default varchar, is_nullable varchar, data_type varchar, character_maximum_length int4, character_octet_length int4, numeric_precision int4, numeric_precision_radix int4, numeric_scale int4, datetime_precision int4, interval_type varchar, interval_precision int4, character_set_catalog name, character_set_schema name, character_set_name name, collation_catalog name, collation_schema name, collation_name name, domain_catalog name, domain_schema name, domain_name name, udt_catalog name, udt_schema name, udt_name name, scope_catalog name, scope_schema name, scope_name name, maximum_cardinality int4, dtd_identifier name, is_self_referencing varchar, is_identity varchar, identity_generation varchar, identity_start varchar, identity_increment varchar, identity_maximum varchar, identity_minimum varchar, identity_cycle varchar, is_generated varchar, generation_expression varchar, is_updatable varchar"),
    rel!(IS, "table_constraints", 13519, 'v', "constraint_catalog name, constraint_schema name, constraint_name name, table_catalog name, table_schema name, table_name name, constraint_type varchar, is_deferrable varchar, initially_deferred varchar, enforced varchar, nulls_distinct varchar"),
    rel!(IS, "check_constraints", 13367, 'v', "constraint_catalog name, constraint_schema name, constraint_name name, check_clause varchar"),
    rel!(IS, "constraint_column_usage", 13407, 'v', "table_catalog name, table_schema name, table_name name, column_name name, constraint_catalog name, constraint_schema name, constraint_name name"),
    rel!(IS, "referential_constraints", 13446, 'v', "constraint_catalog name, constraint_schema name, constraint_name name, unique_constraint_catalog name, unique_constraint_schema name, unique_constraint_name name, match_option varchar, update_rule varchar, delete_rule varchar"),
    rel!(IS, "key_column_usage", 13436, 'v', "constraint_catalog name, constraint_schema name, constraint_name name, table_catalog name, table_schema name, table_name name, column_name name, ordinal_position int4, position_in_unique_constraint int4"),
    rel!(IS, "views", 13591, 'v', "table_catalog name, table_schema name, table_name name, view_definition varchar, check_option varchar, is_updatable varchar, is_insertable_into varchar, is_trigger_updatable varchar, is_trigger_deletable varchar, is_trigger_insertable_into varchar"),
    rel!(IS, "triggers", 13548, 'v', "trigger_catalog name, trigger_schema name, trigger_name name, event_manipulation varchar, event_object_catalog name, event_object_schema name, event_object_table name, action_order int4, action_condition varchar, action_statement varchar, action_orientation varchar, action_timing varchar, action_reference_old_table name, action_reference_new_table name, action_reference_old_row name, action_reference_new_row name, created timestamptz"),
    rel!(IS, "triggered_update_columns", 13543, 'v', "trigger_catalog name, trigger_schema name, trigger_name name, event_object_catalog name, event_object_schema name, event_object_table name, event_object_column name"),
    rel!(IS, "sequences", 13494, 'v', "sequence_catalog name, sequence_schema name, sequence_name name, data_type varchar, numeric_precision int4, numeric_precision_radix int4, numeric_scale int4, start_value varchar, minimum_value varchar, maximum_value varchar, increment varchar, cycle_option varchar"),
];

fn rels() -> &'static [&'static RelDef] {
    static ALL: OnceLock<Vec<&'static RelDef>> = OnceLock::new();
    ALL.get_or_init(|| OWN.iter().chain(crate::pgcat::sysviews::VIEWS).collect())
}

/// Column list of a catalog relation, parsed once.
pub fn columns(def: &RelDef) -> &'static [(String, DataType)] {
    static CACHE: OnceLock<HashMap<u32, Vec<(String, DataType)>>> = OnceLock::new();
    let m = CACHE.get_or_init(|| {
        rels()
            .iter()
            .map(|d| {
                let cols = d
                    .spec
                    .split(", ")
                    .map(|c| {
                        let (n, t) = c.split_once(' ').unwrap();
                        let ty = DataType::from_sql_name(t, None).unwrap_or_else(|e| panic!("{}.{n}: {}", d.name, e.message));
                        (n.to_string(), ty)
                    })
                    .collect();
                (d.oid, cols)
            })
            .collect()
    });
    &m[&def.oid]
}

/// Resolve a relation name from a FROM clause: one marked with pg_catalog
/// or information_schema, or an unqualified name (pg_catalog is searched
/// before public, as in PostgreSQL's search path).
const LANGUAGES: [(u32, &str); 4] = [(12, "internal"), (13, "c"), (14, "sql"), (13672, "plpgsql")];

pub fn language(oid: u32) -> Option<&'static str> {
    LANGUAGES.iter().find(|l| l.0 == oid).map(|l| l.1)
}

pub fn language_oid(name: &str) -> Option<u32> {
    LANGUAGES.iter().find(|l| l.1 == name).map(|l| l.0)
}

pub fn by_oid(oid: u32) -> Option<&'static RelDef> {
    static OIDS: OnceLock<HashMap<u32, &'static RelDef>> = OnceLock::new();
    OIDS.get_or_init(|| rels().iter().map(|d| (d.oid, *d)).collect()).get(&oid).copied()
}

pub fn lookup(name: &str) -> Option<&'static RelDef> {
    let (schema, rel) = (names::explicit(name).unwrap_or(PC), names::bare(name));
    static NAMES: OnceLock<HashMap<&'static str, Vec<&'static RelDef>>> = OnceLock::new();
    let all = NAMES.get_or_init(|| {
        let mut m: HashMap<&'static str, Vec<&'static RelDef>> = HashMap::new();
        rels().iter().for_each(|d| m.entry(d.name).or_default().push(d));
        m
    });
    all.get(rel)?.iter().find(|d| d.schema == schema).copied()
}

pub fn all_relations() -> &'static [&'static RelDef] {
    rels()
}

fn nsp_oid(schema: &str) -> u32 {
    if schema == IS { NS_INFORMATION_SCHEMA } else { NS_PG_CATALOG }
}

// ----------------------------------------------------------------------
// Row construction helpers
// ----------------------------------------------------------------------

fn t(s: impl Into<String>) -> Datum {
    Datum::Text(s.into())
}
fn o(v: u32) -> Datum {
    Datum::Oid(v)
}
fn b(v: bool) -> Datum {
    Datum::Bool(v)
}
fn i2(v: i64) -> Datum {
    Datum::Int2(v as i16)
}
fn i4(v: i64) -> Datum {
    Datum::Int4(v as i32)
}
fn yn(v: bool) -> Datum {
    t(if v { "YES" } else { "NO" })
}
pub(crate) fn int2vec(v: Vec<i64>) -> Datum {
    Datum::Array(Arc::new(ArrayVal { lower: 0, items: v.into_iter().map(i2).collect(), elem_oid: 21, vector: true, dims: None }))
}
fn oidvec(v: Vec<u32>) -> Datum {
    Datum::Array(Arc::new(ArrayVal { lower: 0, items: v.into_iter().map(o).collect(), elem_oid: 26, vector: true, dims: None }))
}
fn reloptions(options: &[crate::reloptions::RelOption]) -> Datum {
    let v = crate::reloptions::shown(options, false);
    if v.is_empty() { Datum::Null } else { ArrayVal::new(v.iter().map(t).collect(), &DataType::Text) }
}
fn int2arr(v: Vec<i64>) -> Datum {
    ArrayVal::new(v.into_iter().map(i2).collect(), &DataType::Int2)
}

/// Build a row in the relation's column order. Columns not given get
/// PostgreSQL's usual values for a plain object: false, 0, '' or NULL.
pub(crate) fn row(cols: &[(String, DataType)], vals: Vec<(&str, Datum)>) -> Row {
    let mut out: Row = cols
        .iter()
        .map(|(_, ty)| match ty {
            DataType::Bool => b(false),
            DataType::Int2 => i2(0),
            DataType::Int4 => i4(0),
            DataType::Int8 => Datum::Int8(0),
            DataType::Float4 => Datum::Float4(0.0),
            DataType::Oid => o(0),
            DataType::Basic(crate::adt::basic::BasicType::Xid) => Datum::Basic(crate::adt::basic::Basic::Xid(0)),
            DataType::Reg(k) => Datum::Reg(0, RegName::Of(*k)),
            DataType::Name | DataType::QChar => t(""),
            _ => Datum::Null,
        })
        .collect();
    for (n, v) in vals {
        let i = cols.iter().position(|(c, _)| c == n).unwrap_or_else(|| panic!("no catalog column {n}"));
        out[i] = v;
    }
    out
}

// ----------------------------------------------------------------------
// Types (pg_type)
// ----------------------------------------------------------------------

struct TypeRow {
    oid: u32,
    ty: DataType,
    len: i16,
    byval: bool,
    category: char,
    preferred: bool,
    align: char,
}

fn base_types() -> &'static [TypeRow] {
    static T: OnceLock<Vec<TypeRow>> = OnceLock::new();
    T.get_or_init(|| {
        use DataType as D;
        let r = |ty: D, len: i16, byval: bool, category: char, preferred: bool, align: char| TypeRow { oid: ty.oid(), ty, len, byval, category, preferred, align };
        let ranges = crate::pgcat::data::RANGES.iter().flat_map(|x| [D::Range(x.typid), D::Multirange(x.multitypid)]).map(|t| {
            let align = crate::pgcat::type_row(t.oid()).map_or('i', |r| r.align);
            r(t, -1, false, 'R', false, align)
        });
        let mut all = vec![
            r(D::Bool, 1, true, 'B', true, 'c'),
            r(D::QChar, 1, true, 'Z', false, 'c'),
            r(D::Name, 64, false, 'S', false, 'c'),
            r(D::Int8, 8, true, 'N', false, 'd'),
            r(D::Int2, 2, true, 'N', false, 's'),
            r(D::Int2Vector, -1, false, 'A', false, 'i'),
            r(D::Int4, 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Proc), 4, true, 'N', false, 'i'),
            r(D::Text, -1, false, 'S', true, 'i'),
            r(D::Oid, 4, true, 'N', true, 'i'),
            r(D::OidVector, -1, false, 'A', false, 'i'),
            r(D::NodeTree, -1, false, 'Z', false, 'i'),
            r(D::Statistics(3361), -1, false, 'Z', false, 'i'),
            r(D::Statistics(3402), -1, false, 'Z', false, 'i'),
            r(D::Statistics(5017), -1, false, 'Z', false, 'i'),
            r(D::AclItem, 16, false, 'U', false, 'd'),
            r(D::Float4, 4, true, 'N', false, 'i'),
            r(D::Float8, 8, true, 'N', true, 'd'),
            r(D::Unknown, -2, false, 'X', false, 'c'),
            r(D::Char(1), -1, false, 'S', false, 'i'),
            r(D::Varchar(None), -1, false, 'S', false, 'i'),
            r(D::Date, 4, true, 'D', false, 'i'),
            r(D::Time(None), 8, true, 'D', false, 'd'),
            r(D::Timestamp(None), 8, true, 'D', false, 'd'),
            r(D::TimestampTz(None), 8, true, 'D', true, 'd'),
            r(D::Interval, 16, false, 'T', true, 'd'),
            r(D::Numeric(None), -1, false, 'N', false, 'i'),
            r(D::Reg(RegKind::Procedure), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Class), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Type), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Namespace), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Role), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Oper), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Operator), 4, true, 'N', false, 'i'),
            r(D::Json, -1, false, 'U', false, 'i'),
            r(D::Jsonb, -1, false, 'U', false, 'i'),
            r(D::JsonPath, -1, false, 'U', false, 'i'),
            r(D::TsVector, -1, false, 'U', false, 'i'),
            r(D::TsQuery, -1, false, 'U', false, 'i'),
            r(D::Reg(RegKind::Config), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Collation), 4, true, 'N', false, 'i'),
            r(D::Reg(RegKind::Dictionary), 4, true, 'N', false, 'i'),
            r(D::Bit(0), -1, false, 'V', false, 'i'),
            r(D::Varbit(None), -1, false, 'V', true, 'i'),
            r(D::Bytea, -1, false, 'U', false, 'i'),
        ];
        all.extend(ranges);
        all.extend(crate::adt::geo::GeoType::ALL.map(|g| {
            let row = crate::pgcat::type_row(g.oid()).expect("it is in pg_type");
            r(D::Geo(g), row.len, false, row.category, row.preferred, row.align)
        }));
        all.extend(crate::adt::basic::BasicType::ALL.map(|b| {
            let row = crate::pgcat::type_row(b.oid()).expect("it is in pg_type");
            r(D::Basic(b), row.len, row.byval, row.category, row.preferred, row.align)
        }));
        all
    })
}

/// Type for a pg_type oid (array types included), without typmod.
pub fn type_by_oid(oid: u32) -> Option<DataType> {
    if oid >= crate::pgcat::FIRST_NORMAL_OID {
        return crate::pgtype::data_type(oid);
    }
    for r in base_types() {
        if r.oid == oid {
            return Some(r.ty.clone());
        }
        if r.ty.array_oid() == oid && oid != 0 {
            return Some(DataType::Array(Box::new(r.ty.clone())));
        }
    }
    None
}

/// atttypmod as PostgreSQL encodes it.
pub fn typmod_of(ty: &DataType) -> i32 {
    match ty {
        DataType::Bit(0) | DataType::Varbit(None) => -1,
        DataType::Bit(n) | DataType::Varbit(Some(n)) => *n as i32,
        DataType::Char(0) => -1,
        DataType::Varchar(Some(n)) | DataType::Char(n) => *n as i32 + 4,
        DataType::Numeric(Some((p, s))) => (((*p as i32) << 16) | (*s & 0xffff)) + 4,
        DataType::Time(Some(p)) | DataType::TimeTz(Some(p)) | DataType::Timestamp(Some(p)) | DataType::TimestampTz(Some(p)) => *p as i32,
        // the modifier of an array is that of its elements
        DataType::Array(e) => typmod_of(e),
        _ => -1,
    }
}

pub fn apply_typmod(ty: DataType, typmod: i32) -> DataType {
    if let DataType::Array(e) = ty {
        return DataType::Array(Box::new(apply_typmod(*e, typmod)));
    }
    if typmod < 0 {
        return match ty {
            DataType::Char(_) => DataType::Char(0),
            DataType::Bit(_) => DataType::Bit(0),
            DataType::Varbit(_) => DataType::Varbit(None),
            other => other,
        };
    }
    match ty {
        DataType::Varchar(_) => DataType::Varchar(Some((typmod - 4) as u32)),
        DataType::Bit(_) => DataType::Bit(typmod as u32),
        DataType::Varbit(_) => DataType::Varbit(Some(typmod as u32)),
        DataType::Char(_) => DataType::Char((typmod - 4) as u32),
        DataType::Numeric(_) => {
            let v = typmod - 4;
            DataType::Numeric(Some(((v >> 16) as u32, ((v & 0xffff) as i16) as i32)))
        }
        DataType::Time(_) => DataType::Time(Some(typmod as u32)),
        DataType::TimeTz(_) => DataType::TimeTz(Some(typmod as u32)),
        DataType::Timestamp(_) => DataType::Timestamp(Some(typmod as u32)),
        DataType::TimestampTz(_) => DataType::TimestampTz(Some(typmod as u32)),
        other => other,
    }
}

/// format_type(oid, typmod)
/// format_type(oid, typmod). A NULL typmod prints the plain SQL name
/// ("character"); an explicit -1 prints bpchar as "bpchar", as PostgreSQL does.
pub fn format_type(oid: u32, typmod: Option<i32>) -> String {
    let Some(ty) = type_by_oid(oid) else {
        // any other built-in type (void, point, ...) by its catalog row
        return if crate::pgcat::type_row(oid).is_some() { crate::pgcat::format_type_be(oid) } else { "???".into() };
    };
    if oid >= crate::pgcat::FIRST_NORMAL_OID {
        return ty.name();
    }
    let (inner, suffix) = match ty {
        DataType::Array(e) => (*e, "[]"),
        other => (other, ""),
    };
    let name = match (&inner, typmod) {
        (DataType::Char(_), None) => "character".to_string(),
        (DataType::Char(_), Some(m)) if m < 0 => "bpchar".to_string(),
        // a bit with typmod -1 is not BIT (which means bit(1)): quoted
        (DataType::Bit(_), Some(m)) if m < 0 => "\"bit\"".to_string(),
        (_, Some(m)) => apply_typmod(inner.clone(), m).name(),
        (DataType::Varchar(_), _) => "character varying".to_string(),
        (DataType::Numeric(_), _) => "numeric".to_string(),
        (DataType::Time(_), _) => "time without time zone".to_string(),
        (DataType::TimeTz(_), _) => "time with time zone".to_string(),
        (DataType::Timestamp(_), _) => "timestamp without time zone".to_string(),
        (DataType::TimestampTz(_), _) => "timestamp with time zone".to_string(),
        _ => inner.name(),
    };
    format!("{name}{suffix}")
}

/// Default btree operator classes: (opclass oid, name, opfamily, input type).
const BTREE_OPCLASSES: &[(u32, &str, u32, u32)] = &[
    (10003, "bool_ops", 424, 16),
    (10004, "bpchar_ops", 426, 1042),
    (10007, "char_ops", 429, 18),
    (10012, "float4_ops", 1970, 700),
    (3123, "float8_ops", 1970, 701),
    (1978, "int4_ops", 1976, 23),
    (1979, "int2_ops", 1976, 21),
    (3124, "int8_ops", 1976, 20),
    (1981, "oid_ops", 1989, 26),
    (10022, "interval_ops", 1982, 1186),
    (10028, "name_ops", 1994, 19),
    (10038, "time_ops", 1996, 1083),
    (10041, "timetz_ops", 2000, 1266),
    (3122, "date_ops", 434, 1082),
    (3125, "numeric_ops", 1988, 1700),
    (3126, "text_ops", 1994, 25),
    (3127, "timestamptz_ops", 434, 1184),
    (3128, "timestamp_ops", 434, 1114),
];

/// The default btree operator class for a column type (varchar uses text_ops).
pub fn opclass_of(ty: &DataType) -> u32 {
    let ty = &crate::pgtype::base_type(ty);
    match ty {
        // enum_ops, record_ops, array_ops
        DataType::Enum(_) => return 3522,
        DataType::Composite(_) | DataType::Record => return 2996,
        DataType::Array(_) => return 397,
        // range_ops, multirange_ops
        DataType::Range(_) => return 10078,
        DataType::Multirange(_) => return 10082,
        DataType::Bit(_) => return 10002,
        DataType::Varbit(_) => return 10043,
        DataType::Bytea => return 10006,
        DataType::Jsonb => return 10090,
        DataType::Basic(b) => return crate::opclasscmds::default_class(crate::opclasscmds::BTREE, b.oid()).ok().flatten().map_or(0, |c| c.oid),
        _ => {}
    }
    let oid = match ty {
        DataType::Varchar(_) => 25,
        other => other.oid(),
    };
    BTREE_OPCLASSES.iter().find(|c| c.3 == oid).map(|c| c.0).unwrap_or(0)
}

/// The default hash operator class of a type
fn hash_opclass_of(ty: &DataType) -> u32 {
    let find = |o: u32| HASH_OPCLASSES.iter().find(|c| c.0 == o).map(|c| c.1);
    match ty {
        DataType::Array(_) => 10001,
        DataType::Basic(b) => crate::opclasscmds::default_class(crate::opclasscmds::HASH, b.oid()).ok().flatten().map_or(0, |c| c.oid),
        // varchar uses that of text; an enum has the one of anyenum
        _ => find(ty.oid()).unwrap_or(if ty.oid() == 1043 { 10037 } else { 10072 }),
    }
}

/// (type, operator class), of those that have a fixed oid
const HASH_OPCLASSES: &[(u32, u32)] = &[(16, 10048), (17, 10049), (18, 10008), (19, 10029), (20, 10021), (21, 10019), (23, 10020), (25, 10037), (26, 10031), (27, 10057), (28, 10051), (29, 10056), (30, 10033), (700, 10013), (701, 10014), (774, 10027), (829, 10025), (869, 10016), (1033, 10061), (1042, 10005), (1082, 10011), (1083, 10039), (1114, 10046), (1184, 10040), (1186, 10023), (1266, 10042), (1700, 10030), (2249, 10035), (2950, 10068), (3220, 10070), (3802, 10091), (5069, 10052)];

/// The btree class that an index column names: None is the built-in default
pub fn check_opclass(name: &str, ty: &DataType) -> PgResult<Option<String>> {
    crate::opclasscmds::resolve(crate::opclasscmds::BTREE, Some(name), ty.oid()).map(|c| crate::opclasscmds::kept(&c))
}

/// The class of a definition
fn class_oid(method: u32, name: &str) -> Option<u32> {
    crate::opclasscmds::referenced(name).or_else(|| crate::opclasscmds::builtin().classes.iter().find(|c| c.method == method && names::bare(&c.key) == name).map(|c| c.oid))
}

fn collation_of(ty: &DataType) -> u32 {
    crate::collate::of_type(ty.oid())
}

/// indcollation, or attcollation of an index's column. The expressions are
/// numbered among themselves
fn index_collation(t: &Table, ix: &IndexInfo, k: usize, ty: &DataType) -> u32 {
    let more = ix.more.as_deref();
    if let Some(c) = more.and_then(|m| m.options.get(k)?.collation.as_deref()) {
        return crate::collate::oid_of(c);
    }
    match ix.all().get(k) {
        _ if collation_of(ty) == 0 => 0,
        Some(c) if *c != crate::catalog::EXPR => t.columns[*c].collation(),
        _ => {
            let n = ix.columns[..k].iter().filter(|c| **c == crate::catalog::EXPR).count();
            more.and_then(|m| m.exprs.get(n)).map_or(0, |e| crate::parse_expr::collation_of(e, t))
        }
    }
}

/// typstorage: p plain, m main, x extended
pub fn type_storage(ty: &DataType) -> &'static str {
    let ty = &crate::pgtype::base_type(ty);
    match ty {
        DataType::Numeric(_) => "m",
        DataType::Name => "p",
        t if type_len(t).0 == -1 => "x",
        _ => "p",
    }
}

fn type_len(ty: &DataType) -> (i16, bool, char) {
    if let Some(r) = crate::pgcat::type_row(ty.oid()) {
        return (r.len, r.byval, r.align);
    }
    let oid = match ty {
        DataType::Array(_) => return (-1, false, 'i'),
        other => other.oid(),
    };
    base_types().iter().find(|r| r.oid == oid).map(|r| (r.len, r.byval, r.align)).unwrap_or((-1, false, 'i'))
}

// ----------------------------------------------------------------------
// Names for reg* values
// ----------------------------------------------------------------------

/// pg_class entries with names: (oid, name, namespace)
fn relation_names(cat: &Catalog) -> Vec<(u32, String, u32)> {
    let mut v = Vec::new();
    v.extend(composites(cat).into_iter().map(|(t, c)| (c.relid, names::bare(&t.key).to_string(), ns_oid(cat, &t.key))));
    for tb in cat.tables.values() {
        let ns = ns_oid(cat, &tb.name);
        v.push((tb.oid, names::bare(&tb.name).to_string(), ns));
        for ix in table_indexes(tb) {
            v.push((ix.oid, ix.name, ns));
        }
    }
    for s in cat.sequences.values() {
        v.push((s.oid, names::bare(&s.name).to_string(), ns_oid(cat, &s.name)));
    }
    for vw in cat.views.values() {
        v.push((vw.oid, names::bare(&vw.name).to_string(), ns_oid(cat, &vw.name)));
    }
    for d in rels() {
        v.push((d.oid, d.name.to_string(), nsp_oid(d.schema)));
    }
    v
}

pub fn namespaces(cat: &Catalog) -> Vec<(u32, &str)> {
    let mut v = vec![(NS_PG_CATALOG, "pg_catalog"), (NS_PG_TOAST, "pg_toast"), (NS_INFORMATION_SCHEMA, "information_schema")];
    v.extend(cat.schemas.iter().map(|(n, s)| (s.oid, n.as_str())));
    v.sort();
    v
}

/// information_schema leaves out what is temporary in other sessions
fn own_or_shared(sess: &SessionInfo, key: &str) -> bool {
    !names::in_temp(key) || names::schema_of(key) == sess.temp.schema
}

/// pg_class.relpersistence
fn persistence(key: &str) -> Datum {
    t(if names::in_temp(key) { "t" } else { "p" })
}

/// The oid of the schema something is in
pub fn ns_oid(cat: &Catalog, key: &str) -> u32 {
    match names::schema_of(key) {
        "pg_catalog" => NS_PG_CATALOG,
        "information_schema" => NS_INFORMATION_SCHEMA,
        s => cat.schemas.get(s).map_or(0, |s| s.oid),
    }
}

/// A relation, by its oid: its key
fn relation_key(cat: &Catalog, oid: u32) -> Option<String> {
    let (_, n, ns) = relation_names(cat).into_iter().find(|r| r.0 == oid)?;
    let schema = namespaces(cat).into_iter().find(|s| s.0 == ns)?.1.to_string();
    Some(if ns == NS_PG_CATALOG { n } else { names::key(&schema, &n) })
}

/// The text a reg* value prints as (None: no such object; prints the oid).
pub fn reg_name(cat: &Catalog, sess: &SessionInfo, kind: RegKind, oid: u32) -> Option<String> {
    names::enter(cat, sess);
    reg_name_in_path(cat, kind, oid)
}

fn reg_name_in_path(cat: &Catalog, kind: RegKind, oid: u32) -> Option<String> {
    match kind {
        RegKind::Class => relation_key(cat, oid).map(|k| names::shown(&k)),
        RegKind::Type => (type_by_oid(oid).is_some() || crate::pgcat::type_row(oid).is_some()).then(|| format_type(oid, None)),
        RegKind::Namespace => namespaces(cat).iter().find(|n| n.0 == oid).map(|n| quote_ident(n.1)),
        RegKind::Role => cat.sec.role(oid).map(|r| quote_ident(&r.name)),
        RegKind::Oper => crate::operatorcmds::reg_name(oid),
        RegKind::Operator => crate::operatorcmds::format(oid),
        RegKind::Config => crate::tsearch::objects::shown(cat, crate::tsearch::objects::Class::Config, oid),
        RegKind::Collation => crate::tsearch::objects::shown(cat, crate::tsearch::objects::Class::Collation, oid),
        RegKind::Dictionary => crate::tsearch::objects::shown(cat, crate::tsearch::objects::Class::Dictionary, oid),
        RegKind::Proc => crate::functions::regproc_name(cat, oid),
        RegKind::Procedure => crate::functions::regprocedure_name(cat, oid),
    }
}

thread_local! {
    /// the catalog of the statement, and the names already looked up in it
    static CURRENT: std::cell::RefCell<(std::sync::Weak<Catalog>, Option<Arc<names::Path>>, HashMap<(u8, u32), Option<String>>)> = Default::default();
}

thread_local! {
    /// a transaction that changed the catalog has it to itself: it has to
    /// last until the statement's values are printed
    static KEPT: std::cell::RefCell<Option<Arc<Catalog>>> = const { std::cell::RefCell::new(None) };
}

/// The end of the statement
pub fn leave() {
    KEPT.take();
}

/// From here on, reg* values are read and printed with this catalog
pub fn enter(cat: &Arc<Catalog>) {
    KEPT.replace(Some(cat.clone()));
    CURRENT.with_borrow_mut(|c| {
        if c.0.as_ptr() != Arc::as_ptr(cat) {
            *c = (Arc::downgrade(cat), None, HashMap::new());
        }
    });
}

pub fn current_catalog() -> Option<Arc<Catalog>> {
    CURRENT.with_borrow(|c| c.0.upgrade())
}

/// regclassout() and the like: None if there is no such object
pub fn reg_out(kind: RegKind, oid: u32) -> Option<String> {
    let cat = current_catalog()?;
    let path = names::path();
    let known = CURRENT.with_borrow_mut(|c| {
        if c.1.as_ref().is_none_or(|p| !Arc::ptr_eq(p, &path)) {
            c.1 = Some(path);
            c.2.clear();
        }
        c.2.get(&(kind.code(), oid)).cloned()
    });
    known.unwrap_or_else(|| {
        let n = reg_name_in_path(&cat, kind, oid);
        CURRENT.with_borrow_mut(|c| c.2.insert((kind.code(), oid), n.clone()));
        n
    })
}

/// Strip quotes / fold case of an identifier written as text.
pub(crate) fn ident_from_text(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1].replace("\"\"", "\"")
    } else {
        s.to_lowercase()
    }
}

/// regclassin / regtypein / ...: name (or number) to oid.
pub fn reg_in(cat: &Catalog, sess: &SessionInfo, kind: RegKind, s: &str) -> PgResult<u32> {
    names::enter(cat, sess);
    reg_in_path(cat, kind, s)
}

/// The same, with the search path entered last
pub fn reg_in_path(cat: &Catalog, kind: RegKind, s: &str) -> PgResult<u32> {
    let st = s.trim();
    if !st.is_empty() && st.chars().all(|c| c.is_ascii_digit()) {
        return st.parse().map_err(|_| PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type oid: \"{s}\"")));
    }
    if st == "-" {
        return Ok(0);
    }
    match kind {
        RegKind::Class => {
            let name = names::from_text(st)?;
            let key = names::find(cat, &names::path(), &name);
            // as RangeVarGetRelid() reports it
            if names::missing_schema(cat, &key).is_some() {
                return Err(names::no_schema(names::schema_of(&key)));
            }
            let (schema, rel) = (names::schema_of(&key), names::bare(&key));
            let system = lookup(&key).map(|d| nsp_oid(d.schema));
            let ns = system.unwrap_or_else(|| ns_oid(cat, &key));
            let found = if schema == names::NOWHERE { None } else { relation_names(cat).into_iter().find(|r| r.1 == rel && r.2 == ns) };
            found.map(|r| r.0).ok_or_else(|| PgError::new(code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", names::dotted(&key))))
        }
        RegKind::Type => {
            let ty = parse_type_text(cat, st).ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("type \"{st}\" does not exist")))?;
            match ty.oid() {
                0 => pg_err!(code::UNDEFINED_OBJECT, "type \"{st}\" does not exist"),
                oid => Ok(oid),
            }
        }
        RegKind::Namespace => {
            let n = ident_from_text(st);
            namespaces(cat).iter().find(|x| x.1 == n).map(|x| x.0).ok_or_else(|| PgError::new(code::UNDEFINED_SCHEMA, format!("schema \"{n}\" does not exist")))
        }
        RegKind::Role => {
            let n = ident_from_text(st);
            cat.sec.role_named(&n).map(|r| r.oid).ok_or_else(|| crate::roles::missing_role(&n))
        }
        RegKind::Proc => crate::functions::regproc_in(cat, st, false),
        RegKind::Procedure => crate::functions::regproc_in(cat, st, true),
        RegKind::Oper => crate::operatorcmds::reg_in(cat, st, false),
        RegKind::Operator => crate::operatorcmds::reg_in(cat, st, true),
        RegKind::Config => crate::tsearch::objects::reg_in(cat, crate::tsearch::objects::Class::Config, st),
        RegKind::Collation => crate::tsearch::objects::reg_in(cat, crate::tsearch::objects::Class::Collation, st),
        RegKind::Dictionary => crate::tsearch::objects::reg_in(cat, crate::tsearch::objects::Class::Dictionary, st),
    }
}

/// pg_input_is_valid() and pg_input_error_info(): what the input function of
/// a type says. Only errors of the value count
pub fn input_error(cat: &Catalog, sess: &SessionInfo, args: &[Datum]) -> PgResult<Result<Datum, PgError>> {
    let text = |i: usize| args[i].to_text().unwrap_or_default();
    let name = text(1);
    // parseTypeString()
    let mut tn = crate::parser::parse_type_name(&name)?;
    crate::resolve::type_name(cat, &names::enter(cat, sess), &mut tn);
    let ty = tn.resolve()?;
    Ok(match crate::typecmds::input(cat, sess, &text(0), &ty) {
        Err(e) if matches!(&e.sqlstate[..2], "0A" | "XX" | "57") => return Err(e),
        r => r,
    })
}

/// A type name written as text ('integer', 'int4', 'character varying(10)',
/// '"char"', 'text[]', '_int4', 'timestamp with time zone').
fn parse_type_text(cat: &Catalog, s: &str) -> Option<DataType> {
    let mut tn = crate::parser::parse_type_name(s).ok()?;
    crate::resolve::type_name(cat, &names::path(), &mut tn);
    let ty = tn.resolve().ok()?;
    // regtype ignores typmods
    Some(match ty {
        DataType::Char(_) => DataType::Char(1),
        DataType::Varchar(_) => DataType::Varchar(None),
        DataType::Numeric(_) => DataType::Numeric(None),
        DataType::Time(_) => DataType::Time(None),
        DataType::TimeTz(_) => DataType::TimeTz(None),
        DataType::Timestamp(_) => DataType::Timestamp(None),
        DataType::TimestampTz(_) => DataType::TimestampTz(None),
        other => other,
    })
}

/// Input function with catalog access: reg* names, arrays of them, and
/// everything else via datum_from_text.
pub fn datum_in(cat: &Catalog, sess: &SessionInfo, s: &str, ty: &DataType) -> PgResult<Datum> {
    match ty {
        DataType::Reg(k) => {
            Ok(Datum::Reg(reg_in(cat, sess, *k, s)?, RegName::Of(*k)))
        }
        // aclitemin()
        DataType::AclItem => {
            let (i, note) = cat.sec.item_from_text(s)?;
            if let Some(n) = note {
                sess.calls.notices.lock().unwrap_or_else(|e| e.into_inner()).push(("WARNING", n));
            }
            Ok(t(cat.sec.item_text(&i)))
        }
        DataType::Array(e) if matches!(**e, DataType::Reg(_) | DataType::AclItem) => {
            let e2 = (**e).clone();
            crate::types::array_in(s, e, &mut |v| datum_in(cat, sess, v, &e2))
        }
        _ => datum_from_text(s, ty),
    }
}

// ----------------------------------------------------------------------
// Deparsing: pg_get_indexdef, pg_get_constraintdef, column defaults
// ----------------------------------------------------------------------

fn find_index(cat: &Catalog, oid: u32) -> Option<(&Table, IndexInfo)> {
    for tb in cat.tables.values() {
        for ix in table_indexes(tb) {
            if ix.oid == oid {
                return Some((tb, ix));
            }
        }
    }
    None
}

fn col_list(tb: &Table, cols: &[usize]) -> String {
    cols.iter().map(|c| quote_ident(&tb.columns[*c].name)).collect::<Vec<_>>().join(", ")
}

pub fn index_def(tb: &Table, ix: &IndexInfo, pretty: bool) -> String {
    let more = ix.more.as_deref();
    let option = |k: usize| more.and_then(|m| m.options.get(k)).map_or(String::new(), |o| crate::indexing::option_sql(o, false));
    let columns: Vec<String> = crate::indexing::column_defs(tb, &ix.columns, more, pretty).into_iter().enumerate().map(|(k, s)| s + &option(k)).collect();
    format!(
        "CREATE {}INDEX {} ON {}{} USING {} ({}){}{}",
        if ix.unique { "UNIQUE " } else { "" },
        quote_ident(&ix.name),
        if tb.partitioned() { "ONLY " } else { "" },
        if pretty { rel_name(&tb.name, true) } else { names::full(&tb.name) },
        crate::opclasscmds::method_name(ix.method()),
        columns.join(", "),
        crate::indexing::tail_sql(tb, more, false),
        crate::indexing::pred_sql(tb, more, pretty).map_or(String::new(), |p| format!(" WHERE {p}"))
    )
}

/// The types of an index's columns
fn index_types(cat: &Catalog, tb: &Table, ix: &IndexInfo) -> Vec<DataType> {
    let rule = tb.indexes.iter().find(|i| i.oid == ix.oid && !i.plain()).and_then(|i| cat.index_rules.get(cat, tb, i).ok());
    match rule {
        Some(r) => r.types.iter().cloned().chain(ix.more.iter().flat_map(|m| &m.include).map(|&c| tb.columns[c].ty.clone())).collect(),
        None => ix.all().iter().map(|&c| tb.columns.get(c).map_or(DataType::Text, |c| c.ty.clone())).collect(),
    }
}

fn find_constraint(cat: &Catalog, oid: u32) -> Option<(&Table, IndexInfo)> {
    for tb in cat.tables.values() {
        for ix in table_indexes(tb) {
            if ix.constraint.map(|c| c.0) == Some(oid) {
                return Some((tb, ix));
            }
        }
    }
    None
}

pub fn constraint_def(tb: &Table, ix: &IndexInfo, pretty: bool) -> String {
    let u = tb.unique.iter().find(|u| u.name == ix.name);
    let mut s = if u.is_some_and(|u| u.exclude) {
        // pg_get_indexdef_worker() with the operators
        let more = ix.more.as_deref();
        let columns: Vec<String> = crate::indexing::column_defs(tb, &ix.columns, more, pretty)
            .into_iter()
            .enumerate()
            .map(|(k, s)| {
                let o = more.and_then(|m| m.options.get(k)).cloned().unwrap_or_default();
                let op = o.excl.and_then(crate::pgcat::oper_row).map_or("???", |o| o.name);
                format!("{s}{} WITH {op}", crate::indexing::option_sql(&o, false))
            })
            .collect();
        let pred = crate::indexing::pred_sql(tb, more, pretty).map_or(String::new(), |p| format!(" WHERE ({p})"));
        format!("EXCLUDE USING {} ({}){}{pred}", crate::opclasscmds::method_name(ix.method()), columns.join(", "), crate::indexing::tail_sql(tb, more, false))
    } else {
        let kind = if ix.primary { "PRIMARY KEY" } else { "UNIQUE" };
        let period = if ix.more.as_ref().is_some_and(|m| m.period) { " WITHOUT OVERLAPS" } else { "" };
        let more = ix.more.as_deref();
        let nulls = if more.is_some_and(|m| m.nulls_not_distinct) { " NULLS NOT DISTINCT" } else { "" };
        let include = more.filter(|m| !m.include.is_empty()).map_or(String::new(), |m| format!(" INCLUDE ({})", col_list(tb, &m.include)));
        format!("{kind}{nulls} ({}{period}){include}", col_list(tb, &ix.columns))
    };
    if u.is_some_and(|u| u.deferrable) {
        s.push_str(" DEFERRABLE");
    }
    if u.is_some_and(|u| u.deferred) {
        s.push_str(" INITIALLY DEFERRED");
    }
    s
}

/// pg_attrdef.adbin: PostgreSQL stores a node tree; here it refers to the
/// column, and pg_get_expr deparses the stored default from it.
pub fn adbin_ref(rel: u32, attnum: usize) -> String {
    format!("{{COLUMNDEFAULT :relid {rel} :attnum {attnum}}}")
}

fn parse_adbin_ref(s: &str) -> Option<(u32, usize)> {
    let rest = s.strip_prefix("{COLUMNDEFAULT :relid ")?.strip_suffix('}')?;
    let (rel, att) = rest.split_once(" :attnum ")?;
    Some((rel.parse().ok()?, att.parse().ok()?))
}

pub fn has_default(c: &crate::catalog::Column) -> bool {
    c.generated.is_some() || c.serial || c.default.as_ref().is_some_and(|e| !matches!(e, ast::Expr::Literal(ast::Literal::Null, _)))
}

/// Column default as pg_get_expr(adbin, adrelid[, pretty]) prints it.
pub fn default_expr(tb: &Table, attnum: usize, pretty: bool) -> Option<String> {
    default_expr_in(tb, attnum, pretty, true)
}

/// default_expr() with relation names qualified unless `visible`
pub fn default_expr_in(tb: &Table, attnum: usize, pretty: bool, visible: bool) -> Option<String> {
    let c = &tb.columns[attnum - 1];
    if c.serial {
        let seq = rel_name(&seq_name(c), visible);
        return Some(format!("nextval({}::regclass)", quote_literal(&seq)));
    }
    if !has_default(c) {
        return None;
    }
    if c.generated.is_some() {
        return Some(generated_expr_sql(tb, attnum - 1, pretty));
    }
    Some(deparse_default(c.default.as_ref()?, &c.ty, pretty, visible))
}

/// The default of a view's column, as default_expr_in()
fn view_default_expr(v: &crate::catalog::View, attnum: usize, pretty: bool, visible: bool) -> Option<String> {
    let (name, ty) = v.columns.get(attnum.checked_sub(1)?)?;
    v.defaults.get(name).map(|e| deparse_default(e, ty, pretty, visible))
}

pub(crate) fn deparse_default(e: &ast::Expr, ty: &DataType, pretty: bool, visible: bool) -> String {
    // cookDefault() and pg_get_expr(): the analyzed tree, deparsed
    if let Ok(node) = crate::parse_expr::cook_default_in(e, ty, visible) {
        return crate::ruleutils::deparse_expression(&node, crate::ruleutils::pretty_flags(pretty), false);
    }
    // not transformable (parse_expr.rs lacks the construct): the SQL text
    e.to_sql()
}

/// pretty-printing drops the parentheses around the whole expression
fn strip_outer_parens(s: &str) -> &str {
    if s.starts_with('(') && s.ends_with(')') {
        let mut depth = 0;
        let mut in_str = false;
        for (i, ch) in s.char_indices() {
            match ch {
                '\'' => in_str = !in_str,
                '(' if !in_str => depth += 1,
                ')' if !in_str => {
                    depth -= 1;
                    if depth == 0 && i != s.len() - 1 {
                        return s;
                    }
                }
                _ => {}
            }
        }
        return &s[1..s.len() - 1];
    }
    s
}

// ----------------------------------------------------------------------
// Relation contents
// ----------------------------------------------------------------------

/// The columns with statistics
fn all_stats(cat: &Catalog) -> impl Iterator<Item = (&Table, usize, &crate::statistics::ColumnStats)> {
    cat.stats.iter().filter_map(|(oid, s)| Some((cat.table_by_oid(*oid)?, s))).flat_map(|(t, s)| {
        let there = move |c: &crate::statistics::ColumnStats| t.column_index(&c.name).filter(|&i| t.columns[i].ty.oid() == c.typ);
        s.columns().iter().filter_map(move |c| Some((t, there(c)?, c)))
    })
}

/// What ANALYZE has found for the objects of CREATE STATISTICS: with their
/// tables, and is it with the tables below?
fn extended(cat: &Catalog) -> Vec<(&crate::statext::Statext, &Table, bool, &crate::statext::Data)> {
    let mut out = vec![];
    for s in &cat.statexts {
        let (Some(t), Some(stats)) = (cat.table_by_oid(s.rel), cat.stats.get(&s.rel)) else { continue };
        out.extend([false, true].into_iter().filter_map(|i| Some((s, t, i, &**stats.extended(s.oid, i)?))));
    }
    out
}

/// The expressions of such an object, their types and statistics
fn expression_stats<'c>(cat: &'c Catalog, s: &crate::statext::Statext, t: &Table, inherited: bool) -> Vec<(String, DataType, Option<&'c crate::statistics::ColumnStats>)> {
    let Some(rule) = s.as_index(t).and_then(|i| cat.index_rules.get(cat, t, &i).ok()) else { return vec![] };
    let names = s.expressions(cat).unwrap_or_default();
    let one = |(i, sql): (usize, String)| {
        let k = s.columns.len() + i;
        let id = crate::statistics::index_column(s.oid, k);
        (sql, rule.types[k].clone(), cat.stats.get(&t.oid).and_then(|x| x.columns().iter().find(|c| c.name == id && c.inherited == inherited)))
    };
    names.into_iter().enumerate().map(one).collect()
}

/// Those of the expressions in indexes: with the names and numbers of the
/// indexes' columns, and their types
fn index_stats(cat: &Catalog) -> Vec<(&Table, &crate::catalog::Index, String, usize, DataType, &crate::statistics::ColumnStats)> {
    let mut out = vec![];
    for (oid, s) in &cat.stats {
        let Some(t) = cat.table_by_oid(*oid) else { continue };
        for i in t.indexes.iter().filter(|i| i.columns.contains(&crate::catalog::EXPR)) {
            let names = crate::indexing::column_names(t, &i.columns, i.more.as_deref());
            let Ok(rule) = cat.index_rules.get(cat, t, i) else { continue };
            for (k, name) in names.into_iter().enumerate() {
                let id = crate::statistics::index_column(i.oid, k);
                if let Some(c) = s.columns().iter().find(|c| c.name == id) {
                    out.push((t, i, name, k, rule.types[k].clone(), c));
                }
            }
        }
    }
    out
}

/// The rows of a catalog that PostgreSQL ships (tools/gen_rows.py), except
/// those that depend on something else
fn shipped(def: &RelDef) -> &'static [Row] {
    const FILES: &[(&str, &str)] = &[
        ("pg_operator", include_str!("pgcat/rows/pg_operator.tsv")),
        ("pg_aggregate", include_str!("pgcat/rows/pg_aggregate.tsv")),
        ("pg_amop", include_str!("pgcat/rows/pg_amop.tsv")),
        ("pg_amproc", include_str!("pgcat/rows/pg_amproc.tsv")),
        ("pg_opclass", include_str!("pgcat/rows/pg_opclass.tsv")),
        ("pg_opfamily", include_str!("pgcat/rows/pg_opfamily.tsv")),
        ("pg_cast", include_str!("pgcat/rows/pg_cast.tsv")),
        ("pg_am", include_str!("pgcat/rows/pg_am.tsv")),
        ("pg_proc", include_str!("pgcat/rows/pg_proc.tsv")),
        ("pg_description", include_str!("pgcat/rows/pg_description.tsv")),
        // (the pseudo-types)
        ("pg_type", include_str!("pgcat/rows/pg_type.tsv")),
        ("sql_features", include_str!("pgcat/rows/sql_features.tsv")),
        ("sql_implementation_info", include_str!("pgcat/rows/sql_implementation_info.tsv")),
        ("sql_parts", include_str!("pgcat/rows/sql_parts.tsv")),
        ("sql_sizing", include_str!("pgcat/rows/sql_sizing.tsv")),
    ];
    static ROWS: [OnceLock<Vec<Row>>; 15] = [const { OnceLock::new() }; 15];
    let Some(k) = FILES.iter().position(|f| f.0 == def.name) else { return &[] };
    ROWS[k].get_or_init(|| {
        let cols = columns(def);
        let value = |s: &str, ty: &DataType| match ty {
            _ if s == "\\N" => Datum::Null,
            // (they are stored as numbers)
            DataType::Reg(k) => Datum::Reg(s.parse().unwrap_or(0), RegName::Of(*k)),
            ty => {
                // (COPY's escapes, as far as they occur)
                let (mut text, mut it) = (String::new(), s.chars());
                while let Some(c) = it.next() {
                    text.push(match c {
                        '\\' => match it.next() {
                            Some('n') => '\n',
                            Some('t') => '\t',
                            Some(c) => c,
                            None => '\\',
                        },
                        c => c,
                    });
                }
                datum_from_text(&text, ty).unwrap_or(Datum::Null)
            }
        };
        FILES[k].1.lines().map(|l| l.split('\t').zip(cols).map(|(s, c)| value(s, &c.1)).collect()).collect()
    })
}

/// Rows of one catalog relation, as of the statement's snapshot.
pub fn rows(def: &RelDef, cat: &Catalog, sess: &SessionInfo) -> Vec<Row> {
    if let Some(r) = crate::aclcat::rows(def, cat, sess) {
        return r;
    }
    let cols = columns(def);
    let mut out = if def.kind == 'r' { shipped(def).to_vec() } else { vec![] };
    if def.oid == 2609 && !cat.tsearch.is_empty() {
        // (a built-in object that was changed has its comment with it)
        out.retain(|r| !cat.tsearch.iter().any(|x| r[0] == Datum::Oid(x.oid) && r[1] == Datum::Oid(x.class().oid())));
    }
    let mut push = |vals: Vec<(&str, Datum)>| out.push(row(cols, vals));
    let user = cat.sec.role_name(ROLE_OID);
    let db = sess.database.clone();
    match (def.schema, def.name) {
        (PC, "pg_namespace") => {
            for (oid, n) in namespaces(cat) {
                push(vec![("oid", o(oid)), ("nspname", t(n))]);
            }
        }
        (PC, "pg_class") => {
            for tb in cat.tables.values() {
                let idx = table_indexes(tb);
                push(vec![
                    ("oid", o(tb.oid)),
                    ("relname", t(names::bare(&tb.name))),
                    ("relchecks", i2(tb.checks.len() as i64)),
                    ("relnamespace", o(ns_oid(cat, &tb.name))),
                    ("relowner", o(ROLE_OID)),
                    ("relam", o(if tb.partitioned() || tb.foreign.is_some() { 0 } else { AM_HEAP })),
                    ("relfilenode", o(if tb.partitioned() || tb.foreign.is_some() { 0 } else { tb.oid })),
                    ("reltablespace", o(tb.tablespace)),
                    ("relispartition", b(tb.bound.is_some())),
                    ("relhassubclass", b(cat.children.contains_key(&tb.oid))),
                    ("relpartbound", if tb.bound.is_some() { t(format!("{{PARTITIONBOUND :relid {}}}", tb.oid)) } else { Datum::Null }),
                    ("reltuples", Datum::Float4(cat.stats.get(&tb.oid).map_or(-1.0, |s| s.tuples))),
                    ("relpages", i4(cat.stats.get(&tb.oid).map_or(0, |s| s.pages) as i64)),
                    ("relallvisible", i4(cat.stats.get(&tb.oid).map_or(0, |s| s.visible) as i64)),
                    ("relallfrozen", i4(cat.stats.get(&tb.oid).map_or(0, |s| s.frozen) as i64)),
                    ("relhasindex", b(!idx.is_empty())),
                    ("relhastriggers", b(has_triggers(cat, tb.oid, Some(tb)))),
                    ("relpersistence", if tb.unlogged { t("u") } else { persistence(&tb.name) }),
                    ("reltype", o(crate::pgtype::row_type(tb.oid))),
                    ("reloftype", o(tb.of_type)),
                    ("relrowsecurity", b(crate::policy::flags(cat, tb.oid).0)),
                    ("relforcerowsecurity", b(crate::policy::flags(cat, tb.oid).1)),
                    ("relkind", t(if tb.partitioned() { "p" } else if tb.matview.is_some() { "m" } else if tb.foreign.is_some() { "f" } else { "r" })),
                    ("relhasrules", b(tb.matview.is_some() || !crate::rules::of(cat, tb.oid).is_empty())),
                    ("relnatts", i2(tb.columns.len() as i64)),
                    ("relispopulated", b(tb.matview.as_ref().is_none_or(|m| m.populated))),
                    ("relreplident", t(tb.replident.to_string())),
                    ("reloptions", reloptions(&tb.options)),
                ]);
                for ix in idx {
                    let mine = crate::inherit::indexes(tb).into_iter().find(|i| i.oid == ix.oid);
                    push(vec![
                        ("relispartition", b(mine.is_some_and(|i| i.parent != 0))),
                        ("relhassubclass", b(tb.partitioned() && !partitions_of(cat, ix.oid).is_empty())),
                        ("oid", o(ix.oid)),
                        ("relname", t(&ix.name)),
                        ("relnamespace", o(ns_oid(cat, &tb.name))),
                        ("relowner", o(ROLE_OID)),
                        ("relam", o(ix.method())),
                        ("reltuples", Datum::Float4(cat.stats.get(&ix.oid).or_else(|| cat.stats.get(&tb.oid)).filter(|_| !tb.partitioned()).map_or(0.0, |s| s.tuples.max(0.0)))),
                        ("relpages", i4(crate::statistics::index_pages(cat, tb, ix.oid) as i64)),
                        ("relallvisible", i4(cat.stats.get(&ix.oid).map_or(0, |s| s.visible) as i64)),
                        ("relallfrozen", i4(cat.stats.get(&ix.oid).map_or(0, |s| s.frozen) as i64)),
                        ("relfilenode", o(if tb.partitioned() { 0 } else { ix.oid })),
                        ("reltablespace", o(ix.more.as_ref().map_or(0, |m| m.tablespace))),
                        ("relpersistence", if tb.unlogged { t("u") } else { persistence(&tb.name) }),
                        ("relkind", t(if tb.partitioned() { "I" } else { "i" })),
                        ("relnatts", i2(ix.all().len() as i64)),
                        ("reloptions", reloptions(ix.more.as_ref().map_or(&[], |m| &m.with))),
                        ("relispopulated", b(true)),
                        ("relreplident", t("n")),
                    ]);
                }
            }
            for s in cat.sequences.values() {
                push(vec![
                    ("oid", o(s.oid)),
                    ("relname", t(names::bare(&s.name))),
                    ("relnamespace", o(ns_oid(cat, &s.name))),
                    ("relowner", o(ROLE_OID)),
                    ("relpersistence", if s.owner.as_ref().and_then(|o| cat.table_by_oid(o.table_oid)).is_some_and(|t| t.unlogged) { t("u") } else { persistence(&s.name) }),
                    ("relkind", t("S")),
                    ("relnatts", i2(3)),
                    ("relispopulated", b(true)),
                    ("relreplident", t("n")),
                ]);
            }
            for v in cat.views.values() {
                push(vec![
                    ("oid", o(v.oid)),
                    ("relname", t(names::bare(&v.name))),
                    ("relnamespace", o(ns_oid(cat, &v.name))),
                    ("relowner", o(ROLE_OID)),
                    ("relam", o(0)),
                    ("reltuples", Datum::Float4(-1.0)),
                    ("relpersistence", persistence(&v.name)),
                    ("relkind", t("v")),
                    ("reltype", o(crate::pgtype::row_type(v.oid))),
                    ("relhastriggers", b(has_triggers(cat, v.oid, None))),
                    ("relnatts", i2(v.columns.len() as i64)),
                    ("relhasrules", b(true)),
                    ("relispopulated", b(true)),
                    ("relreplident", t("n")),
                    ("reloptions", {
                        let l: Vec<Datum> = v.barrier.iter().map(|i| t(format!("security_barrier={i}"))).chain(v.invoker.iter().map(|i| t(format!("security_invoker={i}")))).chain(v.check_option.iter().map(|c| t(format!("check_option={}", c.to_lowercase())))).collect();
                        if l.is_empty() { Datum::Null } else { ArrayVal::new(l, &DataType::Text) }
                    }),
                ]);
            }
            for (ty, c) in composites(cat) {
                push(vec![
                    ("oid", o(c.relid)),
                    ("relname", t(names::bare(&ty.key))),
                    ("relnamespace", o(ns_oid(cat, &ty.key))),
                    ("reltype", o(ty.oid)),
                    ("relowner", o(ROLE_OID)),
                    ("reltuples", Datum::Float4(-1.0)),
                    ("relpersistence", persistence(&ty.key)),
                    ("relkind", t("c")),
                    ("relnatts", i2(c.desc.len() as i64)),
                    ("relispopulated", b(true)),
                    ("relreplident", t("n")),
                ]);
            }
            for d in rels() {
                push(vec![
                    ("oid", o(d.oid)),
                    ("relname", t(d.name)),
                    ("relnamespace", o(nsp_oid(d.schema))),
                    ("relowner", o(ROLE_OID)),
                    ("relpersistence", t("p")),
                    ("relkind", t(d.kind.to_string())),
                    ("relhasrules", b(d.kind == 'v')),
                    ("relnatts", i2(columns(d).len() as i64)),
                    ("relispopulated", b(true)),
                    ("relreplident", t("n")),
                ]);
            }
        }
        (PC, "pg_attribute") => {
            // of the next column: STORAGE and COMPRESSION
            let large = std::cell::Cell::new(crate::catalog::LargeValues::default());
            // and OPTIONS of a foreign table's
            let options = std::cell::Cell::new(Datum::Null);
            // and its collation, where it is not the type's
            let collation = std::cell::Cell::new(0);
            // and SET STATISTICS, SET (...)
            let tuned = std::cell::RefCell::new(crate::catalog::Tuning::default());
            let mut attr = |relid: u32, num: usize, name: &str, ty: &DataType, notnull: bool, hasdef: bool, identity: Option<char>, inh: crate::ast::Inherited| {
                let (len, byval, align) = type_len(ty);
                let ty_oid = match ty {
                    DataType::Array(e) => e.array_oid(),
                    other => other.oid(),
                };
                let tuning = tuned.take();
                push(vec![
                    ("attrelid", o(relid)),
                    ("attname", t(name)),
                    ("atttypid", o(ty_oid)),
                    ("attlen", i2(len as i64)),
                    ("attnum", i2(num as i64)),
                    ("atttypmod", i4(typmod_of(ty) as i64)),
                    ("attndims", i2(matches!(ty, DataType::Array(_)) as i64)),
                    ("attbyval", b(byval)),
                    ("attalign", t(align.to_string())),
                    ("attstorage", large.get().storage.map_or_else(|| t(type_storage(ty)), |c| t(c.to_string()))),
                    ("attcompression", t(large.take().compression.map(String::from).unwrap_or_default())),
                    ("attnotnull", b(notnull)),
                    ("atthasdef", b(hasdef)),
                    // (they exclude each other)
                    ("attidentity", t(identity.filter(|k| matches!(k, 'a' | 'd')).map(String::from).unwrap_or_default())),
                    ("attgenerated", t(identity.filter(|k| matches!(k, 's' | 'v')).map(String::from).unwrap_or_default())),
                    ("attislocal", b(inh.local)),
                    ("attinhcount", i2(inh.count as i64)),
                    ("attstattarget", tuning.target.map_or(Datum::Null, |n| i2(n as i64))),
                    ("attoptions", reloptions(&tuning.options)),
                    ("attcollation", o(crate::collate::effective(ty, collation.take()))),
                    ("attfdwoptions", options.replace(Datum::Null)),
                ]);
            };
            for tb in cat.tables.values() {
                for (i, c) in tb.columns.iter().enumerate() {
                    let hasdef = has_default(c);
                    large.set(c.large);
                    tuned.replace(c.tuning.clone());
                    collation.set(c.collation);
                    if let Some(f) = &tb.foreign {
                        options.set(crate::foreign::shown(f.column(&c.name)));
                    }
                    attr(tb.oid, i + 1, &c.name, &c.ty, c.not_null, hasdef, c.identity.or(c.generated), c.inh.column);
                }
                for ix in table_indexes(tb) {
                    let names = crate::indexing::column_names(tb, &ix.all(), ix.more.as_deref());
                    for (k, (n, ty)) in names.iter().zip(index_types(cat, tb, &ix)).enumerate() {
                        // (a GIN index stores keys: opckeytype)
                        let ty = if ix.method() == crate::opclasscmds::GIN {
                            crate::gin::key_type(ix.more.as_deref(), k, &ty)
                        } else {
                            large.set(ix.all().get(k).and_then(|c| tb.columns.get(*c)).map(|c| c.large).unwrap_or_default());
                            ty
                        };
                        let target = ix.more.as_ref().and_then(|m| m.options.get(k)?.target);
                        tuned.replace(crate::catalog::Tuning { target, options: vec![] });
                        collation.set(index_collation(tb, &ix, k, &ty));
                        attr(ix.oid, k + 1, n, &ty, false, false, None, Default::default());
                    }
                }
            }
            for (_, k) in composites(cat) {
                for (i, (n, ty)) in k.desc.iter().enumerate() {
                    collation.set(k.collations.iter().find(|c| c.0 == *n).map_or(0, |c| c.1));
                    attr(k.relid, i + 1, n, ty, false, false, None, Default::default());
                }
            }
            for s in cat.sequences.values() {
                attr(s.oid, 1, "last_value", &DataType::Int8, true, false, None, Default::default());
                attr(s.oid, 2, "log_cnt", &DataType::Int8, true, false, None, Default::default());
                attr(s.oid, 3, "is_called", &DataType::Bool, true, false, None, Default::default());
            }
            for v in cat.views.values() {
                for (i, (n, ty)) in v.columns.iter().enumerate() {
                    collation.set(v.collations.get(i).copied().unwrap_or(0));
                    attr(v.oid, i + 1, n, ty, false, v.defaults.contains_key(n), None, Default::default());
                }
            }
            for d in rels() {
                for (i, (n, ty)) in columns(d).iter().enumerate() {
                    attr(d.oid, i + 1, n, ty, d.kind == 'r', false, None, Default::default());
                }
            }
        }
        (PC, "pg_type") => {
            let reg = |name: &str| Datum::Reg(crate::pgcat::builtins_named(name).first().map_or(0, |p| p.oid), RegName::Shown(Arc::from(name)));
            for r in base_types() {
                let typname = r.ty.typname();
                let io = match r.ty {
                    DataType::Range(_) => "range_",
                    DataType::Multirange(_) => "multirange_",
                    DataType::Geo(crate::adt::geo::GeoType::Polygon) => "poly_",
                    DataType::Geo(g) => ["point_", "lseg_", "path_", "box_", "line_", "circle_"].into_iter().find(|n| n.starts_with(g.name())).unwrap_or(typname),
                    _ => typname,
                };
                // (timestamptz_in is not timestamptzin)
                let own = crate::pgcat::type_row(r.oid).and_then(|t| t.input.strip_suffix("in")).unwrap_or(io);
                let io_own = if io.ends_with("range_") { io } else { own };
                // name is subscriptable as a fixed-length array of "char"
                let elem = if matches!(r.ty, DataType::Name | DataType::Geo(_)) { crate::pgcat::type_row(r.oid).map_or(0, |t| t.elem) } else { r.ty.elem_type().map(|e| e.oid()).unwrap_or(0) };
                push(vec![
                    ("oid", o(r.oid)),
                    ("typname", t(if matches!(r.ty, DataType::Char(_)) { "bpchar" } else { typname })),
                    ("typnamespace", o(NS_PG_CATALOG)),
                    ("typowner", o(ROLE_OID)),
                    ("typlen", i2(r.len as i64)),
                    ("typbyval", b(r.byval)),
                    ("typtype", t(match r.ty {
                        DataType::Unknown => "p",
                        DataType::Range(_) => "r",
                        DataType::Multirange(_) => "m",
                        _ => "b",
                    })),
                    ("typcategory", t(r.category.to_string())),
                    ("typispreferred", b(r.preferred)),
                    ("typisdefined", b(true)),
                    ("typdelim", t(if r.oid == 603 { ";" } else { "," })),
                    ("typelem", o(elem)),
                    ("typarray", o(r.ty.array_oid())),
                    ("typsubscript", if elem != 0 && !matches!(r.ty, DataType::Int2Vector | DataType::OidVector) { reg("raw_array_subscript_handler") } else { reg("-") }),
                    ("typinput", reg(&format!("{io_own}in"))),
                    ("typoutput", reg(&format!("{io_own}out"))),
                    ("typreceive", reg(&format!("{io_own}recv"))),
                    ("typsend", reg(&format!("{io_own}send"))),
                    ("typanalyze", reg(if matches!(io, "range_" | "multirange_") { if io == "range_" { "range_typanalyze" } else { "multirange_typanalyze" } } else { "-" })),
                    ("typalign", t(r.align.to_string())),
                    ("typstorage", t(type_storage(&r.ty))),
                    ("typtypmod", i4(-1)),
                    ("typcollation", o(collation_of(&r.ty))),
                ]);
                if r.ty.array_oid() != 0 {
                    push(vec![
                        ("oid", o(r.ty.array_oid())),
                        ("typname", t(format!("_{}", if matches!(r.ty, DataType::Char(_)) { "bpchar" } else { typname }))),
                        ("typnamespace", o(NS_PG_CATALOG)),
                        ("typowner", o(ROLE_OID)),
                        ("typlen", i2(-1)),
                        ("typtype", t("b")),
                        ("typcategory", t("A")),
                        ("typisdefined", b(true)),
                        ("typdelim", t(if r.oid == 603 { ";" } else { "," })),
                        ("typelem", o(r.oid)),
                        ("typsubscript", reg("array_subscript_handler")),
                        ("typinput", reg("array_in")),
                        ("typoutput", reg("array_out")),
                        ("typreceive", reg("array_recv")),
                        ("typsend", reg("array_send")),
                        ("typalign", t(if r.align == 'd' { "d" } else { "i" })),
                        ("typstorage", t("x")),
                        ("typtypmod", i4(-1)),
                        ("typcollation", o(collation_of(&r.ty))),
                    ]);
                }
            }
            let reg = |name: &str| Datum::Reg(crate::pgcat::builtins_named(name).first().map_or(0, |p| p.oid), RegName::Shown(Arc::from(name)));
            let proc = |oid: u32| Datum::Reg(oid, RegName::Of(RegKind::Proc));
            for ty in cat.types.list() {
                let io = ty.base().map_or([0; 7], |b| b.oids);
                let preferred = ty.base().is_some_and(|b| b.preferred);
                let ns = ns_oid(cat, &ty.key);
                let Some(r) = crate::pgcat::type_row(ty.oid) else { continue };
                let domain = ty.domain();
                let base = domain.map(|d| &d.base);
                let default = domain.and_then(|d| d.default.as_ref().map(|e| domain_default(&d.base, e))).or_else(|| ty.base()?.default.clone());
                push(vec![
                    ("oid", o(ty.oid)),
                    ("typname", t(r.name)),
                    ("typnamespace", o(ns)),
                    ("typowner", o(ROLE_OID)),
                    ("typlen", i2(r.len as i64)),
                    ("typbyval", b(r.byval)),
                    ("typtype", t(r.typtype.to_string())),
                    ("typcategory", t(r.category.to_string())),
                    ("typispreferred", b(preferred)),
                    ("typisdefined", b(ty.kind != crate::pgtype::Kind::Shell)),
                    ("typdelim", t(r.delim.to_string())),
                    ("typrelid", o(ty.composite().map_or(0, |c| c.relid))),
                    ("typelem", o(io[6])),
                    ("typarray", o(ty.array_oid)),
                    ("typmodin", proc(io[4])),
                    ("typmodout", proc(io[5])),
                    ("typinput", if io[0] != 0 { proc(io[0]) } else { reg(r.input) }),
                    ("typoutput", if io[1] != 0 { proc(io[1]) } else { reg(r.output) }),
                    ("typreceive", if io[2] != 0 { proc(io[2]) } else { reg(match r.typtype { 'e' => "enum_recv", 'd' => "domain_recv", 'c' => "record_recv", 'r' => "range_recv", 'm' => "multirange_recv", _ => "-" }) }),
                    ("typsend", if io[3] != 0 { proc(io[3]) } else { reg(&match r.typtype { 'e' => "enum_send".to_string(), 'c' => "record_send".into(), 'r' => "range_send".into(), 'm' => "multirange_send".into(), 'd' => r.output.replace("out", "send"), _ => "-".into() }) }),
                    ("typanalyze", reg(match r.typtype { 'r' => "range_typanalyze", 'm' => "multirange_typanalyze", _ => "-" })),
                    ("typalign", t(r.align.to_string())),
                    ("typstorage", t(r.storage.to_string())),
                    ("typnotnull", b(domain.is_some_and(|d| d.not_null.is_some()))),
                    ("typbasetype", o(base.map_or(0, DataType::oid))),
                    ("typtypmod", i4(base.map_or(-1, |t| typmod_of(t) as i64))),
                    ("typndims", i4(base.is_some_and(|t| matches!(t, DataType::Array(_))) as i64)),
                    ("typcollation", o(r.collation)),
                    ("typdefaultbin", default.as_ref().filter(|_| domain.is_some()).map_or(Datum::Null, t)),
                    ("typdefault", default.as_ref().map_or(Datum::Null, t)),
                ]);
                let Some(a) = crate::pgcat::type_row(ty.array_oid) else { continue };
                push(vec![
                    ("oid", o(ty.array_oid)),
                    ("typname", t(a.name)),
                    ("typnamespace", o(ns)),
                    ("typowner", o(ROLE_OID)),
                    ("typlen", i2(-1)),
                    ("typbyval", b(false)),
                    ("typtype", t("b")),
                    ("typcategory", t("A")),
                    ("typispreferred", b(false)),
                    ("typisdefined", b(true)),
                    ("typdelim", t(a.delim.to_string())),
                    ("typelem", o(ty.oid)),
                    ("typsubscript", reg("array_subscript_handler")),
                    ("typinput", reg("array_in")),
                    ("typoutput", reg("array_out")),
                    ("typreceive", reg("array_recv")),
                    ("typsend", reg("array_send")),
                    ("typalign", t(a.align.to_string())),
                    ("typstorage", t("x")),
                    ("typtypmod", i4(-1)),
                    ("typcollation", o(a.collation)),
                ]);
            }
        }
        (PC, "pg_range") => {
            use crate::pgcat;
            let reg = |oid: u32| match pgcat::proc_row(oid) {
                Some(p) => Datum::Reg(oid, RegName::Shown(Arc::from(p.name))),
                None => Datum::Reg(0, RegName::Unknown),
            };
            // a function of the built-in ones, by its name and number of arguments
            let named = |name: &str, n: usize, arg: u32| pgcat::builtins_named(name).iter().find(|p| p.args.len() == n && (arg == 0 || p.args[0] == arg)).map_or(0, |p| p.oid);
            for r in pgcat::data::RANGES {
                let (Some(t), Some(m)) = (pgcat::type_row(r.typid), pgcat::type_row(r.multitypid)) else { continue };
                push(vec![
                    ("rngtypid", o(r.typid)),
                    ("rngsubtype", o(r.subtype)),
                    ("rngmultitypid", o(r.multitypid)),
                    ("rngcollation", o(0)),
                    ("rngsubopc", o(DataType::from_oid(r.subtype).map_or(0, |t| opclass_of(&t)))),
                    ("rngconstruct2", reg(named(t.name, 2, 0))),
                    ("rngconstruct3", reg(named(t.name, 3, 0))),
                    ("rngmltconstruct0", reg(named(m.name, 0, 0))),
                    ("rngmltconstruct1", reg(named(m.name, 1, r.typid))),
                    ("rngmltconstruct2", reg(named(m.name, 1, t.array))),
                    ("rngcanonical", reg(named(&format!("{}_canonical", t.name), 1, 0))),
                    ("rngsubdiff", reg(named(&format!("{}_subdiff", t.name), 2, 0))),
                ]);
            }
            for ty in cat.types.list() {
                let Some(r) = ty.range() else { continue };
                let make = cat.types.get(r.multirange).map_or([0; 3], |m| if let crate::pgtype::Kind::Multirange { make, .. } = m.kind { make } else { [0; 3] });
                push(vec![
                    ("rngtypid", o(ty.oid)),
                    ("rngsubtype", o(r.subtype.oid())),
                    ("rngmultitypid", o(r.multirange)),
                    ("rngcollation", o(r.collation)),
                    ("rngsubopc", o(r.opclass)),
                    ("rngconstruct2", reg(r.make[0])),
                    ("rngconstruct3", reg(r.make[1])),
                    ("rngmltconstruct0", reg(make[0])),
                    ("rngmltconstruct1", reg(make[1])),
                    ("rngmltconstruct2", reg(make[2])),
                    ("rngcanonical", reg(0)),
                    ("rngsubdiff", reg(r.diff)),
                ]);
            }
        }
        (PC, "pg_inherits") => {
            for tb in cat.tables.values() {
                for (i, p) in tb.parents.iter().enumerate() {
                    push(vec![("inhrelid", o(tb.oid)), ("inhparent", o(*p)), ("inhseqno", i4(i as i64 + 1)), ("inhdetachpending", b(false))]);
                }
                for ix in table_indexes(tb).iter().filter(|i| i.parent != 0) {
                    push(vec![("inhrelid", o(ix.oid)), ("inhparent", o(ix.parent)), ("inhseqno", i4(1)), ("inhdetachpending", b(false))]);
                }
            }
        }
        (PC, "pg_partitioned_table") => {
            for tb in cat.tables.values() {
                let Some(p) = &tb.partition_by else { continue };
                let key = crate::partition::key_parts(cat, sess, tb).unwrap_or_default();
                let exprs = key.iter().any(|k| k.column.is_none());
                let default = cat.children_of(tb.oid).find(|c| c.bound.as_ref().is_some_and(|x| x.kind == crate::ast::BoundKind::Default)).map_or(0, |c| c.oid);
                push(vec![
                    ("partrelid", o(tb.oid)),
                    ("partstrat", t(p.strategy.to_string())),
                    ("partnatts", i2(key.len() as i64)),
                    ("partdefid", o(default)),
                    ("partattrs", int2vec(key.iter().map(|k| k.column.map_or(0, |c| c as i64 + 1)).collect())),
                    ("partclass", oidvec(key.iter().zip(&p.keys).map(|(k, d)| if let Some(c) = d.opclass.as_deref().and_then(crate::opclasscmds::referenced) { c } else if p.strategy == 'h' { hash_opclass_of(&k.ty) } else { opclass_of(&k.ty) }).collect())),
                    ("partcollation", oidvec(key.iter().map(|k| k.collation).collect())),
                    ("partexprs", if exprs { t(format!("{{PARTITIONKEY :relid {}}}", tb.oid)) } else { Datum::Null }),
                ]);
            }
        }
        (PC, "pg_enum") => {
            for ty in cat.types.list() {
                for l in ty.enum_labels() {
                    push(vec![("oid", o(l.oid)), ("enumtypid", o(ty.oid)), ("enumsortorder", Datum::Float4(l.shown)), ("enumlabel", t(&l.label))]);
                }
            }
        }
        (PC, "pg_index") => {
            for tb in cat.tables.values() {
                for ix in table_indexes(tb) {
                    let n = ix.columns.len();
                    let types = index_types(cat, tb, &ix);
                    let option = |k: usize| ix.more.as_ref().and_then(|m| m.options.get(k));
                    let has = |f: fn(&crate::catalog::IndexMore) -> bool| ix.more.as_ref().is_some_and(|m| f(m));
                    push(vec![
                        ("indexrelid", o(ix.oid)),
                        ("indrelid", o(tb.oid)),
                        ("indnatts", i2(ix.all().len() as i64)),
                        ("indnullsnotdistinct", b(has(|m| m.nulls_not_distinct))),
                        ("indisreplident", b(has(|m| m.replident))),
                        ("indisclustered", b(has(|m| m.clustered))),
                        ("indnkeyatts", i2(n as i64)),
                        ("indisunique", b(ix.unique)),
                        ("indisprimary", b(ix.primary)),
                        ("indimmediate", b(!tb.unique.iter().any(|u| u.deferrable && u.name == ix.name))),
                        ("indisexclusion", b(has(|m| m.excludes()))),
                        ("indisvalid", b(!tb.partitioned() || crate::inherit::indexes(tb).iter().any(|i| i.oid == ix.oid && i.valid))),
                        ("indisready", b(true)),
                        ("indislive", b(true)),
                        ("indkey", int2vec(ix.all().iter().map(|c| if *c == crate::catalog::EXPR { 0 } else { *c as i64 + 1 }).collect())),
                        ("indcollation", oidvec(types.iter().take(n).enumerate().map(|(k, t)| index_collation(tb, &ix, k, t)).collect())),
                        ("indclass", oidvec(types.iter().take(n).enumerate().map(|(k, t)| {
                            option(k).and_then(|o| o.opclass.as_deref()).and_then(|c| class_oid(ix.method(), c)).unwrap_or_else(|| match ix.method() {
                                crate::opclasscmds::BTREE => opclass_of(t),
                                m => crate::opclasscmds::default_class(m, t.oid()).ok().flatten().map_or(0, |c| c.oid),
                            })
                        }).collect())),
                        ("indoption", int2vec((0..n).map(|k| option(k).map_or(0, |o| o.desc as i64 | (o.nulls_first as i64) << 1)).collect())),
                        ("indexprs", if has(|m| !m.exprs.is_empty()) { t(format!("{{INDEXEXPRS :indexrelid {}}}", ix.oid)) } else { Datum::Null }),
                        ("indpred", if has(|m| m.pred.is_some()) { t(format!("{{INDEXPRED :indexrelid {}}}", ix.oid)) } else { Datum::Null }),
                    ]);
                }
            }
        }
        (PC, "pg_constraint") => {
            for tb in cat.tables.values() {
                for ix in table_indexes(tb) {
                    if let Some((coid, kind)) = ix.constraint {
                        push(vec![
                            ("oid", o(coid)),
                            ("conname", t(&ix.name)),
                            ("connamespace", o(ns_oid(cat, &tb.name))),
                            ("contype", t(kind.to_string())),
                            ("condeferrable", b(tb.unique.iter().any(|u| u.deferrable && u.name == ix.name))),
                            ("condeferred", b(tb.unique.iter().any(|u| u.deferred && u.name == ix.name))),
                            ("conperiod", b(ix.more.as_ref().is_some_and(|m| m.period))),
                            ("conexclop", match ix.more.as_ref().filter(|m| m.excludes()) {
                                Some(m) => ArrayVal::new(m.options.iter().filter_map(|x| x.excl).map(o).collect(), &DataType::Oid),
                                None => Datum::Null,
                            }),
                            ("conenforced", b(true)),
                            ("convalidated", b(true)),
                            ("conrelid", o(tb.oid)),
                            ("conindid", o(ix.oid)),
                            ("confupdtype", t(" ")),
                            ("confdeltype", t(" ")),
                            ("confmatchtype", t(" ")),
                            ("conislocal", b(ix.parent == 0)),
                            ("coninhcount", i2((ix.parent != 0) as i64)),
                            ("conparentid", o(if ix.parent == 0 { 0 } else { constraint_oid(ix.parent) })),
                            ("connoinherit", b(ix.parent == 0)),
                            ("conkey", int2arr(ix.columns.iter().map(|c| if *c == crate::catalog::EXPR { 0 } else { *c as i64 + 1 }).collect())),
                        ]);
                    }
                }
                for (k, c) in tb.checks.iter().enumerate() {
                    push(vec![
                        ("oid", o(check_oid(tb, k))),
                        ("conname", t(&c.name)),
                        ("connamespace", o(ns_oid(cat, &tb.name))),
                        ("contype", t("c")),
                        ("conenforced", b(c.enforced)),
                        ("convalidated", b(!c.not_valid)),
                        ("conrelid", o(tb.oid)),
                        ("confupdtype", t(" ")),
                        ("confdeltype", t(" ")),
                        ("confmatchtype", t(" ")),
                        ("conislocal", b(c.inherited.local)),
                        ("coninhcount", i2(c.inherited.count as i64)),
                        ("connoinherit", b(c.no_inherit)),
                        ("conkey", int2arr(check_conkey(tb, &c.expr))),
                        ("conbin", t(format!("{{CHECK :relid {} :name {}}}", tb.oid, c.name))),
                    ]);
                }
                for (k, f) in tb.fkeys.iter().enumerate() {
                    let (frel, fkey, findex) = fkey_target(cat, f).unwrap_or((0, vec![], 0));
                    push(vec![
                        ("oid", o(fkey_oid(tb, k))),
                        ("conname", t(&f.name)),
                        ("connamespace", o(ns_oid(cat, &tb.name))),
                        ("contype", t("f")),
                        ("condeferrable", b(f.deferrable)),
                        ("condeferred", b(f.deferred)),
                        ("conenforced", b(f.enforced)),
                        ("convalidated", b(!f.not_valid)),
                        ("conrelid", o(tb.oid)),
                        ("conindid", o(findex)),
                        ("confrelid", o(frel)),
                        ("confupdtype", t(f.on_update.code().to_string())),
                        ("confdeltype", t(f.on_delete.code().to_string())),
                        ("confmatchtype", t(if f.match_full { "f" } else { "s" })),
                        ("conislocal", b(f.from == 0)),
                        ("coninhcount", i2((f.from != 0) as i64)),
                        ("conparentid", o(parent_fkey(cat, tb, f))),
                        ("conperiod", b(f.period)),
                        ("connoinherit", b(f.from == 0 && !tb.partitioned())),
                        ("conkey", int2arr(f.columns.iter().map(|c| *c as i64 + 1).collect())),
                        ("confkey", int2arr(fkey)),
                        (
                            "confdelsetcols",
                            match &f.del_set_cols {
                                Some(c) => int2arr(c.iter().map(|c| *c as i64 + 1).collect()),
                                None => Datum::Null,
                            },
                        ),
                    ]);
                }
                for (k, c) in tb.columns.iter().enumerate().filter(|(_, c)| c.not_null) {
                    push(vec![
                        ("oid", o(not_null_oid(tb, k + 1))),
                        ("conname", t(not_null_name(tb, c))),
                        ("connamespace", o(ns_oid(cat, &tb.name))),
                        ("contype", t("n")),
                        ("conenforced", b(true)),
                        ("convalidated", b(!c.inh.not_valid)),
                        ("conrelid", o(tb.oid)),
                        ("confupdtype", t(" ")),
                        ("confdeltype", t(" ")),
                        ("confmatchtype", t(" ")),
                        ("conislocal", b(c.inh.not_null.local)),
                        ("coninhcount", i2(c.inh.not_null.count as i64)),
                        ("connoinherit", b(c.inh.no_inherit)),
                        ("conkey", int2arr(vec![k as i64 + 1])),
                    ]);
                }
            }
            for ty in cat.types.list() {
                let Some(d) = ty.domain() else { continue };
                let mut con = |oid: u32, name: &str, kind: &str, valid: bool| {
                    push(vec![
                        ("oid", o(oid)),
                        ("conname", t(name)),
                        ("connamespace", o(ns_oid(cat, &ty.key))),
                        ("contype", t(kind)),
                        ("conenforced", b(true)),
                        ("convalidated", b(valid)),
                        ("contypid", o(ty.oid)),
                        ("confupdtype", t(" ")),
                        ("confdeltype", t(" ")),
                        ("confmatchtype", t(" ")),
                        ("conislocal", b(true)),
                    ]);
                };
                d.not_null.iter().for_each(|c| con(c.oid, &c.name, "n", true));
                d.checks.iter().for_each(|c| con(c.oid, &c.name, "c", c.valid));
            }
        }
        (PC, "pg_attrdef") => {
            for tb in cat.tables.values() {
                for i in 1..=tb.columns.len() {
                    if has_default(&tb.columns[i - 1]) {
                        push(vec![("oid", o(attrdef_oid(tb, i))), ("adrelid", o(tb.oid)), ("adnum", i2(i as i64)), ("adbin", t(adbin_ref(tb.oid, i)))]);
                    }
                }
            }
            for v in cat.views.values() {
                for (i, (n, _)) in v.columns.iter().enumerate() {
                    if v.defaults.contains_key(n) {
                        push(vec![("oid", o(rel_attrdef_oid(v.oid, i + 1))), ("adrelid", o(v.oid)), ("adnum", i2(i as i64 + 1)), ("adbin", t(adbin_ref(v.oid, i + 1)))]);
                    }
                }
            }
        }
        (PC, "pg_event_trigger") => {
            for x in &cat.event_triggers {
                push(vec![
                    ("oid", o(x.oid)),
                    ("evtname", t(&*x.name)),
                    ("evtevent", t(&*x.event)),
                    ("evtowner", o(cat.sec.owner(crate::event_trigger::CLASS, x.oid))),
                    ("evtfoid", o(x.func)),
                    ("evtenabled", t(x.enabled.to_string())),
                    ("evttags", if x.tags.is_empty() { Datum::Null } else { ArrayVal::new(x.tags.iter().cloned().map(Datum::Text).collect(), &DataType::Text) }),
                ]);
            }
        }
        (PC, "pg_description") => {
            let mut d = |objoid: u32, classoid: u32, sub: i64, text: &str| {
                push(vec![("objoid", o(objoid)), ("classoid", o(classoid)), ("objsubid", i4(sub)), ("description", t(text))]);
            };
            for s in cat.schemas.values() {
                match &s.comment {
                    None if s.oid == NS_PUBLIC => d(NS_PUBLIC, 2615, 0, "standard public schema"),
                    Some(Some(c)) => d(s.oid, 2615, 0, c),
                    _ => {}
                }
            }
            for x in &cat.subscriptions {
                x.comment.iter().for_each(|c| d(x.oid, 6100, 0, c));
            }
            for x in &cat.event_triggers {
                x.comment.iter().for_each(|c| d(x.oid, crate::event_trigger::CLASS, 0, c));
            }
            cat.large_comments.iter().for_each(|(o, c)| d(*o, crate::large::CLASS, 0, c));
            for x in &cat.statexts {
                x.comment.iter().for_each(|c| d(x.oid, 3381, 0, c));
            }
            for x in &cat.foreign.wrappers {
                x.comment.iter().for_each(|c| d(x.oid, 2328, 0, c));
            }
            for x in &cat.foreign.servers {
                x.comment.iter().for_each(|c| d(x.oid, 1417, 0, c));
            }
            for x in &cat.publications {
                x.comment.iter().for_each(|c| d(x.oid, 6104, 0, c));
            }
            for x in &cat.opclasses.classes {
                x.comment.iter().for_each(|c| d(x.oid, 2616, 0, c));
            }
            for x in cat.tsearch.iter() {
                x.comment.iter().for_each(|c| d(x.oid, x.class().oid(), 0, c));
            }
            for x in &cat.opclasses.families {
                x.comment.iter().for_each(|c| d(x.oid, 2753, 0, c));
            }
            for x in cat.casts.iter() {
                x.comment.iter().for_each(|c| d(x.oid, 2605, 0, c));
            }
            for x in cat.operators.iter() {
                x.comment.iter().for_each(|c| d(x.row.oid, 2617, 0, c));
            }
            for ty in cat.types.list() {
                ty.comment.iter().for_each(|c| d(ty.oid, 1247, 0, c));
                if let Some(x) = ty.domain() {
                    x.checks.iter().filter_map(|c| Some((c.oid, c.comment.as_ref()?))).chain(x.not_null.iter().filter_map(|c| Some((c.oid, c.comment.as_ref()?)))).for_each(|(o, c)| d(o, 2606, 0, c));
                }
                if let Some(c) = ty.composite() {
                    for (i, (n, _)) in c.desc.iter().enumerate() {
                        c.comments.iter().filter(|x| x.0 == *n).for_each(|x| d(c.relid, 1259, i as i64 + 1, &x.1));
                    }
                }
            }
            for tb in cat.tables.values() {
                use crate::catalog::CommentTarget as T;
                let idx = table_indexes(tb);
                for (k, text) in &tb.comments {
                    match k {
                        T::Table => d(tb.oid, 1259, 0, text),
                        T::Column(c) => {
                            if let Some(i) = tb.column_index(c) {
                                d(tb.oid, 1259, i as i64 + 1, text)
                            }
                        }
                        T::Index(n) => {
                            if let Some(ix) = idx.iter().find(|x| &x.name == n) {
                                d(ix.oid, 1259, 0, text)
                            }
                        }
                        T::Constraint(n) => {
                            let oid = idx
                                .iter()
                                .find(|x| &x.name == n)
                                .and_then(|x| x.constraint.map(|c| c.0))
                                .or_else(|| tb.checks.iter().position(|c| &c.name == n).map(|k| check_oid(tb, k)))
                                .or_else(|| tb.fkeys.iter().position(|f| &f.name == n).map(|k| fkey_oid(tb, k)))
                                .or_else(|| tb.columns.iter().position(|c| c.not_null && &not_null_name(tb, c) == n).map(|k| not_null_oid(tb, k + 1)));
                            if let Some(oid) = oid {
                                d(oid, 2606, 0, text)
                            }
                        }
                    }
                }
            }
            for f in cat.functions.values() {
                if let Some(c) = &f.comment {
                    d(f.oid, 1255, 0, c);
                }
            }
            for g in cat.triggers.values().flat_map(|l| l.iter()) {
                if let Some(c) = &g.comment {
                    d(g.oid, 2620, 0, c);
                }
            }
            for r in crate::rules::all(cat) {
                if let Some(c) = &r.comment {
                    d(r.oid, 2618, 0, c);
                }
            }
            for p in crate::policy::all(cat) {
                if let Some(c) = &p.comment {
                    d(p.oid, 3256, 0, c);
                }
            }
            for v in cat.views.values() {
                use crate::catalog::CommentTarget as T;
                for (k, text) in &v.comments {
                    match k {
                        T::Table => d(v.oid, 1259, 0, text),
                        T::Column(c) => {
                            if let Some(i) = v.columns.iter().position(|x| &x.0 == c) {
                                d(v.oid, 1259, i as i64 + 1, text)
                            }
                        }
                        _ => {}
                    }
                }
            }
            for s in cat.sequences.values() {
                if let Some(c) = &s.comment {
                    d(s.oid, 1259, 0, c);
                }
            }
        }
        (PC, "pg_sequence") => {
            for s in cat.sequences.values() {
                let p = &s.params;
                push(vec![
                    ("seqrelid", o(s.oid)),
                    ("seqtypid", o(seq_type_oid(&p.ty))),
                    ("seqstart", Datum::Int8(p.start)),
                    ("seqincrement", Datum::Int8(p.increment)),
                    ("seqmax", Datum::Int8(p.max)),
                    ("seqmin", Datum::Int8(p.min)),
                    ("seqcache", Datum::Int8(p.cache)),
                    ("seqcycle", b(p.cycle)),
                ]);
            }
        }
        (PC, "pg_depend") => {
            let mut dep_of = |classid: u32, objid: u32, sub: i64, refclassid: u32, refobjid: u32, refsub: i64, deptype: &str| {
                // (in the text of definitions, collations are named as types are)
                let refclassid = if refclassid == 1247 && cat.tsearch.iter().any(|x| x.oid == refobjid) { 3456 } else { refclassid };
                push(vec![
                    ("classid", o(classid)),
                    ("objid", o(objid)),
                    ("objsubid", i4(sub)),
                    ("refclassid", o(refclassid)),
                    ("refobjid", o(refobjid)),
                    ("refobjsubid", i4(refsub)),
                    ("deptype", t(deptype)),
                ]);
            };
            // AggregateCreate()
            for f in cat.functions.values() {
                let Some(a) = &f.agg else { continue };
                for g in a.functions().into_iter().filter(|g| *g >= crate::pgcat::FIRST_NORMAL_OID) {
                    dep_of(1255, f.oid, 0, 1255, g, 0, "n");
                }
                if a.sortop >= crate::pgcat::FIRST_NORMAL_OID {
                    dep_of(1255, f.oid, 0, 2617, a.sortop, 0, "n");
                }
            }
            // DefineOpClass(), CreateOpFamily(), storeOperators() and
            // storeProcedures()
            let first = crate::pgcat::FIRST_NORMAL_OID;
            for f in &cat.opclasses.families {
                dep_of(2753, f.oid, 0, 2615, ns_oid(cat, &f.key), 0, "n");
            }
            // makeParserDependencies() and its relatives
            for x in cat.tsearch.iter().filter(|x| x.oid >= first) {
                let me = x.class().oid();
                dep_of(me, x.oid, 0, 2615, ns_oid(cat, &x.key), 0, "n");
                for (class, on) in x.needs().into_iter().filter(|n| n.1 >= first) {
                    dep_of(me, x.oid, 0, class.oid(), on, 0, "n");
                }
            }
            for c in &cat.opclasses.classes {
                dep_of(2616, c.oid, 0, 2615, ns_oid(cat, &c.key), 0, "n");
                dep_of(2616, c.oid, 0, 2753, c.family, 0, "a");
                for ty in [c.input, c.stored].into_iter().filter(|t| *t >= first) {
                    dep_of(2616, c.oid, 0, 1247, ty, 0, "n");
                }
            }
            for m in &cat.opclasses.members {
                let me = if m.func { 2603 } else { 2602 };
                let (class, of, own, other) = if m.class != 0 { (2616, m.class, "i", "n") } else { (2753, m.family, "a", "a") };
                if m.object >= first {
                    dep_of(me, m.oid, 0, if m.func { 1255 } else { 2617 }, m.object, 0, other);
                }
                dep_of(me, m.oid, 0, class, of, 0, own);
                let mut types = vec![m.left, m.right];
                types.dedup();
                for ty in types.into_iter().filter(|t| crate::opclasscmds::type_needed(m, *t)) {
                    dep_of(me, m.oid, 0, 1247, ty, 0, other);
                }
                if m.sort >= first {
                    dep_of(me, m.oid, 0, 2753, m.sort, 0, other);
                }
            }
            // of indexes and partitioned tables on the classes that they name
            for tb in cat.tables.values() {
                let own = |c: &Option<String>| c.as_deref().and_then(crate::opclasscmds::referenced);
                for ix in &tb.indexes {
                    ix.more.iter().flat_map(|m| &m.options).filter_map(|x| own(&x.opclass)).for_each(|c| dep_of(1259, ix.oid, 0, 2616, c, 0, "n"));
                }
                tb.partition_by.iter().flat_map(|p| &p.keys).filter_map(|k| own(&k.opclass)).for_each(|c| dep_of(1259, tb.oid, 0, 2616, c, 0, "n"));
            }
            // the defaults of views' columns
            for v in cat.views.values() {
                for (i, c) in v.collations.iter().enumerate().filter(|c| *c.1 >= crate::pgcat::FIRST_NORMAL_OID) {
                    dep_of(1259, v.oid, i as i64 + 1, 3456, *c, 0, "n");
                }
                for (i, _) in v.columns.iter().enumerate().filter(|(_, c)| v.defaults.contains_key(&c.0)) {
                    dep_of(2604, rel_attrdef_oid(v.oid, i + 1), 0, 1259, v.oid, i as i64 + 1, "a");
                }
            }
            for t in cat.types.list() {
                if let Some(r) = t.range_of() {
                    dep_of(1247, t.oid, 0, 1247, r, 0, "i");
                }
            }
            for x in &cat.event_triggers {
                dep_of(crate::event_trigger::CLASS, x.oid, 0, 1255, x.func, 0, "n");
            }
            // CastCreate()
            for c in cat.casts.iter() {
                for ty in [c.row.source, c.row.target].into_iter().filter(|t| *t >= first) {
                    dep_of(2605, c.oid, 0, 1247, ty, 0, "n");
                }
                if c.row.func >= first {
                    dep_of(2605, c.oid, 0, 1255, c.row.func, 0, "n");
                    // (the casts that its argument and its result need)
                    if let Some(p) = crate::pgcat::proc_row(c.row.func) {
                        for (a, b) in [(c.row.source, p.args[0]), (p.ret, c.row.target)] {
                            cat.casts.iter().filter(|x| (x.row.source, x.row.target) == (a, b) && a != b).for_each(|x| dep_of(2605, c.oid, 0, 2605, x.oid, 0, "n"));
                        }
                    }
                }
            }
            // makeOperatorDependencies()
            for x in cat.operators.iter() {
                let r = x.row;
                dep_of(2617, r.oid, 0, 2615, ns_oid(cat, &x.key), 0, "n");
                for ty in [r.left, r.right, r.result].into_iter().filter(|t| *t >= crate::pgcat::FIRST_NORMAL_OID) {
                    dep_of(2617, r.oid, 0, 1247, ty, 0, "n");
                }
                for f in [r.code, x.rest, x.join].into_iter().filter(|f| *f >= crate::pgcat::FIRST_NORMAL_OID) {
                    dep_of(2617, r.oid, 0, 1255, f, 0, "n");
                }
            }
            // types, and what has them
            let users = |ty: &DataType| (ty.oid() >= crate::pgcat::FIRST_NORMAL_OID).then_some(ty.oid());
            for ty in cat.types.list() {
                if ty.array_oid != 0 {
                    dep_of(1247, ty.array_oid, 0, 1247, ty.oid, 0, "i");
                }
                if let Some(c) = ty.composite() {
                    if !c.alone {
                        dep_of(1247, ty.oid, 0, 1259, c.relid, 0, "i");
                        continue;
                    }
                    dep_of(1259, c.relid, 0, 1247, ty.oid, 0, "i");
                    for (i, d) in c.desc.iter().enumerate() {
                        users(&d.1).into_iter().for_each(|u| dep_of(1259, c.relid, i as i64 + 1, 1247, u, 0, "n"));
                    }
                }
                dep_of(1247, ty.oid, 0, 2615, ns_oid(cat, &ty.key), 0, "n");
                if let Some(b) = ty.base() {
                    b.oids[..6].iter().filter(|f| **f >= first).for_each(|f| dep_of(1247, ty.oid, 0, 1255, *f, 0, "n"));
                    if b.oids[6] >= first {
                        dep_of(1247, ty.oid, 0, 1247, b.oids[6], 0, "n");
                    }
                }
                if let crate::pgtype::Kind::Range(r) = &ty.kind
                    && r.collation >= first
                {
                    dep_of(1247, ty.oid, 0, 3456, r.collation, 0, "n");
                }
                if let Some(c) = ty.composite() {
                    for (n, on) in c.collations.iter().filter(|x| x.1 >= first && c.alone) {
                        dep_of(1259, c.relid, c.desc.iter().position(|d| d.0 == *n).map_or(0, |i| i as i64 + 1), 3456, *on, 0, "n");
                    }
                }
                if let Some(d) = ty.domain() {
                    users(&d.base).into_iter().for_each(|u| dep_of(1247, ty.oid, 0, 1247, u, 0, "n"));
                    for u in d.default.iter().flat_map(|e| crate::pgtype::named_in(&e.to_sql())) {
                        dep_of(1247, ty.oid, 0, 1247, u, 0, "n");
                    }
                    if d.collation >= first {
                        dep_of(1247, ty.oid, 0, 3456, d.collation, 0, "n");
                        dep_of(1247, crate::pgtype::array_oid(ty.oid), 0, 3456, d.collation, 0, "n");
                    }
                    for c in &d.checks {
                        dep_of(2606, c.oid, 0, 1247, ty.oid, 0, "a");
                        for u in crate::pgtype::named_in(&c.expr.to_sql()) {
                            dep_of(2606, c.oid, 0, 1247, u, 0, "n");
                        }
                    }
                    if let Some(c) = &d.not_null {
                        dep_of(2606, c.oid, 0, 1247, ty.oid, 0, "a");
                    }
                }
            }
            for tb in cat.tables.values() {
                if tb.of_type != 0 {
                    dep_of(1259, tb.oid, 0, 1247, tb.of_type, 0, "n");
                }
                for (i, c) in tb.columns.iter().enumerate() {
                    users(&c.ty).into_iter().for_each(|u| dep_of(1259, tb.oid, i as i64 + 1, 1247, u, 0, "n"));
                    if c.collation() >= first {
                        dep_of(1259, tb.oid, i as i64 + 1, 3456, c.collation(), 0, "n");
                    }
                    for u in c.default.iter().flat_map(|e| crate::pgtype::named_in(&e.to_sql())) {
                        dep_of(2604, attrdef_oid(tb, i + 1), 0, 1247, u, 0, "n");
                    }
                }
                for ix in table_indexes(tb) {
                    let mut all: Vec<u32> = ix.all().iter().enumerate().map(|(k, c)| index_collation(&tb, &ix, k, if *c == crate::catalog::EXPR { &DataType::Text } else { &tb.columns[*c].ty })).collect();
                    all.extend(ix.more.iter().flat_map(|m| m.each_expr()).flat_map(|e| crate::pgtype::named_in(&e.to_sql())).filter(|u| cat.tsearch.iter().any(|x| x.oid == *u)));
                    all.sort_unstable();
                    all.dedup();
                    all.into_iter().filter(|u| *u >= first).for_each(|u| dep_of(1259, ix.oid, 0, 3456, u, 0, "n"));
                }
                for c in tb.partition_by.iter().flat_map(|p| &p.keys).filter_map(|k| k.collation.as_deref()).map(crate::collate::oid_of).filter(|c| *c >= first) {
                    dep_of(1259, tb.oid, 0, 3456, c, 0, "n");
                }
                for (k, c) in tb.checks.iter().enumerate() {
                    for u in crate::pgtype::named_in(&c.expr.to_sql()) {
                        dep_of(2606, check_oid(tb, k), 0, 1247, u, 0, "n");
                    }
                }
            }
            for v in cat.rules() {
                let mut all: Vec<u32> = crate::pgtype::named_in(&v.query_sql);
                all.extend(v.columns.iter().filter_map(|c| users(&c.1)));
                all.sort_unstable();
                all.dedup();
                all.into_iter().for_each(|u| dep_of(2618, rule_oid(v.oid), 0, 1247, u, 0, "n"));
            }
            for r in crate::rules::all(cat) {
                crate::pgtype::named_in(&r.def.sql).into_iter().for_each(|u| dep_of(2618, r.oid, 0, 1247, u, 0, "n"));
            }
            for f in cat.functions.values() {
                let mut all: Vec<u32> = f.params.iter().map(|p| p.ty.oid).chain([f.ret.oid]).filter(|t| *t >= crate::pgcat::FIRST_NORMAL_OID).collect();
                match &f.body {
                    crate::functions::Body::Text(_) => {}
                    crate::functions::Body::Return(_, sql) => all.extend(crate::pgtype::named_in(sql)),
                    crate::functions::Body::Atomic(l) => all.extend(l.iter().flat_map(|x| crate::pgtype::named_in(&x.1))),
                }
                all.extend(f.params.iter().filter_map(|p| p.default.as_ref()).flat_map(|d| crate::pgtype::named_in(&d.to_sql())));
                all.sort_unstable();
                all.dedup();
                all.into_iter().for_each(|u| dep_of(1255, f.oid, 0, 1247, u, 0, "n"));
            }
            let mut dep = |classid: u32, objid: u32, refclassid: u32, refobjid: u32, refsub: i64, deptype: &str| dep_of(classid, objid, 0, refclassid, refobjid, refsub, deptype);
            for g in cat.triggers.values().flat_map(|l| l.iter()) {
                if g.func >= 16384 {
                    dep(2620, g.oid, 1255, g.func, 0, "n");
                }
                dep(2620, g.oid, 1259, g.rel, 0, "a");
                if g.inherited != 0 {
                    dep(2620, g.oid, 2620, g.inherited, 0, "P");
                    dep(2620, g.oid, 1259, g.rel, 0, "S");
                }
                if g.from != 0 {
                    dep(2620, g.oid, 1259, g.from, 0, "a");
                }
            }
            for s in &cat.statexts {
                let Some(tb) = cat.table_by_oid(s.rel) else { continue };
                let used = s.used(tb);
                used.iter().for_each(|c| dep(3381, s.oid, 1259, tb.oid, *c as i64 + 1, "a"));
                if used.is_empty() || s.columns.is_empty() {
                    dep(3381, s.oid, 1259, tb.oid, 0, "a");
                }
                for e in s.exprs() {
                    crate::functions::check_calls(cat, sess, tb, e).into_iter().filter(|f| *f >= 16384).for_each(|f| dep(3381, s.oid, 1255, f, 0, "n"));
                    crate::pgtype::named_in(&e.to_sql()).into_iter().for_each(|u| dep(3381, s.oid, 1247, u, 0, "n"));
                }
                dep(3381, s.oid, 2615, ns_oid(cat, &s.key), 0, "n");
            }
            for w in &cat.foreign.wrappers {
                [w.handler, w.validator, w.connection].into_iter().filter(|f| *f >= 16384).for_each(|f| dep(2328, w.oid, 1255, f, 0, "n"));
            }
            cat.foreign.servers.iter().for_each(|s| dep(1417, s.oid, 2328, s.wrapper, 0, "n"));
            cat.foreign.mappings.iter().for_each(|m| dep(1418, m.oid, 1417, m.server, 0, "n"));
            cat.subscriptions.iter().filter(|s| s.server != 0).for_each(|s| dep(6100, s.oid, 1417, s.server, 0, "n"));
            for tb in cat.tables.values() {
                tb.foreign.iter().for_each(|f| dep(1259, tb.oid, 1417, f.server, 0, "n"));
            }
            for p in &cat.publications {
                for m in &p.tables {
                    dep(6106, m.oid, 6104, p.oid, 0, "a");
                    dep(6106, m.oid, 1259, m.rel, 0, "a");
                    let used = cat.table_by_oid(m.rel).map_or(vec![], |tb| m.used(tb));
                    used.into_iter().for_each(|c| dep(6106, m.oid, 1259, m.rel, c as i64 + 1, "n"));
                }
                for (oid, schema) in &p.schemas {
                    dep(6237, *oid, 6104, p.oid, 0, "a");
                    dep(6237, *oid, 2615, *schema, 0, "a");
                }
            }
            for p in crate::policy::all(cat) {
                dep(3256, p.oid, 1259, p.rel, 0, "a");
                for f in crate::policy::calls(cat, sess, p).into_iter().filter(|f| *f >= 16384) {
                    dep(3256, p.oid, 1255, f, 0, "n");
                }
                for (rel, columns) in crate::policy::relations(cat, p) {
                    for c in columns {
                        dep(3256, p.oid, 1259, rel, c as i64, "n");
                    }
                }
            }
            // relations are in their schema
            for tb in cat.tables.values() {
                dep(1259, tb.oid, 2615, ns_oid(cat, &tb.name), 0, "n");
                // StoreCatalogInheritance1()
                for p in &tb.parents {
                    dep(1259, tb.oid, 1259, *p, 0, if tb.bound.is_some() { "a" } else { "n" });
                }
                // StorePartitionKey(): the functions in its expressions
                for e in tb.partition_by.iter().flat_map(|p| &p.keys).filter_map(|k| k.expr.as_ref()) {
                    for g in crate::functions::check_calls(cat, sess, tb, e) {
                        dep(1259, tb.oid, 1255, g, 0, "n");
                    }
                }
                for ix in table_indexes(tb).iter().filter(|ix| ix.parent != 0) {
                    dep(1259, ix.oid, 1259, ix.parent, 0, "P");
                    dep(1259, ix.oid, 1259, tb.oid, 0, "S");
                    if let Some((coid, _)) = ix.constraint {
                        dep(2606, coid, 2606, constraint_oid(ix.parent), 0, "P");
                        dep(2606, coid, 1259, tb.oid, 0, "S");
                    }
                }
                for (k, f) in tb.fkeys.iter().enumerate() {
                    let up = parent_fkey(cat, tb, f);
                    if up != 0 {
                        dep(2606, fkey_oid(tb, k), 2606, up, 0, "P");
                        dep(2606, fkey_oid(tb, k), 1259, tb.oid, 0, "S");
                    }
                }
            }
            for s in cat.sequences.values() {
                dep(1259, s.oid, 2615, ns_oid(cat, &s.name), 0, "n");
            }
            // a view: in its schema; its _RETURN rule belongs to it and
            // depends on the columns (or whole relations) its query uses
            for v in cat.rules() {
                if cat.views.contains_key(&v.name) {
                    dep(1259, v.oid, 2615, ns_oid(cat, &v.name), 0, "n");
                }
                let r = rule_oid(v.oid);
                dep(2618, r, 1259, v.oid, 0, "i");
                // (check_functional_grouping())
                for t in crate::functions::view_keys(cat, sess, v) {
                    if let Some((con, _)) = cat.table_by_oid(t).and_then(|t| table_indexes(t).into_iter().find_map(|ix| ix.constraint.filter(|c| c.1 == 'p'))) {
                        dep(2618, r, 2606, con, 0, "n");
                    }
                }
                let mut rels = std::collections::BTreeSet::new();
                crate::views::query_relations(&v.query, &mut rels);
                let needs = crate::colrefs::used(cat, sess, v);
                for rel in rels {
                    let cols: Vec<String> = if let Some(tb) = cat.tables.get(&rel) {
                        tb.columns.iter().map(|c| c.name.clone()).collect()
                    } else if let Some(w) = cat.views.get(&rel) {
                        w.columns.iter().map(|c| c.0.clone()).collect()
                    } else {
                        continue;
                    };
                    let oid = cat.tables.get(&rel).map(|t| t.oid).or_else(|| cat.views.get(&rel).map(|w| w.oid)).unwrap();
                    let mut used = false;
                    for (i, c) in cols.iter().enumerate() {
                        if needs.as_ref().map_or_else(|| crate::views::query_uses_column(&v.query, c), |n| n.contains(&(oid, i))) {
                            dep(2618, r, 1259, oid, i as i64 + 1, "n");
                            used = true;
                        }
                    }
                    if !used {
                        dep(2618, r, 1259, oid, 0, "n");
                    }
                }
            }
            // functions: in their schema, with the row type they return and
            // what a SQL-standard body uses
            for f in cat.functions.values() {
                dep(1255, f.oid, 2615, ns_oid(cat, &f.name), 0, "n");
                if let Some(oid) = f.ret.rel().as_ref().and_then(|r| cat.tables.get(r).map(|t| t.oid).or_else(|| cat.views.get(r).map(|v| v.oid))) {
                    dep(1255, f.oid, 1259, oid, 0, "n");
                }
                for r in crate::functions::body_relations(f) {
                    if let Some(oid) = cat.tables.get(&r).map(|t| t.oid).or_else(|| cat.views.get(&r).map(|v| v.oid))
                        && f.ret.rel().as_ref() != Some(&r)
                    {
                        dep(1255, f.oid, 1259, oid, 0, "n");
                    }
                }
                for g in crate::functions::body_calls(cat, sess, f) {
                    if g != f.oid {
                        dep(1255, f.oid, 1255, g, 0, "n");
                    }
                }
            }
            // rules: with their relation, and what they use
            for r in crate::rules::all(cat) {
                dep(2618, r.oid, 1259, r.rel, 0, "a");
                dep(2618, r.oid, 1259, r.rel, 0, "n");
                for (oid, used) in crate::colrefs::rule_relations(cat, sess, r) {
                    used.into_iter().for_each(|c| dep(2618, r.oid, 1259, oid, c as i64, "n"));
                }
                crate::rules::calls(cat, sess, r).into_iter().for_each(|g| dep(2618, r.oid, 1255, g, 0, "n"));
            }
            for v in cat.rules() {
                for g in crate::functions::view_calls(cat, sess, v) {
                    dep(2618, rule_oid(v.oid), 1255, g, 0, "n");
                }
            }
            for tb in cat.tables.values() {
                for (i, c) in tb.columns.iter().enumerate() {
                    if let Some(d) = &c.default {
                        for g in if c.generated.is_some() { crate::functions::check_calls(cat, sess, tb, d) } else { crate::functions::default_calls(cat, sess, d, &c.ty) } {
                            dep(2604, attrdef_oid(tb, i + 1), 1255, g, 0, "n");
                        }
                    }
                }
                for (k, c) in tb.checks.iter().enumerate() {
                    for g in crate::functions::check_calls(cat, sess, tb, &c.expr) {
                        dep(2606, check_oid(tb, k), 1255, g, 0, "n");
                    }
                }
            }
            // Constraints and indexes belong to the columns they use, a
            // constraint's index to the constraint, and a foreign key needs
            // the referenced columns and their unique index. pg_restore -j
            // orders its work by these.
            for tb in cat.tables.values() {
                for ix in table_indexes(tb) {
                    let (class, id) = match ix.constraint {
                        Some((coid, _)) => {
                            dep(1259, ix.oid, 2606, coid, 0, "i");
                            (2606, coid)
                        }
                        None => (1259, ix.oid),
                    };
                    let mut cols: std::collections::BTreeSet<usize> = ix.all().iter().copied().filter(|c| *c != crate::catalog::EXPR).collect();
                    for e in ix.more.iter().flat_map(|m| m.each_expr()) {
                        cols.extend(crate::ri::check_columns(tb, e).iter().filter_map(|n| tb.column_index(n)));
                        for g in crate::functions::check_calls(cat, sess, tb, e) {
                            dep(1259, ix.oid, 1255, g, 0, "n");
                        }
                    }
                    // (one without columns belongs to the table)
                    if cols.is_empty() {
                        dep(class, id, 1259, tb.oid, 0, "a");
                    }
                    for c in cols {
                        dep(class, id, 1259, tb.oid, c as i64 + 1, "a");
                    }
                }
                for (k, c) in tb.checks.iter().enumerate() {
                    let cols = check_conkey(tb, &c.expr);
                    if cols.is_empty() {
                        dep(2606, check_oid(tb, k), 1259, tb.oid, 0, "a");
                    }
                    for c in cols {
                        dep(2606, check_oid(tb, k), 1259, tb.oid, c, "a");
                        dep(2606, check_oid(tb, k), 1259, tb.oid, c, "n");
                    }
                }
                for (k, c) in tb.columns.iter().enumerate() {
                    if c.not_null {
                        dep(2606, not_null_oid(tb, k + 1), 1259, tb.oid, k as i64 + 1, "a");
                    }
                }
                for (k, f) in tb.fkeys.iter().enumerate() {
                    let id = fkey_oid(tb, k);
                    for &c in &f.columns {
                        dep(2606, id, 1259, tb.oid, c as i64 + 1, "a");
                    }
                    if let Some((rel, cols, index)) = fkey_target(cat, f) {
                        for c in cols {
                            dep(2606, id, 1259, rel, c, "n");
                        }
                        if index != 0 {
                            dep(2606, id, 1259, index, 0, "n");
                        }
                    }
                }
            }
            // a default belongs to its column and depends on the sequences
            // it calls nextval() of
            for tb in cat.tables.values() {
                for (i, c) in tb.columns.iter().enumerate() {
                    if !has_default(c) {
                        continue;
                    }
                    let ad = attrdef_oid(tb, i + 1);
                    dep(2604, ad, 1259, tb.oid, i as i64 + 1, if c.generated.is_some() { "i" } else { "a" });
                    if let Some(e) = c.default.as_ref().filter(|_| c.generated.is_some()) {
                        for k in check_conkey(tb, e) {
                            dep(2604, ad, 1259, tb.oid, k, "n");
                        }
                    }
                    let mut seqs: Vec<String> = Vec::new();
                    if c.serial {
                        seqs.push(seq_name(c));
                    }
                    if let Some(d) = &c.default {
                        crate::sequence::default_sequences(d, &mut seqs);
                    }
                    for n in seqs {
                        if let Some(s) = cat.sequences.get(&n) {
                            dep(2604, ad, 1259, s.oid, 0, "n");
                        }
                    }
                }
            }
            // a sequence owned by a column: deptype 'a', or 'i' for an
            // identity column's
            for s in cat.sequences.values() {
                if let Some(ow) = &s.owner {
                    push(vec![
                        ("classid", o(1259)),
                        ("objid", o(s.oid)),
                        ("objsubid", i4(0)),
                        ("refclassid", o(1259)),
                        ("refobjid", o(ow.table_oid)),
                        ("refobjsubid", i4(ow.column as i64 + 1)),
                        ("deptype", t(if ow.identity { "i" } else { "a" })),
                    ]);
                }
            }
        }
        (PC, "pg_aggregate") => {
            for f in cat.functions.values() {
                let Some(a) = &f.agg else { continue };
                let proc = |oid: u32| Datum::Reg(oid, RegName::Of(RegKind::Proc));
                push(vec![
                    ("aggfnoid", proc(f.oid)),
                    ("aggkind", t(a.kind.to_string())),
                    ("aggnumdirectargs", i2(a.direct as i64)),
                    ("aggtransfn", proc(a.transfn)),
                    ("aggfinalfn", proc(a.finalfn)),
                    ("aggcombinefn", proc(a.combinefn)),
                    ("aggserialfn", proc(a.serialfn)),
                    ("aggdeserialfn", proc(a.deserialfn)),
                    ("aggmtransfn", proc(a.mtransfn)),
                    ("aggminvtransfn", proc(a.minvtransfn)),
                    ("aggmfinalfn", proc(a.mfinalfn)),
                    ("aggfinalextra", b(a.finalextra)),
                    ("aggmfinalextra", b(a.mfinalextra)),
                    ("aggfinalmodify", t(a.finalmodify.to_string())),
                    ("aggmfinalmodify", t(a.mfinalmodify.to_string())),
                    ("aggsortop", o(a.sortop)),
                    ("aggtranstype", o(a.transtype)),
                    ("aggtransspace", i4(a.transspace as i64)),
                    ("aggmtranstype", o(a.mtranstype)),
                    ("aggmtransspace", i4(a.mtransspace as i64)),
                    ("agginitval", a.init.as_ref().map_or(Datum::Null, t)),
                    ("aggminitval", a.minit.as_ref().map_or(Datum::Null, t)),
                ]);
            }
        }
        (PC, "pg_collation" | "pg_conversion" | "pg_ts_parser" | "pg_ts_template" | "pg_ts_dict" | "pg_ts_config" | "pg_ts_config_map") => crate::tsearch::objects::rows(cat, def.name, &mut push),
        (PC, "pg_opfamily") => {
            for f in &cat.opclasses.families {
                push(vec![("oid", o(f.oid)), ("opfmethod", o(f.method)), ("opfname", t(names::bare(&f.key))), ("opfnamespace", o(ns_oid(cat, &f.key))), ("opfowner", o(ROLE_OID))]);
            }
        }
        (PC, "pg_opclass") => {
            for c in &cat.opclasses.classes {
                push(vec![
                    ("oid", o(c.oid)),
                    ("opcmethod", o(c.method)),
                    ("opcname", t(names::bare(&c.key))),
                    ("opcnamespace", o(ns_oid(cat, &c.key))),
                    ("opcowner", o(ROLE_OID)),
                    ("opcfamily", o(c.family)),
                    ("opcintype", o(c.input)),
                    ("opcdefault", b(c.default)),
                    ("opckeytype", o(c.stored)),
                ]);
            }
        }
        (PC, "pg_amop") => {
            for m in cat.opclasses.members.iter().filter(|m| !m.func) {
                push(vec![
                    ("oid", o(m.oid)),
                    ("amopfamily", o(m.family)),
                    ("amoplefttype", o(m.left)),
                    ("amoprighttype", o(m.right)),
                    ("amopstrategy", i2(m.number as i64)),
                    ("amoppurpose", t(if m.sort != 0 { "o" } else { "s" })),
                    ("amopopr", o(m.object)),
                    ("amopmethod", o(m.method)),
                    ("amopsortfamily", o(m.sort)),
                ]);
            }
        }
        (PC, "pg_amproc") => {
            for m in cat.opclasses.members.iter().filter(|m| m.func) {
                push(vec![
                    ("oid", o(m.oid)),
                    ("amprocfamily", o(m.family)),
                    ("amproclefttype", o(m.left)),
                    ("amprocrighttype", o(m.right)),
                    ("amprocnum", i2(m.number as i64)),
                    ("amproc", Datum::Reg(m.object, RegName::Of(RegKind::Proc))),
                ]);
            }
        }
        (PC, "pg_cast") => {
            for x in cat.casts.iter() {
                let r = x.row;
                push(vec![
                    ("oid", o(x.oid)),
                    ("castsource", o(r.source)),
                    ("casttarget", o(r.target)),
                    ("castfunc", o(r.func)),
                    ("castcontext", t(r.context.to_string())),
                    ("castmethod", t(r.method.to_string())),
                ]);
            }
        }
        (PC, "pg_operator") => {
            for x in cat.operators.iter() {
                let r = x.row;
                let proc = |oid: u32| Datum::Reg(oid, RegName::Of(RegKind::Proc));
                push(vec![
                    ("oid", o(r.oid)),
                    ("oprname", t(r.name)),
                    ("oprnamespace", o(ns_oid(cat, &x.key))),
                    ("oprowner", o(ROLE_OID)),
                    ("oprkind", t(r.kind.to_string())),
                    ("oprcanmerge", b(x.merges)),
                    ("oprcanhash", b(x.hashes)),
                    ("oprleft", o(r.left)),
                    ("oprright", o(r.right)),
                    ("oprresult", o(r.result)),
                    ("oprcom", o(r.com)),
                    ("oprnegate", o(r.negate)),
                    ("oprcode", proc(r.code)),
                    ("oprrest", proc(x.rest)),
                    ("oprjoin", proc(x.join)),
                ]);
            }
        }
        (PC, "pg_database") => {
            push(vec![
                ("oid", o(DATABASE_OID)),
                ("datname", t(&db)),
                ("datdba", o(ROLE_OID)),
                ("encoding", i4(6)),
                ("datlocprovider", t("c")),
                ("datallowconn", b(true)),
                ("dathasloginevt", b(cat.event_triggers.iter().any(|t| t.event == "login"))),
                ("datconnlimit", i4(-1)),
                ("dattablespace", o(1663)),
                ("datcollate", t("C")),
                ("datctype", t("C.UTF-8")),
            ]);
        }
        (PC, "pg_tablespace") => {
            for x in &crate::tablespace::all(cat) {
                let options = if x.options.is_empty() { Datum::Null } else { ArrayVal::new(crate::tablespace::options(x).into_iter().map(t).collect(), &DataType::Text) };
                push(vec![("oid", o(x.oid)), ("spcname", t(&x.name)), ("spcowner", o(ROLE_OID)), ("spcoptions", options)]);
            }
        }
        (PC, "pg_tables") => {
            for tb in cat.tables.values().filter(|x| x.matview.is_none() && x.foreign.is_none()) {
                push(vec![("schemaname", t(names::schema_of(&tb.name))), ("tablename", t(names::bare(&tb.name))), ("tableowner", t(&user)), ("tablespace", crate::tablespace::shown(cat, tb.tablespace)), ("hasindexes", b(!table_indexes(tb).is_empty())), ("hastriggers", b(has_triggers(cat, tb.oid, Some(tb)))), ("rowsecurity", b(crate::policy::flags(cat, tb.oid).0))]);
            }
            for d in rels().iter().filter(|d| d.kind == 'r') {
                push(vec![("schemaname", t(d.schema)), ("tablename", t(d.name)), ("tableowner", t(&user)), ("tablespace", Datum::Null)]);
            }
        }
        (PC, "pg_locks") => {
            use crate::storage::LockTarget;
            // the lock of the query itself
            if let Some(d) = rels().iter().find(|d| d.schema == PC && d.name == "pg_locks") {
                push(vec![("locktype", t("relation")), ("database", o(DATABASE_OID)), ("relation", o(d.oid)), ("pid", i4(sess.pid as i64)), ("mode", t("AccessShareLock")), ("granted", b(true)), ("fastpath", b(true))]);
            }
            let locks = sess.seq.as_ref().map(|s| s.db.storage.list_locks()).unwrap_or_default();
            for l in locks {
                let mut r = vec![("database", o(DATABASE_OID)), ("pid", i4(l.pid as i64)), ("mode", t(l.mode.name())), ("granted", b(l.granted)), ("fastpath", b(false))];
                r.extend(["page", "tuple", "virtualxid", "transactionid", "virtualtransaction", "waitstart"].map(|c| (c, Datum::Null)));
                match l.target {
                    LockTarget::Table(s) if cat.schemas.values().any(|x| x.oid == s) => r.extend([("locktype", t("object")), ("relation", Datum::Null), ("classid", o(2615)), ("objid", o(s)), ("objsubid", i2(0))]),
                    LockTarget::Table(rel) => r.extend([("locktype", t("relation")), ("relation", o(rel)), ("classid", Datum::Null), ("objid", Datum::Null), ("objsubid", Datum::Null)]),
                    LockTarget::NewIndex(_) => continue,
                    LockTarget::Advisory(class, id, sub) => r.extend([("relation", Datum::Null), ("locktype", t("advisory")), ("classid", o(class)), ("objid", o(id)), ("objsubid", i2(sub as i64))]),
                }
                push(r);
            }
            // SIREAD locks
            for l in sess.seq.as_ref().map(|s| s.db.storage.list_predicate_locks()).unwrap_or_default() {
                let mut r = vec![("locktype", t(l.kind)), ("database", o(DATABASE_OID)), ("relation", o(l.tree)), ("page", l.page.map_or(Datum::Null, |p| i4(p as i64))), ("tuple", l.tuple.map_or(Datum::Null, |x| i2(x as i64)))];
                r.extend(["virtualxid", "transactionid", "classid", "objid", "objsubid", "virtualtransaction", "waitstart"].map(|c| (c, Datum::Null)));
                r.extend([("pid", if l.pid == 0 { Datum::Null } else { i4(l.pid as i64) }), ("mode", t("SIReadLock")), ("granted", b(true)), ("fastpath", b(false))]);
                push(r);
            }
        }
        (PC, "pg_views") => {
            for d in rels().iter().filter(|d| d.kind == 'v') {
                push(vec![("schemaname", t(d.schema)), ("viewname", t(d.name)), ("viewowner", t(&user)), ("definition", system_definition(cat, sess, d, false).map_or(Datum::Null, t))]);
            }
            for v in cat.views.values() {
                push(vec![("schemaname", t(names::schema_of(&v.name))), ("viewname", t(names::bare(&v.name))), ("viewowner", t(&user)), ("definition", t(crate::viewdef::viewdef(cat, sess, v, false)))]);
            }
        }
        (PC, "pg_matviews") => {
            for tb in cat.tables.values() {
                let Some(m) = &tb.matview else { continue };
                push(vec![
                    ("schemaname", t(names::schema_of(&tb.name))),
                    ("matviewname", t(names::bare(&tb.name))),
                    ("matviewowner", t(&user)),
                    ("tablespace", crate::tablespace::shown(cat, tb.tablespace)),
                    ("hasindexes", b(!table_indexes(tb).is_empty())),
                    ("ispopulated", b(m.populated)),
                    ("definition", t(crate::viewdef::viewdef(cat, sess, &m.view, false))),
                ]);
            }
        }
        (PC, "pg_rewrite") => {
            for v in cat.rules() {
                push(vec![
                    ("oid", o(rule_oid(v.oid))),
                    ("rulename", t("_RETURN")),
                    ("ev_class", o(v.oid)),
                    ("ev_type", t("1")),
                    ("ev_enabled", t("O")),
                    ("is_instead", b(true)),
                    ("ev_qual", t("<>")),
                    ("ev_action", t(format!("({{QUERY :commandType 1 :querySource 0 :canSetTag true :sql {}}})", v.query_sql.replace('}', "\\}")))),
                ]);
            }
            for r in crate::rules::all(cat) {
                let q = |s: &str| format!("({{QUERY :commandType {} :querySource 0 :canSetTag true :sql {}}})", r.def.event.number(), s.replace('}', "\\}"));
                push(vec![
                    ("oid", o(r.oid)),
                    ("rulename", t(&r.def.name)),
                    ("ev_class", o(r.rel)),
                    ("ev_type", t(r.def.event.number().to_string())),
                    ("ev_enabled", t(r.enabled.to_string())),
                    ("is_instead", b(r.def.instead)),
                    ("ev_qual", t(r.def.qual.as_ref().map_or("<>".to_string(), |e| q(&e.to_sql())))),
                    ("ev_action", t(q(&r.def.sql))),
                ]);
            }
        }
        (IS, "views") => {
            for v in cat.views.values().filter(|x| own_or_shared(sess, &x.name)) {
                let instead = |op| crate::trigger::of(cat, v.oid).iter().any(|g| g.tgtype() & 64 != 0 && g.on(op));
                push(vec![
                    ("table_catalog", t(&db)),
                    ("table_schema", t(names::schema_of(&v.name))),
                    ("table_name", t(names::bare(&v.name))),
                    ("view_definition", t(crate::viewdef::viewdef(cat, sess, v, false))),
                    ("check_option", t(v.check_option.as_ref().map(|c| c.to_uppercase()).unwrap_or_else(|| "NONE".into()))),
                    ("is_updatable", yn(crate::rewrite::updatable_events(cat, sess, v.oid, false, None) & 20 == 20)),
                    ("is_insertable_into", yn(crate::rewrite::updatable_events(cat, sess, v.oid, false, None) & crate::rewrite::EVENT_INSERT != 0)),
                    ("is_trigger_updatable", yn(instead(crate::trigger::Op::Update))),
                    ("is_trigger_deletable", yn(instead(crate::trigger::Op::Delete))),
                    ("is_trigger_insertable_into", yn(instead(crate::trigger::Op::Insert))),
                ]);
            }
        }
        (PC, "pg_indexes") => {
            for tb in cat.tables.values() {
                for ix in table_indexes(tb) {
                    push(vec![("schemaname", t(names::schema_of(&tb.name))), ("tablename", t(names::bare(&tb.name))), ("indexname", t(&ix.name)), ("tablespace", crate::tablespace::shown(cat, ix.more.as_ref().map_or(0, |m| m.tablespace))), ("indexdef", t(index_def(tb, &ix, false)))]);
                }
            }
        }
        (PC, "pg_sequences") => {
            for s in cat.sequences.values() {
                let p = &s.params;
                let ty = seq_type_oid(&p.ty);
                // pg_sequence_last_value(): NULL until the first nextval()
                let last = match seq_data(sess, s) {
                    Some(v) if v.called => Datum::Int8(v.last),
                    _ => Datum::Null,
                };
                push(vec![
                    ("schemaname", t(names::schema_of(&s.name))),
                    ("sequencename", t(names::bare(&s.name))),
                    ("sequenceowner", t(&user)),
                    ("data_type", Datum::Reg(ty, RegName::Shown(Arc::from(format_type(ty, None))))),
                    ("start_value", Datum::Int8(p.start)),
                    ("min_value", Datum::Int8(p.min)),
                    ("max_value", Datum::Int8(p.max)),
                    ("increment_by", Datum::Int8(p.increment)),
                    ("cycle", b(p.cycle)),
                    ("cache_size", Datum::Int8(p.cache)),
                    ("last_value", last),
                ]);
            }
        }
        (IS, "schemata") => {
            for (_, n) in namespaces(cat) {
                push(vec![("catalog_name", t(&db)), ("schema_name", t(n)), ("schema_owner", t(&user))]);
            }
        }
        (IS, "tables") => {
            for tb in cat.tables.values().filter(|x| x.matview.is_none() && own_or_shared(sess, &x.name)) {
                push(vec![
                    ("table_catalog", t(&db)),
                    ("table_schema", t(names::schema_of(&tb.name))),
                    ("table_name", t(names::bare(&tb.name))),
                    ("table_type", t(if names::in_temp(&tb.name) { "LOCAL TEMPORARY" } else { "BASE TABLE" })),
                    ("self_referencing_column_name", Datum::Null),
                    ("user_defined_type_catalog", Datum::Null),
                    ("user_defined_type_schema", Datum::Null),
                    ("user_defined_type_name", Datum::Null),
                    ("is_insertable_into", yn(true)),
                    ("is_typed", yn(false)),
                ]);
            }
            for v in cat.views.values().filter(|x| own_or_shared(sess, &x.name)) {
                push(vec![
                    ("table_catalog", t(&db)),
                    ("table_schema", t(names::schema_of(&v.name))),
                    ("table_name", t(names::bare(&v.name))),
                    ("table_type", t("VIEW")),
                    ("self_referencing_column_name", Datum::Null),
                    ("user_defined_type_catalog", Datum::Null),
                    ("user_defined_type_schema", Datum::Null),
                    ("user_defined_type_name", Datum::Null),
                    ("is_insertable_into", yn(crate::rewrite::updatable_events(cat, sess, v.oid, false, None) & crate::rewrite::EVENT_INSERT != 0)),
                    ("is_typed", yn(false)),
                ]);
            }
            for d in rels() {
                push(vec![
                    ("table_catalog", t(&db)),
                    ("table_schema", t(d.schema)),
                    ("table_name", t(d.name)),
                    ("table_type", t(if d.kind == 'v' { "VIEW" } else { "BASE TABLE" })),
                    ("self_referencing_column_name", Datum::Null),
                    ("user_defined_type_catalog", Datum::Null),
                    ("user_defined_type_schema", Datum::Null),
                    ("user_defined_type_name", Datum::Null),
                    ("is_insertable_into", yn(false)),
                    ("is_typed", yn(false)),
                ]);
            }
        }
        (IS, "columns") => {
            for tb in cat.tables.values().filter(|x| x.matview.is_none() && own_or_shared(sess, &x.name)) {
                for (i, c) in tb.columns.iter().enumerate() {
                    let mut r = info_column(&db, names::schema_of(&tb.name), names::bare(&tb.name), i + 1, &c.name, &c.ty, c.collation, !c.not_null, default_expr_in(tb, i + 1, false, true));
                    if c.generated.is_some() {
                        for (k, v) in r.iter_mut() {
                            match *k {
                                "is_generated" => *v = t("ALWAYS"),
                                "generation_expression" => *v = t(generated_expr_sql(tb, i, false)),
                                "column_default" => *v = Datum::Null,
                                _ => {}
                            }
                        }
                    }
                    if let (Some(kind), Some(sq)) = (c.identity, &c.seq) {
                        let p = &sq.params;
                        for (k, v) in r.iter_mut() {
                            *v = match *k {
                                "is_identity" => yn(true),
                                "identity_generation" => t(if kind == 'a' { "ALWAYS" } else { "BY DEFAULT" }),
                                "identity_start" => t(p.start.to_string()),
                                "identity_increment" => t(p.increment.to_string()),
                                "identity_maximum" => t(p.max.to_string()),
                                "identity_minimum" => t(p.min.to_string()),
                                "identity_cycle" => yn(p.cycle),
                                _ => continue,
                            };
                        }
                    }
                    push(r);
                }
            }
            for v in cat.views.values().filter(|x| own_or_shared(sess, &x.name)) {
                for (i, (n, ty)) in v.columns.iter().enumerate() {
                    let mut r = info_column(&db, names::schema_of(&v.name), names::bare(&v.name), i + 1, n, ty, v.collations.get(i).copied().unwrap_or(0), true, view_default_expr(v, i + 1, false, true));
                    for (k, val) in r.iter_mut() {
                        if *k == "is_updatable" {
                            *val = yn(crate::rewrite::column_is_updatable(cat, sess, v.oid, i as i64 + 1, false));
                        }
                    }
                    push(r);
                }
            }
            for d in rels() {
                for (i, (n, ty)) in columns(d).iter().enumerate() {
                    push(info_column(&db, d.schema, d.name, i + 1, n, ty, 0, true, None));
                }
            }
        }
        (IS, "column_column_usage") => {
            for tb in cat.tables.values().filter(|x| cat.sec.owns(sess.me.role, crate::acl::CLASS_REL, x.oid)) {
                for c in tb.columns.iter().filter(|c| c.generated.is_some()) {
                    for n in c.default.iter().flat_map(|e| crate::ri::check_columns(tb, e)) {
                        push(vec![("table_catalog", t(&db)), ("table_schema", t(names::schema_of(&tb.name))), ("table_name", t(names::bare(&tb.name))), ("column_name", t(n)), ("dependent_column", t(&c.name))]);
                    }
                }
            }
        }
        (IS, "table_constraints") => {
            for tb in cat.tables.values().filter(|x| own_or_shared(sess, &x.name)) {
                for ix in table_indexes(tb) {
                    if ix.constraint.is_some_and(|c| c.1 != 'x') {
                        let defer = tb.unique.iter().find(|u| u.name == ix.name).map_or((false, false), |u| (u.deferrable, u.deferred));
                        push(vec![
                            ("constraint_catalog", t(&db)),
                            ("constraint_schema", t(names::schema_of(&tb.name))),
                            ("constraint_name", t(&ix.name)),
                            ("table_catalog", t(&db)),
                            ("table_schema", t(names::schema_of(&tb.name))),
                            ("table_name", t(names::bare(&tb.name))),
                            ("constraint_type", t(if ix.primary { "PRIMARY KEY" } else { "UNIQUE" })),
                            ("is_deferrable", yn(defer.0)),
                            ("initially_deferred", yn(defer.1)),
                            ("enforced", yn(true)),
                            ("nulls_distinct", if ix.primary { Datum::Null } else { yn(!ix.more.as_ref().is_some_and(|m| m.nulls_not_distinct)) }),
                        ]);
                    }
                }
                for c in &tb.checks {
                    push(vec![
                        ("constraint_catalog", t(&db)),
                        ("constraint_schema", t(names::schema_of(&tb.name))),
                        ("constraint_name", t(&c.name)),
                        ("table_catalog", t(&db)),
                        ("table_schema", t(names::schema_of(&tb.name))),
                        ("table_name", t(names::bare(&tb.name))),
                        ("constraint_type", t("CHECK")),
                        ("is_deferrable", yn(false)),
                        ("initially_deferred", yn(false)),
                        ("enforced", yn(c.enforced)),
                        ("nulls_distinct", Datum::Null),
                    ]);
                }
                for f in &tb.fkeys {
                    push(vec![
                        ("constraint_catalog", t(&db)),
                        ("constraint_schema", t(names::schema_of(&tb.name))),
                        ("constraint_name", t(&f.name)),
                        ("table_catalog", t(&db)),
                        ("table_schema", t(names::schema_of(&tb.name))),
                        ("table_name", t(names::bare(&tb.name))),
                        ("constraint_type", t("FOREIGN KEY")),
                        ("is_deferrable", yn(f.deferrable)),
                        ("initially_deferred", yn(f.deferred)),
                        ("enforced", yn(f.enforced)),
                        ("nulls_distinct", Datum::Null),
                    ]);
                }
                // NOT NULL constraints are listed as CHECK constraints
                for c in &tb.columns {
                    if c.not_null {
                        push(vec![
                            ("constraint_catalog", t(&db)),
                            ("constraint_schema", t(names::schema_of(&tb.name))),
                            ("constraint_name", t(not_null_name(tb, c))),
                            ("table_catalog", t(&db)),
                            ("table_schema", t(names::schema_of(&tb.name))),
                            ("table_name", t(names::bare(&tb.name))),
                            ("constraint_type", t("CHECK")),
                            ("is_deferrable", yn(false)),
                            ("initially_deferred", yn(false)),
                            ("enforced", yn(true)),
                            ("nulls_distinct", Datum::Null),
                        ]);
                    }
                }
            }
        }
        (IS, "check_constraints") => {
            for tb in cat.tables.values().filter(|x| own_or_shared(sess, &x.name)) {
                for c in &tb.checks {
                    push(vec![
                        ("constraint_catalog", t(&db)),
                        ("constraint_schema", t(names::schema_of(&tb.name))),
                        ("constraint_name", t(&c.name)),
                        ("check_clause", t(check_expr_sql(tb, &c.expr, false))),
                    ]);
                }
                for c in tb.columns.iter().filter(|c| c.not_null) {
                    push(vec![
                        ("constraint_catalog", t(&db)),
                        ("constraint_schema", t(names::schema_of(&tb.name))),
                        ("constraint_name", t(not_null_name(tb, c))),
                        ("check_clause", t(format!("{} IS NOT NULL", c.name))),
                    ]);
                }
            }
        }
        (IS, "referential_constraints") => {
            for tb in cat.tables.values().filter(|x| own_or_shared(sess, &x.name)) {
                for f in &tb.fkeys {
                    let uname = cat.tables.get(&f.ref_table).and_then(|p| {
                        let set: std::collections::BTreeSet<String> = f.ref_columns.iter().cloned().collect();
                        p.unique.iter().find(|u| u.columns.iter().map(|&c| p.columns[c].name.clone()).collect::<std::collections::BTreeSet<_>>() == set).map(|u| u.name.clone())
                    });
                    let rule = |a: ast::FkAction| t(a.sql());
                    push(vec![
                        ("constraint_catalog", t(&db)),
                        ("constraint_schema", t(names::schema_of(&tb.name))),
                        ("constraint_name", t(&f.name)),
                        ("unique_constraint_catalog", t(&db)),
                        ("unique_constraint_schema", t(names::schema_of(&f.ref_table))),
                        ("unique_constraint_name", uname.map(t).unwrap_or(Datum::Null)),
                        ("match_option", t(if f.match_full { "FULL" } else { "NONE" })),
                        ("update_rule", rule(f.on_update)),
                        ("delete_rule", rule(f.on_delete)),
                    ]);
                }
            }
        }
        (IS, "constraint_column_usage") => {
            for tb in cat.tables.values().filter(|x| own_or_shared(sess, &x.name)) {
                let mut add = |table: &str, col: &str, con: &str| {
                    push(vec![
                        ("table_catalog", t(&db)),
                        ("table_schema", t(names::schema_of(table))),
                        ("table_name", t(names::bare(table))),
                        ("column_name", t(col)),
                        ("constraint_catalog", t(&db)),
                        ("constraint_schema", t(names::schema_of(&tb.name))),
                        ("constraint_name", t(con)),
                    ]);
                };
                for u in tb.unique.iter().filter(|u| !u.exclude) {
                    for &c in &u.columns {
                        add(&tb.name, &tb.columns[c].name, &u.name);
                    }
                }
                for c in &tb.checks {
                    for col in crate::ri::check_columns(tb, &c.expr) {
                        add(&tb.name, &col, &c.name);
                    }
                }
                for c in tb.columns.iter().filter(|c| c.not_null) {
                    add(&tb.name, &c.name, &not_null_name(tb, c));
                }
                for f in &tb.fkeys {
                    for col in &f.ref_columns {
                        add(&f.ref_table, col, &f.name);
                    }
                }
            }
        }
        (IS, "key_column_usage") => {
            for tb in cat.tables.values().filter(|x| own_or_shared(sess, &x.name)) {
                for f in &tb.fkeys {
                    // the referenced column's position in its unique constraint
                    let upos: Vec<Option<i64>> = match cat.tables.get(&f.ref_table) {
                        Some(p) => {
                            let set: std::collections::BTreeSet<String> = f.ref_columns.iter().cloned().collect();
                            let u = p.unique.iter().find(|u| u.columns.iter().map(|&c| p.columns[c].name.clone()).collect::<std::collections::BTreeSet<_>>() == set);
                            f.ref_columns
                                .iter()
                                .map(|rc| u.and_then(|u| u.columns.iter().position(|&c| &p.columns[c].name == rc)).map(|k| k as i64 + 1))
                                .collect()
                        }
                        None => vec![None; f.columns.len()],
                    };
                    for (k, c) in f.columns.iter().enumerate() {
                        push(vec![
                            ("constraint_catalog", t(&db)),
                            ("constraint_schema", t(names::schema_of(&tb.name))),
                            ("constraint_name", t(&f.name)),
                            ("table_catalog", t(&db)),
                            ("table_schema", t(names::schema_of(&tb.name))),
                            ("table_name", t(names::bare(&tb.name))),
                            ("column_name", t(&tb.columns[*c].name)),
                            ("ordinal_position", i4(k as i64 + 1)),
                            ("position_in_unique_constraint", upos.get(k).copied().flatten().map(i4).unwrap_or(Datum::Null)),
                        ]);
                    }
                }
                for ix in table_indexes(tb) {
                    if ix.constraint.is_some() {
                        for (k, c) in ix.columns.iter().enumerate() {
                            push(vec![
                                ("constraint_catalog", t(&db)),
                                ("constraint_schema", t(names::schema_of(&tb.name))),
                                ("constraint_name", t(&ix.name)),
                                ("table_catalog", t(&db)),
                                ("table_schema", t(names::schema_of(&tb.name))),
                                ("table_name", t(names::bare(&tb.name))),
                                ("column_name", t(&tb.columns[*c].name)),
                                ("ordinal_position", i4(k as i64 + 1)),
                                ("position_in_unique_constraint", Datum::Null),
                            ]);
                        }
                    }
                }
            }
        }
        (IS, "sequences") => {
            for s in cat.sequences.values().filter(|x| own_or_shared(sess, &x.name)) {
                let p = &s.params;
                let bits = match p.ty {
                    DataType::Int2 => 16,
                    DataType::Int4 => 32,
                    _ => 64,
                };
                push(vec![
                    ("sequence_catalog", t(&db)),
                    ("sequence_schema", t(names::schema_of(&s.name))),
                    ("sequence_name", t(names::bare(&s.name))),
                    ("data_type", t(crate::sequence::type_name(&p.ty))),
                    ("numeric_precision", i4(bits)),
                    ("numeric_precision_radix", i4(2)),
                    ("numeric_scale", i4(0)),
                    ("start_value", t(p.start.to_string())),
                    ("minimum_value", t(p.min.to_string())),
                    ("maximum_value", t(p.max.to_string())),
                    ("increment", t(p.increment.to_string())),
                    ("cycle_option", yn(p.cycle)),
                ]);
            }
        }
        // the user's functions only: the built-in ones are not listed
        (PC, "pg_proc") => {
            for f in cat.functions.values() {
                let all_in = f.params.iter().all(|p| p.mode == 'i');
                let oids = |v: Vec<u32>| ArrayVal::new(v.into_iter().map(o).collect(), &DataType::Oid);
                let texts = |v: Vec<String>| ArrayVal::new(v.into_iter().map(t).collect(), &DataType::Text);
                let defaults: Vec<String> = f.params.iter().filter_map(|p| p.default.as_ref().map(|d| d.to_sql())).collect();
                push(vec![
                    ("oid", o(f.oid)),
                    ("proname", t(names::bare(&f.name))),
                    ("pronamespace", o(ns_oid(cat, &f.name))),
                    ("proowner", o(ROLE_OID)),
                    ("prolang", o(f.lang.oid())),
                    ("procost", Datum::Float4(f.cost as f32)),
                    ("prorows", Datum::Float4(f.rows as f32)),
                    ("provariadic", o(f.params.iter().find(|p| p.mode == 'v').map_or(0, |p| match p.ty.oid {
                        crate::pgcat::ANYARRAYOID => crate::pgcat::ANYELEMENTOID,
                        crate::pgcat::ANYCOMPATIBLEARRAYOID => crate::pgcat::ANYCOMPATIBLEOID,
                        crate::pgcat::ANYOID => crate::pgcat::ANYOID,
                        x => crate::pgcat::get_element_type(x),
                    }))),
                    ("prokind", t(if f.agg.is_some() { "a" } else if f.procedure { "p" } else { "f" })),
                    ("prosecdef", b(f.secdef)),
                    ("proleakproof", b(f.leakproof)),
                    ("proisstrict", b(f.strict)),
                    ("proretset", b(f.retset)),
                    ("provolatile", t(f.volatile.to_string())),
                    ("proparallel", t(f.parallel.to_string())),
                    ("pronargs", i2(f.inputs().count() as i64)),
                    ("pronargdefaults", i2(defaults.len() as i64)),
                    ("prorettype", o(f.ret.oid)),
                    ("proargtypes", oidvec(f.input_types())),
                    ("proallargtypes", if all_in { Datum::Null } else { oids(f.params.iter().map(|p| p.ty.oid).collect()) }),
                    ("proargmodes", if all_in { Datum::Null } else { ArrayVal::new(f.params.iter().map(|p| t(p.mode.to_string())).collect(), &DataType::QChar) }),
                    ("proargnames", if f.params.iter().all(|p| p.name.is_empty()) { Datum::Null } else { texts(f.params.iter().map(|p| p.name.clone()).collect()) }),
                    ("proargdefaults", if defaults.is_empty() { Datum::Null } else { t(defaults.join(", ")) }),
                    ("prosrc", t(match &f.body {
                        crate::functions::Body::Text(s) => s.clone(),
                        _ => String::new(),
                    })),
                    ("prosqlbody", crate::functions::sqlbody(cat, sess, f).map_or(Datum::Null, t)),
                    ("proconfig", if f.config.is_empty() { Datum::Null } else { texts(f.config.iter().map(|(n, v)| format!("{n}={v}")).collect()) }),
                ]);
            }
        }
        (PC, "pg_language") => {
            for (oid, name, trusted, validator) in [(12, "internal", false, 2246), (13, "c", false, 2247), (14, "sql", true, 2248)] {
                push(vec![("oid", o(oid)), ("lanname", t(name)), ("lanowner", o(ROLE_OID)), ("lanpltrusted", b(trusted)), ("lanvalidator", o(validator))]);
            }
            push(vec![
                ("oid", o(13672)),
                ("lanname", t("plpgsql")),
                ("lanowner", o(ROLE_OID)),
                ("lanispl", b(true)),
                ("lanpltrusted", b(true)),
                ("lanplcallfoid", o(13669)),
                ("laninline", o(13670)),
                ("lanvalidator", o(13671)),
            ]);
        }
        (PC, "pg_statistic") => {
            let reals = |v: &[f32]| if v.is_empty() { Datum::Null } else { ArrayVal::new(v.iter().map(|f| Datum::Float4(*f)).collect(), &DataType::Float4) };
            let columns = all_stats(cat).map(|(tb, i, s)| (tb.oid, i, tb.columns[i].ty.clone(), s));
            let indexes = index_stats(cat).into_iter().map(|(_, x, _, k, ty, s)| (x.oid, k, ty, s));
            for (rel, i, ty, s) in columns.chain(indexes) {
                let ty = &ty;
                let coll = crate::pgcat::type_row(crate::pgtype::base_type(ty).oid()).map_or(0, |r| r.collation);
                const NAMES: [[&str; 5]; 5] = [
                    ["stakind1", "staop1", "stacoll1", "stanumbers1", "stavalues1"],
                    ["stakind2", "staop2", "stacoll2", "stanumbers2", "stavalues2"],
                    ["stakind3", "staop3", "stacoll3", "stanumbers3", "stavalues3"],
                    ["stakind4", "staop4", "stacoll4", "stanumbers4", "stavalues4"],
                    ["stakind5", "staop5", "stacoll5", "stanumbers5", "stavalues5"],
                ];
                let mut r = vec![("starelid", o(rel)), ("staattnum", i2(i as i64 + 1)), ("stainherit", b(s.inherited)), ("stanullfrac", Datum::Float4(s.null_frac)), ("stawidth", i4(s.width as i64)), ("stadistinct", Datum::Float4(s.distinct))];
                for (k, n) in NAMES.iter().enumerate() {
                    let slot = s.slots.get(k);
                    r.push((n[0], i2(slot.map_or(0, |x| x.kind) as i64)));
                    r.push((n[1], o(slot.map_or(0, |x| x.op))));
                    r.push((n[2], o(slot.map_or(0, |_| coll))));
                    r.push((n[3], slot.map_or(Datum::Null, |x| reals(&x.numbers))));
                    r.push((n[4], slot.filter(|x| !x.values.is_empty()).map_or(Datum::Null, |x| crate::statistics::array(&x.values, &crate::statistics::slot_type(x.kind, ty)).to_text().map_or(Datum::Null, t))));
                }
                push(r);
            }
        }
        (PC, "pg_statistic_ext") => {
            for s in &cat.statexts {
                let Some(tb) = cat.table_by_oid(s.rel) else { continue };
                push(vec![
                    ("oid", o(s.oid)),
                    ("stxrelid", o(s.rel)),
                    ("stxname", t(names::bare(&s.key))),
                    ("stxnamespace", o(ns_oid(cat, &s.key))),
                    ("stxowner", o(ROLE_OID)),
                    ("stxkeys", int2vec(s.columns.iter().filter_map(|c| tb.column_index(c)).map(|i| i as i64 + 1).collect())),
                    ("stxstattarget", s.target.map_or(Datum::Null, |n| i2(n as i64))),
                    ("stxkind", ArrayVal::new(s.kinds.chars().map(|k| t(k.to_string())).collect(), &DataType::QChar)),
                    ("stxexprs", s.expressions(cat).map_or(Datum::Null, |v| t(v.join(", ")))),
                ]);
            }
        }
        (PC, "pg_statistic_ext_data") => {
            for (s, tb, inherited, d) in extended(cat) {
                let exprs = expression_stats(cat, s, tb, inherited);
                push(vec![
                    ("stxoid", o(s.oid)),
                    ("stxdinherit", b(inherited)),
                    ("stxdndistinct", d.ndistinct.as_ref().map_or(Datum::Null, |l| t(crate::statext::sets_text(s, tb, l, false)))),
                    ("stxddependencies", d.dependencies.as_ref().map_or(Datum::Null, |l| t(crate::statext::sets_text(s, tb, l, true)))),
                    ("stxdmcv", crate::statext::mcv_datum(d)),
                    ("stxdexpr", if exprs.is_empty() { Datum::Null } else { t(format!("{{{}}}", exprs.iter().map(|e| e.2.map_or("NULL".to_string(), |c| format!("\"(0,0,{},{},{},{})\"", if c.inherited { 't' } else { 'f' }, c.null_frac, c.width, c.distinct))).collect::<Vec<_>>().join(","))) }),
                ]);
            }
        }
        (PC, "pg_stats_ext") => {
            for (s, tb, inherited, d) in extended(cat) {
                if !cat.sec.has_privs_of(sess.me.role, cat.sec.owner(crate::acl::CLASS_REL, tb.oid)) || crate::policy::active(cat, sess, tb) {
                    continue;
                }
                let floats = |f: &dyn Fn(&crate::statext::Item) -> f64| d.mcv.as_ref().map_or(Datum::Null, |l| ArrayVal::new(l.iter().map(|i| Datum::Float8(f(i))).collect(), &DataType::Float8));
                // an array of arrays
                let nested = |f: &dyn Fn(&Datum) -> Datum, ty: &DataType| {
                    let Some(l) = d.mcv.as_ref().filter(|l| !l.is_empty()) else { return Datum::Null };
                    let items = l.iter().flat_map(|i| i.values.iter().map(f)).collect();
                    let dims = [(l.len() as i32, 1), (l[0].values.len() as i32, 1)];
                    Datum::Array(std::sync::Arc::new(ArrayVal { lower: 1, items, elem_oid: ty.oid(), vector: false, dims: Some(dims.into()) }))
                };
                push(vec![
                    ("schemaname", t(names::schema_of(&tb.name))),
                    ("tablename", t(names::bare(&tb.name))),
                    ("tableid", o(tb.oid)),
                    ("statistics_schemaname", t(names::schema_of(&s.key))),
                    ("statistics_name", t(names::bare(&s.key))),
                    ("statistics_id", o(s.oid)),
                    ("statistics_owner", t(cat.sec.role_name(cat.sec.owner(crate::acl::CLASS_STATEXT, s.oid)))),
                    ("attnames", if s.columns.is_empty() { Datum::Null } else { ArrayVal::new(s.columns.iter().map(t).collect(), &DataType::Name) }),
                    ("exprs", s.expressions(cat).map_or(Datum::Null, |v| ArrayVal::new(v.into_iter().map(Datum::Text).collect(), &DataType::Text))),
                    ("kinds", ArrayVal::new(s.kinds.chars().map(|k| t(k.to_string())).collect(), &DataType::QChar)),
                    ("inherited", b(inherited)),
                    ("n_distinct", d.ndistinct.as_ref().map_or(Datum::Null, |l| t(crate::statext::sets_text(s, tb, l, false)))),
                    ("dependencies", d.dependencies.as_ref().map_or(Datum::Null, |l| t(crate::statext::sets_text(s, tb, l, true)))),
                    ("most_common_vals", nested(&|v| v.to_text().map_or(Datum::Null, Datum::Text), &DataType::Text)),
                    ("most_common_val_nulls", nested(&|v| Datum::Bool(v.is_null()), &DataType::Bool)),
                    ("most_common_freqs", floats(&|i| i.frequency)),
                    ("most_common_base_freqs", floats(&|i| i.base)),
                ]);
            }
        }
        (PC, "pg_stats") | (PC, "pg_stats_ext_exprs") => {
            use crate::statistics::{KIND_DISTINCT_COUNTS, KIND_ELEMENTS, KIND_HISTOGRAM, KIND_MCV, KIND_RANGE_BOUNDS, KIND_RANGE_LENGTHS};
            let numbers = |c: &crate::statistics::ColumnStats, k: i16| c.slot(k).map_or(Datum::Null, |x| ArrayVal::new(x.numbers.iter().map(|f| Datum::Float4(*f)).collect(), &DataType::Float4));
            if def.name == "pg_stats_ext_exprs" {
                for s in &cat.statexts {
                    let Some(tb) = cat.table_by_oid(s.rel) else { continue };
                    if !cat.sec.has_privs_of(sess.me.role, cat.sec.owner(crate::acl::CLASS_REL, tb.oid)) || crate::policy::active(cat, sess, tb) {
                        continue;
                    }
                    let mut found: Vec<bool> = extended(cat).into_iter().filter(|x| x.0.oid == s.oid).map(|x| x.2).collect();
                    let never = found.is_empty();
                    if never {
                        found.push(false);
                    }
                    for inherited in found {
                        for (sql, ty, c) in expression_stats(cat, s, tb, inherited) {
                            let values = |k: i16| c.and_then(|c| c.slot(k)).and_then(|x| crate::statistics::array(&x.values, &crate::statistics::slot_type(k, &ty)).to_text()).map_or(Datum::Null, t);
                            push(vec![
                                ("schemaname", t(names::schema_of(&tb.name))),
                                ("tablename", t(names::bare(&tb.name))),
                                ("tableid", o(tb.oid)),
                                ("statistics_schemaname", t(names::schema_of(&s.key))),
                                ("statistics_name", t(names::bare(&s.key))),
                                ("statistics_id", o(s.oid)),
                                ("statistics_owner", t(cat.sec.role_name(cat.sec.owner(crate::acl::CLASS_STATEXT, s.oid)))),
                                ("expr", t(sql)),
                                ("inherited", if never { Datum::Null } else { b(inherited) }),
                                ("null_frac", c.map_or(Datum::Null, |c| Datum::Float4(c.null_frac))),
                                ("avg_width", c.map_or(Datum::Null, |c| i4(c.width as i64))),
                                ("n_distinct", c.map_or(Datum::Null, |c| Datum::Float4(c.distinct))),
                                ("most_common_vals", values(KIND_MCV)),
                                ("most_common_freqs", c.and_then(|c| c.slot(KIND_MCV)).map_or(Datum::Null, |x| ArrayVal::new(x.numbers.iter().map(|f| Datum::Float4(*f)).collect(), &DataType::Float4))),
                                ("histogram_bounds", values(KIND_HISTOGRAM)),
                                ("correlation", c.and_then(|c| c.correlation()).map_or(Datum::Null, Datum::Float4)),
                                ("most_common_elems", values(KIND_ELEMENTS)),
                                ("most_common_elem_freqs", c.map_or(Datum::Null, |c| numbers(c, KIND_ELEMENTS))),
                                ("elem_count_histogram", c.map_or(Datum::Null, |c| numbers(c, KIND_DISTINCT_COUNTS))),
                                ("range_length_histogram", values(KIND_RANGE_LENGTHS)),
                                ("range_empty_frac", c.and_then(|c| c.slot(KIND_RANGE_LENGTHS)).and_then(|x| x.numbers.first()).map_or(Datum::Null, |f| Datum::Float4(*f))),
                                ("range_bounds_histogram", values(KIND_RANGE_BOUNDS)),
                            ]);
                        }
                    }
                }
                return out;
            }
            let columns = all_stats(cat).map(|(tb, i, s)| (tb, names::bare(&tb.name).to_string(), tb.oid, tb.columns[i].name.clone(), i, tb.columns[i].ty.clone(), s));
            let indexes = index_stats(cat).into_iter().map(|(tb, x, name, k, ty, s)| (tb, x.name.clone(), x.oid, name, k, ty, s));
            for (tb, of, rel, name, i, ty, s) in columns.chain(indexes) {
                // (security_barrier)
                let read: Vec<String> = if rel == tb.oid { vec![name.clone()] } else { tb.columns.iter().map(|c| c.name.clone()).collect() };
                if !crate::aclcat::may_see(cat, sess, tb.oid, &read) || crate::policy::active(cat, sess, tb) {
                    continue;
                }
                let values = |k: i16| s.slot(k).and_then(|x| crate::statistics::array(&x.values, &crate::statistics::slot_type(k, &ty)).to_text()).map_or(Datum::Null, t);
                push(vec![
                    ("schemaname", t(names::schema_of(&tb.name))),
                    ("tablename", t(&of)),
                    ("tableid", o(rel)),
                    ("attname", t(&name)),
                    ("attnum", i2(i as i64 + 1)),
                    ("inherited", b(s.inherited)),
                    ("null_frac", Datum::Float4(s.null_frac)),
                    ("avg_width", i4(s.width as i64)),
                    ("n_distinct", Datum::Float4(s.distinct)),
                    ("most_common_vals", values(KIND_MCV)),
                    ("most_common_freqs", s.slot(KIND_MCV).map_or(Datum::Null, |x| ArrayVal::new(x.numbers.iter().map(|f| Datum::Float4(*f)).collect(), &DataType::Float4))),
                    ("histogram_bounds", values(KIND_HISTOGRAM)),
                    ("correlation", s.correlation().map_or(Datum::Null, Datum::Float4)),
                    ("most_common_elems", values(KIND_ELEMENTS)),
                    ("most_common_elem_freqs", numbers(&s, KIND_ELEMENTS)),
                    ("elem_count_histogram", numbers(&s, KIND_DISTINCT_COUNTS)),
                    ("range_length_histogram", values(KIND_RANGE_LENGTHS)),
                    ("range_empty_frac", s.slot(KIND_RANGE_LENGTHS).and_then(|x| x.numbers.first()).map_or(Datum::Null, |f| Datum::Float4(*f))),
                    ("range_bounds_histogram", values(KIND_RANGE_BOUNDS)),
                ]);
            }
        }
        (PC, "pg_foreign_data_wrapper") => {
            for w in &cat.foreign.wrappers {
                push(vec![
                    ("oid", o(w.oid)),
                    ("fdwname", t(&w.name)),
                    ("fdwhandler", o(w.handler)),
                    ("fdwvalidator", o(w.validator)),
                    ("fdwconnection", o(w.connection)),
                    ("fdwacl", Datum::Null),
                    ("fdwoptions", crate::foreign::shown(&w.options)),
                ]);
            }
        }
        (PC, "pg_foreign_server") => {
            let maybe = |s: &Option<String>| s.as_ref().map_or(Datum::Null, t);
            for s in &cat.foreign.servers {
                push(vec![
                    ("oid", o(s.oid)),
                    ("srvname", t(&s.name)),
                    ("srvfdw", o(s.wrapper)),
                    ("srvtype", maybe(&s.ty)),
                    ("srvversion", maybe(&s.version)),
                    ("srvacl", Datum::Null),
                    ("srvoptions", crate::foreign::shown(&s.options)),
                ]);
            }
        }
        (PC, "pg_user_mapping") => {
            for m in &cat.foreign.mappings {
                push(vec![("oid", o(m.oid)), ("umuser", o(m.user)), ("umserver", o(m.server)), ("umoptions", crate::foreign::shown(&m.options))]);
            }
        }
        (PC, "pg_foreign_table") => {
            for tb in cat.tables.values() {
                if let Some(f) = &tb.foreign {
                    push(vec![("ftrelid", o(tb.oid)), ("ftserver", o(f.server)), ("ftoptions", crate::foreign::shown(&f.options))]);
                }
            }
        }
        (PC, "pg_subscription") => {
            for s in &cat.subscriptions {
                let maybe = |x: &Option<String>| x.as_ref().map_or(Datum::Null, t);
                push(vec![
                    ("oid", o(s.oid)),
                    ("subdbid", o(DATABASE_OID)),
                    ("subskiplsn", Datum::Basic(crate::adt::basic::Basic::Lsn(s.skip))),
                    ("subname", t(&s.name)),
                    ("subowner", o(cat.sec.owner(crate::acl::CLASS_SUBSCRIPTION, s.oid))),
                    ("subenabled", b(s.enabled)),
                    ("subbinary", b(s.binary)),
                    ("substream", t(s.streaming.to_string())),
                    ("subtwophasestate", t(s.two_phase.to_string())),
                    ("subdisableonerr", b(s.disable_on_error)),
                    ("subpasswordrequired", b(s.password_required)),
                    ("subrunasowner", b(s.run_as_owner)),
                    ("subfailover", b(s.failover)),
                    ("subretaindeadtuples", b(s.retain_dead_tuples)),
                    ("submaxretention", i4(s.max_retention as i64)),
                    ("subretentionactive", b(s.retention_active)),
                    ("subserver", o(s.server)),
                    ("subconninfo", maybe(&s.conninfo)),
                    ("subslotname", maybe(&s.slot)),
                    ("subsynccommit", t(&s.synchronous_commit)),
                    ("subwalrcvtimeout", t(&s.receiver_timeout)),
                    ("subpublications", ArrayVal::new(s.publications.iter().map(t).collect(), &DataType::Text)),
                    ("suborigin", t(&s.origin)),
                ]);
            }
        }
        (PC, "pg_publication") => {
            for p in &cat.publications {
                push(vec![
                    ("oid", o(p.oid)),
                    ("pubname", t(&p.name)),
                    ("pubowner", o(cat.sec.owner(crate::acl::CLASS_PUBLICATION, p.oid))),
                    ("puballtables", b(p.all_tables)),
                    ("puballsequences", b(p.all_sequences)),
                    ("pubinsert", b(p.insert)),
                    ("pubupdate", b(p.update)),
                    ("pubdelete", b(p.delete)),
                    ("pubtruncate", b(p.truncate)),
                    ("pubviaroot", b(p.via_root)),
                    ("pubgencols", t(p.gencols.to_string())),
                ]);
            }
        }
        (PC, "pg_publication_namespace") => {
            for p in &cat.publications {
                p.schemas.iter().for_each(|(oid, s)| push(vec![("oid", o(*oid)), ("pnpubid", o(p.oid)), ("pnnspid", o(*s))]));
            }
        }
        (PC, "pg_publication_rel") => {
            for p in &cat.publications {
                for m in &p.tables {
                    let Some(tb) = cat.table_by_oid(m.rel) else { continue };
                    push(vec![
                        ("oid", o(m.oid)),
                        ("prpubid", o(p.oid)),
                        ("prrelid", o(m.rel)),
                        ("prexcept", b(m.except)),
                        ("prqual", m.filter.as_ref().map_or(Datum::Null, |_| t(crate::publication::filter_ref(m.oid)))),
                        ("prattrs", m.columns.as_ref().map_or(Datum::Null, |c| int2vec(crate::publication::numbers(tb, c).into_iter().map(|i| i as i64 + 1).collect()))),
                    ]);
                }
            }
        }
        (PC, "pg_policy") => {
            for p in crate::policy::all(cat) {
                let expr = |c: bool, there: bool| if there { t(format!("{{POLICY :oid {} :check {c}}}", p.oid)) } else { Datum::Null };
                push(vec![
                    ("oid", o(p.oid)),
                    ("polname", t(&p.name)),
                    ("polrelid", o(p.rel)),
                    ("polcmd", t(p.command.to_string())),
                    ("polpermissive", b(p.permissive)),
                    ("polroles", ArrayVal::new(p.roles.iter().map(|r| o(*r)).collect(), &DataType::Oid)),
                    ("polqual", expr(false, p.using.is_some())),
                    ("polwithcheck", expr(true, p.check.is_some())),
                ]);
            }
        }
        (PC, "pg_policies") => {
            for p in crate::policy::all(cat) {
                let Some(tb) = cat.table_by_oid(p.rel) else { continue };
                let mut roles: Vec<String> = if p.roles == [0] { vec!["public".into()] } else { p.roles.iter().map(|r| cat.sec.role_name(*r)).collect() };
                roles.sort();
                let text = |c: bool| p.text(cat, sess, c, false).map_or(Datum::Null, t);
                push(vec![
                    ("schemaname", t(names::schema_of(&tb.name))),
                    ("tablename", t(names::bare(&tb.name))),
                    ("policyname", t(&p.name)),
                    ("permissive", t(if p.permissive { "PERMISSIVE" } else { "RESTRICTIVE" })),
                    ("roles", ArrayVal::new(roles.into_iter().map(t).collect(), &DataType::Name)),
                    ("cmd", t(match p.command {
                        crate::policy::SELECT => "SELECT",
                        crate::policy::INSERT => "INSERT",
                        crate::policy::UPDATE => "UPDATE",
                        crate::policy::DELETE => "DELETE",
                        _ => "ALL",
                    })),
                    ("qual", text(false)),
                    ("with_check", text(true)),
                ]);
            }
        }
        (PC, "pg_trigger") => {
            for g in cat.triggers.values().flat_map(|l| l.iter()) {
                let Some((_, columns)) = crate::trigger::relation(cat, g.rel) else { continue };
                let attrs = g.def.columns.iter().filter_map(|c| columns.iter().position(|x| x.0 == *c)).map(|i| i2(i as i64 + 1)).collect();
                let args = g.def.args.iter().flat_map(|a| a.bytes().chain([0])).collect::<Vec<u8>>();
                push(vec![
                    ("oid", o(g.oid)),
                    ("tgrelid", o(g.rel)),
                    ("tgname", t(&g.def.name)),
                    ("tgfoid", o(g.func)),
                    ("tgtype", i2(g.tgtype() as i64)),
                    ("tgenabled", t(g.enabled.to_string())),
                    ("tgconstrrelid", o(g.from)),
                    ("tgparentid", o(g.inherited)),
                    ("tgconstraint", o(if g.def.constraint { g.oid } else { 0 })),
                    ("tgdeferrable", b(g.def.deferrable)),
                    ("tginitdeferred", b(g.def.deferred)),
                    ("tgnargs", i2(g.def.args.len() as i64)),
                    ("tgattr", Datum::Array(std::sync::Arc::new(ArrayVal { lower: 0, items: attrs, elem_oid: 21, vector: true, dims: None }))),
                    ("tgargs", Datum::Bytea(args.into())),
                    ("tgqual", g.def.when.as_ref().map_or(Datum::Null, |w| t(format!("{{{}}}", w.to_sql())))),
                    ("tgoldtable", g.old_table().map_or(Datum::Null, |n| t(n))),
                    ("tgnewtable", g.new_table().map_or(Datum::Null, |n| t(n))),
                ]);
            }
        }
        (IS, "triggers") => {
            use crate::trigger::Op;
            for list in cat.triggers.values() {
                for op in [Op::Insert, Op::Delete, Op::Update] {
                    for (i, g) in list.iter().enumerate().filter(|(_, g)| g.on(op)) {
                        let Some((table, _)) = crate::trigger::relation(cat, g.rel) else { continue };
                        let order = list[..i].iter().filter(|x| x.on(op) && x.tgtype() & 67 == g.tgtype() & 67).count() as i64 + 1;
                        let def = g.definition(cat, sess, false).unwrap_or_default();
                        let run = def.rfind("EXECUTE FUNCTION").unwrap_or(0);
                        let name = |n: Option<&str>| n.map_or(Datum::Null, |n| t(n));
                        push(vec![
                            ("trigger_catalog", t(&db)),
                            ("trigger_schema", t(names::schema_of(table))),
                            ("trigger_name", t(&g.def.name)),
                            ("event_manipulation", t(op.name())),
                            ("event_object_catalog", t(&db)),
                            ("event_object_schema", t(names::schema_of(table))),
                            ("event_object_table", t(names::bare(table))),
                            ("action_order", i4(order)),
                            ("action_condition", def.find(" WHEN (").filter(|_| g.def.when.is_some()).map_or(Datum::Null, |w| t(&def[w + 7..run - 2]))),
                            ("action_statement", t(&def[run..])),
                            ("action_orientation", t(if g.def.row { "ROW" } else { "STATEMENT" })),
                            ("action_timing", t(["AFTER", "BEFORE", "INSTEAD OF"][match g.tgtype() & 66 {
                                2 => 1,
                                64 => 2,
                                _ => 0,
                            }])),
                            ("action_reference_old_table", name(g.old_table())),
                            ("action_reference_new_table", name(g.new_table())),
                            ("action_reference_old_row", Datum::Null),
                            ("action_reference_new_row", Datum::Null),
                            ("created", Datum::Null),
                        ]);
                    }
                }
            }
        }
        (IS, "triggered_update_columns") => {
            for g in cat.triggers.values().flat_map(|l| l.iter()) {
                let Some((table, _)) = crate::trigger::relation(cat, g.rel) else { continue };
                for c in &g.def.columns {
                    push(vec![
                        ("trigger_catalog", t(&db)),
                        ("trigger_schema", t(names::schema_of(table))),
                        ("trigger_name", t(&g.def.name)),
                        ("event_object_catalog", t(&db)),
                        ("event_object_schema", t(names::schema_of(table))),
                        ("event_object_table", t(names::bare(table))),
                        ("event_object_column", t(c)),
                    ]);
                }
            }
        }
        // empty in this server: no publications, inheritance,
        // rules, extensions, ...
        _ => {}
    }
    crate::aclcat::finish(def, cat, sess, &mut out);
    out
}

/// relhastriggers: foreign keys are triggers too, if they are enforced
fn has_triggers(cat: &Catalog, oid: u32, t: Option<&Table>) -> bool {
    cat.triggers.contains_key(&oid) || t.is_some_and(|t| t.fkeys.iter().any(|f| f.enforced) || t.unique.iter().any(|u| u.deferrable) || cat.referencing(&t.name).iter().any(|r| r.1.enforced))
}

fn info_column(db: &str, schema: &str, table: &str, pos: usize, name: &str, ty: &DataType, own: u32, nullable: bool, default: Option<String>) -> Vec<(&'static str, Datum)> {
    let null = Datum::Null;
    let (data_type, udt) = match ty {
        DataType::Array(e) => ("ARRAY".to_string(), format!("_{}", e.typname())),
        DataType::Char(_) => ("character".to_string(), "bpchar".to_string()),
        DataType::Name => ("name".to_string(), "name".to_string()),
        DataType::QChar => ("\"char\"".to_string(), "char".to_string()),
        DataType::Reg(_) | DataType::Oid | DataType::Int2Vector | DataType::OidVector | DataType::NodeTree | DataType::Statistics(_) | DataType::AclItem => (ty.typname().to_string(), ty.typname().to_string()),
        other => {
            let n = other.name();
            let n = n.split('(').next().unwrap().to_string();
            let n = match other {
                DataType::Time(_) => "time without time zone".into(),
                DataType::TimeTz(_) => "time with time zone".into(),
                DataType::Timestamp(_) => "timestamp without time zone".into(),
                DataType::TimestampTz(_) => "timestamp with time zone".into(),
                _ => n,
            };
            (n, other.typname().to_string())
        }
    };
    let (char_len, octet_len) = match ty {
        DataType::Varchar(Some(n)) | DataType::Char(n) if *n > 0 => (i4(*n as i64), i4(*n as i64 * 4)),
        DataType::Varchar(None) | DataType::Char(0) | DataType::Text => (null.clone(), i4(1073741824)),
        _ => (null.clone(), null.clone()),
    };
    let (prec, radix, scale) = match ty {
        DataType::Int2 => (i4(16), i4(2), i4(0)),
        DataType::Int4 => (i4(32), i4(2), i4(0)),
        DataType::Int8 => (i4(64), i4(2), i4(0)),
        DataType::Float4 => (i4(24), i4(2), null.clone()),
        DataType::Float8 => (i4(53), i4(2), null.clone()),
        DataType::Numeric(Some((p, s))) => (i4(*p as i64), i4(10), i4(*s as i64)),
        DataType::Numeric(None) => (null.clone(), i4(10), null.clone()),
        _ => (null.clone(), null.clone(), null.clone()),
    };
    let dt_prec = match ty {
        DataType::Date => i4(0),
        DataType::Time(p) | DataType::TimeTz(p) | DataType::Timestamp(p) | DataType::TimestampTz(p) => i4(p.unwrap_or(6) as i64),
        DataType::Interval => i4(6),
        _ => null.clone(),
    };
    // (the default one is not shown)
    let oid = crate::collate::effective(ty, own);
    let collation = !matches!(oid, 0 | crate::collate::DEFAULT);
    vec![
        ("table_catalog", t(db)),
        ("table_schema", t(schema)),
        ("table_name", t(table)),
        ("column_name", t(name)),
        ("ordinal_position", i4(pos as i64)),
        ("column_default", default.map(t).unwrap_or(Datum::Null)),
        ("is_nullable", yn(nullable)),
        ("data_type", t(data_type)),
        ("character_maximum_length", char_len),
        ("character_octet_length", octet_len),
        ("numeric_precision", prec),
        ("numeric_precision_radix", radix),
        ("numeric_scale", scale),
        ("datetime_precision", dt_prec),
        ("interval_type", null.clone()),
        ("interval_precision", null.clone()),
        ("character_set_catalog", null.clone()),
        ("character_set_schema", null.clone()),
        ("character_set_name", null.clone()),
        ("collation_catalog", if collation { t(db) } else { null.clone() }),
        ("collation_schema", if collation { t(crate::collate::schema(oid)) } else { null.clone() }),
        ("collation_name", if collation { t(crate::collate::name(oid)) } else { null.clone() }),
        ("domain_catalog", null.clone()),
        ("domain_schema", null.clone()),
        ("domain_name", null.clone()),
        ("udt_catalog", t(db)),
        ("udt_schema", t("pg_catalog")),
        ("udt_name", t(udt)),
        ("scope_catalog", null.clone()),
        ("scope_schema", null.clone()),
        ("scope_name", null.clone()),
        ("maximum_cardinality", null.clone()),
        ("dtd_identifier", t(pos.to_string())),
        ("is_self_referencing", yn(false)),
        ("is_identity", yn(false)),
        ("identity_generation", null.clone()),
        ("identity_start", null.clone()),
        ("identity_increment", null.clone()),
        ("identity_maximum", null.clone()),
        ("identity_minimum", null.clone()),
        ("identity_cycle", yn(false)),
        ("is_generated", t("NEVER")),
        ("generation_expression", null.clone()),
        ("is_updatable", yn(schema != PC && schema != IS)),
    ]
}

// ----------------------------------------------------------------------
// Catalog and array functions
// ----------------------------------------------------------------------

/// The functions about transactions
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum XactFunc {
    Current,
    IfAssigned,
    Snapshot,
    Status,
    Age,
    MultiAge,
}

/// xid8funcs.c, and age() of an xid
fn xact(f: XactFunc, args: &[Datum], ty: &DataType, ctx: &ExecCtx) -> PgResult<Datum> {
    use crate::adt::basic::{Basic, BasicType, Snapshot};
    let Some((storage, txn)) = ctx.rows.transaction() else { return Ok(Datum::Null) };
    // (the historical variants have bigint)
    let fxid = |v: u64| if *ty == DataType::Int8 { Datum::Int8(v as i64) } else { Datum::Basic(Basic::Xid8(v)) };
    let arg = match args.first() {
        Some(Datum::Basic(Basic::Xid8(v))) => *v,
        Some(Datum::Basic(Basic::Xid(v))) => u64::from(*v),
        Some(d) => d.as_i64().unwrap_or(0) as u64,
        None => 0,
    };
    Ok(match f {
        XactFunc::Current => {
            txn.known.set(true);
            fxid(txn.oxid())
        }
        XactFunc::IfAssigned => if storage.untouched(txn) { Datum::Null } else { fxid(txn.oxid()) },
        XactFunc::Snapshot => {
            let (xip, xmax) = storage.running(txn);
            Datum::Basic(Basic::Snapshot(Arc::new(Snapshot { xmin: xip.first().copied().unwrap_or(xmax), xmax, xip, old: *ty == DataType::Basic(BasicType::TxidSnapshot) })))
        }
        XactFunc::Status => match storage.xact_status(arg) {
            _ if arg == 0 => Datum::Null,
            // (the bootstrap transaction and the frozen one)
            _ if arg < 3 => t("committed"),
            Ok(s) => s.map_or(Datum::Null, t),
            Err(()) => return pg_err!(code::INVALID_PARAMETER_VALUE, "transaction ID {arg} is in the future"),
        },
        XactFunc::Age if arg < 3 => Datum::Int4(i32::MAX),
        XactFunc::Age => Datum::Int4((txn.oxid() as u32).wrapping_sub(arg as u32) as i32),
        XactFunc::MultiAge if arg == 0 => Datum::Int4(i32::MAX),
        XactFunc::MultiAge => Datum::Int4(1u32.wrapping_sub(arg as u32) as i32),
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CatFunc {
    /// pg_restore_relation_stats() and its relatives
    Statistics(crate::stats_import::Import),
    Xact(XactFunc),
    /// pg_relation_is_updatable(regclass, boolean)
    RelationIsUpdatable,
    /// pg_column_is_updatable(regclass, smallint, boolean)
    ColumnIsUpdatable,
    GetUserById,
    TableIsVisible,
    TypeIsVisible,
    /// pg_collation_actual_version()
    CollationVersion,
    /// pg_import_system_collations()
    ImportCollations,
    /// enum_first, enum_last, enum_range (all, or between bounds); the
    /// first argument is the oid of the type
    EnumRange(char),
    /// pg_input_is_valid(text, type)
    InputIsValid,
    FunctionIsVisible,
    OperatorIsVisible,
    /// of a class, or a family
    OpObjectIsVisible { class: bool },
    /// the functions of text search that need a configuration
    TextSearch(crate::tsearch::Func),
    DescribeObject,
    /// brin_summarize_range() and the others
    Brin(&'static str),
    /// the row of a function in sysfuncs.rs
    RecordOf(u32),
    MyTempSchema,
    IsOtherTempSchema,
    FormatType,
    GetExpr,
    GetIndexDef,
    GetConstraintDef,
    PartKeyDef,
    /// pg_get_statisticsobjdef() and its relatives
    StatisticsDef,
    StatisticsColumns,
    StatisticsExpressions,
    StatisticsIsVisible,
    PartConstraintDef,
    PartitionRoot,
    SatisfiesHash,
    /// pg_get_viewdef(oid | name [, pretty | wrap])
    GetViewDef { by_name: bool },
    /// pg_get_ruledef(oid [, pretty]): a view's _RETURN rule (make_ruledef)
    GetRuleDef,
    /// pg_get_functiondef() and its relatives, by prosrc
    FunctionInfo(&'static str),
    GetSerialSequence,
    /// col_description, obj_description, shobj_description: no comments here
    Description,
    RelationIsPublishable,
    FdwValidator,
    /// functions that return NULL for every object this server has
    AlwaysNull,
    /// has_*_privilege()
    HasPrivilege(crate::aclcat::Asks),
    /// pg_has_role(): is the user (if given) and the role a name?
    HasRole(Option<bool>, bool),
    MakeAclItem,
    AclContains,
    /// pg_is_in_recovery(): never a standby
    AlwaysFalse,
    /// acldefault(objtype, owner)
    AclDefault,
    /// pg_export_snapshot(): the transaction's snapshot as an identifier
    ExportSnapshot,
    ToReg(RegKind),
    CurrentSchemas,
    ArrayToString,
    ArrayUpper,
    ArrayLower,
    ArrayLength,
    Cardinality,
    ArrayCat,
    ArrayAppend,
    ArrayPrepend,
    ArrayPosition,
    ArrayRemove,
    PgBackendPid,
    TriggerDepth,
    RowSecurityActive,
    /// pg_get_triggerdef(oid[, pretty])
    GetTriggerDef,
    /// pg_table_size and friends: page counts are not visible here
    /// record_image_eq() and the others: '=', 'n', '<', '>', 'l' and 'g'
    RecordImage(char),
    /// ctid, from the key of a row
    RowTid,
    /// float8_combine(), float8_regr_combine(), by the length of their state
    FloatCombine(usize),
    /// of the relation ('r'), its indexes ('i') or all ('a')
    RelationSize(char),
    /// pg_tablespace_location() or pg_tablespace_size()
    Tablespace { size: bool },
    GinCleanPendingList,
    SizePretty,
    QuoteIdent,
    QuoteLiteral,
    QuoteNullable,
    CurrentSetting,
    /// pg_settings_get_flags(text)
    SettingFlags,
    /// nameconcatoid(name, oid)
    NameConcatOid,
    /// pg_encoding_max_length(integer)
    EncodingMaxLength,
    /// pg_stat_get_*(), by prosrc without that prefix
    Statistic(&'static str),
    /// pg_stat_reset(), pg_stat_reset_single_table_counters(oid) ...
    ResetStatistics(&'static str),
    /// pg_stat_have_stats(text, oid, bigint)
    HaveStatistics,
    /// sequence.c
    NextVal,
    CurrVal,
    SetVal,
    LastVal,
    SetConfig,
    IsolationTestSessionIsBlocked,
    BlockingPids,
    SafeSnapshotBlockingPids,
    /// pg_advisory_lock() and its relatives
    AdvisoryLock { shared: bool, session: bool, wait: bool },
    AdvisoryUnlock { shared: bool },
    AdvisoryUnlockAll,
    /// pg_event_trigger_table_rewrite_oid() and _reason()
    Rewritten(&'static str),
    /// the functions of large objects (see large.rs)
    Large(&'static str),
    /// pg_notify(), pg_notification_queue_usage()
    Notify,
    QueueUsage,
    /// pg_cancel_backend(), pg_terminate_backend()
    SignalBackend { terminate: bool },
}

fn arr(d: &Datum) -> Option<&ArrayVal> {
    match d {
        Datum::Array(a) => Some(a),
        _ => None,
    }
}

pub fn call(f: CatFunc, args: Vec<Datum>, ty: &DataType, ctx: &ExecCtx) -> PgResult<Datum> {
    use CatFunc as F;
    let cat = ctx.catalog;
    let sess = ctx.session;
    // strict functions
    let strict = !matches!(f, F::QuoteNullable | F::FormatType | F::ArrayCat | F::ArrayAppend | F::ArrayPrepend | F::ArrayToString | F::PgBackendPid | F::SetConfig | F::ArrayRemove | F::ArrayPosition | F::EnumRange(_) | F::ResetStatistics("shared") | F::Notify | F::Statistics(_));
    if strict && args.iter().any(|a| a.is_null()) {
        return Ok(Datum::Null);
    }
    let oid_arg = |i: usize| args.get(i).and_then(|d| d.as_oid()).unwrap_or(0);
    let flag = |i: usize| args.get(i).and_then(|d| d.as_bool()).unwrap_or(false);
    if let F::Statistics(f) = f {
        return crate::stats_import::call(f, args, ctx);
    }
    if let F::Xact(f) = f {
        return xact(f, &args, ty, ctx);
    }
    Ok(match f {
        F::Xact(_) | F::Statistics(_) => Datum::Null,
        F::GetUserById => {
            let o = oid_arg(0);
            t(cat.sec.role(o).map_or_else(|| format!("unknown (OID={o})"), |r| r.name.clone()))
        }
        F::RelationIsUpdatable => i4(crate::rewrite::updatable_events(cat, sess, oid_arg(0), args.get(1) == Some(&Datum::Bool(true)), None) as i64),
        F::ColumnIsUpdatable => b(crate::rewrite::column_is_updatable(cat, sess, oid_arg(0), args[1].as_i64().unwrap_or(0), args.get(2) == Some(&Datum::Bool(true)))),
        F::TableIsVisible => {
            let o = oid_arg(0);
            names::enter(cat, sess);
            relation_key(cat, o).map_or(Datum::Null, |k| b(names::visible(&k)))
        }
        F::CollationVersion => {
            let Datum::Oid(oid) = args[0] else { return Ok(Datum::Null) };
            match crate::tsearch::objects::with_collation(oid, |c, _| c.actual_version()) {
                Some(v) => v.map_or(Datum::Null, Datum::Text),
                None => return pg_err!(code::UNDEFINED_OBJECT, "collation with OID {oid} does not exist"),
            }
        }
        // (all that there are, are there)
        F::ImportCollations => {
            if !cat.sec.is_superuser(sess.me.role) {
                return pg_err!(code::INSUFFICIENT_PRIVILEGE, "must be superuser to import system collations");
            }
            Datum::Int4(0)
        }
        F::TypeIsVisible => {
            names::enter(cat, sess);
            let ty = oid_arg(0);
            match crate::pgtype::key_of(ty) {
                Some(k) => b(crate::pgtype::visible(&k)),
                None if crate::pgcat::type_row(ty).is_some() || ty < crate::pgcat::FIRST_NORMAL_OID => b(true),
                None => Datum::Null,
            }
        }
        F::EnumRange(what) => {
            let ty = oid_arg(0);
            let e = crate::pgtype::get(ty);
            let labels = e.as_ref().map_or(&[][..], |e| e.enum_labels());
            let at = |d: Option<&Datum>| match d {
                Some(Datum::Enum(_, o)) => Some(*o),
                _ => None,
            };
            let (from, to) = if what == 'b' { (at(args.get(1)), at(args.get(2))) } else { (None, None) };
            match what {
                'f' | 'l' => match if what == 'f' { labels.first() } else { labels.last() } {
                    Some(l) => crate::pgtype::usable(ty, l)?,
                    None => pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "enum {} contains no values", format_type(ty, None))?,
                },
                _ => {
                    let within = labels.iter().filter(|l| from.is_none_or(|f| l.order >= f) && to.is_none_or(|t| l.order <= t));
                    ArrayVal::new(within.map(|l| crate::pgtype::usable(ty, l)).collect::<PgResult<_>>()?, &DataType::Enum(ty))
                }
            }
        }
        F::InputIsValid => match input_error(cat, sess, &args)? {
            Ok(_) => b(true),
            Err(_) => b(false),
        },
        F::MyTempSchema => o(cat.schemas.get(&sess.temp.schema).map_or(0, |s| s.oid)),
        F::IsOtherTempSchema => b(cat.schemas.iter().any(|(n, s)| s.oid == oid_arg(0) && names::is_temp(n) && *n != sess.temp.schema)),
        F::RecordOf(f) => {
            let desc = crate::sysfuncs::columns(f).unwrap_or_default().iter().map(|(n, t)| (n.to_string(), t.clone())).collect();
            crate::types::RecordVal::datum(crate::objectaddress::call(f, &*crate::large::shown_by(ctx, f == 3954, &args)?, sess, &args)?, std::sync::Arc::new(desc))
        }
        F::DescribeObject => crate::objectaddress::describe(&*crate::large::shown_to(ctx, oid_arg(0), oid_arg(1))?, sess, oid_arg(0), oid_arg(1), args[2].as_i64().unwrap_or(0) as i32).map_or(Datum::Null, t),
        F::TextSearch(f) => crate::tsearch::call(f, &args, ctx)?,
        F::OpObjectIsVisible { class } => {
            names::enter(cat, sess);
            crate::opclasscmds::visible(cat, class, oid_arg(0)).map_or(Datum::Null, b)
        }
        F::OperatorIsVisible => {
            names::enter(cat, sess);
            crate::operatorcmds::visible(oid_arg(0)).map_or(Datum::Null, b)
        }
        F::FunctionIsVisible => {
            names::enter(cat, sess);
            match cat.functions.get(&oid_arg(0)) {
                Some(f) => b(names::function_visible(&f.name, &f.input_types())),
                None => crate::pgcat::proc_row(oid_arg(0)).map_or(Datum::Null, |_| b(true)),
            }
        }
        F::FormatType => {
            if args[0].is_null() {
                return Ok(Datum::Null);
            }
            let typmod = args.get(1).and_then(|d| d.as_i64()).map(|v| v as i32);
            match oid_arg(0) {
                0 => t("-"),
                o => t(format_type(o, typmod)),
            }
        }
        F::GetExpr => {
            let txt = args[0].to_text().unwrap_or_default();
            if let Some(rel) = txt.strip_prefix("{PARTITIONBOUND :relid ").and_then(|r| r.strip_suffix('}')).and_then(|r| r.parse::<u32>().ok()) {
                let bound = cat.table_by_oid(rel).and_then(|t| Some((t.oid, cat.table_by_oid(*t.parents.first()?)?))).and_then(|(oid, p)| crate::partition::desc(cat, sess, p).ok()?.parts.iter().find(|x| x.0 == oid).map(|x| x.1.sql()));
                return Ok(bound.map_or(Datum::Null, Datum::Text));
            }
            if let Some((oid, check)) = txt.strip_prefix("{POLICY :oid ").and_then(|r| r.strip_suffix('}')).and_then(|r| r.split_once(" :check "))
                && let Ok(oid) = oid.parse::<u32>()
            {
                let pretty = args.get(2).and_then(|d| d.as_bool()).unwrap_or(false);
                return Ok(crate::policy::all(cat).find(|p| p.oid == oid).and_then(|p| p.text(cat, sess, check == "true", pretty)).map_or(Datum::Null, Datum::Text));
            }
            if let Some(oid) = txt.strip_prefix("{PUBLICATIONREL :oid ").and_then(|r| r.strip_suffix('}')).and_then(|r| r.parse::<u32>().ok()) {
                return Ok(crate::publication::member(cat, oid).and_then(|m| m.1.filter_text(cat, sess, flag(2))).map_or(Datum::Null, Datum::Text));
            }
            if let Some((rel, con)) = txt.strip_prefix("{CHECK :relid ").and_then(|r| r.strip_suffix('}')).and_then(|r| r.split_once(" :name "))
                && let Ok(rel) = rel.parse::<u32>()
            {
                let pretty = args.get(2).and_then(|d| d.as_bool()).unwrap_or(false);
                let sql = cat.table_by_oid(rel).and_then(|t| Some(check_expr_sql(t, &t.checks.iter().find(|c| c.name == con)?.expr, pretty)));
                return Ok(sql.map_or(Datum::Null, Datum::Text));
            }
            if let Some(rel) = txt.strip_prefix("{PARTITIONKEY :relid ").and_then(|r| r.strip_suffix('}')).and_then(|r| r.parse::<u32>().ok()) {
                let exprs = cat.table_by_oid(rel).and_then(|t| {
                    let keys = t.partition_by.as_ref()?.keys.iter().filter_map(|k| k.expr.as_ref());
                    Some(keys.map(|e| crate::partition::key_expr_sql(t, e, false).0).collect::<Vec<_>>().join(", "))
                });
                return Ok(exprs.map_or(Datum::Null, Datum::Text));
            }
            let index = |prefix: &str| txt.strip_prefix(prefix).and_then(|r| r.strip_suffix('}')).and_then(|r| r.parse::<u32>().ok()).map(|o| find_index(cat, o));
            if let Some(ix) = index("{INDEXEXPRS :indexrelid ") {
                let exprs = ix.map(|(t, ix)| ix.more.iter().flat_map(|m| &m.exprs).map(|e| crate::partition::key_expr_sql(t, e, flag(2)).0).collect::<Vec<_>>().join(", "));
                return Ok(exprs.map_or(Datum::Null, Datum::Text));
            }
            if let Some(ix) = index("{INDEXPRED :indexrelid ") {
                return Ok(ix.and_then(|(t, ix)| crate::indexing::pred_sql(t, ix.more.as_deref(), flag(2))).map_or(Datum::Null, Datum::Text));
            }
            match parse_adbin_ref(&txt) {
                Some((rel, att)) => match cat.tables.values().find(|tb| tb.oid == rel).filter(|tb| att >= 1 && att <= tb.columns.len()) {
                    Some(tb) => default_expr_in(tb, att, flag(2), true).map(t).unwrap_or(Datum::Null),
                    None => cat.views.values().find(|v| v.oid == rel).and_then(|v| view_default_expr(v, att, flag(2), true)).map(t).unwrap_or(Datum::Null),
                },
                None if flag(2) => t(strip_outer_parens(&txt)),
                None => t(txt),
            }
        }
        F::StatisticsDef | F::StatisticsColumns => crate::statext::by_oid(cat, oid_arg(0)).and_then(|s| s.definition(cat, matches!(f, F::StatisticsColumns))).map_or(Datum::Null, Datum::Text),
        F::StatisticsExpressions => crate::statext::by_oid(cat, oid_arg(0)).and_then(|s| s.expressions(cat)).map_or(Datum::Null, |v| ArrayVal::new(v.into_iter().map(Datum::Text).collect(), &DataType::Text)),
        F::StatisticsIsVisible => crate::statext::is_visible(cat, oid_arg(0)).map_or(Datum::Null, Datum::Bool),
        F::PartKeyDef => cat.table_by_oid(oid_arg(0)).and_then(|t| crate::partition::key_def(t, false, false)).map_or(Datum::Null, Datum::Text),
        F::PartConstraintDef => cat.table_by_oid(oid_arg(0)).and_then(|t| crate::partition::constraint_def(cat, sess, t)).map_or(Datum::Null, Datum::Text),
        F::PartitionRoot => match above(cat, oid_arg(0)) {
            Some(v) => Datum::Reg(*v.last().expect("itself at least"), RegName::Of(RegKind::Class)),
            None => Datum::Null,
        },
        F::SatisfiesHash => crate::partition::satisfies_hash(cat, sess, &args)?,
        F::GetIndexDef => {
            let col = args.get(1).and_then(|d| d.as_i64()).unwrap_or(0);
            match find_index(cat, oid_arg(0)) {
                None => Datum::Null,
                Some((tb, ix)) if col == 0 => t(index_def(tb, &ix, flag(2))),
                Some((tb, ix)) => t(crate::indexing::column_defs(tb, &ix.all(), ix.more.as_deref(), flag(2)).into_iter().nth(col as usize - 1).unwrap_or_default()),
            }
        }
        F::FunctionInfo(what) => {
            if args.iter().any(Datum::is_null) {
                return Ok(Datum::Null);
            }
            let n = args.get(1).and_then(|d| d.as_i64()).unwrap_or(0);
            crate::functions::describe(cat, sess, what, oid_arg(0), n)?.map_or(Datum::Null, t)
        }
        F::GetViewDef { by_name } => {
            let system;
            let v = if by_name {
                let n = args[0].to_text().unwrap_or_default();
                let n = names::find(cat, &names::enter(cat, sess), &names::from_text(&n)?);
                system = lookup(&n);
                match cat.rule(&n) {
                    _ if system.is_some() => None,
                    Some(v) => Some(v),
                    None if names::relation_there(cat, &n) => None,
                    None => return Err(cat.missing(&n)),
                }
            } else {
                system = by_oid(oid_arg(0));
                cat.rules().find(|v| v.oid == oid_arg(0))
            };
            // a wrap column argument means pretty printing
            let pretty = match args.get(1) {
                Some(Datum::Bool(p)) => *p,
                Some(Datum::Null) | None => false,
                Some(_) => true,
            };
            match v {
                Some(v) => t(crate::viewdef::viewdef(cat, sess, v, pretty)),
                None => system.and_then(|d| system_definition(cat, sess, d, pretty)).map_or(Datum::Null, t),
            }
        }
        F::GetRuleDef if system_rule(oid_arg(0)).is_some() => {
            let def = system_rule(oid_arg(0)).expect("just seen");
            let pretty = args.get(1).is_some_and(|d| *d == Datum::Bool(true));
            system_definition(cat, sess, def, pretty).map_or(Datum::Null, |body| t(format!("CREATE RULE \"_RETURN\" AS\n    ON SELECT TO {} DO INSTEAD {body}", if pretty { def.name.to_string() } else { format!("{}.{}", def.schema, def.name) })))
        }
        F::GetRuleDef => {
            let pretty = args.get(1).is_some_and(|d| *d == Datum::Bool(true));
            match cat.rules().find(|v| rule_oid(v.oid) == oid_arg(0)) {
                Some(v) => {
                    let rel = rel_name(&v.name, pretty);
                    let body = crate::viewdef::viewdef(cat, sess, v, pretty);
                    t(format!("CREATE RULE \"_RETURN\" AS\n    ON SELECT TO {rel} DO INSTEAD {body}"))
                }
                None => crate::rules::all(cat).find(|r| r.oid == oid_arg(0)).and_then(|r| crate::rules::definition(cat, sess, r, pretty)).map_or(Datum::Null, t),
            }
        }
        F::GetConstraintDef => match find_constraint(cat, oid_arg(0)) {
            Some((tb, ix)) => t(constraint_def(tb, &ix, args.get(1).is_some_and(|d| *d == Datum::Bool(true)))),
            None if let Some((tb, k)) = cat.tables.values().find_map(|tb| (0..tb.checks.len()).find(|k| check_oid(tb, *k) == oid_arg(0)).map(|k| (tb, k))) => {
                let pretty = args.get(1).is_some_and(|d| *d == Datum::Bool(true));
                t(check_def(tb, &tb.checks[k], pretty))
            }
            None if let Some((tb, k)) = cat.tables.values().find_map(|tb| (0..tb.fkeys.len()).find(|k| fkey_oid(tb, *k) == oid_arg(0)).map(|k| (tb, k))) => {
                t(fkey_def(tb, &tb.fkeys[k], true))
            }
            None if let Some((tb, k)) = cat.tables.values().find_map(|tb| {
                tb.columns.iter().enumerate().find(|(k, c)| c.not_null && not_null_oid(tb, k + 1) == oid_arg(0)).map(|(k, _)| (tb, k))
            }) =>
            {
                let c = &tb.columns[k];
                t(format!("NOT NULL {}{}{}", quote_ident(&c.name), if c.inh.no_inherit { " NO INHERIT" } else { "" }, if c.inh.not_valid { " NOT VALID" } else { "" }))
            }
            None => {
                let ty = cat.types.list().into_iter().filter_map(|t| t.domain()).find_map(|d| {
                    let c = d.checks.iter().find(|c| c.oid == oid_arg(0)).map(|c| domain_check_def(&d.base, c, args.get(1).is_some_and(|d| *d == Datum::Bool(true))));
                    c.or_else(|| d.not_null.as_ref().filter(|c| c.oid == oid_arg(0)).map(|_| "NOT NULL".to_string()))
                });
                match ty {
                    Some(s) => t(s),
                    None => Datum::Null,
                }
            }
        },
        F::GetSerialSequence => {
            let tname = args[0].to_text().unwrap_or_default();
            let tname = names::find(cat, &names::enter(cat, sess), &names::from_text(&tname)?);
            let cname = args[1].to_text().unwrap_or_default();
            let tb = cat.tables.get(&tname).ok_or_else(|| cat.missing(&tname))?;
            let c = tb
                .columns
                .iter()
                .find(|c| c.name == cname)
                .ok_or_else(|| PgError::new(code::UNDEFINED_COLUMN, format!("column \"{cname}\" of relation \"{tname}\" does not exist")))?;
            match &c.seq {
                Some(s) => t(names::full(&s.name)),
                None => Datum::Null,
            }
        }
        F::NextVal => {
            let s = crate::sequence::by_oid(cat, oid_arg(0))?;
            crate::sequence::allowed(cat, sess, s, crate::acl::USAGE | crate::acl::UPDATE)?;
            Datum::Int8(crate::sequence::nextval(sess, s)?)
        }
        F::CurrVal => {
            let s = crate::sequence::by_oid(cat, oid_arg(0))?;
            crate::sequence::allowed(cat, sess, s, crate::acl::USAGE | crate::acl::SELECT)?;
            Datum::Int8(crate::sequence::currval(sess, s)?)
        }
        F::SetVal => {
            let v = args[1].as_i64().unwrap_or(0);
            let called = args.get(2).map_or(true, |d| *d == Datum::Bool(true));
            let s = crate::sequence::by_oid(cat, oid_arg(0))?;
            crate::sequence::allowed(cat, sess, s, crate::acl::UPDATE)?;
            Datum::Int8(crate::sequence::setval(sess, s, v, called)?)
        }
        F::LastVal => Datum::Int8(crate::sequence::lastval(sess, cat)?),
        F::Description | F::AlwaysNull => Datum::Null,
        F::FdwValidator => crate::foreign::call_validator(&args)?,
        F::RelationIsPublishable => {
            let o = oid_arg(0);
            if cat.table_by_oid(o).is_none() && cat.views.values().all(|v| v.oid != o) && cat.sequences.values().all(|s| s.oid != o) && find_index(cat, o).is_none() && by_oid(o).is_none() {
                return Ok(Datum::Null);
            }
            b(crate::publication::publishable(cat, o))
        }
        F::HasPrivilege(a) => crate::aclcat::has_privilege(ctx, a, &args)?,
        F::HasRole(u, r) => crate::aclcat::has_role(cat, sess, (u, r), &args)?,
        F::MakeAclItem => crate::aclcat::make_item(&cat.sec, &args)?,
        F::AclContains => crate::aclcat::contains(&cat.sec, &args)?,
        F::AlwaysFalse => b(false),
        F::ExportSnapshot => match sess.txn_snapshot {
            Some((oxid, csn)) => t(format!("{csn:016X}-{oxid:X}")),
            None => return pg_err!(code::OBJECT_NOT_IN_PREREQUISITE_STATE, "cannot export a snapshot here"),
        },
        F::AclDefault => {
            crate::aclcat::default_list(&cat.sec, &args[0].to_text().unwrap_or_default(), oid_arg(1))?
        }
        F::ToReg(k) => {
            let s = args[0].to_text().unwrap_or_default();
            match reg_in(cat, sess, k, &s) {
                Ok(0) if s.trim() == "-" => Datum::Reg(0, RegName::Unknown),
                Ok(o) if reg_name(cat, sess, k, o).is_some() => Datum::Reg(o, RegName::Of(k)),
                _ => Datum::Null,
            }
        }
        F::CurrentSchemas => {
            // fetch_search_path(): pg_catalog first when implicit
            let path = names::enter(cat, sess);
            let mut v: Vec<Datum> = path.schemas.iter().map(t).collect();
            if flag(0) || path.explicit_system {
                v.insert(path.system, t("pg_catalog"));
            }
            if flag(0) && path.temp_there && !path.temp_listed {
                v.insert(0, t(&path.temp));
            }
            ArrayVal::new(v, &DataType::Name)
        }
        F::ArrayToString => {
            if args[0].is_null() || args[1].is_null() {
                return Ok(Datum::Null);
            }
            let a = arr(&args[0]).unwrap();
            let sep = args[1].to_text().unwrap_or_default();
            let null_str = args.get(2).and_then(|d| d.to_text());
            let parts: Vec<String> = a.items.iter().filter_map(|d| d.to_text().or_else(|| null_str.clone())).collect();
            t(parts.join(&sep))
        }
        F::ArrayUpper | F::ArrayLower | F::ArrayLength => {
            let a = arr(&args[0]).unwrap();
            let dim = args[1].as_i64().unwrap_or(0);
            let dims = a.dimensions();
            let Some(d) = usize::try_from(dim - 1).ok().and_then(|k| dims.get(k)) else { return Ok(Datum::Null) };
            i4(match f {
                F::ArrayUpper => d.1 as i64 + d.0 as i64 - 1,
                F::ArrayLower => d.1 as i64,
                _ => d.0 as i64,
            })
        }
        F::Cardinality => i4(arr(&args[0]).unwrap().items.len() as i64),
        F::ArrayCat => return crate::adt::arrays::cat(&args[0], &args[1]),
        F::ArrayAppend | F::ArrayPrepend => {
            let elem = ty.elem_type().unwrap_or(DataType::Text).oid();
            let front = f == F::ArrayPrepend;
            return crate::adt::arrays::add(&args[front as usize], &args[!front as usize], elem, front);
        }
        F::ArrayPosition => {
            let Some(a) = arr(&args[0]) else { return Ok(Datum::Null) };
            if a.ndim() > 1 {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "searching for elements in multidimensional arrays is not supported");
            }
            match a.items.iter().position(|d| d.is_null() == args[1].is_null() && (d.is_null() || crate::types::compare_datums(d, &args[1]) == std::cmp::Ordering::Equal)) {
                Some(i) => i4(i as i64 + a.lower as i64),
                None => Datum::Null,
            }
        }
        F::ArrayRemove => {
            // array_remove(): not strict; NULL elements match a NULL
            let Some(a) = arr(&args[0]) else { return Ok(Datum::Null) };
            if a.ndim() > 1 {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "removing elements from multidimensional arrays is not supported");
            }
            let items: Vec<Datum> = a
                .items
                .iter()
                .filter(|d| match (d.is_null(), args[1].is_null()) {
                    (true, true) => false,
                    (false, false) => crate::types::compare_datums(d, &args[1]) != std::cmp::Ordering::Equal,
                    _ => true,
                })
                .cloned()
                .collect();
            crate::adt::misc::with_items(a, items, a.lower)
        }
        F::RowSecurityActive => {
            let table = match &args[0] {
                Datum::Text(s) => {
                    datum_in(cat, sess, s, &DataType::Reg(crate::types::RegKind::Class))?.as_oid().and_then(|rel| cat.table_by_oid(rel))
                }
                d => d.as_oid().and_then(|rel| cat.table_by_oid(rel)),
            };
            b(table.is_some_and(|t| crate::policy::active(cat, sess, t)))
        }
        F::TriggerDepth => i4(crate::trigger::depth() as i64),
        F::GetTriggerDef => {
            let oid = oid_arg(0);
            let pretty = args.get(1) == Some(&Datum::Bool(true));
            cat.triggers.values().flat_map(|l| l.iter()).find(|g| g.oid == oid).and_then(|g| g.definition(cat, sess, pretty)).map_or(Datum::Null, Datum::Text)
        }
        F::PgBackendPid => i4(if sess.pid != 0 { sess.pid as i64 } else { crate::platform::pid() as i64 }),
        // guc.c: set_config_by_name(). The new value is visible from the next
        // statement on, and is_local is not honored (nor is SET LOCAL yet)
        F::SetConfig => {
            let Some(name) = args[0].to_text() else {
                return pg_err!("22004", "SET requires parameter name");
            };
            let mut value = args[1].to_text().unwrap_or_else(|| "default".into());
            crate::guc_names::check_permission(&name, &cat.sec, sess.me.role)?;
            if crate::roles::is_identity(&name) {
                value = crate::roles::check_identity(cat, sess, &name, &value)?;
            } else if value != "default" && !name.eq_ignore_ascii_case("search_path") && !name.to_lowercase().starts_with("transaction_") {
                value = crate::engine::check_setting(&name.to_lowercase(), &value)?;
            }
            if name == "client_encoding" {
                crate::encoding::set_client(crate::encoding::number(&value));
            }
            sess.set_config.lock().unwrap_or_else(|e| e.into_inner()).push((name, value.clone(), args.get(2) == Some(&Datum::Bool(true))));
            t(value)
        }
        // waitfuncs.c: is the first session waiting for one of the others?
        F::IsolationTestSessionIsBlocked => {
            let pid = args[0].as_i64().unwrap_or(0) as i32;
            let blockers = ctx.rows.blocking_pids(pid);
            b(!ctx.rows.safe_snapshot_blockers(pid).is_empty() || arr(&args[1]).is_some_and(|a| a.items.iter().any(|d| blockers.iter().any(|p| d.as_i64() == Some(*p as i64)))))
        }
        F::SafeSnapshotBlockingPids => ArrayVal::new(ctx.rows.safe_snapshot_blockers(args[0].as_i64().unwrap_or(0) as i32).into_iter().map(|p| i4(p as i64)).collect(), &DataType::Int4),
        F::BlockingPids => ArrayVal::new(ctx.rows.blocking_pids(args[0].as_i64().unwrap_or(0) as i32).into_iter().map(|p| i4(p as i64)).collect(), &DataType::Int4),
        // lockfuncs.c
        F::AdvisoryLock { .. } | F::AdvisoryUnlock { .. } | F::AdvisoryUnlockAll => {
            let Some((storage, txn)) = ctx.rows.transaction() else {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "advisory locks cannot be used here");
            };
            let int = |i: usize| args.get(i).and_then(|a| a.as_i64()).unwrap_or(0);
            let target = match args.len() {
                // SET_LOCKTAG_INT64, SET_LOCKTAG_INT32
                1 => crate::storage::LockTarget::Advisory((int(0) as u64 >> 32) as u32, int(0) as u32, 1),
                _ => crate::storage::LockTarget::Advisory(int(0) as u32, int(1) as u32, 2),
            };
            match f {
                F::AdvisoryLock { shared, session, wait } => {
                    let got = storage.lock_advisory(txn, target, shared, session, wait)?;
                    match ty {
                        _ if !wait => b(got),
                        // (void is 0 to a function that is said to return a number)
                        DataType::Int4 => Datum::Int4(0),
                        DataType::Int8 => Datum::Int8(0),
                        _ => t(""),
                    }
                }
                F::AdvisoryUnlock { shared } => {
                    let done = storage.unlock_advisory(txn, target, shared);
                    if !done {
                        let mode = if shared { "ShareLock" } else { "ExclusiveLock" };
                        sess.calls.notices.lock().unwrap_or_else(|e| e.into_inner()).push(("WARNING", format!("you don't own a lock of type {mode}")));
                    }
                    b(done)
                }
                _ => {
                    storage.unlock_all(txn);
                    t("")
                }
            }
        }
        // async.c
        F::Large(f) => crate::large::call(f, &args, ctx)?,
        F::Rewritten(f) => crate::event_trigger::rewritten(f)?,
        F::Notify => {
            let Some((storage, txn)) = ctx.rows.transaction() else {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "pg_notify() cannot be used here");
            };
            let text = |i: usize| args[i].to_text().unwrap_or_default();
            storage.notes(txn, |p| p.notify(&text(0), &text(1)))?;
            t("")
        }
        F::QueueUsage => Datum::Float8(ctx.rows.transaction().map_or(0.0, |(s, _)| s.notifications.usage())),
        // signalfuncs.c
        F::SignalBackend { terminate } => {
            let warn = |m: String| sess.calls.notices.lock().unwrap_or_else(|e| e.into_inner()).push(("WARNING", m));
            let int = |i: usize| args.get(i).and_then(|a| a.as_i64()).unwrap_or(0);
            let (pid, timeout) = (int(0) as i32, int(1));
            if timeout < 0 {
                return pg_err!("22003", "\"timeout\" must not be negative");
            }
            let Some((i, role)) = crate::interrupt::backend(pid) else {
                warn(format!("PID {pid} is not a PostgreSQL backend process"));
                return Ok(b(false));
            };
            // SIGNAL_BACKEND_NOAUTOVAC
            if role == 0 && !crate::interrupt::is_worker(pid) {
                crate::aclcat::may_signal(cat, sess, crate::acl::BOOTSTRAP, terminate)?;
            } else if role == 0 && !crate::autovacuum::may_signal(cat, sess.me.role) {
                let (what, verb) = if terminate { ("terminate process", "terminate") } else { ("cancel query", "cancel") };
                return Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to {what}")).with_detail(format!("Only roles with privileges of the \"pg_signal_autovacuum_worker\" role may {verb} autovacuum workers.")));
            }
            if role != 0 {
                crate::aclcat::may_signal(cat, sess, role, terminate)?;
            }
            if !terminate {
                i.cancel();
            } else {
                i.terminate();
            }
            // it may be this session
            crate::interrupt::check_for_interrupts()?;
            let end = std::time::Instant::now() + std::time::Duration::from_millis(timeout as u64);
            // pg_wait_until_termination()
            while timeout > 0 && crate::interrupt::backend(pid).is_some() {
                if std::time::Instant::now() >= end {
                    warn(format!("backend with PID {pid} did not terminate within {timeout} millisecond{}", if timeout == 1 { "" } else { "s" }));
                    return Ok(b(false));
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
                crate::interrupt::check_for_interrupts()?;
            }
            b(true)
        }
        F::RowTid => row_tid(&args[0])?,
        F::FloatCombine(n) => crate::node_agg::float_combine(&args[0], &args[1], n)?,
        F::RecordImage(op) => match (&args[0], &args[1]) {
            (Datum::Record(a), Datum::Record(c)) => {
                let o = crate::adt::rowtypes::image_compare(a, c, matches!(op, '=' | 'n'))?;
                b(match op {
                    '=' => o.is_eq(),
                    'n' => o.is_ne(),
                    '<' => o.is_lt(),
                    '>' => o.is_gt(),
                    'l' => o.is_le(),
                    _ => o.is_ge(),
                })
            }
            _ => Datum::Null,
        },
        F::Tablespace { size } => {
            if args[0].is_null() {
                return Ok(Datum::Null);
            }
            let oid = match &args[0] {
                Datum::Text(n) => crate::tablespace::named(cat, n)?,
                _ => oid_arg(0),
            };
            match size {
                true => crate::tablespace::size(cat, sess, sess.seq.as_ref().map(|s| &*s.db.storage), oid)?,
                false => Datum::Text(crate::tablespace::location(cat, oid)?),
            }
        }
        F::RelationSize(which) => {
            let fork = args.get(1).map_or("main".to_string(), |d| d.to_text().unwrap_or_default());
            if args.iter().any(Datum::is_null) {
                return Ok(Datum::Null);
            }
            if !matches!(fork.as_str(), "main" | "fsm" | "vm" | "init") {
                // forkname_to_number()
                return Err(PgError::new("22023", "invalid fork name").with_hint("Valid fork names are \"main\", \"fsm\", \"vm\", and \"init\"."));
            }
            let (table, indexes) = (which != 'i', which == 'i' || which == 'a');
            crate::statistics::relation_size(cat, oid_arg(0), table && fork == "main", indexes).map_or(Datum::Null, Datum::Int8)
        }
        // (there is no such list: entries go to their place at once)
        F::GinCleanPendingList => {
            let oid = oid_arg(0);
            let Some((t, i)) = index_by_oid(cat, oid) else {
                return Err(match cat.table_by_oid(oid) {
                    Some(t) => PgError::new("42809", format!("\"{}\" is not an index", crate::names::bare(&t.name))),
                    None => PgError::new("XX000", format!("could not open relation with OID {oid}")),
                });
            };
            let (name, method) = (names::bare(&i.name), i.method());
            if method != crate::opclasscmds::GIN {
                return Err(PgError::new("42809", format!("\"{name}\" is not a GIN index")));
            }
            if !cat.sec.owns(sess.me.role, crate::acl::CLASS_REL, t.oid) {
                return Err(PgError::new("42501", format!("must be owner of index {name}")));
            }
            Datum::Int8(0)
        }
        F::Brin(what) => {
            let blk = if what == "new" { u32::MAX as i64 } else { args[1].as_i64().unwrap_or(0) };
            let most = if what == "desummarize" { u32::MAX as i64 - 1 } else { u32::MAX as i64 };
            if !(0..=most).contains(&blk) {
                return pg_err!(code::NUMERIC_VALUE_OUT_OF_RANGE, "block number out of range: {blk}");
            }
            let oid = oid_arg(0);
            let Some((tb, i)) = index_by_oid(cat, oid) else {
                return match cat.table_by_oid(oid) {
                    Some(tb) => Err(PgError::new("42809", format!("\"{}\" is not an index", names::bare(&tb.name)))),
                    None => Err(PgError::new("XX000", format!("could not open relation with OID {oid}"))),
                };
            };
            if i.method() != crate::brin::BRIN || tb.partitioned() {
                return Err(PgError::new("42809", format!("\"{}\" is not a BRIN index", names::bare(&i.name))));
            }
            if !cat.sec.owns(sess.me.role, crate::acl::CLASS_REL, tb.oid) {
                return Err(PgError::new("42501", format!("must be owner of index {}", names::bare(&i.name))));
            }
            let Some(i) = tb.indexes.iter().find(|x| x.oid == oid) else { return pg_err!(code::INTERNAL_ERROR, "could not open relation with OID {oid}") };
            let Some((storage, txn)) = ctx.rows.transaction() else { return pg_err!(code::FEATURE_NOT_SUPPORTED, "BRIN control functions are not possible here") };
            let per = crate::brin::pages_per_range(i.more.as_deref()) as i64;
            let only = (blk < u32::MAX as i64).then_some((blk / per) as usize);
            if what == "desummarize" {
                storage.lock_table(txn, tb.oid, crate::storage::LockMode::ShareUpdateExclusive)?;
                let types = cat.index_rules.get(cat, tb, i)?.types.clone();
                crate::brin::desummarize(storage, txn, i, &types, only.unwrap_or(0))?;
                return Ok(t(""));
            }
            storage.lock_table(txn, tb.oid, crate::storage::LockMode::Share)?;
            Datum::Int4(crate::engine::summarize_index(storage, txn, (cat, sess), tb, i, only, true)?)
        }
        F::SettingFlags => crate::guc::flags(&args[0].to_text().unwrap_or_default()),
        F::NameConcatOid => {
            let (name, tail) = (args[0].to_text().unwrap_or_default(), format!("_{}", oid_arg(1)));
            let mut end = name.len().min(63 - tail.len());
            while !name.is_char_boundary(end) {
                end -= 1;
            }
            t(format!("{}{tail}", &name[..end]))
        }
        // (UTF8, the only encoding here)
        F::EncodingMaxLength => match args[0].as_i64() {
            Some(6) => i4(4),
            Some(0) => i4(1),
            _ => Datum::Null,
        },
        F::Statistic(what) => crate::sysfuncs::statistic_value(what, &args, ctx)?,
        F::HaveStatistics => b(crate::sysfuncs::have_statistics(ctx, &args)?),
        F::ResetStatistics(what) => {
            if let Some(s) = sess.seq.as_ref().map(|s| &s.db.stats) {
                match what {
                    "" => s.reset(),
                    "table" => s.reset_relation(oid_arg(0)),
                    "function" => s.reset_function(oid_arg(0)),
                    "subscription" if args[0].is_null() => s.reset_subscriptions(None, sess.seq.as_ref().map_or(0, |x| x.db.storage.alloc_oid())),
                    "subscription" if oid_arg(0) == 0 => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid subscription OID 0"),
                    "subscription" => s.reset_subscriptions(Some(oid_arg(0)), 0),
                    "shared" => crate::sysfuncs::reset_shared(sess, args[0].to_text())?,
                    "slru" => crate::sysfuncs::reset_shared(sess, Some("slru".into()))?,
                    _ => {}
                }
            }
            t("")
        }
        F::CurrentSetting => {
            let name = args[0].to_text().unwrap_or_default();
            if let Some(g) = crate::guc::find(&name) {
                crate::guc::examine(g, &cat.sec, sess.me.role)?;
            }
            match sess.setting(&name) {
                Some(v) => t(v),
                None if flag(1) => Datum::Null,
                None => return pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\""),
            }
        }
        F::QuoteIdent => t(quote_ident(&args[0].to_text().unwrap_or_default())),
        F::QuoteLiteral => t(quote_literal_e(&args[0].to_text().unwrap_or_default())),
        F::QuoteNullable => match args[0].to_text() {
            None => t("NULL"),
            Some(v) => t(quote_literal_e(&v)),
        },
        F::SizePretty => {
            let v = match &args[0] {
                d @ Datum::Numeric(_) => d.to_text().and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0) as i64,
                d => d.as_i64().unwrap_or(0),
            };
            // pg_size_pretty: switch units when the value reaches 10240 of the current one
            let mut size = v as f64;
            let mut unit = 0;
            let units = ["bytes", "kB", "MB", "GB", "TB", "PB"];
            while size.abs() >= 10240.0 && unit < units.len() - 1 {
                size /= 1024.0;
                unit += 1;
            }
            t(format!("{} {}", if unit == 0 { v } else { size.round() as i64 }, units[unit]))
        }
    })
}

// ----------------------------------------------------------------------
// Set-returning functions in FROM
// ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Srf {
    /// a user's function: the only argument is the call
    User,
    GenerateSeries,
    GenerateSeriesTs,
    Unnest,
    /// of an array of rows with that many columns, spread out (FROM)
    UnnestRows(usize),
    GenerateSubscripts,
    /// pg_partition_ancestors(regclass), pg_partition_tree(regclass)
    PgPartitionAncestors,
    PgPartitionTree,
    /// string_to_table() (varlena.c text_to_table): not strict
    TextToTable,
    /// regexp_matches()
    RegexpMatches,
    /// regexp_split_to_table()
    RegexpSplitToTable,
    /// pg_get_sequence_data(regclass): (last_value, is_called)
    PgGetSequenceData,
    /// pg_options_to_table(text[]): (option_name, option_value)
    PgOptionsToTable,
    /// aclexplode(aclitem[])
    AclExplode,
    /// pg_input_error_info(text, type)
    InputErrorInfo,
    /// range_minus_multi(), multirange_minus_multi()
    RangeMinusMulti,
    /// json_array_elements(), jsonb_each(), json_to_record(), ...
    Json(crate::adt::json::JsonSrf),
    /// a function that says something about the server (sysfuncs.rs), by its
    /// pg_proc oid
    System(u32),
    /// a function that returns one value, in FROM, by its pg_proc oid: the
    /// only argument is the call
    Scalar(u32),
    /// several functions side by side, ROWS FROM(...): the arguments are,
    /// for each, the number of its columns and the call (SrfCall or UserFn)
    RowsFrom,
}

impl Srf {
    /// The name EXPLAIN shows
    pub fn name(self) -> String {
        match self {
            Srf::Json(j) => j.name(),
            Srf::System(o) => crate::sysfuncs::proc(o).name.into(),
            Srf::Scalar(o) => crate::pgcat::proc_row(o).map_or(String::new(), |p| p.name.into()),
            Srf::GenerateSeries | Srf::GenerateSeriesTs => "generate_series".into(),
            // the variants are named after their functions
            other => {
                let mut s = String::new();
                for c in format!("{other:?}").chars() {
                    if c.is_ascii_uppercase() && !s.is_empty() {
                        s.push('_');
                    }
                    s.push(c.to_ascii_lowercase());
                }
                match s.as_str() {
                    "text_to_table" => "string_to_table".into(),
                    _ => s,
                }
            }
        }
    }

    /// Does each result row spread into columns?
    pub fn returns_record(self) -> bool {
        use crate::adt::json::JsonSrf as J;
        matches!(self, Srf::System(o) if crate::sysfuncs::columns(o).is_some())
            || matches!(self, Srf::PgGetSequenceData | Srf::PgOptionsToTable | Srf::PgPartitionTree | Srf::AclExplode | Srf::InputErrorInfo | Srf::Json(J::Each { .. } | J::Record { .. }))
    }
}

/// srf_columns() as a record description
pub fn srf_desc(f: Srf) -> crate::types::RowDesc {
    Arc::new(srf_columns(f).unwrap_or_default().into_iter().map(|(n, t)| (n.to_string(), t)).collect())
}

/// The output columns of a function returning a record (its OUT
/// parameters); None for the one-column functions
pub fn srf_columns(f: Srf) -> Option<Vec<(&'static str, DataType)>> {
    match f {
        Srf::System(o) => crate::sysfuncs::columns(o).map(<[_]>::to_vec),
        Srf::PgGetSequenceData => Some(vec![("last_value", DataType::Int8), ("is_called", DataType::Bool)]),
        Srf::InputErrorInfo => Some(["message", "detail", "hint", "sql_error_code"].map(|n| (n, DataType::Text)).to_vec()),
        Srf::AclExplode => Some(vec![("grantor", DataType::Oid), ("grantee", DataType::Oid), ("privilege_type", DataType::Text), ("is_grantable", DataType::Bool)]),
        Srf::PgPartitionTree => Some(vec![("relid", DataType::Reg(RegKind::Class)), ("parentrelid", DataType::Reg(RegKind::Class)), ("isleaf", DataType::Bool), ("level", DataType::Int4)]),
        Srf::PgOptionsToTable => Some(vec![("option_name", DataType::Text), ("option_value", DataType::Text)]),
        _ => None,
    }
}

/// An index of a table, by its oid
fn index_by_oid(cat: &Catalog, oid: u32) -> Option<(&Table, crate::inherit::AnIndex)> {
    cat.tables.values().find_map(|t| Some((t, crate::inherit::indexes(t).into_iter().find(|i| i.oid == oid)?)))
}

/// The column of the system with a negative attribute number
pub fn system_column_by_number(n: i64) -> Option<&'static str> {
    usize::try_from(-1 - n).ok().and_then(|i| crate::acl::SYSTEM_COLUMNS.get(i)).copied()
}

pub fn is_index(cat: &Catalog, oid: u32) -> bool {
    index_by_oid(cat, oid).is_some()
}

/// pg_get_viewdef() of a view of the system's
fn system_definition(cat: &Catalog, sess: &SessionInfo, def: &'static RelDef, pretty: bool) -> Option<String> {
    let v = crate::analyze::system_view(cat, def).ok()??;
    let _path = names::keep();
    names::enter_system(def.schema);
    Some(crate::viewdef::viewdef(cat, sess, &v, pretty))
}

fn system_rule(oid: u32) -> Option<&'static RelDef> {
    rels().iter().copied().find(|d| d.kind == 'v' && rule_oid(d.oid) == oid)
}

fn is_partitioned(cat: &Catalog, oid: u32) -> bool {
    cat.table_by_oid(oid).or_else(|| index_by_oid(cat, oid).map(|i| i.0)).is_some_and(Table::partitioned)
}

/// The partitions of a partitioned table or index
fn partitions_of(cat: &Catalog, oid: u32) -> Vec<u32> {
    if let Some(t) = cat.table_by_oid(oid) {
        return cat.children_of(t.oid).filter(|c| c.bound.is_some()).map(|c| c.oid).collect();
    }
    let mut v: Vec<u32> = match index_by_oid(cat, oid) {
        Some((t, _)) => cat.children_of(t.oid).flat_map(crate::inherit::indexes).filter(|i| i.parent == oid).map(|i| i.oid).collect(),
        None => vec![],
    };
    v.sort();
    v
}

/// A partitioned table or index, or a partition, and those above it. None:
/// something else
fn above(cat: &Catalog, oid: u32) -> Option<Vec<u32>> {
    if let Some(t) = cat.table_by_oid(oid) {
        return (t.partitioned() || t.bound.is_some()).then(|| std::iter::once(oid).chain(cat.ancestors(t).iter().map(|a| a.oid)).collect());
    }
    let (t, i) = index_by_oid(cat, oid)?;
    if !t.partitioned() && i.parent == 0 {
        return None;
    }
    let mut v = vec![oid];
    let mut parent = i.parent;
    while parent != 0 {
        v.push(parent);
        parent = index_by_oid(cat, parent).map_or(0, |x| x.1.parent);
    }
    Some(v)
}

/// Rows of a set-returning function (one column, plus ordinality).
/// generate_series(): its values one by one, until `emit` wants no more
pub fn series(f: Srf, args: &[Datum], ty: &DataType, emit: &mut dyn FnMut(Datum) -> PgResult<bool>) -> PgResult<()> {
    if args.iter().any(|a| a.is_null()) {
        return Ok(());
    }
    match f {
        Srf::GenerateSeries => {
            if let DataType::Numeric(_) = ty {
                let start = args[0].as_numeric().unwrap();
                let stop = args[1].as_numeric().unwrap();
                // generate_series_step_numeric() rejects special values
                let special = |what: &str, d: &crate::numeric::Numeric| -> PgResult<()> {
                    if d.is_nan() {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "{what} cannot be NaN");
                    }
                    if !d.is_finite() {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "{what} cannot be infinity");
                    }
                    Ok(())
                };
                special("start value", &start)?;
                special("stop value", &stop)?;
                let step = args.get(2).and_then(|d| d.as_numeric()).unwrap_or_else(|| crate::numeric::Numeric::from_i64(1));
                special("step size", &step)?;
                if step.is_zero() {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "step size cannot equal zero");
                }
                let up = step.cmp(&crate::numeric::Numeric::from_i64(0)) == std::cmp::Ordering::Greater;
                let mut cur = start;
                while if up { cur.cmp(&stop) != std::cmp::Ordering::Greater } else { cur.cmp(&stop) != std::cmp::Ordering::Less } {
                    crate::interrupt::check_for_interrupts()?;
                    if !emit(Datum::Numeric(cur.clone()))? {
                        break;
                    }
                    cur = cur.add(&step)?;
                }
                return Ok(());
            }
            let start = args[0].as_i64().unwrap();
            let stop = args[1].as_i64().unwrap();
            let step = args.get(2).and_then(|d| d.as_i64()).unwrap_or(1);
            if step == 0 {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "step size cannot equal zero");
            }
            let mut cur = start;
            while if step > 0 { cur <= stop } else { cur >= stop } {
                crate::interrupt::check_for_interrupts()?;
                let more = emit(match ty {
                    DataType::Int8 => Datum::Int8(cur),
                    _ => Datum::Int4(cur as i32),
                })?;
                if !more {
                    break;
                }
                match cur.checked_add(step) {
                    Some(n) => cur = n,
                    None => break,
                }
            }
        }
        Srf::GenerateSeriesTs => {
            let Datum::Interval(step) = &args[2] else { return Ok(()) };
            let zero = crate::datetime::Interval { months: 0, days: 0, micros: 0 };
            let dir = step.cmp_span(&zero);
            if dir == std::cmp::Ordering::Equal {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "step size cannot equal zero");
            }
            if !step.is_finite() {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "step size cannot be infinite");
            }
            let get = |d: &Datum| match d {
                Datum::Timestamp(v) | Datum::TimestampTz(v) => *v,
                _ => 0,
            };
            let tz = matches!(ty, DataType::TimestampTz(_));
            let (mut cur, stop) = (get(&args[0]), get(&args[1]));
            while if dir == std::cmp::Ordering::Greater { cur <= stop } else { cur >= stop } {
                crate::interrupt::check_for_interrupts()?;
                if !emit(if tz { Datum::TimestampTz(cur) } else { Datum::Timestamp(cur) })? {
                    break;
                }
                cur = if tz { crate::datetime::timestamptz_add(cur, step)? } else { crate::datetime::timestamp_add(cur, step)? };
            }
        }
        _ => unreachable!("not a series"),
    }
    Ok(())
}

pub fn srf_rows(f: Srf, args: &[Datum], ty: &DataType, ctx: &ExecCtx) -> PgResult<Vec<Datum>> {
    if let Srf::Json(j) = f {
        return crate::adt::json::srf_rows(j, args, ctx);
    }
    if let Srf::Scalar(_) = f {
        return Ok(args.to_vec());
    }
    if let Srf::System(o) = f {
        let rows = crate::sysfuncs::rows(o, args, ctx)?;
        let record = crate::sysfuncs::columns(o).is_some();
        return Ok(rows.into_iter().map(|mut r| if record { crate::sysfuncs::record(o, r) } else { r.pop().unwrap_or(Datum::Null) }).collect());
    }
    if f == Srf::TextToTable {
        return Ok(crate::adt::varlena::text_to_array(args).unwrap_or_default());
    }
    if args.iter().any(|a| a.is_null()) {
        return Ok(vec![]);
    }
    let mut out = Vec::new();
    match f {
        Srf::PgGetSequenceData | Srf::Json(_) | Srf::User | Srf::System(_) | Srf::Scalar(_) | Srf::RowsFrom => unreachable!("evaluated by the executor"),
        Srf::InputErrorInfo => {
            let e = input_error(ctx.catalog, ctx.session, args)?.err();
            let text = |s: Option<String>| s.map_or(Datum::Null, Datum::Text);
            let vals = match e {
                Some(e) => vec![text(Some(e.message)), text(e.detail), text(e.hint), text(Some(e.sqlstate.to_string()))],
                None => vec![Datum::Null; 4],
            };
            out.push(crate::types::RecordVal::datum(vals, srf_desc(f)));
        }
        Srf::AclExplode => {
            for v in crate::aclcat::explode(&ctx.catalog.sec, &args[0])? {
                out.push(crate::types::RecordVal::datum(v, srf_desc(f)));
            }
        }
        Srf::PgOptionsToTable => {
            if let Datum::Array(a) = &args[0] {
                for d in &a.items {
                    let s = d.to_text().unwrap_or_default();
                    let (k, v) = match s.split_once('=') {
                        Some((k, v)) => (Datum::Text(k.into()), Datum::Text(v.into())),
                        None => (Datum::Text(s.as_str().into()), Datum::Null),
                    };
                    out.push(crate::types::RecordVal::datum(vec![k, v], srf_desc(f)));
                }
            }
        }
        Srf::GenerateSeries | Srf::GenerateSeriesTs => series(f, args, ty, &mut |d| {
            out.push(d);
            Ok(true)
        })?,
        Srf::TextToTable => unreachable!(),
        Srf::RangeMinusMulti => {
            return match (&args[0], &args[1]) {
                (Datum::Range(a), Datum::Range(b)) => crate::adt::rangetypes::minus_multi(a, b),
                (a, b) => crate::adt::rangetypes::multirange_minus_multi(a, b),
            };
        }
        Srf::RegexpMatches => {
            let t = |i: usize| args.get(i).and_then(|d| d.to_text());
            out = crate::adt::regexp::regexp_matches(&t(0).unwrap_or_default(), &t(1).unwrap_or_default(), t(2).as_deref())?;
        }
        Srf::RegexpSplitToTable => {
            let t = |i: usize| args.get(i).and_then(|d| d.to_text());
            out = crate::adt::regexp::regexp_split(&t(0).unwrap_or_default(), &t(1).unwrap_or_default(), t(2).as_deref(), "regexp_split_to_table()")?;
        }
        Srf::Unnest if matches!(args[0], Datum::Multirange(_)) => {
            if let Datum::Multirange(m) = &args[0] {
                out = crate::adt::rangetypes::unnest(m);
            }
        }
        Srf::Unnest | Srf::UnnestRows(_) => out = arr(&args[0]).map(|a| a.items.clone()).unwrap_or_default(),
        Srf::PgPartitionAncestors | Srf::PgPartitionTree => {
            let cat = ctx.catalog;
            let oid = args[0].as_oid().unwrap_or(0);
            let reg = |o: u32| Datum::Reg(o, RegName::Of(RegKind::Class));
            let Some(up) = above(cat, oid) else { return Ok(out) };
            if f == Srf::PgPartitionAncestors {
                return Ok(up.into_iter().map(reg).collect());
            }
            let mut todo = vec![(oid, up.get(1).copied(), 0)];
            let mut k = 0;
            while k < todo.len() {
                let (o, parent, level) = todo[k];
                let below = partitions_of(cat, o);
                let leaf = !is_partitioned(cat, o);
                todo.extend(below.into_iter().map(|c| (c, Some(o), level + 1)));
                out.push(crate::types::RecordVal::datum(vec![reg(o), parent.map_or(Datum::Null, reg), b(leaf), i4(level)], srf_desc(f)));
                k += 1;
            }
        }
        Srf::GenerateSubscripts => {
            let a = arr(&args[0]).unwrap();
            let rev = args.get(2).and_then(|d| d.as_bool()).unwrap_or(false);
            let dims = a.dimensions();
            if let Some(d) = args[1].as_i64().and_then(|k| usize::try_from(k - 1).ok()).and_then(|k| dims.get(k)) {
                let mut v: Vec<Datum> = (d.1 as i64..d.1 as i64 + d.0 as i64).map(i4).collect();
                if rev {
                    v.reverse();
                }
                out = v;
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Column, Index, UniqueConstraint};

    fn sample() -> Catalog {
        let mut cat = Catalog::new();
        let tb = Table {
            tablespace: 0,
            name: "customers".into(),
            oid: 16390,
            columns: vec![
                Column { name: "id".into(), ty: DataType::Int4, collation: 0, not_null: true, default: None, generated: None, serial: true, identity: None, seq: Some(crate::catalog::OwnedSeq { name: "customers_id_seq".into(), oid: None, params: crate::catalog::SeqParams::ascending(DataType::Int4), comment: None }), not_null_name: None, inh: Default::default(), large: Default::default(), tuning: Default::default() },
                Column { name: "email".into(), ty: DataType::Varchar(Some(100)), collation: 0, not_null: true, default: None, generated: None, serial: false, identity: None, seq: None, not_null_name: None, inh: Default::default(), large: Default::default(), tuning: Default::default() },
                Column { name: "score".into(), ty: DataType::Numeric(Some((8, 2))), collation: 0, not_null: false, default: Some(ast::Expr::Literal(ast::Literal::Integer("0".into()), ast::Loc::NONE)), generated: None, serial: false, identity: None, seq: None, not_null_name: None, inh: Default::default(), large: Default::default(), tuning: Default::default() },
            ],
            unique: vec![
                UniqueConstraint { name: "customers_pkey".into(), columns: vec![0], primary: true, parent: 0, ..Default::default() },
                UniqueConstraint { name: "customers_email_key".into(), columns: vec![1], primary: false, parent: 0, ..Default::default() },
            ],
            indexes: vec![Index { name: "customers_email_key".into(), oid: 16391, columns: vec![1], unique: true, constraint: true, parent: 0, valid: true, more: None }],
            checks: vec![],
            fkeys: vec![],
            comments: Default::default(),
            parents: vec![],
            of_type: 0,
            partition_by: None,
            bound: None,
            pk_invalid: false,
            options: vec![],
            replident: 'd',
            unlogged: false,
            foreign: None,
            matview: None,
        };
        cat.tables.insert(tb.name.clone(), tb);
        cat.add_owned_sequences();
        cat
    }

    #[test]
    fn every_relation_builds() {
        let cat = sample();
        let sess = SessionInfo { user: "postgres".into(), database: "postgres".into(), ..Default::default() };
        for d in all_relations() {
            let cols = columns(d);
            for r in rows(d, &cat, &sess) {
                assert_eq!(r.len(), cols.len(), "{}", d.name);
            }
        }
    }

    #[test]
    fn deparse_and_defs() {
        let cat = sample();
        let tb = &cat.tables["customers"];
        assert_eq!(default_expr(tb, 1, true).unwrap(), "nextval('customers_id_seq'::regclass)");
        assert_eq!(default_expr(tb, 3, true).unwrap(), "0");
        let idx = table_indexes(tb);
        assert_eq!(index_def(tb, &idx[1], false), "CREATE UNIQUE INDEX customers_email_key ON public.customers USING btree (email)");
        assert_eq!(constraint_def(tb, &idx[0], false), "PRIMARY KEY (id)");
        assert_eq!(format_type(1043, Some(104)), "character varying(100)");
        assert_eq!(format_type(1700, Some(typmod_of(&DataType::Numeric(Some((8, 2)))))), "numeric(8,2)");
        assert_eq!(format_type(1184, Some(-1)), "timestamp with time zone");
        assert_eq!(format_type(1007, Some(-1)), "integer[]");

    }

    #[test]
    fn reg_names() {
        let cat = sample();
        let sess = SessionInfo { user: "postgres".into(), database: "postgres".into(), ..Default::default() };
        assert_eq!(reg_in(&cat, &sess, RegKind::Class, "customers").unwrap(), 16390);
        assert_eq!(reg_in(&cat, &sess, RegKind::Class, "pg_class").unwrap(), 1259);
        assert_eq!(reg_in(&cat, &sess, RegKind::Type, "integer").unwrap(), 23);
        assert_eq!(reg_in(&cat, &sess, RegKind::Type, "int4").unwrap(), 23);
        assert_eq!(reg_in(&cat, &sess, RegKind::Type, "timestamp with time zone").unwrap(), 1184);
        assert_eq!(reg_in(&cat, &sess, RegKind::Type, "text[]").unwrap(), 1009);
        assert_eq!(reg_in(&cat, &sess, RegKind::Type, "_int4").unwrap(), 1007);
        assert_eq!(reg_in(&cat, &sess, RegKind::Type, "\"char\"").unwrap(), 18);
        assert!(reg_in(&cat, &sess, RegKind::Class, "nosuch").is_err());
        assert_eq!(reg_name(&cat, &sess, RegKind::Type, 1043).unwrap(), "character varying");
        let tables = lookup(&names::key("information_schema", "tables")).unwrap().oid;
        assert_eq!(reg_name(&cat, &sess, RegKind::Class, tables).unwrap(), "information_schema.tables");
    }
}

/// Where a row is, as PostgreSQL would say it: the keys of the rows of a
/// table without a primary key count from 1. Each page has as many rows as
/// one of PostgreSQL's has of a single integer
fn row_tid(key: &Datum) -> PgResult<Datum> {
    const ROWS: i64 = 226;
    let n = match key {
        Datum::Null => return Ok(Datum::Null),
        Datum::Record(r) if r.vals.len() == 1 => return row_tid(&r.vals[0]),
        Datum::Int2(v) => i64::from(*v),
        Datum::Int4(v) => i64::from(*v),
        Datum::Int8(v) if v.unsigned_abs() < 1 << 38 => *v,
        _ => return pg_err!(code::FEATURE_NOT_SUPPORTED, "this row has no ctid: it is found by its primary key"),
    };
    let n = (n - 1).rem_euclid(ROWS << 32);
    Ok(Datum::Basic(crate::adt::basic::Basic::Tid((n / ROWS) as u32, (n % ROWS) as u16 + 1)))
}
