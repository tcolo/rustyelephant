//! CREATE TABLE (LIKE table ...): transformTableLikeClause() and
//! expandTableLikeClause() of parser/parse_utilcmd.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{Kind, Need, SELECT};
use crate::analyze::{SessionInfo, errpos};
use crate::ast::*;
use crate::catalog::{Catalog, CommentTarget, Table, EXPR};
use crate::error::{PgError, PgResult, code};
use crate::names;
use crate::syscat::not_null_name;
use crate::types::DataType;

// TableLikeOption
pub const COMMENTS: u32 = 1;
pub const COMPRESSION: u32 = 2;
pub const CONSTRAINTS: u32 = 4;
pub const DEFAULTS: u32 = 8;
pub const GENERATED: u32 = 16;
pub const IDENTITY: u32 = 32;
pub const INDEXES: u32 = 64;
pub const STATISTICS: u32 = 128;
pub const STORAGE: u32 = 256;
pub const ALL: u32 = 0x7fff_ffff;

/// The statement with the columns and constraints of its LIKE clauses, and
/// the indexes and statistics objects to make for them
pub fn expand(cat: &Catalog, info: &SessionInfo, c: &CreateTableStmt) -> PgResult<(CreateTableStmt, Vec<CreateIndexStmt>, Vec<CreateStatsStmt>)> {
    let mut out = CreateTableStmt { likes: vec![], source: String::new(), ..c.clone() };
    let mut indexes = Vec::new();
    let mut statistics = Vec::new();
    let mut before = 0;
    for l in &c.likes {
        let has = |o: u32| l.options & o != 0;
        let columns: Vec<(String, DataType)>;
        let (oid, kind);
        let composite = cat.types.named(&l.table).and_then(|o| cat.types.get(o)).filter(|_| !cat.relation_exists(&l.table));
        if let Some(t) = composite
            && let Some(d) = t.composite().filter(|c| c.alone)
        {
            crate::acl::check_type(cat, info, &DataType::Composite(t.oid))?;
            let of = |n: &str| d.collations.iter().find(|c| c.0 == n).map_or(0, |c| c.1);
            let new = d.desc.iter().map(|c| collated(column(&c.0, &c.1)?, of(&c.0))).collect::<PgResult<Vec<_>>>()?;
            let count = new.len();
            out.columns.splice(l.at + before..l.at + before, new);
            before += count;
            continue;
        }
        let src = if let Some(t) = cat.tables.get(&l.table) {
            (oid, kind) = (t.oid, crate::acl::table_kind(t));
            columns = crate::conflict::columns(t);
            Some(t)
        } else if let Some(v) = cat.views.get(&l.table) {
            (oid, kind) = (v.oid, Kind::View);
            columns = v.columns.clone();
            None
        } else {
            let what = if cat.sequences.contains_key(&l.table) {
                "sequences"
            } else if cat.relation_exists(&l.table) {
                "indexes"
            } else {
                return Err(errpos(cat.missing(&l.table), l.loc.get()));
            };
            let e = PgError::new(code::WRONG_OBJECT_TYPE, format!("relation \"{}\" is invalid in LIKE clause", names::bare(&l.table))).with_detail(format!("This operation is not supported for {what}."));
            return Err(errpos(e, l.loc.get()));
        };
        let mut n = Need::new(oid, &l.table, kind, SELECT, columns.iter().map(|c| c.0.clone()).collect());
        n.whole = true;
        crate::acl::check(cat, info, &[n], &Default::default())?;
        let new = match src {
            Some(t) => table_columns(t, l.options)?,
            None => {
                let own = &cat.views[&l.table].collations;
                columns.iter().enumerate().map(|(i, (n, t))| collated(column(n, t)?, own.get(i).copied().unwrap_or(0))).collect::<PgResult<_>>()?
            }
        };
        let count = new.len();
        out.columns.splice(l.at + before..l.at + before, new);
        before += count;
        let Some(t) = src else { continue };
        if has(COMMENTS) {
            out.comments.extend(t.comments.iter().filter(|(k, _)| match k {
                CommentTarget::Column(_) => true,
                CommentTarget::Constraint(n) => has(CONSTRAINTS) && t.checks.iter().any(|c| c.name == *n) || t.columns.iter().any(|c| c.not_null && not_null_name(t, c) == *n),
                _ => false,
            }).map(|(k, v)| (k.clone(), v.clone())));
        }
        if has(CONSTRAINTS) {
            for k in &t.checks {
                out.constraints.push(TableConstraint { name: Some(k.name.clone()), check: Some(k.expr.clone()), no_inherit: k.no_inherit, enforced: k.enforced, not_valid: !k.enforced, loc: l.loc, ..Default::default() });
            }
        }
        if has(STATISTICS) {
            statistics.extend(crate::statext::cloned(cat, t, &c.name, has(COMMENTS)));
        }
        if has(INDEXES) {
            for i in crate::inherit::indexes(t) {
                match i.constraint {
                    Some(primary) => {
                        // transformIndexConstraints(): the same one twice is one
                        let tc = TableConstraint { loc: l.loc, ..constraint_of(t, &i, primary) };
                        if tc.exclude.is_some() || !out.constraints.iter().any(|x| x.check.is_none() && x.fk.is_none() && x.exclude.is_none() && !x.not_null && x.columns == tc.columns && x.primary == primary && x.period == tc.period && x.tail.include == tc.tail.include && (x.deferrable, x.initially_deferred) == (tc.deferrable, tc.initially_deferred)) {
                            out.constraints.push(tc);
                        }
                    }
                    None => indexes.push(CreateIndexStmt { table: c.name.clone(), ..index_stmt(t, &i) }),
                }
            }
        }
    }
    Ok((out, indexes, statistics))
}

fn parsed(sql: &str) -> PgResult<CreateTableStmt> {
    match crate::parser::parse(sql)?.into_iter().next() {
        Some(Statement::CreateTable(c)) => Ok(c),
        _ => Err(PgError::new(code::INTERNAL_ERROR, "a definition of columns cannot be read")),
    }
}

fn column(name: &str, ty: &DataType) -> PgResult<ColumnDef> {
    let c = parsed(&format!("CREATE TABLE t ({} {})", names::stored(name), ty.stored()))?;
    Ok(c.columns.into_iter().next().expect("one column"))
}

fn collated(mut d: ColumnDef, own: u32) -> PgResult<ColumnDef> {
    d.collate = (own != 0).then(|| crate::ast::Collate { name: crate::collate::stored(own), loc: Loc::NONE });
    Ok(d)
}

fn table_columns(t: &Table, options: u32) -> PgResult<Vec<ColumnDef>> {
    let has = |o: u32| options & o != 0;
    t.columns
        .iter()
        .map(|c| {
            let mut d = collated(column(&c.name, &c.ty)?, c.collation)?;
            // the NOT NULL constraints come with their names
            d.not_null = c.not_null;
            d.not_null_name = c.not_null.then(|| not_null_name(t, c));
            d.not_null_no_inherit = c.not_null && c.inh.no_inherit;
            if has(STORAGE) {
                d.storage = c.large.storage.map(|k| crate::catalog::storage_name(k).into());
            }
            if has(COMPRESSION) {
                d.compression = c.large.compression.map(|_| "pglz".into());
            }
            if c.generated.is_some() {
                if has(GENERATED) {
                    d.generated = c.generated;
                    d.default = c.default.clone();
                }
            } else if has(DEFAULTS) {
                d.default = if c.serial { c.seq.as_ref().map(|s| crate::sequence::nextval_expr(&s.name)) } else { c.default.clone() };
            }
            if let (Some(kind), Some(s), true) = (c.identity, &c.seq, has(IDENTITY)) {
                // with a sequence of its own, like the other
                let x = parsed(&format!("CREATE TABLE t (a {} OWNED SEQUENCE x ({}))", c.ty.stored(), crate::sequence::params_sql(&s.params)))?;
                let options = x.columns.into_iter().next().and_then(|c| c.owned_seq).map_or(vec![], |s| s.2.into_iter().filter(|o| !matches!(o.kind, SeqOpt::As(_))).collect());
                d.identity = Some(IdentitySpec { always: kind == 'a', options, loc: Loc::NONE });
            }
            Ok(d)
        })
        .collect()
}

/// generateClonedIndexStmt(): an index as a command for a table with the
/// same columns
pub fn index_stmt(t: &Table, i: &crate::inherit::AnIndex) -> CreateIndexStmt {
    let mut exprs = i.more.iter().flat_map(|m| m.exprs.iter().cloned());
    let option = |k: usize| i.more.as_ref().and_then(|m| m.options.get(k).cloned()).unwrap_or_default();
    let sorted = i.method() == crate::opclasscmds::BTREE;
    let elem = |(k, &c): (usize, &usize)| {
        let expr = if c == EXPR { exprs.next() } else { None };
        let o = option(k);
        IndexElem { name: expr.is_none().then(|| t.columns[c].name.clone()), expr, desc: o.desc, nulls_first: sorted.then_some(o.nulls_first), collation: o.collation, opclass: o.opclass, params: o.params, excl: o.excl.map(crate::ast::ExclOp::Oid), ..Default::default() }
    };
    CreateIndexStmt {
        name: None,
        table: t.name.clone(),
        method: crate::opclasscmds::method_name(i.method()).into(),
        elems: i.columns.iter().enumerate().map(elem).collect(),
        pred: i.more.as_ref().and_then(|m| m.pred.clone()),
        unique: i.unique,
        if_not_exists: false,
        only: false,
        parent: 0,
        invalid: false,
        period: false,
        tail: tail_of(t, i),
    }
}

fn tail_of(t: &Table, i: &crate::inherit::AnIndex) -> IndexTail {
    let Some(m) = &i.more else { return IndexTail::default() };
    let include = m.include.iter().map(|&c| IndexElem { name: Some(t.columns[c].name.clone()), ..Default::default() }).collect();
    IndexTail { include, nulls_not_distinct: m.nulls_not_distinct, with: m.with.clone(), tablespace: crate::tablespace::token(m.tablespace), replident: false, clustered: false }
}

/// The same for the constraint that an index belongs to
pub fn constraint_of(t: &Table, i: &crate::inherit::AnIndex, primary: bool) -> TableConstraint {
    let u = t.unique.iter().find(|u| u.name == i.name);
    let mut tc = TableConstraint { primary, cloned: true, deferrable: u.is_some_and(|u| u.deferrable), initially_deferred: u.is_some_and(|u| u.deferred), ..Default::default() };
    if u.is_some_and(|u| u.exclude) {
        tc.exclude = Some(Box::new(index_stmt(t, i)));
    } else {
        tc.columns = i.columns.iter().filter_map(|&k| t.columns.get(k)).map(|c| c.name.clone()).collect();
        tc.period = i.more.as_ref().is_some_and(|m| m.period);
        tc.tail = tail_of(t, i);
    }
    tc
}
