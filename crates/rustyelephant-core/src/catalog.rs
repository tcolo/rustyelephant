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
    /// attcollation, where it is not the type's; 0: it is
    pub collation: u32,
    pub not_null: bool,
    /// DEFAULT expression (raw, bound at use time like adbin/adsrc)
    pub default: Option<ast::Expr>,
    /// generated column: 's' (STORED) or 'v' (VIRTUAL), by its `default`
    pub generated: Option<char>,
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
    pub inh: ColInherit,
    pub large: LargeValues,
    pub tuning: Tuning,
}

/// attstattarget and attoptions of a column
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tuning {
    pub target: Option<i16>,
    pub options: Vec<crate::reloptions::RelOption>,
}

impl Tuning {
    /// n_distinct, n_distinct_inherited
    pub fn distinct(&self, inherited: bool) -> Option<f64> {
        let name = if inherited { "n_distinct_inherited" } else { "n_distinct" };
        self.options.iter().find(|o| o.name == name)?.value.as_ref()?.parse().ok().filter(|v| *v != 0.0)
    }
}

impl Column {
    /// attcollation
    pub fn collation(&self) -> u32 {
        crate::collate::effective(&self.ty, self.collation)
    }

    /// attstorage: 'p', 'e', 'x' or 'm'
    pub fn storage(&self) -> char {
        self.large.storage.unwrap_or_else(|| crate::syscat::type_storage(&self.ty).chars().next().unwrap_or('p'))
    }

    /// attnullability is ATTNULLABLE_VALID: no row has NULL in it
    pub fn never_null(&self) -> bool {
        self.not_null && !self.inh.not_valid
    }
}

use crate::error::{PgError, PgResult, code};

/// STORAGE and COMPRESSION of a column, where they are given
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LargeValues {
    pub storage: Option<char>,
    /// attcompression: 'p' (pglz)
    pub compression: Option<char>,
}

/// GetAttributeStorage()
pub fn storage_of(ty: &DataType, name: &str) -> PgResult<char> {
    let own = crate::syscat::type_storage(ty).chars().next().unwrap_or('p');
    let c = match name.to_ascii_lowercase().as_str() {
        "plain" => 'p',
        "external" => 'e',
        "extended" => 'x',
        "main" => 'm',
        "default" => own,
        _ => return Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid storage type \"{name}\""))),
    };
    if c != 'p' && own == 'p' {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("column data type {} can only have storage PLAIN", crate::pgcat::format_type_be(ty.oid()))));
    }
    Ok(c)
}

/// GetAttributeCompression()
pub fn compression_of(ty: &DataType, name: &str) -> PgResult<Option<char>> {
    if name == "default" {
        return Ok(None);
    }
    if crate::syscat::type_storage(ty) == "p" {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("column data type {} does not support compression", crate::pgcat::format_type_be(ty.oid()))));
    }
    match name {
        "pglz" => Ok(Some('p')),
        "lz4" => Err(PgError::new(code::FEATURE_NOT_SUPPORTED, "compression method lz4 not supported").with_detail("This functionality requires the server to be built with lz4 support.")),
        _ => Err(PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid compression method \"{name}\""))),
    }
}

/// storage_name()
pub fn storage_name(c: char) -> &'static str {
    match c {
        'p' => "PLAIN",
        'm' => "MAIN",
        'x' => "EXTENDED",
        _ => "EXTERNAL",
    }
}

/// What a column has to do with those of the table's parents
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ColInherit {
    pub column: ast::Inherited,
    /// of its NOT NULL constraint
    pub not_null: ast::Inherited,
    /// NOT NULL NO INHERIT
    pub no_inherit: bool,
    /// NOT NULL ... NOT VALID: rows that were there may have NULL
    pub not_valid: bool,
    /// a partition's: the identity is that of the partitioned table, and is
    /// not stored here
    pub identity: bool,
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

#[derive(Debug, Clone, Default)]
pub struct UniqueConstraint {
    /// pg_constraint.conname, e.g. "t_pkey" or "t_email_key"
    pub name: String,
    pub columns: Vec<usize>,
    pub primary: bool,
    /// a partition's: the oid of the index of the partitioned table that its
    /// index belongs to, or 0
    pub parent: u32,
    /// EXCLUDE; the columns are those that are no expressions
    pub exclude: bool,
    /// what is not that of a btree index: WITHOUT OVERLAPS
    pub more: Option<std::sync::Arc<IndexMore>>,
    pub deferrable: bool,
    pub deferred: bool,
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
    pub inherited: ast::Inherited,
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
    /// PERIOD before the last column, on either side
    pub period: bool,
    pub ref_period: bool,
    pub match_full: bool,
    pub on_delete: ast::FkAction,
    pub on_update: ast::FkAction,
    /// ON DELETE SET NULL / SET DEFAULT (columns)
    pub del_set_cols: Option<Vec<usize>>,
    pub deferrable: bool,
    pub deferred: bool,
    pub not_valid: bool,
    pub enforced: bool,
    /// a partition's: the oid of the partitioned table above it whose
    /// constraint this is, or 0
    pub from: u32,
    /// is it stored with this table? A partition can have one that was its
    /// own before it was attached
    pub own: bool,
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
    /// as UniqueConstraint::parent
    pub parent: u32,
    /// a partitioned table's: all partitions have one
    pub valid: bool,
    /// what a plain index on columns does not have
    pub more: Option<std::sync::Arc<IndexMore>>,
}

/// In Index::columns: the next one of its expressions (indkey 0)
pub const EXPR: usize = usize::MAX;

/// The expressions, predicate and column options of an index (indexprs,
/// indpred, indoption)
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexMore {
    pub exprs: Vec<ast::Expr>,
    /// WHERE
    pub pred: Option<ast::Expr>,
    /// of each column
    pub options: Vec<IndexOption>,
    /// the access method; 0: btree
    pub method: u32,
    /// WITHOUT OVERLAPS
    pub period: bool,
    /// INCLUDE: columns that the entries have beside the key
    pub include: Vec<usize>,
    pub nulls_not_distinct: bool,
    /// WITH (...)
    pub with: Vec<crate::reloptions::RelOption>,
    /// reltablespace
    pub tablespace: u32,
    /// the replica identity of the table (indisreplident)
    pub replident: bool,
    /// the index that the table was clustered by last (indisclustered)
    pub clustered: bool,
}

/// What is not the default of an index's column. The entries are ordered
/// ascending, by the bytes of a text, all the same: nothing relies on their
/// order
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexOption {
    pub desc: bool,
    pub nulls_first: bool,
    /// where it is not that of the column or expression
    pub collation: Option<String>,
    /// one of the ..._pattern_ops
    pub opclass: Option<String>,
    /// its parameters (attoptions)
    pub params: Vec<crate::reloptions::RelOption>,
    /// the operator of an exclusion constraint
    pub excl: Option<u32>,
    /// attstattarget, of an expression
    pub target: Option<i16>,
}

impl IndexOption {
    /// Has it an operator class that a user made?
    pub fn own(&self) -> bool {
        self.opclass.as_deref().and_then(crate::opclasscmds::referenced).is_some()
    }
}

impl IndexMore {
    /// None if there is nothing in it
    pub fn settled(self) -> Option<std::sync::Arc<IndexMore>> {
        let some = self.method != 0 || !self.exprs.is_empty() || self.pred.is_some() || self.options.iter().any(|o| *o != IndexOption::default()) || self.period || self.has_tail();
        some.then(|| std::sync::Arc::new(self))
    }

    fn has_tail(&self) -> bool {
        !self.include.is_empty() || self.nulls_not_distinct || !self.with.is_empty() || self.tablespace != 0 || self.replident || self.clustered
    }

    pub fn each_expr(&self) -> impl Iterator<Item = &ast::Expr> {
        self.exprs.iter().chain(&self.pred)
    }

    pub fn each_expr_mut(&mut self) -> impl Iterator<Item = &mut ast::Expr> {
        self.exprs.iter_mut().chain(&mut self.pred)
    }
}

impl Index {
    /// Neither expressions nor a predicate
    pub fn plain(&self) -> bool {
        self.more.as_ref().is_none_or(|m| m.method == 0 && m.exprs.is_empty() && m.pred.is_none() && m.options.iter().all(|o| o.collation.is_none() && !o.own()))
    }

    pub fn include(&self) -> &[usize] {
        self.more.as_ref().map_or(&[], |m| &m.include)
    }

    /// NULLS NOT DISTINCT
    pub fn equal_nulls(&self) -> bool {
        self.more.as_ref().is_some_and(|m| m.nulls_not_distinct)
    }

    /// Can a row with this key be in conflict with another one?
    pub fn may_repeat(&self, key: &[Datum]) -> bool {
        self.equal_nulls() || !key.iter().any(|d| d.is_null())
    }

    /// The access method
    pub fn method(&self) -> u32 {
        self.more.as_ref().map_or(0, |m| m.method).max(crate::opclasscmds::BTREE)
    }

    pub fn exprs(&self) -> impl Iterator<Item = &ast::Expr> {
        self.more.iter().flat_map(|m| m.each_expr())
    }

    /// Does it have a column, also in an expression?
    pub fn uses(&self, t: &Table, column: usize) -> bool {
        self.columns.contains(&column) || self.include().contains(&column) || self.exprs().any(|e| crate::ri::check_columns(t, e).contains(&t.columns[column].name))
    }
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
    /// the tables it inherits from, or the one it is a partition of
    pub parents: Vec<u32>,
    /// reloftype: the composite type of CREATE TABLE ... OF, or 0
    pub of_type: u32,
    /// PARTITION BY: it has no rows itself
    pub partition_by: Option<std::sync::Arc<ast::PartitionSpec>>,
    /// a partition: FOR VALUES ...
    pub bound: Option<std::sync::Arc<ast::BoundSpec>>,
    /// a partitioned table's primary key: not all partitions have it
    pub pk_invalid: bool,
    /// WITH (...)
    pub options: Vec<crate::reloptions::RelOption>,
    /// relreplident
    pub replident: char,
    /// UNLOGGED: relpersistence only, the storage makes no difference
    pub unlogged: bool,
    /// reltablespace; 0: the database's
    pub tablespace: u32,
    /// it is a foreign table
    pub foreign: Option<std::sync::Arc<crate::foreign::ForeignTable>>,
    /// it is a materialized view
    pub matview: Option<std::sync::Arc<MatView>>,
}

/// What a materialized view (relkind 'm') has beyond a table
#[derive(Debug, Clone)]
pub struct MatView {
    /// its query; the name, oid and columns are the table's
    pub view: View,
    /// relispopulated
    pub populated: bool,
}

/// A view (relkind 'v'): its query, rebound wherever the view is used
#[derive(Debug, Clone)]
pub struct View {
    pub name: String,
    pub oid: u32,
    pub columns: Vec<(String, DataType)>,
    /// of the first columns, where they are not the type's (0: they are)
    pub collations: Vec<u32>,
    pub query: ast::SelectStmt,
    /// the query as stored (and as written, unless rewritten by a rename)
    pub query_sql: String,
    pub check_option: Option<String>,
    /// security_invoker, as written
    pub invoker: Option<String>,
    /// security_barrier
    pub barrier: Option<String>,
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
    pub fn is_barrier(&self) -> bool {
        self.barrier.as_ref().and_then(|v| crate::roles::parse_bool(v)) == Some(true)
    }

    pub fn reads_as(&self, sec: &crate::acl::Security) -> Option<u32> {
        let invoker = self.invoker.as_ref().and_then(|v| crate::roles::parse_bool(v)) == Some(true);
        (!invoker).then(|| sec.owner(crate::acl::CLASS_REL, self.oid))
    }
}

impl Table {
    /// How to store large values, if not as usual
    pub fn rules(&self) -> Option<crate::storage::toast::Rules> {
        let target = self.options.iter().find(|o| o.namespace.is_none() && o.name == "toast_tuple_target").and_then(|o| o.value.as_ref()?.parse().ok());
        (target.is_some() || self.columns.iter().any(|c| c.large.storage.is_some())).then(|| crate::storage::toast::Rules { storage: self.columns.iter().map(Column::storage).collect(), target })
    }

    pub fn pk_valid(&self) -> bool {
        !self.pk_invalid
    }

    /// RELKIND_PARTITIONED_TABLE
    pub fn partitioned(&self) -> bool {
        self.partition_by.is_some()
    }

    /// Where this table's columns are in one that inherits from it. None: in
    /// the same places, and it has no others
    pub fn map_to(&self, child: &Table) -> Option<Vec<usize>> {
        let map: Vec<usize> = self.columns.iter().map(|c| child.column_index(&c.name).unwrap_or(usize::MAX)).collect();
        let same = child.columns.len() == self.columns.len() && map.iter().enumerate().all(|(i, m)| i == *m);
        (!same).then_some(map)
    }

    /// The columns of the unique keys: changing them is what FOR KEY SHARE
    /// stops (HeapDetermineColumnsInfo's key_attrs)
    pub fn key_columns(&self) -> Vec<usize> {
        let mut v: Vec<usize> = self.unique.iter().filter(|u| !u.exclude).flat_map(|u| u.columns.clone()).chain(self.indexes.iter().filter(|i| i.unique && i.plain()).flat_map(|i| i.columns.clone())).collect();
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

    /// Are new rows looked at again after the statement, for foreign keys or
    /// deferrable constraints?
    pub fn checks_later(&self) -> bool {
        !self.fkeys.is_empty() || self.unique.iter().any(|u| u.deferrable)
    }

    /// The access method of an index, by its name
    pub fn index_method(&self, name: &str) -> u32 {
        let more = match self.indexes.iter().find(|i| i.name == name) {
            Some(i) => i.more.as_ref(),
            None => self.unique.iter().find(|u| u.primary).and_then(|u| u.more.as_ref()),
        };
        more.map_or(0, |m| m.method).max(crate::opclasscmds::BTREE)
    }

    /// The index backing a UNIQUE constraint, if it has one.
    pub fn constraint_index(&self, u: &UniqueConstraint) -> Option<&Index> {
        self.indexes.iter().find(|i| i.constraint && i.name == u.name)
    }
}

/// The catalog as seen by one statement's snapshot.
#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: Shared<Table>,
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
    pub views: Shared<View>,
    /// the types users made, and the row types of the tables and views
    pub types: std::sync::Arc<crate::pgtype::Types>,
    /// by oid
    pub functions: BTreeMap<u32, std::sync::Arc<crate::functions::Function>>,
    pub operators: std::sync::Arc<Vec<crate::pgcat::UserOper>>,
    pub casts: std::sync::Arc<Vec<crate::pgcat::UserCast>>,
    pub opclasses: std::sync::Arc<crate::opclasscmds::Classes>,
    /// text search: the objects of users
    pub tsearch: std::sync::Arc<Vec<crate::tsearch::objects::Object>>,
    /// by the oid of their table or view, in the order of their names
    pub triggers: BTreeMap<u32, std::sync::Arc<Vec<crate::trigger::Trigger>>>,
    /// the same of rules
    pub rewrites: BTreeMap<u32, std::sync::Arc<Vec<crate::rules::Rule>>>,
    /// by the oid of a table: what ANALYZE found
    pub stats: BTreeMap<u32, std::sync::Arc<crate::statistics::TableStats>>,
    /// the objects of CREATE STATISTICS, the oldest first
    pub statexts: Vec<crate::statext::Statext>,
    pub foreign: crate::foreign::Foreign,
    /// by name
    pub event_triggers: Vec<crate::event_trigger::EventTrigger>,
    pub tablespaces: Vec<crate::tablespace::Tablespace>,
    /// the comments on large objects
    pub large_comments: BTreeMap<u32, String>,
    /// by age
    pub publications: Vec<crate::publication::Publication>,
    pub subscriptions: Vec<crate::subscription::Subscription>,
    /// by the oid of a table: row-level security
    pub policies: BTreeMap<u32, std::sync::Arc<crate::policy::RowSecurity>>,
    /// by the oid of a table: the foreign keys (oid of the referencing table,
    /// name) whose triggers on it ALTER TABLE ... DISABLE TRIGGER ALL disabled
    pub keys_off: BTreeMap<u32, Vec<(u32, String)>>,
    /// the triggers that partitions have from above and say something about
    pub trigger_rows: std::collections::HashSet<(u32, String)>,
    /// the names of the tables, by oid
    pub oids: std::collections::HashMap<u32, String>,
    /// the tables that inherit from a table, and its partitions
    pub children: BTreeMap<u32, Vec<u32>>,
    /// the bounds of partitioned tables, as they are asked for
    pub bounds: crate::partition::Bounds,
    /// the expressions of indexes, as they are asked for
    pub index_rules: crate::indexing::Rules,
    /// where the tables are, for the planner to see how large they are
    pub storage: StorageRef,
}

#[derive(Clone, Default)]
pub struct StorageRef(pub Option<std::sync::Arc<crate::storage::Storage>>);

impl std::fmt::Debug for StorageRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("storage")
    }
}

/// Definitions by name. The catalog is read again after each DDL statement:
/// what did not change is shared with the one before
#[derive(Debug, Clone)]
pub struct Shared<T>(BTreeMap<String, std::sync::Arc<T>>);

impl<T> Default for Shared<T> {
    fn default() -> Self {
        Shared(BTreeMap::new())
    }
}

/// What is found by its name, but is not listed
pub trait Unlisted: Clone + 'static {
    fn unlisted(_name: &str) -> Option<&'static Self> {
        None
    }
}

impl Unlisted for View {}

impl Unlisted for Table {
    fn unlisted(name: &str) -> Option<&'static Table> {
        crate::large::table(name)
    }
}

impl<T: Unlisted> Shared<T> {
    pub fn get(&self, name: &str) -> Option<&T> {
        self.0.get(name).map(|t| &**t).or_else(|| T::unlisted(name))
    }
    pub fn get_mut(&mut self, name: &str) -> Option<&mut T> {
        self.0.get_mut(name).map(std::sync::Arc::make_mut)
    }
    pub fn insert(&mut self, name: String, t: T) {
        self.0.insert(name, std::sync::Arc::new(t));
    }
    pub fn share(&mut self, name: String, t: std::sync::Arc<T>) {
        self.0.insert(name, t);
    }
    pub fn remove(&mut self, name: &str) {
        self.0.remove(name);
    }
    pub fn contains_key(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }
    pub fn keys(&self) -> std::collections::btree_map::Keys<'_, String, std::sync::Arc<T>> {
        self.0.keys()
    }
    pub fn values(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator + Clone {
        self.0.values().map(|t| &**t)
    }
    pub fn arc(&self, name: &str) -> Option<&std::sync::Arc<T>> {
        self.0.get(name)
    }
    /// Without those that are not in the list
    pub fn only(&self, names: &std::collections::BTreeSet<String>) -> Shared<T> {
        Shared(names.iter().filter_map(|n| Some((n.clone(), self.0.get(n)?.clone()))).collect())
    }
    pub fn arcs(&self) -> impl Iterator<Item = &std::sync::Arc<T>> {
        self.0.values()
    }
    pub fn iter(&self) -> impl Iterator<Item = (&String, &T)> {
        self.0.iter().map(|(n, t)| (n, &**t))
    }
    pub fn len(&self) -> usize {
        self.0.len()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<T> std::ops::Index<&str> for Shared<T> {
    type Output = T;
    fn index(&self, name: &str) -> &T {
        &self.0[name]
    }
}

impl<T> std::ops::Index<&String> for Shared<T> {
    type Output = T;
    fn index(&self, name: &String) -> &T {
        &self.0[name.as_str()]
    }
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

    /// A view, or a materialized view as one: what has a _RETURN rule
    pub fn rule(&self, key: &str) -> Option<&View> {
        self.views.get(key).or_else(|| self.tables.get(key)?.matview.as_ref().map(|m| &m.view))
    }

    pub fn rules(&self) -> impl Iterator<Item = &View> {
        self.views.values().chain(self.tables.values().filter_map(|t| t.matview.as_ref().map(|m| &m.view)))
    }

    pub fn is_matview(&self, key: &str) -> bool {
        self.tables.get(key).is_some_and(|t| t.matview.is_some())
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
        Catalog { tables: Default::default(), broken: BTreeMap::new(), sequences: BTreeMap::new(), schemas: public_only(), twins: Default::default(), views: Default::default(), sec: Default::default(), types: Default::default(), functions: BTreeMap::new(), triggers: BTreeMap::new(), keys_off: BTreeMap::new(), ..Default::default() }
    }

    pub fn table_by_oid(&self, oid: u32) -> Option<&Table> {
        self.tables.get(self.oids.get(&oid).map(String::as_str).or_else(|| crate::large::name_of(oid))?)
    }

    /// find_inheritance_children()
    pub fn children_of(&self, oid: u32) -> impl Iterator<Item = &Table> {
        self.children.get(&oid).into_iter().flatten().filter_map(|c| self.table_by_oid(*c))
    }

    /// find_all_inheritors(): the table, then those below it, level by level
    pub fn inheritors<'c>(&'c self, t: &'c Table) -> Vec<&'c Table> {
        let mut out = vec![t];
        let mut k = 0;
        while k < out.len() {
            for c in self.children_of(out[k].oid) {
                if !out.iter().any(|o| o.oid == c.oid) {
                    out.push(c);
                }
            }
            k += 1;
        }
        out
    }

    /// The partitioned tables a partition belongs to, the nearest first
    pub fn ancestors(&self, t: &Table) -> Vec<&Table> {
        let mut out: Vec<&Table> = Vec::new();
        let mut at = t;
        while at.bound.is_some()
            && let Some(p) = at.parents.first().and_then(|o| self.table_by_oid(*o))
        {
            out.push(p);
            at = p;
        }
        out
    }

    /// After the tables are read: who inherits from whom, and what
    /// partitions have from the tables they belong to
    pub fn link_tables(&mut self) {
        self.oids = self.tables.values().map(|t| (t.oid, t.name.clone())).collect();
        for t in self.tables.values() {
            for p in &t.parents {
                self.children.entry(*p).or_default().push(t.oid);
            }
        }
        if self.children.is_empty() {
            return;
        }
        self.children.values_mut().for_each(|c| c.sort());
        // CloneForeignKeyConstraints()
        let mut add: Vec<(String, Vec<ForeignKey>)> = Vec::new();
        for t in self.tables.values().filter(|t| t.bound.is_some()) {
            let mut own = t.fkeys.clone();
            let n = own.len();
            for a in self.ancestors(t) {
                for fk in a.fkeys.iter().filter(|f| f.from == 0) {
                    let place = |c: &usize| t.column_index(&a.columns[*c].name);
                    let Some(columns) = fk.columns.iter().map(place).collect::<Option<Vec<_>>>() else { continue };
                    let new = ForeignKey { columns, del_set_cols: fk.del_set_cols.as_ref().map(|d| d.iter().filter_map(place).collect()), from: a.oid, own: false, ..fk.clone() };
                    // tryAttachPartitionForeignKey()
                    let same = |f: &ForeignKey| {
                        f.columns == new.columns && f.ref_table == new.ref_table && f.ref_columns == new.ref_columns && f.enforced == new.enforced && f.deferrable == new.deferrable && f.deferred == new.deferred && f.on_delete == new.on_delete && f.on_update == new.on_update && f.match_full == new.match_full
                    };
                    if let Some(f) = own.iter_mut().find(|f| same(f)) {
                        f.from = a.oid;
                        continue;
                    }
                    let mut name = new.name.clone();
                    let taken = |n: &str| own.iter().any(|f| f.name == n) || t.checks.iter().any(|c| c.name == n) || t.unique.iter().any(|u| u.name == n);
                    let mut k = 0;
                    while taken(&name) {
                        k += 1;
                        name = format!("{}{k}", new.name);
                    }
                    own.push(ForeignKey { name, ..new });
                }
            }
            if own.len() > n || own.iter().any(|f| f.from != 0) {
                add.push((t.name.clone(), own));
            }
        }
        // the identity columns of partitioned tables
        let mut identities: Vec<(String, usize, Column)> = Vec::new();
        for t in self.tables.values().filter(|t| t.bound.is_some()) {
            if let Some(root) = self.ancestors(t).last() {
                for rc in root.columns.iter().filter(|c| c.identity.is_some()) {
                    if let Some(i) = t.column_index(&rc.name) {
                        identities.push((t.name.clone(), i, rc.clone()));
                    }
                }
            }
        }
        for (n, i, rc) in identities {
            let x = &mut self.tables.get_mut(&n).expect("listed above").columns[i];
            (x.identity, x.seq, x.default) = (rc.identity, rc.seq, None);
            x.inh.identity = true;
        }
        for (n, fkeys) in add {
            self.tables.get_mut(&n).expect("listed above").fkeys = fkeys;
        }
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
            for ci in (0..t.columns.len()).filter(|&i| !t.columns[i].inh.identity) {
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
    /// Is it a composite type, which is a relation of its own in PostgreSQL?
    pub fn composite_named(&self, name: &str) -> bool {
        self.types.named(name).and_then(|o| self.types.get(o)).is_some_and(|t| t.own() && t.composite().is_some_and(|c| c.alone))
    }

    pub fn missing(&self, name: &str) -> crate::error::PgError {
        if self.composite_named(name) {
            return crate::error::PgError::new(crate::error::code::WRONG_OBJECT_TYPE, format!("cannot open relation \"{}\"", crate::names::bare(name))).with_detail("This operation is not supported for composite types.");
        }
        if self.views.contains_key(name) {
            return crate::error::PgError::new(crate::error::code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not a table"));
        }
        match self.broken.get(name) {
            Some(b) => crate::error::PgError::new("XX001", format!("the stored definition of relation \"{name}\" cannot be read: {}", b.why))
                .with_hint(format!("DROP {} \"{name}\" removes it.", if b.view { "VIEW" } else { "TABLE" })),
            None => crate::error::PgError::new(crate::error::code::UNDEFINED_TABLE, format!("relation \"{}\" does not exist", crate::names::dotted(name))),
        }
    }

    /// The foreign keys that the rows of a table count for: those that
    /// reference it, or a partitioned table that it belongs to, with the
    /// referenced columns here
    pub fn referencing_rows(&self, t: &Table) -> Vec<(&Table, &ForeignKey, Vec<usize>)> {
        let mut out = Vec::new();
        for name in std::iter::once(t.name.as_str()).chain(self.ancestors(t).iter().map(|a| a.name.as_str())) {
            for (c, fk) in self.referencing(name) {
                if let Some(cols) = fk.ref_columns.iter().map(|n| t.column_index(n)).collect::<Option<Vec<_>>>() {
                    out.push((c, fk, cols));
                }
            }
        }
        out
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
