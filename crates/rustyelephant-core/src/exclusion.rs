//! Exclusion constraints: EXCLUDE, and PRIMARY KEY and UNIQUE with WITHOUT
//! OVERLAPS. A port of what ComputeIndexAttrs() (commands/indexcmds.c),
//! transformIndexConstraint() (parser/parse_utilcmd.c) and
//! check_exclusion_or_unique_constraint() (executor/execIndexing.c,
//! PostgreSQL 19.0) do for them.
//!
//! PostgreSQL inserts the row, and then looks for others in its way. Here
//! the search and the insertion of the index entry are one step of the
//! storage, so that two transactions cannot both miss the other's.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::rangetypes::{RangeOp, whole};
use crate::analyze::{SessionInfo, errpos};
use crate::ast::{CreateIndexStmt, ExclOp, TableConstraint};
use crate::catalog::{Catalog, Index, IndexMore, IndexOption, Table, UniqueConstraint};
use crate::error::{PgError, PgResult, code};
use crate::gist::{Search, Strategy};
use crate::opclasscmds::{Class, GIST};
use crate::pg_err;
use crate::pgcat;
use crate::storage::codec::{Key, KeyRange};
use crate::storage::{Storage, Txn, WAIT_SQLSTATE};
use crate::types::{DataType, Datum};
use crate::{indexing, names, ri};
use std::sync::Arc;

pub const EXCLUSION_VIOLATION: &str = "23P01";

/// What the operator of a column asks an index for
fn strategy(op: u32) -> Option<Strategy> {
    if let Some(f) = crate::gist::geo_function(op) {
        return crate::gist::searchable(GIST, f, false).then_some(Strategy::Geo(f));
    }
    if let Some(s) = crate::gist::net_strategy(op) {
        return Some(s);
    }
    Some(match pgcat::oper_row(op)?.name {
        "=" => Strategy::Equal,
        "&&" => Strategy::Op(RangeOp::Overlaps),
        "-|-" => Strategy::Op(RangeOp::Adjacent),
        _ => return None,
    })
}

impl IndexMore {
    /// Does the index belong to an exclusion constraint?
    pub fn excludes(&self) -> bool {
        self.options.first().is_some_and(|o| o.excl.is_some())
    }
}

impl UniqueConstraint {
    /// ... with WITHOUT OVERLAPS
    pub fn period(&self) -> bool {
        self.more.as_ref().is_some_and(|m| m.period)
    }
}

/// The entries that are in the way of one with these values. None: with a
/// NULL there are none
pub fn conflicts(more: &IndexMore, vals: &[Datum]) -> Option<KeyRange> {
    if !more.excludes() || vals.iter().any(Datum::is_null) {
        return None;
    }
    let search = more.options.iter().zip(vals).enumerate().filter_map(|(column, (o, v))| Some(Search { column, strategy: strategy(o.excl?)?, value: v.clone() })).collect();
    Some(KeyRange { search, ..Default::default() })
}

/// GetOperatorFromCompareType() for the columns of a key WITHOUT OVERLAPS,
/// and the operator classes that it needs
pub fn period_key(types: &[DataType], check: bool) -> PgResult<Arc<IndexMore>> {
    let mut options = Vec::new();
    for (i, ty) in types.iter().enumerate() {
        if check {
            crate::opclasscmds::usable(&crate::opclasscmds::resolve(GIST, None, ty.oid())?)?;
        }
        let multi = matches!(crate::pgtype::base_type(ty), DataType::Multirange(_));
        let excl = match (i + 1 == types.len(), multi) {
            (true, false) => 3888,
            (true, true) => 2868,
            (false, false) => 3882,
            (false, true) => 2860,
        };
        options.push(IndexOption { excl: Some(excl), ..Default::default() });
    }
    Ok(Arc::new(IndexMore { options, method: GIST, period: true, ..Default::default() }))
}

/// The checks of transformIndexConstraint() for WITHOUT OVERLAPS. The
/// columns are there
pub fn check_period(t: &[crate::catalog::Column], columns: &[usize], tc: &TableConstraint) -> PgResult<()> {
    let last = &t[*columns.last().expect("a column")];
    if !matches!(crate::pgtype::base_type(&last.ty), DataType::Range(_) | DataType::Multirange(_)) {
        return Err(errpos(PgError::new(code::DATATYPE_MISMATCH, format!("column \"{}\" in WITHOUT OVERLAPS is not a range or multirange type", last.name)), tc.loc.get()));
    }
    if columns.len() < 2 {
        return pg_err!(code::SYNTAX_ERROR, "constraint using WITHOUT OVERLAPS needs at least two columns");
    }
    Ok(())
}

/// The operator of a column of an exclusion constraint
pub fn operator(op: &ExclOp, ty: &DataType, class: &Class) -> PgResult<u32> {
    let op = match op {
        ExclOp::Oid(o) => return Ok(*o),
        ExclOp::Name(n) => pgcat::parse_oper::oper(n, ty.oid(), ty.oid())?,
    };
    let text = || crate::operatorcmds::format(op.oid).unwrap_or_default();
    if op.com != op.oid {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("operator {} is not commutative", text())).with_detail("Only commutative operators can be used in exclusion constraints."));
    }
    if crate::opclasscmds::strategy_of(class.family, op.oid).is_none() {
        return Err(
            PgError::new(code::WRONG_OBJECT_TYPE, format!("operator {} is not a member of operator family \"{}\"", text(), crate::opclasscmds::family_name(class.family)))
                .with_detail("The exclusion operator must be related to the index operator class for the constraint."),
        );
    }
    if op.oid >= pgcat::FIRST_NORMAL_OID || strategy(op.oid).is_none() || !crate::opclasscmds::like_default(class).1 {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "exclusion constraints with operator {} are not implemented yet", text());
    }
    Ok(op.oid)
}

/// A new EXCLUDE constraint of a table: its index, without an oid yet
pub fn add(cat: &Catalog, info: &SessionInfo, t: &mut Table, tc: &TableConstraint, taken: &dyn Fn(&Table, &str) -> bool) -> PgResult<()> {
    let ci: &CreateIndexStmt = tc.exclude.as_deref().expect("an EXCLUDE constraint");
    let (columns, more) = indexing::define(cat, info, t, ci)?;
    let name = match &tc.name {
        Some(n) => {
            if taken(t, n) {
                return pg_err!(code::DUPLICATE_TABLE, "relation \"{n}\" already exists");
            }
            n.clone()
        }
        None => {
            // ChooseIndexName()
            let cols = indexing::column_names(t, &indexing::all_columns(&columns, more.as_deref()), more.as_deref()).join("_");
            crate::engine::choose_constraint_name(names::bare(&t.name), Some(&cols), "excl", &|n| taken(t, n), &[])
        }
    };
    let own = columns.iter().copied().filter(|c| *c != crate::catalog::EXPR).collect();
    t.indexes.push(Index { name: name.clone(), oid: 0, columns, unique: false, constraint: true, parent: 0, valid: true, more });
    t.unique.push(UniqueConstraint { name, columns: own, exclude: true, deferrable: tc.deferrable, deferred: tc.initially_deferred, ..Default::default() });
    Ok(())
}

/// ExecWithoutOverlapsNotEmpty()
pub fn not_empty(t: &Table, columns: &[usize], more: Option<&IndexMore>, vals: &[Datum]) -> PgResult<()> {
    if more.is_some_and(|m| m.period)
        && let (Some(d @ (Datum::Range(_) | Datum::Multirange(_))), Some(&c)) = (vals.last(), columns.last())
        && whole(d).is_none()
    {
        return pg_err!(code::CHECK_VIOLATION, "empty WITHOUT OVERLAPS value found in column \"{}\" in relation \"{}\"", t.columns[c].name, names::bare(&t.name));
    }
    Ok(())
}

/// `made`: while the index is built
pub fn violation(t: &Table, name: &str, keys: &str, vals: &[Datum], other: &[Datum], made: bool) -> PgError {
    let (new, old) = (ri::format_row(vals), ri::format_row(&other[..vals.len().min(other.len())]));
    let e = if made {
        PgError::new(EXCLUSION_VIOLATION, format!("could not create exclusion constraint \"{name}\"")).with_detail(format!("Key ({keys})=({new}) conflicts with key ({keys})=({old})."))
    } else {
        PgError::new(EXCLUSION_VIOLATION, format!("conflicting key value violates exclusion constraint \"{name}\"")).with_detail(format!("Key ({keys})=({new}) conflicts with existing key ({keys})=({old})."))
    };
    e.with_constraint(&t.name, name)
}

/// What a constraint is enforced with: the tree of its entries, how many of
/// their first values are the key, and the text of its columns
pub struct Enforced<'t> {
    pub tree: u32,
    pub columns: &'t [usize],
    pub more: Option<&'t IndexMore>,
    pub keys: String,
}

pub fn enforced<'t>(t: &'t Table, u: &'t UniqueConstraint) -> Option<Enforced<'t>> {
    if u.primary {
        let keys = u.columns.iter().map(|&c| crate::syscat::quote_ident(&t.columns[c].name)).collect::<Vec<_>>().join(", ");
        return Some(Enforced { tree: t.oid, columns: &u.columns, more: u.more.as_deref(), keys });
    }
    let i = t.constraint_index(u)?;
    Some(Enforced { tree: i.oid, columns: &i.columns, more: i.more.as_deref(), keys: indexing::key_names(t, i) })
}

/// The check of a deferrable constraint, after the statement or at COMMIT
/// (unique_key_recheck()).
/// `later`: is this key still to be checked itself? PostgreSQL only looks
/// again at a row that was in conflict when it came, so not at the first one
pub fn recheck(storage: &Storage, txn: &Txn, t: &Table, u: &UniqueConstraint, vals: &[Datum], later: &dyn Fn(&[Datum]) -> bool) -> PgResult<()> {
    let Some(e) = enforced(t, u) else { return Ok(()) };
    let own = KeyRange { lo: Some((vals.to_vec(), true)), hi: Some((vals.to_vec(), true)), ..Default::default() };
    let same: Vec<Key> = storage.scan_latest_range(txn, e.tree, &own)?.into_iter().filter(|x| x.1.is_none()).map(|x| x.0).collect();
    // the row may be gone, or have other values now
    let Some(me) = same.first() else { return Ok(()) };
    let range = match e.more.filter(|m| m.excludes()) {
        Some(m) => match conflicts(m, vals) {
            Some(r) => r,
            None => return Ok(()),
        },
        None => own,
    };
    for (key, holder) in storage.scan_latest_range(txn, e.tree, &range)? {
        if crate::storage::codec::cmp_keys(&key, me).is_eq() {
            continue;
        }
        if let Some(h) = holder {
            storage.wait_error(txn, h);
            return Err(PgError::new(WAIT_SQLSTATE, "key held by another transaction"));
        }
        if later(&key[..vals.len()]) {
            continue;
        }
        if e.more.is_some_and(|m| m.excludes()) {
            return Err(violation(t, &u.name, &e.keys, vals, &key, false));
        }
        return Err(PgError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", u.name))
            .with_constraint(&t.name, &u.name)
            .with_detail(format!("Key ({})=({}) already exists.", e.keys, ri::format_row(vals))));
    }
    Ok(())
}
