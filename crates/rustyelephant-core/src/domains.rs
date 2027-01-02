//! The constraints of domains (src/backend/utils/adt/domains.c, and
//! load_domaintype_info() of utils/cache/typcache.c).
//!
//! Input functions and casts make a value of the domain's base type;
//! `Checks::run` is what CoerceToDomain and domain_in() do then.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo};
use crate::ast::Expr;
use crate::catalog::{Catalog, Column, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, NoRows, eval};
use crate::pgcat::format_type_be;
use crate::pgtype;
use crate::plan::BExpr;
use crate::types::{DataType, Datum};
use std::sync::Arc;

#[derive(Debug, PartialEq)]
struct Constraints {
    oid: u32,
    not_null: bool,
    checks: Vec<(String, BExpr)>,
}

/// The constraints of the domains in a type
#[derive(Debug, Clone, PartialEq)]
pub struct Checks {
    ty: DataType,
    domains: Arc<Vec<Constraints>>,
}

/// A table with VALUE as its column
pub fn value_table(base: &DataType) -> Table {
    let c = Column { name: "value".into(), ty: base.clone(), collation: 0, not_null: false, default: None, generated: None, serial: false, identity: None, seq: None, not_null_name: None, inh: Default::default(), large: Default::default(), tuning: Default::default() };
    Table { name: String::new(), oid: 0, columns: vec![c], unique: vec![], indexes: vec![], checks: vec![], fkeys: vec![], comments: Default::default(), parents: vec![], of_type: 0, partition_by: None, bound: None, pk_invalid: false, options: vec![], replident: 'd', unlogged: false, tablespace: 0, foreign: None, matview: None }
}

/// The CHECK expression of a domain, over a row of VALUE alone
pub fn bind_check(cat: &Catalog, info: &SessionInfo, base: &DataType, e: &Expr) -> PgResult<BExpr> {
    let mut b = Binder::plain(cat, info);
    b.push_table_scope(&value_table(base), None);
    b.set_expr_kind("check constraints");
    let e = b.bind_bool(e, "CHECK").map_err(|e| PgError { position: None, ..e })?;
    b.check_calls()?;
    Ok(e)
}

impl Checks {
    /// None: there is nothing to check
    pub fn new(cat: &Catalog, info: &SessionInfo, ty: &DataType) -> PgResult<Option<Checks>> {
        if !pgtype::has_domain(ty) {
            return Ok(None);
        }
        let mut domains = Vec::new();
        collect(cat, info, ty, &mut domains)?;
        if domains.iter().all(|d| !d.not_null && d.checks.is_empty()) {
            return Ok(None);
        }
        Ok(Some(Checks { ty: ty.clone(), domains: Arc::new(domains) }))
    }

    pub fn run(&self, d: &Datum, ctx: &ExecCtx) -> PgResult<()> {
        self.value(&self.ty, d, ctx)
    }

    /// outside of a query
    pub fn run_alone(&self, d: &Datum, cat: &Catalog, info: &SessionInfo) -> PgResult<()> {
        self.run(d, &ExecCtx::new(cat, &NoRows, &[], info))
    }

    fn value(&self, ty: &DataType, d: &Datum, ctx: &ExecCtx) -> PgResult<()> {
        match (ty, d) {
            (DataType::Domain(oid), _) => {
                // the parts of the value are those of the base type
                self.value(&pgtype::base_type(ty), d, ctx)?;
                let Some(c) = self.domains.iter().find(|c| c.oid == *oid) else { return Ok(()) };
                if c.not_null && d.is_null() {
                    return Err(PgError::new(code::NOT_NULL_VIOLATION, format!("domain {} does not allow null values", format_type_be(*oid))));
                }
                let row = vec![d.clone()];
                for (name, e) in &c.checks {
                    if eval(e, &row, ctx, None)? == Datum::Bool(false) {
                        return Err(PgError::new(code::CHECK_VIOLATION, format!("value for domain {} violates check constraint \"{name}\"", format_type_be(*oid))));
                    }
                }
                Ok(())
            }
            (DataType::Array(e), Datum::Array(a)) if pgtype::has_domain(e) => a.items.iter().try_for_each(|x| self.value(e, x, ctx)),
            (DataType::Composite(o), Datum::Record(r)) => {
                let desc = pgtype::row_desc(*o).unwrap_or_default();
                desc.iter().zip(&r.vals).filter(|(c, _)| pgtype::has_domain(&c.1)).try_for_each(|(c, x)| self.value(&c.1, x, ctx))
            }
            (DataType::Range(_) | DataType::Multirange(_), Datum::Range(_) | Datum::Multirange(_)) => {
                let sub = crate::adt::rangetypes::subtype(ty).unwrap_or(DataType::Void);
                crate::adt::rangetypes::bound_values(d).into_iter().try_for_each(|x| self.value(&sub, x, ctx))
            }
            _ => Ok(()),
        }
    }
}

fn collect(cat: &Catalog, info: &SessionInfo, ty: &DataType, out: &mut Vec<Constraints>) -> PgResult<()> {
    match ty {
        DataType::Array(e) => collect(cat, info, e, out),
        DataType::Range(_) | DataType::Multirange(_) => crate::adt::rangetypes::subtype(ty).map_or(Ok(()), |s| collect(cat, info, &s, out)),
        DataType::Composite(o) => pgtype::row_desc(*o).unwrap_or_default().iter().try_for_each(|c| collect(cat, info, &c.1, out)),
        DataType::Domain(oid) => {
            if out.iter().any(|c| c.oid == *oid) {
                return Ok(());
            }
            let base = pgtype::base_type(ty);
            let mut c = Constraints { oid: *oid, not_null: false, checks: vec![] };
            // the constraints of the domain that this one is over come first
            let mut levels = Vec::new();
            let mut t = ty.clone();
            while let DataType::Domain(o) = t {
                let Some(d) = pgtype::get(o).and_then(|t| t.domain().cloned()) else { break };
                t = d.base.clone();
                levels.push(d);
            }
            for d in levels.iter().rev() {
                c.not_null |= d.not_null.is_some();
                let mut checks: Vec<_> = d.checks.iter().collect();
                checks.sort_by(|a, b| a.name.cmp(&b.name));
                for k in checks {
                    c.checks.push((k.name.clone(), bind_check(cat, info, &d.base, &k.expr)?));
                }
            }
            out.push(c);
            collect(cat, info, &base, out)
        }
        _ => Ok(()),
    }
}

/// The default that a column of this type has without one of its own
pub fn type_default(ty: &DataType) -> Option<Expr> {
    let mut t = ty.clone();
    while let DataType::Domain(o) = t {
        let d = pgtype::get(o)?.domain().cloned()?;
        if d.default.is_some() {
            return d.default;
        }
        t = d.base;
    }
    // (typdefault, which the input function reads)
    if let DataType::Base(o) = t {
        let default = pgtype::get(o)?.base()?.default.clone()?;
        return Some(Expr::Literal(crate::ast::Literal::String(default), crate::ast::Loc::NONE));
    }
    None
}
