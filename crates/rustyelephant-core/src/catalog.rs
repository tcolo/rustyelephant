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
}

impl Catalog {
    pub fn new() -> Self {
        Catalog { tables: BTreeMap::new() }
    }
}
