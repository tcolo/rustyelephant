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
    /// serial column: the default is nextval() of the column's own sequence
    pub serial: bool,
    /// identity column: 'a' (GENERATED ALWAYS) or 'd' (BY DEFAULT)
    pub identity: Option<char>,
    /// the sequence the column owns (serial, identity or OWNED BY); its
    /// definition is part of the table's
    pub seq: Option<OwnedSeq>,
    /// the NOT NULL constraint's name, when given or fixed by a rename
    /// (otherwise <table>_<column>_not_null)
    pub not_null_name: Option<String>,
}

/// The parameters of a sequence (pg_sequence)
#[derive(Debug, Clone, PartialEq)]
pub struct SeqParams {
    /// smallint, integer or bigint
    pub ty: DataType,
    pub start: i64,
    pub increment: i64,
    pub max: i64,
    pub min: i64,
    pub cache: i64,
    pub cycle: bool,
}

impl SeqParams {
    /// An ascending sequence of type `ty` starting at 1 (serial's)
    pub fn ascending(ty: DataType) -> Self {
        let max = match ty {
            DataType::Int2 => i16::MAX as i64,
            DataType::Int4 => i32::MAX as i64,
            _ => i64::MAX,
        };
        SeqParams { ty, start: 1, increment: 1, max, min: 1, cache: 1, cycle: false }
    }
}

/// A sequence owned by a column
#[derive(Debug, Clone, PartialEq)]
pub struct OwnedSeq {
    pub name: String,
    /// the sequence's oid; None in definitions written by older versions,
    /// whose sequence state is kept under (table oid, column index)
    pub oid: Option<u32>,
    pub params: SeqParams,
    pub comment: Option<String>,
}

/// The column that owns a sequence (pg_depend deptype 'a', or 'i' for an
/// identity column)
#[derive(Debug, Clone, PartialEq)]
pub struct SeqOwner {
    pub table: String,
    pub table_oid: u32,
    pub column: usize,
    pub identity: bool,
}

/// A sequence relation (relkind 'S')
#[derive(Debug, Clone, PartialEq)]
pub struct Sequence {
    pub name: String,
    pub oid: u32,
    pub params: SeqParams,
    /// where the storage keeps its state
    pub key: (u32, u16),
    /// the key is an older version's serial counter
    pub legacy: bool,
    pub owner: Option<SeqOwner>,
    pub comment: Option<String>,
}

/// oid of a sequence that an older version kept for a serial column
pub fn legacy_seq_oid(table_oid: u32, attnum: usize) -> u32 {
    0x5000_0000 | ((table_oid << 6) | attnum as u32)
}

impl Sequence {
    /// The sequence owned by column `ci` of `t`
    pub fn owned(t: &Table, ci: usize) -> Option<Sequence> {
        let c = &t.columns[ci];
        let s = c.seq.as_ref()?;
        let (oid, key, legacy) = match s.oid {
            Some(o) => (o, (o, 0), false),
            None => (legacy_seq_oid(t.oid, ci + 1), (t.oid, ci as u16), true),
        };
        Some(Sequence {
            name: s.name.clone(),
            oid,
            params: s.params.clone(),
            key,
            legacy,
            owner: Some(SeqOwner { table: t.name.clone(), table_oid: t.oid, column: ci, identity: c.identity.is_some() }),
            comment: s.comment.clone(),
        })
    }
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
    /// COMMENT ON the table, its columns, constraints and indexes
    pub comments: BTreeMap<CommentTarget, String>,
}

/// A view (relkind 'v'): its query, rebound wherever the view is used
#[derive(Debug, Clone)]
pub struct View {
    pub name: String,
    pub oid: u32,
    pub columns: Vec<(String, DataType)>,
    pub query: ast::SelectStmt,
    /// the query as stored (and as written, unless rewritten by a rename)
    pub query_sql: String,
    pub check_option: Option<String>,
    /// security_invoker, as written
    pub invoker: Option<String>,
    /// ALTER VIEW ... ALTER COLUMN ... SET DEFAULT
    pub defaults: BTreeMap<String, ast::Expr>,
    /// the view as a table, if it has INSTEAD OF triggers
    pub target: Option<std::sync::Arc<Table>>,
    /// COMMENT ON the view and its columns
    pub comments: BTreeMap<CommentTarget, String>,
}

/// What a comment of a table's definition is on
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum CommentTarget {
    Table,
    Column(String),
    Constraint(String),
    Index(String),
}

impl View {
    /// The role whose privileges count for what its query reads. None: that
    /// of who reads it
    pub fn reads_as(&self, sec: &crate::acl::Security) -> Option<u32> {
        let invoker = self.invoker.as_ref().and_then(|v| crate::roles::parse_bool(v)) == Some(true);
        (!invoker).then(|| sec.owner(crate::acl::CLASS_REL, self.oid))
    }
}

impl Table {
    /// The columns of the unique keys: changing them is what FOR KEY SHARE
    /// stops (HeapDetermineColumnsInfo's key_attrs)
    pub fn key_columns(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.unique.iter().flat_map(|u| u.columns.clone()).chain(self.indexes.iter().filter(|i| i.unique).flat_map(|i| i.columns.clone())).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Drop the comments whose objects are gone
    pub fn prune_comments(&mut self) {
        let cols: Vec<String> = self.columns.iter().map(|c| c.name.clone()).collect();
        let mut cons: Vec<String> = self.unique.iter().map(|u| u.name.clone()).collect();
        cons.extend(self.checks.iter().map(|c| c.name.clone()));
        cons.extend(self.fkeys.iter().map(|f| f.name.clone()));
        cons.extend(self.columns.iter().filter(|c| c.not_null).map(|c| crate::syscat::not_null_name(self, c)));
        let mut idx: Vec<String> = self.indexes.iter().map(|i| i.name.clone()).collect();
        idx.extend(self.unique.iter().filter(|u| u.primary).map(|u| u.name.clone()));
        self.comments.retain(|k, _| match k {
            CommentTarget::Table => true,
            CommentTarget::Column(c) => cols.contains(c),
            CommentTarget::Constraint(c) => cons.contains(c),
            CommentTarget::Index(i) => idx.contains(i),
        });
    }

    /// Follow a rename of a column, constraint or index
    pub fn rename_comment(&mut self, from: CommentTarget, to: CommentTarget) {
        if let Some(c) = self.comments.remove(&from) {
            self.comments.insert(to, c);
        }
    }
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
    /// sequences, standalone and owned by columns
    pub sequences: BTreeMap<String, Sequence>,
    pub schemas: std::sync::Arc<BTreeMap<String, crate::names::Schema>>,
    /// roles, owners and privileges
    pub sec: std::sync::Arc<crate::acl::Security>,
    /// the names that several schemas have, and which (see names.rs)
    pub twins: std::sync::Arc<BTreeMap<String, Vec<String>>>,
    pub views: BTreeMap<String, View>,
    /// the types users made, and the row types of the tables and views
    pub types: std::sync::Arc<crate::pgtype::Types>,
    /// by oid
    pub functions: BTreeMap<u32, std::sync::Arc<crate::functions::Function>>,
    /// by the oid of their table or view, in the order of their names
    pub triggers: BTreeMap<u32, std::sync::Arc<Vec<crate::trigger::Trigger>>>,
    /// by the oid of a table: the foreign keys (oid of the referencing table,
    /// name) whose triggers on it ALTER TABLE ... DISABLE TRIGGER ALL disabled
    pub keys_off: BTreeMap<u32, Vec<(u32, String)>>,
}

#[derive(Debug, Clone, Default)]
pub struct BrokenRel {
    pub view: bool,
    pub oid: u32,
    /// why the definition could not be read
    pub why: String,
    /// the relation's indexes: (name, oid)
    pub indexes: Vec<(String, u32)>,
}

/// In front of a table's name in a scan: the rows come with their key (the
/// ctid) as one more column, for a table without a primary key
pub const KEYED: char = '\0';

/// The schemas of a new database
fn public_only() -> std::sync::Arc<BTreeMap<String, crate::names::Schema>> {
    static ONLY: std::sync::LazyLock<std::sync::Arc<BTreeMap<String, crate::names::Schema>>> =
        std::sync::LazyLock::new(|| std::sync::Arc::new(BTreeMap::from([("public".to_string(), crate::names::public_schema())])));
    ONLY.clone()
}

impl Catalog {
    /// The table that has an index, that of its primary key too
    pub fn index_owner(&self, key: &str) -> Option<&Table> {
        let (schema, name) = (crate::names::schema_of(key), crate::names::bare(key));
        self.tables.values().find(|t| crate::names::schema_of(&t.name) == schema && (t.indexes.iter().any(|i| i.name == name) || t.unique.iter().any(|u| u.primary && u.name == name)))
    }

    /// The columns of a table or view
    pub fn relation_columns(&self, rel: &str) -> crate::error::PgResult<Vec<(String, DataType)>> {
        match (self.tables.get(rel), self.views.get(rel)) {
            (Some(t), _) => Ok(t.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect()),
            (_, Some(v)) => Ok(v.columns.clone()),
            _ => Err(self.missing(rel)),
        }
    }

    pub fn new() -> Self {
        Catalog { tables: BTreeMap::new(), broken: BTreeMap::new(), sequences: BTreeMap::new(), schemas: public_only(), twins: Default::default(), views: BTreeMap::new(), sec: Default::default(), types: Default::default(), functions: BTreeMap::new(), triggers: BTreeMap::new(), keys_off: BTreeMap::new() }
    }

    /// The table a scan of the plan reads (see [`KEYED`])
    pub fn scanned(&self, name: &str) -> Option<&Table> {
        self.tables.get(name.strip_prefix(KEYED).unwrap_or(name))
    }

    /// Are the triggers of a foreign key on this table disabled?
    pub fn key_off(&self, rel: u32, child: u32, fk: &str) -> bool {
        self.keys_off.get(&rel).is_some_and(|v| v.iter().any(|(c, n)| *c == child && n == fk))
    }

    /// Add the sequences that columns own (after the tables are loaded)
    pub fn add_owned_sequences(&mut self) {
        for t in self.tables.values() {
            for ci in 0..t.columns.len() {
                if let Some(s) = Sequence::owned(t, ci) {
                    self.sequences.insert(s.name.clone(), s);
                }
            }
        }
    }

    pub fn sequence_by_oid(&self, oid: u32) -> Option<&Sequence> {
        self.sequences.values().find(|s| s.oid == oid)
    }

    /// The error for a relation that is missing, or whose stored
    /// definition is unreadable
    pub fn missing(&self, name: &str) -> crate::error::PgError {
        if self.views.contains_key(name) {
            return crate::error::PgError::new(crate::error::code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not a table"));
        }
        match self.broken.get(name) {
            Some(b) => crate::error::PgError::new("XX001", format!("the stored definition of relation \"{name}\" cannot be read: {}", b.why))
                .with_hint(format!("DROP {} \"{name}\" removes it.", if b.view { "VIEW" } else { "TABLE" })),
            None => crate::error::PgError::new(crate::error::code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", crate::names::dotted(name))),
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
