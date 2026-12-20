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
}

#[derive(Debug, Clone)]
pub struct UniqueConstraint {
    /// pg_constraint.conname, e.g. "t_pkey" or "t_email_key"
    pub name: String,
    pub columns: Vec<usize>,
    pub primary: bool,
}

#[derive(Debug, Clone)]
pub struct Table {
    pub name: String,
    pub oid: u32,
    pub columns: Vec<Column>,
    pub rows: Vec<Row>,
    pub unique: Vec<UniqueConstraint>,
    /// per-column sequence state for serial columns (last value)
    pub sequences: BTreeMap<usize, i64>,
}

impl Table {
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }
}

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: BTreeMap<String, Table>,
    pub next_oid: u32,
    /// bumped on every committed write; used for commit conflict detection
    pub version: u64,
}

impl Catalog {
    pub fn new() -> Self {
        // user OIDs start at FirstNormalObjectId
        Catalog { tables: BTreeMap::new(), next_oid: 16384, version: 0 }
    }

    pub fn alloc_oid(&mut self) -> u32 {
        let o = self.next_oid;
        self.next_oid += 1;
        o
    }
}
