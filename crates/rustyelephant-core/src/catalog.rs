//! System catalog + heap storage, in memory for now.
//! Plays the role of pg_class/pg_attribute/pg_constraint (catalog) and
//! access/heap (storage). The on-disk page format comes later.

use crate::ast;
use crate::types::{DataType, Datum};
use std::collections::BTreeMap;

pub type Row = Vec<Datum>;

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    /// DEFAULT expression (raw, bound at use time like adbin/adsrc)
    pub default: Option<ast::Expr>,
    /// serial column: default is nextval of this table-local sequence
    pub serial: bool,
    /// the sequence's name once it no longer follows <table>_<column>_seq
    pub seq_name: Option<String>,
    /// the NOT NULL constraint's name, when given or fixed by a rename
    /// (otherwise <table>_<column>_not_null)
    pub not_null_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UniqueConstraint {
    /// pg_constraint.conname, e.g. "t_pkey" or "t_email_key"
    pub name: String,
    pub columns: Vec<usize>,
    pub primary: bool,
}

/// A CHECK constraint (pg_constraint contype 'c'); the expression is kept
/// as written, with column references by name
#[derive(Debug, Clone)]
pub struct CheckConstraint {
    pub name: String,
    pub expr: ast::Expr,
    pub no_inherit: bool,
    pub not_valid: bool,
    pub enforced: bool,
}

/// A FOREIGN KEY constraint (pg_constraint contype 'f')
#[derive(Debug, Clone)]
pub struct ForeignKey {
    pub name: String,
    /// referencing columns of this table
    pub columns: Vec<usize>,
    pub ref_table: String,
    /// referenced columns, by name (the referenced table resolves them)
    pub ref_columns: Vec<String>,
    pub match_full: bool,
    pub on_delete: ast::FkAction,
    pub on_update: ast::FkAction,
    /// ON DELETE SET NULL / SET DEFAULT (columns)
    pub del_set_cols: Option<Vec<usize>>,
    pub deferrable: bool,
    pub deferred: bool,
    pub not_valid: bool,
    pub enforced: bool,
}

/// A secondary index: its own tree, keyed by the indexed columns followed
/// by the table's primary key (as in OrioleDB), with empty payload.
#[derive(Debug, Clone, PartialEq)]
pub struct Index {
    pub name: String,
    pub oid: u32,
    pub columns: Vec<usize>,
    pub unique: bool,
    /// created for a UNIQUE constraint (dropped with the table only)
    pub constraint: bool,
}

/// Table metadata (pg_class + pg_attribute + pg_constraint + pg_index).
/// The rows live in the storage tree with id `oid`.
#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    /// also the id of the table's index-organized storage tree
    pub oid: u32,
    pub columns: Vec<Column>,
    pub unique: Vec<UniqueConstraint>,
    pub indexes: Vec<Index>,
    pub checks: Vec<CheckConstraint>,
    pub fkeys: Vec<ForeignKey>,
}

impl Table {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Primary key columns: the table's tree is ordered by them. Tables
    /// without a primary key use a hidden ctid key.
    pub fn pk_columns(&self) -> Option<&[usize]> {
        self.unique.iter().find(|u| u.primary).map(|u| u.columns.as_slice())
    }

    /// The index backing a UNIQUE constraint, if it has one.
    pub fn constraint_index(&self, u: &UniqueConstraint) -> Option<&Index> {
        self.indexes.iter().find(|i| i.constraint && i.name == u.name)
    }
}

/// The catalog as seen by one statement's snapshot.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Table>,
    /// relations whose stored definition could not be read; they can
    /// only be dropped
    pub broken: BTreeMap<String, BrokenRel>,
}

#[derive(Debug, Clone, Default)]
pub struct BrokenRel {
    pub oid: u32,
    /// why the definition could not be read
    pub why: String,
    /// the relation's indexes: (name, oid)
    pub indexes: Vec<(String, u32)>,
}

impl Catalog {
    pub fn new() -> Self {
        Catalog { tables: BTreeMap::new(), broken: BTreeMap::new() }
    }

    /// The error for a relation that is missing, or whose stored
    /// definition is unreadable
    pub fn missing(&self, name: &str) -> crate::error::PgError {
        match self.broken.get(name) {
            Some(b) => crate::error::PgError::new("XX001", format!("the stored definition of relation \"{name}\" cannot be read: {}", b.why))
                .with_hint(format!("DROP TABLE \"{name}\" removes it.")),
            None => crate::error::PgError::new(crate::error::code::UNDEFINED_TABLE, format!("relation \"{name}\" does not exist")),
        }
    }

    /// The foreign keys that reference a table: (referencing table, key)
    pub fn referencing(&self, table: &str) -> Vec<(&Table, &ForeignKey)> {
        let mut out = Vec::new();
        for t in self.tables.values() {
            for fk in &t.fkeys {
                if fk.ref_table == table {
                    out.push((t, fk));
                }
            }
        }
        out
    }
}
