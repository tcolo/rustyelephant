//! Raw parse tree, the counterpart of include/nodes/parsenodes.h
//! (SelectStmt, InsertStmt, ColumnRef, A_Expr, FuncCall, ...).
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::tsearch::objects::Class as TsClass;
use crate::types::DataType;

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Select(Box<SelectStmt>),
    /// COPY
    Copy(Box<CopyStmt>),
    /// the data of a COPY FROM STDIN, once the client has sent it all
    /// (not produced by the parser)
    CopyFromData { stmt: Box<CopyStmt>, data: Vec<u8> },
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    Merge(Box<MergeStmt>),
    CreateFunction(Box<CreateFunctionStmt>),
    AlterFunction { kind: RoutineKind, name: FunctionRef, action: AlterFunctionAction },
    DropFunction { kind: RoutineKind, names: Vec<FunctionRef>, if_exists: bool, cascade: bool },
    /// DO [LANGUAGE name] 'body'; where the text starts, as body_at
    Do { language: String, body: String, at: Option<(usize, bool)> },
    CreateTrigger(Box<CreateTriggerStmt>),
    /// DROP TRIGGER [IF EXISTS] name ON table [CASCADE | RESTRICT]
    DropTrigger { name: String, table: String, if_exists: bool },
    /// ALTER TRIGGER name ON table RENAME TO new
    RenameTrigger { name: String, table: String, to: String },
    CreateRule(Box<CreateRuleStmt>),
    /// DROP RULE [IF EXISTS] name ON table [CASCADE | RESTRICT]
    DropRule { name: String, table: String, if_exists: bool },
    /// only as the action of a rule
    Notify { channel: String, payload: Option<String> },
    Listen { channel: String },
    /// None: UNLISTEN *
    Unlisten { channel: Option<String> },
    /// ALTER RULE name ON table RENAME TO new
    RenameRule { name: String, table: String, to: String },
    /// CREATE, ALTER or DROP POLICY
    Foreign(Box<ForeignStmt>),
    Publication(Box<PublicationStmt>),
    DropPublication { names: Vec<String>, if_exists: bool },
    Subscription(Box<SubscriptionStmt>),
    Policy(Box<PolicyStmt>),
    /// CALL name(args): an Expr::Func
    Call(Box<Expr>),
    CreateTable(CreateTableStmt),
    /// CREATE TABLE name [(columns)] AS query [WITH [NO] DATA], and
    /// SELECT ... INTO name
    CreateTableAs { name: String, if_not_exists: bool, columns: Vec<String>, query: Box<SelectStmt>, with_data: bool, select_into: bool, on_commit: OnCommit, options: Vec<crate::reloptions::RelOption>, tablespace: Option<String> },
    /// `foreign`: written DROP FOREIGN TABLE
    DropTable { names: Vec<String>, if_exists: bool, cascade: bool, foreign: bool },
    /// SET CONSTRAINTS { ALL | name, ... } { DEFERRED | IMMEDIATE }
    SetConstraints { names: Option<Vec<String>>, deferred: bool },
    CreateIndex(CreateIndexStmt),
    /// CREATE SCHEMA [IF NOT EXISTS] [name] [AUTHORIZATION role] [elements];
    /// each with the location of the name it makes, or is made on
    CreateSchema { name: Option<String>, owner: Option<RoleSpec>, if_not_exists: bool, elements: Vec<(Statement, Loc)> },
    DropSchema { names: Vec<String>, if_exists: bool, cascade: bool },
    /// ALTER SCHEMA name RENAME TO new, or OWNER TO role
    AlterSchema { name: String, rename: Option<String>, owner: Option<RoleSpec> },
    DropIndex { names: Vec<String>, if_exists: bool },
    AlterTable(AlterTableStmt),
    /// ALTER INDEX name RENAME TO new
    /// ALTER INDEX name ATTACH PARTITION index
    AttachIndex { index: String, partition: String, loc: Loc },
    AlterIndexRename { name: String, to: String, if_exists: bool },
    /// ALTER INDEX ... SET (...) and RESET (...)
    AlterIndexOptions { name: String, if_exists: bool, actions: Vec<AlterIndexAction> },
    /// TRUNCATE [TABLE] names [RESTART IDENTITY | CONTINUE IDENTITY] [CASCADE]
    /// `only`: the names after ONLY
    Truncate { names: Vec<String>, only: Vec<String>, cascade: bool, restart_identity: bool },
    /// CREATE SEQUENCE [IF NOT EXISTS] name [options]
    CreateSequence { name: String, if_not_exists: bool, options: Vec<SeqOption>, comment: Option<String> },
    /// COMMENT ON object IS 'text' | NULL
    Comment { on: CommentOn, text: Option<String> },
    /// ALTER SEQUENCE [IF EXISTS] name ...
    AlterSequence { name: String, if_exists: bool, action: AlterSeqAction },
    /// PREPARE name [(types)] AS statement
    Prepare { name: String, types: Vec<TypeName>, stmt: Box<Statement> },
    /// EXECUTE name [(args)]
    Execute { name: String, args: Vec<Expr> },
    /// DEALLOCATE [PREPARE] name | ALL (None)
    Deallocate { name: Option<String> },
    /// DECLARE name ... CURSOR [WITH HOLD] FOR query
    /// `scroll`: None if neither SCROLL nor NO SCROLL is given
    DeclareCursor { name: String, hold: bool, scroll: Option<bool>, binary: bool, insensitive: bool, query: Box<SelectStmt> },
    /// FETCH / MOVE [direction] [FROM | IN] name
    Fetch { name: String, dir: FetchDir, move_only: bool },
    /// CLOSE name | ALL (None)
    CloseCursor { name: Option<String> },
    /// SET TRANSACTION SNAPSHOT 'id'
    SetTransactionSnapshot { id: String },
    /// LOCK [TABLE] names [IN mode MODE] [NOWAIT]
    Lock { names: Vec<(String, Loc)>, only: Vec<String>, mode: crate::storage::LockMode, nowait: bool },
    /// CREATE [OR REPLACE] [TEMP] VIEW name [(columns)] AS query
    /// [WITH [CASCADED | LOCAL] CHECK OPTION]
    CreateView(Box<CreateViewStmt>),
    CreateMatView(Box<CreateMatViewStmt>),
    /// REFRESH MATERIALIZED VIEW [CONCURRENTLY] name [WITH [NO] DATA]
    RefreshMatView { name: String, concurrently: bool, with_data: bool },
    DropMatView { names: Vec<String>, if_exists: bool, cascade: bool },
    /// DROP VIEW [IF EXISTS] names [CASCADE | RESTRICT]
    DropView { names: Vec<String>, if_exists: bool, cascade: bool },
    /// DROP SEQUENCE [IF EXISTS] names [CASCADE | RESTRICT]
    DropSequence { names: Vec<String>, if_exists: bool, cascade: bool },
    CreateAggregate(Box<CreateAggregateStmt>),
    CreateOperator { name: String, defs: Vec<DefElem> },
    CreateCast(Box<CastStmt>),
    /// CLUSTER and REPACK
    Cluster(ClusterStmt),
    DropCast { source: TypeName, target: TypeName, if_exists: bool, cascade: bool },
    /// CREATE TEXT SEARCH PARSER, DICTIONARY, TEMPLATE, CONFIGURATION
    CreateTsObject { class: TsClass, name: String, defs: Vec<DefElem> },
    CreateConversion { name: String, default: bool, from: String, to: String, func: String },
    CreateCollation { name: String, defs: Vec<DefElem>, locs: Vec<Loc>, if_not_exists: bool },
    RefreshCollation { name: String },
    AlterTsDictionary { name: String, defs: Vec<DefElem> },
    AlterTsConfig(Box<AlterTsConfigStmt>),
    AlterTsObject { class: TsClass, name: String, action: AlterOpObject },
    DropTsObject { class: TsClass, names: Vec<String>, if_exists: bool, cascade: bool },
    CreateOpFamily { name: String, method: String },
    CreateOpClass(Box<CreateOpClassStmt>),
    AlterOpFamily { name: String, method: String, drop: bool, items: Vec<OpItem> },
    /// of a class, or a family
    AlterOpObject { class: bool, name: String, method: String, action: AlterOpObject },
    DropOpObject { class: bool, name: String, method: String, if_exists: bool, cascade: bool },
    CreateStats(Box<CreateStatsStmt>),
    AlterStats { name: String, if_exists: bool, action: StatsAction },
    DropStats { names: Vec<String>, if_exists: bool, cascade: bool },
    AlterOperator { op: OperatorRef, action: AlterOperatorAction },
    DropOperator { list: Vec<OperatorRef>, if_exists: bool, cascade: bool },
    /// CREATE TYPE and CREATE DOMAIN
    CreateType { name: String, def: TypeDef },
    AlterType { domain: bool, name: TypeName, action: AlterTypeAction },
    DropType { domain: bool, names: Vec<TypeName>, if_exists: bool, cascade: bool },
    /// `start`: written START TRANSACTION
    Begin { modes: Vec<TxnMode>, start: bool },
    /// SET TRANSACTION, or (session) SET SESSION CHARACTERISTICS AS
    /// TRANSACTION
    SetTransaction { session: bool, modes: Vec<TxnMode> },
    /// COMMIT / END [AND [NO] CHAIN]
    Commit { chain: bool },
    /// ROLLBACK / ABORT [AND [NO] CHAIN]
    Rollback { chain: bool },
    Savepoint { name: String },
    Release { name: String },
    RollbackTo { name: String },
    /// SET name = value / SET name TO value (accepted, mostly ignored)
    Set { name: String, value: String },
    /// SET LOCAL
    SetLocal { name: String, value: String },
    /// RESET name / RESET ALL (None)
    Reset { name: Option<String> },
    /// SHOW name
    Show { name: String },
    /// CREATE ROLE, USER (`user`) and GROUP
    CreateRole { user: bool, name: String, options: Vec<(RoleOption, Loc)> },
    /// `add`: ALTER GROUP ... ADD USER, or DROP USER
    AlterRole { role: RoleSpec, options: Vec<(RoleOption, Loc)>, add: Option<bool> },
    /// ALTER ROLE ... SET, and ALTER DATABASE ... SET
    AlterRoleSet { role: Option<RoleSpec>, database: Option<String>, setting: RoleSetting },
    RenameRole { from: String, to: String },
    DropRole { roles: Vec<RoleSpec>, if_exists: bool },
    /// GRANT and REVOKE of roles: options with their values and locations
    GrantRole { grant: bool, roles: Vec<AccessPriv>, grantees: Vec<RoleSpec>, options: Vec<(String, String, Loc)>, grantor: Option<RoleSpec>, cascade: bool },
    Grant(GrantStmt),
    /// ALTER DEFAULT PRIVILEGES
    DefaultPrivileges { roles: Vec<RoleSpec>, schemas: Vec<String>, action: GrantStmt },
    ReassignOwned { roles: Vec<RoleSpec>, to: RoleSpec },
    DropOwned { roles: Vec<RoleSpec>, cascade: bool },
    AlterDatabaseOwner { database: String, owner: RoleSpec },
    EventTrigger(Box<EventTriggerStmt>),
    Tablespace(Box<TablespaceStmt>),
    /// CREATE TABLE ... AS EXECUTE: a CreateTableAs whose query is still to
    /// come, and the Execute
    CreateAsExecute { into: Box<Statement>, stmt: Box<Statement> },
    /// ALTER TABLE ALL IN TABLESPACE ... SET TABLESPACE: kind is r, i or m
    MoveAll { kind: char, from: String, roles: Vec<RoleSpec>, to: String, nowait: bool },
    /// no command: the event triggers for a login
    Login,
    /// ALTER LARGE OBJECT ... OWNER TO
    AlterLargeObject { oid: u32, owner: RoleSpec },
    /// CHECKPOINT
    Checkpoint,
    /// VACUUM and ANALYZE: (table, columns, location)
    Reindex(ReindexStmt),
    Vacuum { vacuum: bool, full: bool, analyze: bool, skip_locked: bool, rels: Vec<(String, Vec<String>, Loc)>, only: Vec<String> },
    /// EXPLAIN [(options)] statement
    Explain { options: Vec<ExplainOption>, stmt: Box<Statement> },
    /// DEALLOCATE [PREPARE] name|ALL, DISCARD ALL|PLANS|...: accepted (tag only)
    Utility { tag: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum RoleRef {
    Name(String),
    /// CURRENT_ROLE, CURRENT_USER
    Current,
    Session,
    Public,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoleSpec {
    pub role: RoleRef,
    /// a special one as in messages
    pub shown: &'static str,
    pub loc: Loc,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoleFlag {
    Superuser,
    Inherit,
    CreateRole,
    CreateDb,
    Login,
    Replication,
    BypassRls,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RoleOption {
    Flag(RoleFlag, bool),
    Password(Option<String>),
    Limit(i64),
    ValidUntil(String),
    Members(Vec<RoleSpec>),
    Admins(Vec<RoleSpec>),
    InRoles(Vec<RoleSpec>),
    Sysid,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RoleSetting {
    Set(String, String),
    Reset(String),
    ResetAll,
}

/// One privilege of a GRANT, with columns; None: ALL
#[derive(Debug, Clone, PartialEq)]
pub struct AccessPriv {
    pub name: Option<String>,
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum GrantTarget {
    Relations(Vec<(String, Loc)>),
    Functions(Vec<FunctionRef>),
    Types(Vec<TypeName>),
    /// databases, schemas, languages, ...
    Names(Vec<String>),
    /// ALL ... IN SCHEMA
    AllIn(Vec<String>),
}

/// GrantStmt; `privileges` None: ALL
#[derive(Debug, Clone, PartialEq)]
pub struct GrantStmt {
    pub grant: bool,
    pub privileges: Option<Vec<AccessPriv>>,
    pub kind: crate::acl::Kind,
    pub target: GrantTarget,
    pub grantees: Vec<RoleSpec>,
    pub grant_option: bool,
    pub grantor: Option<RoleSpec>,
    pub cascade: bool,
}

/// an option of EXPLAIN: name, value, location
pub type ExplainOption = (String, Option<String>, Loc);

#[derive(Default, Debug, Clone, PartialEq)]
pub struct SelectStmt {
    /// VALUES with one row: the target list is what it has
    pub one_row: bool,
    pub distinct: bool,
    /// DISTINCT ON (expressions); empty for none
    pub distinct_on: Vec<Expr>,
    pub targets: Vec<SelectItem>,
    /// VALUES with several rows: all of them (`targets` is the first);
    /// empty for a SELECT
    pub values: Vec<Vec<Expr>>,
    pub from: Vec<FromItem>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    /// GROUP BY DISTINCT
    pub group_distinct: bool,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// UNION / INTERSECT / EXCEPT chain
    pub set_op: Option<(SetOp, bool /* all */, Box<SelectStmt>)>,
    /// WITH [RECURSIVE] ... in front of the statement
    pub with: Option<WithClause>,
    /// SELECT ... INTO name (only at the top of a statement)
    pub into: Option<(String, Loc)>,
    /// WINDOW name AS (...), ...
    pub window: Vec<WindowSpec>,
    /// FOR UPDATE and its relatives
    pub locking: Vec<LockingClause>,
}

pub use crate::storage::LockStrength;

/// LockingClause
#[derive(Debug, Clone, PartialEq)]
pub struct LockingClause {
    pub strength: LockStrength,
    /// OF these: the name, whether it was qualified, where; empty: all
    pub rels: Vec<(String, bool, Loc)>,
    pub wait: WaitPolicy,
}

/// LockWaitPolicy; of two clauses for one table the higher one counts
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WaitPolicy {
    Block,
    Skip,
    Error,
}

/// CopyStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CopyStmt {
    pub table: Option<String>,
    pub table_loc: Loc,
    /// COPY (query) TO
    pub query: Option<Box<SelectStmt>>,
    /// or INSERT, UPDATE, DELETE or MERGE
    pub dml: Option<Box<Statement>>,
    pub columns: Vec<String>,
    pub is_from: bool,
    pub is_program: bool,
    /// None: STDIN / STDOUT
    pub filename: Option<String>,
    pub options: Vec<CopyOption>,
    pub where_clause: Option<Expr>,
}

/// A COPY option (DefElem)
#[derive(Debug, Clone, PartialEq)]
pub struct CopyOption {
    pub name: String,
    pub arg: CopyArg,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CopyArg {
    None,
    Str(String),
    Num(String),
    Bool(bool),
    Star,
    List(Vec<String>),
}

/// WindowDef: a window specification (OVER (...), OVER name, or an entry
/// of the WINDOW clause)
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSpec {
    /// the window's own name (WINDOW clause, or OVER name)
    pub name: Option<String>,
    /// the existing window this one is based on: OVER (w ...)
    pub refname: Option<String>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderItem>,
    pub frame: Option<WindowFrame>,
    /// the '(' of the specification, or the name of OVER name
    pub loc: Loc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    Range,
    Rows,
    Groups,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    UnboundedPreceding,
    Preceding(Box<Expr>),
    CurrentRow,
    Following(Box<Expr>),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameExclude {
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

/// opt_frame_clause: the frame mode, its bounds (the end is CURRENT ROW
/// without BETWEEN) and its exclusion
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    pub mode: FrameMode,
    pub start: FrameBound,
    pub end: FrameBound,
    pub between: bool,
    pub exclude: FrameExclude,
}

impl FrameBound {
    pub fn to_sql(&self) -> String {
        match self {
            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
            FrameBound::Preceding(e) => format!("{} PRECEDING", e.to_sql()),
            FrameBound::CurrentRow => "CURRENT ROW".into(),
            FrameBound::Following(e) => format!("{} FOLLOWING", e.to_sql()),
            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
        }
    }
}

impl WindowSpec {
    pub fn to_sql(&self) -> String {
        if self.refname.is_none() && self.partition_by.is_empty() && self.order_by.is_empty() && self.frame.is_none()
            && let Some(n) = &self.name {
                return quote_id(n);
            }
        let mut parts = Vec::new();
        if let Some(r) = &self.refname {
            parts.push(quote_id(r));
        }
        if !self.partition_by.is_empty() {
            parts.push(format!("PARTITION BY {}", self.partition_by.iter().map(|e| e.to_sql()).collect::<Vec<_>>().join(", ")));
        }
        if !self.order_by.is_empty() {
            let items: Vec<String> = self.order_by.iter().map(|o| format!("{}{}", o.expr.to_sql(), if o.desc { " DESC" } else { "" })).collect();
            parts.push(format!("ORDER BY {}", items.join(", ")));
        }
        if let Some(f) = &self.frame {
            let mode = match f.mode {
                FrameMode::Range => "RANGE",
                FrameMode::Rows => "ROWS",
                FrameMode::Groups => "GROUPS",
            };
            let ext = if f.between { format!("BETWEEN {} AND {}", f.start.to_sql(), f.end.to_sql()) } else { f.start.to_sql() };
            let excl = match f.exclude {
                FrameExclude::NoOthers => "",
                FrameExclude::CurrentRow => " EXCLUDE CURRENT ROW",
                FrameExclude::Group => " EXCLUDE GROUP",
                FrameExclude::Ties => " EXCLUDE TIES",
            };
            parts.push(format!("{mode} {ext}{excl}"));
        }
        format!("({})", parts.join(" "))
    }
}

/// WithClause
#[derive(Debug, Clone, PartialEq)]
pub struct WithClause {
    pub recursive: bool,
    pub ctes: Vec<Cte>,
    /// while one of its data-modifying queries runs: the WITH clause that
    /// query is in, as far as it sees it
    pub outer: Option<Box<WithClause>>,
}

/// CommonTableExpr: name [(columns)] AS [[NOT] MATERIALIZED] (query)
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    pub name: String,
    pub columns: Vec<String>,
    /// [NOT] MATERIALIZED; None: not said
    pub materialized: Option<bool>,
    pub query: Box<SelectStmt>,
    /// INSERT, UPDATE, DELETE or MERGE instead of the query
    pub dml: Option<Box<Statement>>,
    /// what that returns, while the statement runs
    pub result: Option<CteResult>,
    pub search: Option<SearchClause>,
    pub cycle: Option<CycleClause>,
    pub loc: Loc,
}

/// CTESearchClause: SEARCH BREADTH | DEPTH FIRST BY columns SET seq
#[derive(Debug, Clone, PartialEq)]
pub struct SearchClause {
    pub breadth: bool,
    pub columns: Vec<String>,
    pub seq: String,
    pub loc: Loc,
}

/// CTECycleClause: CYCLE columns SET mark [TO value DEFAULT default]
/// USING path
#[derive(Debug, Clone, PartialEq)]
pub struct CycleClause {
    pub columns: Vec<String>,
    pub mark: String,
    pub value: Expr,
    pub default: Expr,
    pub path: String,
    pub loc: Loc,
}

/// What a data-modifying WITH query returns
#[derive(Debug, Clone, PartialEq)]
pub struct CteResult {
    /// None without RETURNING
    pub columns: Option<Vec<crate::plan::OutputColumn>>,
    /// None until it has run
    pub rows: Option<std::sync::Arc<Vec<crate::catalog::Row>>>,
}

impl WithClause {
    /// the first data-modifying query (hasModifyingCTE)
    pub fn modifying(&self) -> Option<&Cte> {
        self.ctes.iter().find(|c| c.dml.is_some())
    }
}

/// The first data-modifying query of an optional WITH clause
pub fn modifying(w: &Option<WithClause>) -> Option<&Cte> {
    w.as_ref().and_then(WithClause::modifying)
}

impl Statement {
    /// The WITH clause of a query or of INSERT, UPDATE or DELETE
    pub fn with(&self) -> Option<&WithClause> {
        match self {
            Statement::Select(s) => s.with.as_ref(),
            Statement::Insert(i) => i.with.as_ref(),
            Statement::Update(u) => u.with.as_ref(),
            Statement::Delete(d) => d.with.as_ref(),
            Statement::Merge(m) => m.with.as_ref(),
            _ => None,
        }
    }

    pub fn with_mut(&mut self) -> Option<&mut Option<WithClause>> {
        match self {
            Statement::Select(s) => Some(&mut s.with),
            Statement::Insert(i) => Some(&mut i.with),
            Statement::Update(u) => Some(&mut u.with),
            Statement::Delete(d) => Some(&mut d.with),
            Statement::Merge(m) => Some(&mut m.with),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*` or `t.*`, and where it starts and ends (TABLE t: the keyword)
    Star(Option<String>, (Loc, Loc)),
    Expr { expr: Expr, alias: Option<String> },
}

/// Another function of ROWS FROM(...)
#[derive(Debug, Clone, PartialEq)]
pub struct FuncItem {
    pub name: String,
    pub args: Vec<Expr>,
    pub col_defs: Vec<(String, TypeName, Loc)>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FromItem {
    Table { name: String, alias: Option<String>, col_aliases: Vec<String>, loc: Loc, only: bool },
    /// alias is empty for an unaliased subquery (allowed since PostgreSQL 16)
    Subquery { query: Box<SelectStmt>, alias: String, col_aliases: Vec<String>, lateral: bool },
    /// `natural`: NATURAL join, whose USING list is the common column names,
    /// and where the word is
    /// `alias`: (a JOIN b ...) AS x (c, d), and where; `using_alias`: USING (...) AS x
    Join { kind: JoinKind, left: Box<FromItem>, right: Box<FromItem>, on: Option<Expr>, using: Vec<String>, natural: Option<Loc>, alias: Option<(String, Vec<String>, Loc)>, using_alias: Option<String> },
    /// set-returning function in FROM: generate_series(1, 3) AS g(x)
    Function { name: String, args: Vec<Expr>, alias: Option<String>, col_aliases: Vec<String>, col_defs: Vec<(String, TypeName, Loc)>, ordinality: bool, loc: Loc, more: Vec<FuncItem> },
    JsonTable(Box<crate::sqljson::JsonTable>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
    /// None = default (NULLS LAST for ASC, NULLS FIRST for DESC)
    pub nulls_first: Option<bool>,
    /// ORDER BY ... USING operator: the operator and its location
    pub using: Option<(String, Loc)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub with: Option<WithClause>,
    pub table: String,
    /// location of the target relation
    pub table_loc: Loc,
    pub alias: Option<String>,
    pub columns: Vec<String>,
    pub column_locs: Vec<Loc>,
    /// what is behind the columns' names, as UpdateStmt::subscripts
    pub indirection: Vec<Vec<Expr>>,
    pub source: InsertSource,
    pub on_conflict: Option<Box<OnConflict>>,
    pub returning: Returning,
    /// OVERRIDING SYSTEM VALUE (Some(true)) / USER VALUE (Some(false))
    pub overriding: Option<bool>,
    /// not written by anybody: CREATE TABLE AS and its relatives fill their
    /// new table with it
    pub fills: bool,
}

/// transaction_mode_item
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TxnMode {
    Isolation(IsoLevel),
    ReadOnly(bool),
    Deferrable(bool),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum IsoLevel {
    ReadUncommitted,
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl IsoLevel {
    pub const ALL: [IsoLevel; 4] = [IsoLevel::Serializable, IsoLevel::RepeatableRead, IsoLevel::ReadCommitted, IsoLevel::ReadUncommitted];
    pub fn name(self) -> &'static str {
        match self {
            IsoLevel::ReadUncommitted => "read uncommitted",
            IsoLevel::ReadCommitted => "read committed",
            IsoLevel::RepeatableRead => "repeatable read",
            IsoLevel::Serializable => "serializable",
        }
    }
    /// IsolationUsesXactSnapshot(): one snapshot for the whole transaction
    pub fn one_snapshot(self) -> bool {
        matches!(self, IsoLevel::RepeatableRead | IsoLevel::Serializable)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConflictAction {
    Nothing,
    Update,
    Select,
}

/// OnConflictClause
#[derive(Debug, Clone, PartialEq)]
pub struct OnConflict {
    /// DO SELECT FOR ...
    pub lock: Option<LockStrength>,
    pub action: ConflictAction,
    pub infer: Option<InferClause>,
    /// SET and WHERE (DO SELECT has only the latter), as an UPDATE of the
    /// target
    pub update: UpdateStmt,
    pub loc: Loc,
}

/// InferClause: the unique index meant
/// What ALTER INDEX does beside RENAME and ATTACH PARTITION
#[derive(Debug, Clone, PartialEq)]
pub enum AlterIndexAction {
    /// SET (option, ...) and RESET
    Options { options: Vec<crate::reloptions::RelOption>, reset: bool },
    /// ALTER COLUMN n SET STATISTICS (None: DEFAULT)
    Statistics { column: Result<i64, String>, target: Option<i64> },
    Tablespace(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InferClause {
    pub elems: Vec<InferElem>,
    pub where_clause: Option<Expr>,
    /// ON CONSTRAINT
    pub constraint: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InferElem {
    pub expr: Expr,
    pub collation: Option<String>,
    pub opclass: Option<String>,
    /// ASC or DESC, and NULLS FIRST or LAST, which are errors
    pub ordering: bool,
    pub nulls: bool,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Select(Box<SelectStmt>),
    DefaultValues,
}

impl UpdateStmt {
    /// Is any column set to more than another column?
    pub fn computes(&self) -> bool {
        self.assignments.iter().any(|(_, e)| !matches!(e, Expr::ColumnRef(..)))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub with: Option<WithClause>,
    pub table: String,
    /// ONLY: without the tables that inherit from it
    pub only: bool,
    pub table_loc: Loc,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    /// location of each assignment's target
    pub target_locs: Vec<Loc>,
    /// the subscripts of each assignment's column: SET j['a'][0] = ...
    pub subscripts: Vec<Vec<Expr>>,
    /// SET (a, b) = (SELECT ...): the subquery and how many columns it is
    /// for, to check; the assignments have one subquery each
    pub multi: Vec<(usize, Expr)>,
    /// FROM
    pub from: Vec<FromItem>,
    pub where_clause: Option<Expr>,
    pub returning: Returning,
}

/// ReturningClause: RETURNING [WITH (OLD AS name, NEW AS name)] list. It
/// is used as that list, which is empty without the clause
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Returning {
    pub options: Vec<ReturningOption>,
    pub items: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReturningOption {
    /// NEW, not OLD
    pub new: bool,
    pub alias: String,
    pub loc: Loc,
}

impl std::ops::Deref for Returning {
    type Target = [SelectItem];
    fn deref(&self) -> &[SelectItem] {
        &self.items
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MergeStmt {
    pub with: Option<WithClause>,
    pub table: String,
    /// ONLY: without the tables that inherit from it
    pub only: bool,
    pub table_loc: Loc,
    pub alias: Option<String>,
    /// USING
    pub source: FromItem,
    pub on: Expr,
    pub when: Vec<MergeWhen>,
    pub returning: Returning,
}

/// MergeMatchKind
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MatchKind {
    Matched,
    NotMatchedBySource,
    NotMatchedByTarget,
}

/// MergeWhenClause: WHEN ... [AND condition] THEN action
#[derive(Debug, Clone, PartialEq)]
pub struct MergeWhen {
    pub kind: MatchKind,
    pub condition: Option<Expr>,
    pub action: MergeAction,
}

/// The statements are of the target, without anything MERGE does not have
#[derive(Debug, Clone, PartialEq)]
pub enum MergeAction {
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete,
    Nothing,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub with: Option<WithClause>,
    pub table: String,
    /// ONLY: without the tables that inherit from it
    pub only: bool,
    pub table_loc: Loc,
    pub alias: Option<String>,
    /// USING
    pub using: Vec<FromItem>,
    pub where_clause: Option<Expr>,
    pub returning: Returning,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub name: String,
    pub loc: Loc,
    pub on_commit: OnCommit,
    pub unlogged: bool,
    pub foreign: Option<Box<ForeignClause>>,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    /// table-level PRIMARY KEY (cols) / UNIQUE (cols)
    pub constraints: Vec<TableConstraint>,
    /// the statement's SQL text, stored in the catalog
    pub source: String,
    /// stored definitions: COMMENTS (...), the comments of the table
    pub comments: Vec<(crate::catalog::CommentTarget, String)>,
    pub likes: Vec<LikeClause>,
    /// INHERITS (parent, ...)
    pub inherits: Vec<(String, Loc)>,
    /// PARTITION OF parent
    pub of: Option<(String, Loc)>,
    /// OF type
    pub of_type: Option<TypeName>,
    /// stored definitions: TYPED oid
    pub typed: u32,
    /// FOR VALUES ... or DEFAULT
    pub bound: Option<BoundSpec>,
    /// PARTITION BY
    pub partition_by: Option<PartitionSpec>,
    /// stored definitions: PARENTS (oid, ...)
    pub parents: Vec<u32>,
    /// WITH (...)
    pub options: Vec<crate::reloptions::RelOption>,
    /// TABLESPACE; once it is known which one, its oid as a token
    pub tablespace: Option<String>,
    /// stored definitions: REPLICA IDENTITY FULL, NOTHING or by an INDEX
    pub replident: Option<char>,
    /// stored definitions: MATERIALIZED [EMPTY] AS query, the query and its
    /// text, and is it populated
    pub matview: Option<Box<(SelectStmt, String, bool)>>,
}

/// TableLikeClause: LIKE table INCLUDING ...
#[derive(Debug, Clone, PartialEq)]
pub struct LikeClause {
    /// how many columns are before it
    pub at: usize,
    pub table: String,
    pub loc: Loc,
    /// see like.rs
    pub options: u32,
}

/// PartitionSpec: PARTITION BY strategy (key, ...)
#[derive(Debug, Clone, PartialEq)]
pub struct PartitionSpec {
    /// 'r', 'l' or 'h'
    pub strategy: char,
    pub keys: Vec<PartElem>,
    pub loc: Loc,
}

/// PartitionElem: a column or an expression
#[derive(Debug, Clone, PartialEq)]
pub struct PartElem {
    pub name: Option<String>,
    pub expr: Option<Expr>,
    pub collation: Option<String>,
    pub opclass: Option<String>,
    pub loc: Loc,
}

/// PartitionBoundSpec
#[derive(Debug, Clone, PartialEq)]
pub struct BoundSpec {
    pub kind: BoundKind,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum BoundKind {
    Default,
    List(Vec<Expr>),
    Range(Vec<Expr>, Vec<Expr>),
    Hash { modulus: i32, remainder: i32 },
}

/// IndexElem: a column or an expression
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexElem {
    pub name: Option<String>,
    pub expr: Option<Expr>,
    pub collation: Option<String>,
    pub opclass: Option<String>,
    /// of the operator class
    pub params: Vec<crate::reloptions::RelOption>,
    pub desc: bool,
    /// NULLS FIRST or LAST, if given
    pub nulls_first: Option<bool>,
    /// WITH operator, in EXCLUDE
    pub excl: Option<ExclOp>,
    /// (only in stored definitions) attstattarget
    pub target: Option<i16>,
    pub loc: Loc,
}

/// The operator of a column of an exclusion constraint; in stored
/// definitions its oid
#[derive(Debug, Clone, PartialEq)]
pub enum ExclOp {
    Name(String),
    Oid(u32),
}

/// What an index and a key constraint have after their columns
#[derive(Debug, Clone, PartialEq, Default)]
pub struct IndexTail {
    /// INCLUDE (...)
    pub include: Vec<IndexElem>,
    pub nulls_not_distinct: bool,
    /// WITH (...)
    pub with: Vec<crate::reloptions::RelOption>,
    /// as of a table
    pub tablespace: Option<String>,
    /// stored definitions: the table's replica identity
    pub replident: bool,
    /// and is the table clustered by it?
    pub clustered: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    /// None: derive "<table>_<cols>_idx" like ChooseRelationName()
    pub name: Option<String>,
    pub table: String,
    /// USING; "": btree
    pub method: String,
    pub elems: Vec<IndexElem>,
    /// WHERE: the rows of a partial index
    pub pred: Option<Expr>,
    pub unique: bool,
    pub if_not_exists: bool,
    /// ON ONLY
    pub only: bool,
    /// stored definitions: see TableConstraint::parent
    pub parent: u32,
    /// stored definitions: not all partitions have one (not indisvalid)
    pub invalid: bool,
    /// stored definitions: WITHOUT OVERLAPS
    pub period: bool,
    pub tail: IndexTail,
}

/// SeqOptElem: an option of CREATE/ALTER SEQUENCE or of an identity
/// column (the DefElem list of the grammar)
#[derive(Debug, Clone, PartialEq)]
pub struct SeqOption {
    pub kind: SeqOpt,
    pub loc: Loc,
}

/// ON COMMIT of a temporary table
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OnCommit {
    /// not written
    #[default]
    None,
    Preserve,
    Delete,
    Drop,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SeqOpt {
    As(TypeName),
    /// NumericOnly arguments as written (ICONST or FCONST, sign included)
    Cache(String),
    Cycle(bool),
    Increment(String),
    /// None: NO MAXVALUE
    MaxValue(Option<String>),
    MinValue(Option<String>),
    OwnedBy(Vec<String>),
    SequenceName(Vec<String>),
    Start(String),
    /// None: RESTART without a value
    Restart(Option<String>),
    Logged,
    Unlogged,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterSeqAction {
    Options(Vec<SeqOption>),
    Rename(String),
    OwnerTo(RoleSpec),
    /// SET SCHEMA
    Schema(String),
}

/// CreateMatViewStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CreateMatViewStmt {
    pub name: String,
    pub if_not_exists: bool,
    pub unlogged: bool,
    pub columns: Vec<String>,
    pub query: SelectStmt,
    /// the query as written
    pub query_sql: String,
    pub with_data: bool,
    pub options: Vec<crate::reloptions::RelOption>,
    pub tablespace: Option<String>,
}

/// ViewStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CreateViewStmt {
    pub name: String,
    /// it will be temporary because of this (set by resolve.rs)
    pub temp_on: Option<String>,
    pub or_replace: bool,
    /// the column name list, if given
    pub columns: Vec<String>,
    /// stored definitions: each column's type
    pub col_types: Vec<TypeName>,
    /// (only in stored definitions) their collations
    pub col_collations: Vec<Option<String>>,
    pub query: SelectStmt,
    /// the query as written
    pub query_sql: String,
    /// WITH [CASCADED | LOCAL] CHECK OPTION: "cascaded" or "local"
    pub check_option: Option<String>,
    /// security_invoker, as written
    pub invoker: Option<String>,
    /// security_barrier
    pub barrier: Option<String>,
    /// stored definitions: DEFAULTS (column expression, ...)
    pub defaults: Vec<(String, Expr)>,
    /// stored definitions: COMMENTS (TABLE 'x', COLUMN "c" 'y')
    pub comments: Vec<(crate::catalog::CommentTarget, String)>,
}

/// fetch_args: how far FETCH / MOVE goes
#[derive(Debug, Clone, PartialEq)]
pub enum FetchDir {
    /// FORWARD n (None: ALL)
    Forward(Option<i64>),
    /// BACKWARD n (None: ALL)
    Backward(Option<i64>),
    Absolute(i64),
    Relative(i64),
}

/// The object of COMMENT ON
#[derive(Debug, Clone, PartialEq)]
pub enum CommentOn {
    Role(String),
    LargeObject(u32),
    Table(String),
    Column(String, String),
    Index(String),
    Sequence(String),
    View(String),
    ForeignTable(String),
    MatView(String),
    /// CONSTRAINT name ON table
    Constraint(String, String),
    Schema(String),
    Function(RoutineKind, FunctionRef),
    Operator(OperatorRef),
    Cast(TypeName, TypeName),
    /// OPERATOR CLASS, or FAMILY, name USING method
    OpObject { class: bool, name: String, method: String },
    Statistics(String),
    Publication(String),
    Subscription(String),
    TextSearch(TsClass, String),
    /// TRIGGER name ON table
    Trigger(String, String),
    /// RULE name ON table
    Rule(String, String),
    /// POLICY name ON table
    Policy(String, String),
    Type(TypeName),
    Domain(TypeName),
    DomainConstraint(String, TypeName),
}

/// The commands about event triggers
#[derive(Debug, Clone, PartialEq)]
pub struct TablespaceStmt {
    pub name: String,
    pub cmd: TablespaceCmd,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TablespaceCmd {
    Create { owner: Option<RoleSpec>, location: String, options: Vec<crate::reloptions::RelOption> },
    Drop { if_exists: bool },
    Rename(String),
    Owner(RoleSpec),
    Options { options: Vec<crate::reloptions::RelOption>, reset: bool },
    Comment(Option<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct EventTriggerStmt {
    pub name: String,
    pub cmd: EventTriggerCmd,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EventTriggerCmd {
    Create { event: String, when: Vec<(String, Vec<String>)>, func: String },
    /// tgenabled
    Enable(char),
    Rename(String),
    Owner(RoleSpec),
    /// with the names after the first one
    Drop { more: Vec<String>, if_exists: bool },
    Comment(Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum OptionAction {
    Unspecified,
    Set,
    Add,
    Drop,
}

/// generic_option_elem, alter_generic_option_elem
#[derive(Debug, Clone, PartialEq)]
pub struct GenericOption {
    pub action: OptionAction,
    pub name: String,
    pub value: String,
}

/// What CREATE FOREIGN TABLE has beyond CREATE TABLE
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignClause {
    pub server: String,
    pub options: Vec<GenericOption>,
    /// OPTIONS (...) of columns
    pub columns: Vec<(String, Vec<GenericOption>)>,
    /// stored definitions: what it is
    pub stored: Option<crate::foreign::ForeignTable>,
}

/// The commands of foreigncmds.c
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignStmt {
    pub cmd: ForeignCmd,
}

/// HANDLER, VALIDATOR and CONNECTION (None: NO ...)
pub type FdwFunctions = Vec<(String, Option<String>, Loc)>;

#[derive(Debug, Clone, PartialEq)]
pub enum ForeignCmd {
    CreateWrapper { name: String, functions: FdwFunctions, options: Vec<GenericOption> },
    AlterWrapper { name: String, functions: FdwFunctions, options: Vec<GenericOption> },
    CreateServer { name: String, if_not_exists: bool, ty: Option<String>, version: Option<String>, wrapper: String, options: Vec<GenericOption> },
    AlterServer { name: String, version: Option<Option<String>>, options: Vec<GenericOption> },
    CreateMapping { user: RoleSpec, server: String, if_not_exists: bool, options: Vec<GenericOption> },
    AlterMapping { user: RoleSpec, server: String, options: Vec<GenericOption> },
    DropMapping { user: RoleSpec, server: String, if_exists: bool },
    /// `wrapper`: or a server
    Drop { wrapper: bool, names: Vec<String>, if_exists: bool, cascade: bool },
    Rename { wrapper: bool, name: String, to: String },
    Owner { wrapper: bool, name: String, to: RoleSpec },
    Comment { wrapper: bool, name: String, text: Option<String> },
    /// IMPORT FOREIGN SCHEMA
    Import { server: String, schema: String },
}

/// CreatePublicationStmt, AlterPublicationStmt, RENAME and OWNER TO
#[derive(Debug, Clone, PartialEq)]
pub struct PublicationStmt {
    pub name: String,
    pub cmd: PublicationCmd,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PublicationCmd {
    Create { objects: PublicationObjects, options: Vec<(DefElem, Loc)> },
    Options(Vec<(DefElem, Loc)>),
    Objects(PubAction, PublicationObjects),
    Rename(String),
    Owner(RoleSpec),
}

/// CREATE, ALTER, DROP and COMMENT ON SUBSCRIPTION
#[derive(Debug, Clone, PartialEq)]
pub struct SubscriptionStmt {
    pub name: String,
    pub cmd: SubscriptionCmd,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubSource {
    Connection(String),
    Server(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SubscriptionCmd {
    Create { source: SubSource, publications: Vec<String>, options: Vec<(DefElem, Loc)> },
    Options(Vec<(DefElem, Loc)>),
    Source(SubSource),
    /// ADD (Some(true)), DROP or SET (None) PUBLICATION
    Publications { add: Option<bool>, publications: Vec<String>, options: Vec<(DefElem, Loc)> },
    Refresh(Vec<(DefElem, Loc)>),
    RefreshSequences,
    Enable(bool),
    Skip(Vec<(DefElem, Loc)>),
    Rename(String),
    Owner(RoleSpec),
    Drop { if_exists: bool },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PubAction {
    Add,
    Drop,
    Set,
}

/// FOR ...
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PublicationObjects {
    pub objects: Vec<PubObject>,
    pub all_tables: bool,
    pub all_sequences: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PubObject {
    Table(PubTable),
    /// TABLES IN SCHEMA
    Schema(String),
    CurrentSchema,
}

/// PublicationTable
#[derive(Debug, Clone, PartialEq)]
pub struct PubTable {
    pub name: String,
    pub only: bool,
    pub columns: Option<Vec<String>>,
    pub filter: Option<Expr>,
    /// in EXCEPT (...)
    pub except: bool,
}

/// CreatePolicyStmt, AlterPolicyStmt, and RENAME and DROP
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyStmt {
    pub name: String,
    pub table: String,
    pub cmd: PolicyCmd,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PolicyCmd {
    /// `command`: as polcmd
    Create { permissive: bool, command: char, roles: Vec<RoleSpec>, using: Option<crate::policy::Clause>, check: Option<crate::policy::Clause> },
    Alter { roles: Option<Vec<RoleSpec>>, using: Option<crate::policy::Clause>, check: Option<crate::policy::Clause> },
    Rename { to: String },
    Drop { if_exists: bool },
}

/// CreateTrigStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTriggerStmt {
    pub or_replace: bool,
    pub constraint: bool,
    pub name: String,
    pub timing: TriggerTiming,
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
    pub truncate: bool,
    /// UPDATE OF these
    pub columns: Vec<String>,
    pub table: String,
    /// FROM table, of a constraint trigger
    pub from: Option<String>,
    pub deferrable: bool,
    pub deferred: bool,
    /// REFERENCING: is it NEW, is it a TABLE, the name
    pub referencing: Vec<(bool, bool, String)>,
    /// FOR EACH ROW
    pub row: bool,
    pub when: Option<Expr>,
    pub func: String,
    pub args: Vec<String>,
}

/// RuleStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CreateRuleStmt {
    pub or_replace: bool,
    pub name: String,
    pub event: RuleEvent,
    pub table: String,
    pub table_loc: Loc,
    pub qual: Option<Expr>,
    pub instead: bool,
    /// empty: NOTHING
    pub actions: Vec<Statement>,
    /// the statement as written
    pub sql: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleEvent {
    Select,
    Update,
    Insert,
    Delete,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
}

/// ENABLE and DISABLE TRIGGER
#[derive(Debug, Clone, PartialEq)]
pub enum TriggerSet {
    Named(String),
    All,
    User,
}

/// GENERATED { ALWAYS | BY DEFAULT } AS IDENTITY [ ( options ) ]
#[derive(Debug, Clone, PartialEq)]
pub struct IdentitySpec {
    pub always: bool,
    pub options: Vec<SeqOption>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub type_name: TypeName,
    pub collate: Option<Collate>,
    pub not_null: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub default: Option<Expr>,
    /// serial/bigserial: an implicit sequence default
    pub serial: bool,
    /// CONSTRAINT names given for the column's PRIMARY KEY / UNIQUE
    pub pk_name: Option<String>,
    pub unique_name: Option<String>,
    /// (DEFERRABLE, INITIALLY DEFERRED) of PRIMARY KEY and of UNIQUE
    pub key_defer: [(bool, bool); 2],
    /// the rest of the two
    pub key_tail: [IndexTail; 2],
    /// serial ... SEQUENCE NAME x (written by ALTER TABLE renames)
    pub seq_name: Option<String>,
    /// GENERATED ALWAYS AS (default) STORED ('s') or VIRTUAL ('v')
    pub generated: Option<char>,
    /// GENERATED ... AS IDENTITY
    pub identity: Option<IdentitySpec>,
    /// stored definitions: OWNED SEQUENCE name [OID n] (options), the
    /// sequence the column owns
    pub owned_seq: Option<(String, Option<u32>, Vec<SeqOption>)>,
    pub owned_seq_comment: Option<String>,
    /// CONSTRAINT name NOT NULL
    pub not_null_name: Option<String>,
    /// column CHECK and REFERENCES constraints (their `columns` hold this
    /// column for REFERENCES)
    pub constraints: Vec<TableConstraint>,
    /// columnOptions of PARTITION OF: the type is the parent's
    pub typeless: bool,
    pub loc: Loc,
    pub inherited: Inherited,
    /// the same of its NOT NULL constraint
    pub not_null_inherited: Inherited,
    pub not_null_no_inherit: bool,
    /// (only in stored definitions)
    pub not_null_not_valid: bool,
    /// STORAGE and COMPRESSION
    pub storage: Option<String>,
    /// stored definitions
    pub tuning: crate::catalog::Tuning,
    pub compression: Option<String>,
}

/// Where a column or constraint comes from: how many parents have it
/// (attinhcount, coninhcount), and whether the table defines it itself
/// (attislocal, conislocal)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Inherited {
    pub count: u16,
    pub local: bool,
}

impl Default for Inherited {
    fn default() -> Self {
        Inherited { count: 0, local: true }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableConstraint {
    /// CONSTRAINT name, if given
    pub name: Option<String>,
    pub primary: bool,
    /// [CONSTRAINT name] NOT NULL column (table form, PostgreSQL 18+)
    pub not_null: bool,
    pub columns: Vec<String>,
    /// CHECK (expr)
    pub check: Option<Expr>,
    /// FOREIGN KEY (columns) REFERENCES ...
    pub fk: Option<ForeignKeyDef>,
    /// EXCLUDE: its index
    pub exclude: Option<Box<CreateIndexStmt>>,
    /// stored definitions: an EXCLUDE constraint, whose index is stored
    /// by itself
    pub excluded: bool,
    /// WITHOUT OVERLAPS, or PERIOD before the last column of a foreign key
    pub period: bool,
    /// a copy of another table's
    pub cloned: bool,
    pub tail: IndexTail,
    /// PRIMARY KEY or UNIQUE USING INDEX
    pub using_index: Option<String>,
    pub deferrable: bool,
    pub initially_deferred: bool,
    pub not_valid: bool,
    pub no_inherit: bool,
    /// [NOT] ENFORCED (PostgreSQL 18+)
    pub enforced: bool,
    /// the constraint's first token
    pub loc: Loc,
    pub inherited: Inherited,
    /// stored definitions: the oid of the partitioned table's index that the
    /// index of this one belongs to
    pub parent: u32,
    /// stored definitions: see Table::pk_invalid
    pub invalid: bool,
}

impl Default for TableConstraint {
    fn default() -> Self {
        TableConstraint {
            name: None,
            primary: false,
            not_null: false,
            columns: vec![],
            check: None,
            fk: None,
            exclude: None,
            excluded: false,
            period: false,
            cloned: false,
            tail: IndexTail::default(),
            using_index: None,
            deferrable: false,
            initially_deferred: false,
            not_valid: false,
            no_inherit: false,
            enforced: true,
            loc: Loc::NONE,
            inherited: Inherited::default(),
            parent: 0,
            invalid: false,
        }
    }
}

/// FKCONSTR_ACTION_*
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl FkAction {
    pub fn sql(self) -> &'static str {
        match self {
            FkAction::NoAction => "NO ACTION",
            FkAction::Restrict => "RESTRICT",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
            FkAction::SetDefault => "SET DEFAULT",
        }
    }
    /// pg_constraint.confupdtype / confdeltype
    pub fn code(self) -> char {
        match self {
            FkAction::NoAction => 'a',
            FkAction::Restrict => 'r',
            FkAction::Cascade => 'c',
            FkAction::SetNull => 'n',
            FkAction::SetDefault => 'd',
        }
    }
}

/// REFERENCES table [(columns)] [MATCH ...] [ON DELETE ...] [ON UPDATE ...]
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKeyDef {
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    /// PERIOD before the last referenced column
    pub period: bool,
    pub match_full: bool,
    pub on_delete: FkAction,
    pub on_update: FkAction,
    /// ON DELETE SET NULL / SET DEFAULT (columns)
    pub del_set_cols: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeName {
    pub name: String,
    pub typmod: Option<u32>,
    /// second modifier, e.g. the scale of numeric(p, s)
    pub scale: Option<i32>,
    /// location of the type name (typenameType() reports there)
    pub loc: Loc,
}

/// COLLATE name, in a definition
#[derive(Debug, Clone, PartialEq)]
pub struct Collate {
    pub name: String,
    pub loc: Loc,
}

/// What CREATE TYPE makes
#[derive(Debug, Clone, PartialEq)]
pub enum TypeDef {
    Shell,
    Enum(Vec<String>),
    Composite(Vec<TypeAttr>),
    Domain { ty: TypeName, collate: Option<Collate>, constraints: Vec<DomainConstraint> },
    /// AS RANGE: the attributes with their values, as written
    Range(Vec<RangeAttr>),
    /// with input and output functions
    Base(Vec<DefElem>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct RangeAttr {
    pub name: String,
    /// a type, or a name of something else, which is written the same way
    pub value: Option<TypeName>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeAttr {
    pub name: String,
    pub ty: TypeName,
    pub collate: Option<Collate>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DomainConstraint {
    pub name: Option<String>,
    pub kind: DomainConstraintKind,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DomainConstraintKind {
    Default(Expr),
    NotNull { no_inherit: bool },
    Null,
    Check { expr: Expr, not_valid: bool, no_inherit: bool },
    /// one that domains cannot have: the error's SQLSTATE and message
    Refused(&'static str, String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTypeAction {
    Rename(String),
    Owner(RoleSpec),
    Schema(String),
    // enums
    AddValue { label: String, if_not_exists: bool, neighbor: Option<String>, after: bool },
    RenameValue { from: String, to: String },
    // composite types
    Attributes(Vec<AttrCmd>),
    RenameAttribute { from: String, to: String, cascade: bool },
    // domains
    SetDefault(Option<Expr>),
    SetNotNull(bool),
    AddConstraint(DomainConstraint),
    DropConstraint { name: String, if_exists: bool, cascade: bool },
    ValidateConstraint(String),
    RenameConstraint { from: String, to: String },
}

#[derive(Debug, Clone, PartialEq)]
pub enum AttrCmd {
    Add { attr: TypeAttr, cascade: bool },
    Drop { name: String, if_exists: bool, cascade: bool },
    Alter { attr: TypeAttr, cascade: bool },
}

/// CreateFunctionStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CreateFunctionStmt {
    pub procedure: bool,
    pub or_replace: bool,
    pub name: String,
    pub params: Vec<FunctionParam>,
    /// RETURNS [SETOF] type
    pub returns: Option<(TypeName, bool)>,
    /// RETURNS TABLE (...): its columns are the last parameters
    pub table: bool,
    pub options: Vec<(FnOption, Loc)>,
    /// RETURN ... or BEGIN ATOMIC ... END
    pub body: Option<crate::functions::Body>,
    /// where the text of AS starts, and whether quotes in it are doubled;
    /// None if it is written in another way
    pub body_at: Option<(usize, bool)>,
    /// in stored definitions
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FunctionParam {
    pub name: String,
    /// as proargmodes
    pub mode: char,
    pub ty: TypeName,
    pub setof: bool,
    pub default: Option<Expr>,
    pub loc: Loc,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FnOption {
    Language(String),
    As(String, Option<String>),
    Window,
    Volatility(char),
    Strict(bool),
    Security(bool),
    Leakproof(bool),
    Parallel(String),
    Cost(f64),
    Rows(f64),
    /// rustyelephant extension, in stored definitions: pg_aggregate's row
    Aggregate(String),
    Support,
    /// SET name TO value; None: FROM CURRENT
    Set(String, Option<String>),
    /// RESET name, or RESET ALL
    Reset(Option<String>),
}

impl FnOption {
    /// DefElem.defname
    pub fn name(&self) -> &'static str {
        match self {
            FnOption::Language(_) => "language",
            FnOption::As(..) => "as",
            FnOption::Aggregate(_) => "aggregate",
            FnOption::Window => "window",
            FnOption::Volatility(_) => "volatility",
            FnOption::Strict(_) => "strict",
            FnOption::Security(_) => "security",
            FnOption::Leakproof(_) => "leakproof",
            FnOption::Parallel(_) => "parallel",
            FnOption::Cost(_) => "cost",
            FnOption::Rows(_) => "rows",
            FnOption::Support => "support",
            FnOption::Set(..) | FnOption::Reset(_) => "set",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RoutineKind {
    Function,
    Procedure,
    Routine,
    Aggregate,
}

impl RoutineKind {
    pub fn name(self) -> &'static str {
        match self {
            RoutineKind::Function => "function",
            RoutineKind::Procedure => "procedure",
            RoutineKind::Routine => "routine",
            RoutineKind::Aggregate => "aggregate",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateAggregateStmt {
    pub or_replace: bool,
    pub name: String,
    /// None in the old style, with BASETYPE
    pub args: Option<Vec<FunctionParam>>,
    /// the number of direct arguments; -1 without ORDER BY
    pub direct: i32,
    pub defs: Vec<DefElem>,
}

/// An element of a definition: name [= value]
#[derive(Debug, Clone, PartialEq)]
pub struct DefElem {
    pub name: String,
    pub arg: Option<DefArg>,
}

/// def_arg. A name can also be read as a type
#[derive(Debug, Clone, PartialEq)]
pub enum DefArg {
    Type { names: Option<String>, ty: TypeName, setof: bool },
    /// a reserved word, or NONE
    Word(String),
    Operator(String),
    Number(String),
    String(String),
}

/// operator_with_argtypes: None is NONE
#[derive(Debug, Clone, PartialEq)]
pub struct OperatorRef {
    pub name: String,
    pub left: Option<TypeName>,
    pub right: Option<TypeName>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateOpClassStmt {
    pub name: String,
    pub default: bool,
    pub ty: TypeName,
    pub method: String,
    pub family: Option<String>,
    pub items: Vec<OpItem>,
}

/// opclass_item and opclass_drop
#[derive(Debug, Clone, PartialEq)]
pub enum OpItem {
    /// `typed`: with its argument types; `sort`: FOR ORDER BY family
    Operator { number: i32, op: OperatorRef, typed: bool, sort: Option<String> },
    Function { number: i32, func: Option<FunctionRef>, types: Vec<TypeName> },
    Storage(TypeName),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterOpObject {
    Rename(String),
    Owner(RoleSpec),
    Schema(String),
}

/// ALTER TEXT SEARCH CONFIGURATION ... MAPPING
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTsConfigStmt {
    pub name: String,
    pub tokens: Vec<String>,
    pub action: TsMapping,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TsMapping {
    /// ADD, or ALTER, which replaces the list that there is
    With { dictionaries: Vec<String>, over: bool },
    Replace { old: String, new: String },
    Drop { if_exists: bool },
}

/// CREATE STATISTICS
#[derive(Debug, Clone, PartialEq)]
pub struct CreateStatsStmt {
    pub name: Option<String>,
    pub if_not_exists: bool,
    pub kinds: Vec<String>,
    /// StatsElem: a name or an expression
    pub elems: Vec<IndexElem>,
    /// FROM, if that is one table
    pub table: Option<String>,
    /// how many things FROM has
    pub tables: usize,
    pub comment: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StatsAction {
    /// SET STATISTICS; None: DEFAULT
    Target(Option<i32>),
    Object(AlterOpObject),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterOperatorAction {
    Set(Vec<DefElem>),
    Owner(RoleSpec),
    Schema(String),
}

/// ObjectWithArgs: name[(argtypes)], with the mode of each argument
#[derive(Debug, Clone, PartialEq)]
pub struct FunctionRef {
    pub name: String,
    pub args: Option<Vec<(char, TypeName)>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterFunctionAction {
    Options(Vec<(FnOption, Loc)>),
    Rename(String),
    Owner(RoleSpec),
    Schema(String),
}

/// ALTER TABLE name action, ...
#[derive(Debug, Clone, PartialEq)]
pub struct AlterTableStmt {
    /// written as ALTER VIEW
    pub view: bool,
    /// written as ALTER MATERIALIZED VIEW
    /// ALTER FOREIGN TABLE
    pub foreign: bool,
    pub matview: bool,
    pub only: bool,
    pub table: String,
    pub if_exists: bool,
    pub actions: Vec<AlterAction>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    AddColumn { col: ColumnDef, if_not_exists: bool },
    AddConstraint(TableConstraint),
    DropColumn { name: String, if_exists: bool, cascade: bool },
    DropConstraint { name: String, if_exists: bool, cascade: bool },
    ValidateConstraint { name: String },
    AlterType { column: String, type_name: TypeName, collate: Option<Collate>, using: Option<Expr>, loc: Loc },
    SetDefault { column: String, default: Option<Expr> },
    /// ALTER VIEW ... SET (option = ...) and RESET (None)
    SetViewOptions { options: Vec<(String, Option<String>)> },
    SetNotNull { column: String, not_null: bool },
    RenameColumn { from: String, to: String },
    RenameTable { to: String },
    RenameConstraint { from: String, to: String },
    /// ALTER COLUMN SET EXPRESSION AS (expr)
    SetExpression { column: String, expr: Expr },
    /// ALTER COLUMN SET STORAGE and SET COMPRESSION
    SetStorage { column: String, storage: String },
    /// SET STATISTICS n (None: DEFAULT)
    /// A number, for an index, has the character 1 before it
    SetStatistics { column: String, target: Option<i64> },
    /// SET and RESET (option, ...) of a column
    SetColumnOptions { column: String, options: Vec<crate::reloptions::RelOption>, reset: bool },
    SetTablespace(String),
    SetCompression { column: String, method: String },
    /// ALTER COLUMN DROP EXPRESSION [IF EXISTS]
    DropExpression { column: String, if_exists: bool },
    /// ALTER COLUMN ADD GENERATED ... AS IDENTITY [(options)]
    AddIdentity { column: String, always: bool, options: Vec<SeqOption> },
    /// ALTER COLUMN { SET GENERATED ... | SET option | RESTART [WITH n] } ...
    SetIdentity { column: String, always: Option<bool>, options: Vec<SeqOption> },
    /// ALTER COLUMN DROP IDENTITY [IF EXISTS]
    DropIdentity { column: String, if_exists: bool },
    /// SET SCHEMA
    SetSchema { schema: String },
    /// OWNER TO role
    OwnerTo { role: RoleSpec },
    /// ENABLE [REPLICA | ALWAYS] / DISABLE TRIGGER; the state, as tgenabled
    EnableTrigger { which: TriggerSet, state: char },
    /// the same of RULE; the state, as ev_enabled
    EnableRule { name: String, state: char },
    /// ENABLE, DISABLE, FORCE and NO FORCE ROW LEVEL SECURITY
    RowSecurity { what: &'static str, enabled: Option<bool>, forced: Option<bool> },
    /// SET (option = value, ...) and RESET (option, ...)
    SetRelOptions { options: Vec<crate::reloptions::RelOption>, reset: bool },
    /// REPLICA IDENTITY: 'd', 'f', 'n' or 'i' with the index
    ReplicaIdentity { kind: char, index: Option<String> },
    /// OPTIONS (...) of the foreign table, or of its column
    ForeignOptions { column: Option<String>, options: Vec<GenericOption> },
    /// SET LOGGED, SET UNLOGGED
    SetLogged(bool),
    /// INHERIT parent (true), NO INHERIT parent
    Inherit { parent: String, loc: Loc, on: bool },
    /// CLUSTER ON index, SET WITHOUT CLUSTER (mark); of CLUSTER and REPACK
    /// with `rewrite`
    Cluster { index: Option<String>, mark: bool, rewrite: bool },
    /// OF type
    OfType(TypeName),
    /// reloftype, after a change of the type too; 0: NOT OF
    Typed(u32),
    AttachPartition { table: String, loc: Loc, bound: BoundSpec },
    DetachPartition { table: String, loc: Loc, concurrently: bool, finalize: bool },
    /// ALTER CONSTRAINT name [NOT] ENFORCED, [NOT] DEFERRABLE [INITIALLY
    /// DEFERRED | IMMEDIATE], [NO] INHERIT
    AlterConstraint { name: String, enforced: Option<bool>, deferrable: Option<(bool, bool)>, no_inherit: Option<bool> },
}

impl TypeName {
    /// SQL text that parses back to this type name.
    pub fn to_sql(&self) -> String {
        let (base, arr) = match self.name.strip_suffix("[]") {
            Some(b) => (b, "[]"),
            None => (self.name.as_str(), ""),
        };
        let mods = match (self.typmod, self.scale) {
            (Some(p), Some(s)) => format!("({p},{s})"),
            (Some(p), None) => format!("({p})"),
            _ => String::new(),
        };
        let base = match base {
            "timestamptz" => format!("timestamp{mods} with time zone"),
            "timetz" => format!("time{mods} with time zone"),
            // a type that somebody made
            b if crate::pgtype::token_oid(b).is_some() => quote_id(b),
            b => format!("{b}{mods}"),
        };
        format!("{base}{arr}")
    }
}

fn quote_id(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn quote_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// An operator, or AND, OR and NOT
pub fn operator_sql(op: &str) -> String {
    match crate::names::explicit(op) {
        Some(s) => format!("OPERATOR({}.{})", quote_id(s), crate::names::bare(op)),
        None => op.to_uppercase(),
    }
}

/// A_Indices: [upper], or a slice [lower:upper] of which both may be missing
#[derive(Debug, Clone, PartialEq)]
pub struct Sub<T> {
    pub slice: bool,
    pub lower: Option<T>,
    pub upper: Option<T>,
}

impl<T> Sub<T> {
    pub fn each(&self) -> impl Iterator<Item = &T> {
        self.lower.iter().chain(self.upper.iter())
    }
    pub fn each_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.lower.iter_mut().chain(self.upper.iter_mut())
    }
    pub fn map<U>(self, f: &mut dyn FnMut(T) -> U) -> Sub<U> {
        Sub { slice: self.slice, lower: self.lower.map(&mut *f), upper: self.upper.map(&mut *f) }
    }
}

impl Expr {
    /// SQL text that parses back to the same expression (used to store
    /// definitions rewritten by ALTER TABLE). Fully parenthesized.
    pub fn to_sql(&self) -> String {
        let list = |v: &[Expr]| v.iter().map(|e| e.to_sql()).collect::<Vec<_>>().join(", ");
        match self {
            Expr::Literal(Literal::Null, _) => "NULL".into(),
            Expr::Literal(Literal::Bool(b), _) => if *b { "TRUE" } else { "FALSE" }.into(),
            Expr::Literal(Literal::BitString(s), _) => format!("{}'{}'", s[..1].to_uppercase(), &s[1..]),
            Expr::Literal(Literal::Integer(s), _) | Expr::Literal(Literal::Float(s), _) => {
                if s.starts_with('-') { format!("({s})") } else { s.clone() }
            }
            Expr::Literal(Literal::String(s), _) => quote_str(s),
            Expr::ColumnRef(parts, _) => parts.iter().map(|p| quote_id(p)).collect::<Vec<_>>().join("."),
            Expr::Param(n, _) => format!("${}", n + 1),
            Expr::BinaryOp { op, left, right, .. } => format!("({} {} {})", left.to_sql(), operator_sql(op), right.to_sql()),
            Expr::UnaryOp { op, expr, .. } => format!("({} {})", operator_sql(op), expr.to_sql()),
            Expr::IsNull { expr, negated, .. } => format!("({} IS {}NULL)", expr.to_sql(), if *negated { "NOT " } else { "" }),
            Expr::IsBool { expr, value, negated, .. } => format!(
                "({} IS {}{})",
                expr.to_sql(),
                if *negated { "NOT " } else { "" },
                match value {
                    Some(true) => "TRUE",
                    Some(false) => "FALSE",
                    None => "UNKNOWN",
                }
            ),
            Expr::IsDistinctFrom { left, right, negated, .. } => {
                format!("({} IS {}DISTINCT FROM {})", left.to_sql(), if *negated { "NOT " } else { "" }, right.to_sql())
            }
            Expr::Between { expr, low, high, negated, symmetric, .. } => format!(
                "({} {}BETWEEN {}{} AND {})",
                expr.to_sql(),
                if *negated { "NOT " } else { "" },
                if *symmetric { "SYMMETRIC " } else { "" },
                low.to_sql(),
                high.to_sql()
            ),
            Expr::InList { expr, list: l, negated, .. } => format!("({} {}IN ({}))", expr.to_sql(), if *negated { "NOT " } else { "" }, list(l)),
            Expr::Like { expr, pattern, case_insensitive, negated, .. } => format!(
                "({} {}{} {})",
                expr.to_sql(),
                if *negated { "NOT " } else { "" },
                if *case_insensitive { "ILIKE" } else { "LIKE" },
                pattern.to_sql()
            ),
            Expr::Cast { expr, type_name, .. } => format!("CAST({} AS {})", expr.to_sql(), type_name.to_sql()),
            Expr::Case { operand, whens, else_expr, .. } => {
                let mut s = String::from("CASE");
                if let Some(o) = operand {
                    s.push(' ');
                    s.push_str(&o.to_sql());
                }
                for (w, t) in whens {
                    s.push_str(&format!(" WHEN {} THEN {}", w.to_sql(), t.to_sql()));
                }
                if let Some(e) = else_expr {
                    s.push_str(&format!(" ELSE {}", e.to_sql()));
                }
                s.push_str(" END");
                s
            }
            Expr::Func { name, args, .. } if name == crate::grouping::GROUPING => format!("GROUPING({})", list(args)),
            Expr::Func { name, args, star, distinct, filter, order_by, sql_syntax, within, .. } => {
                let bare = name.strip_prefix("pg_catalog.").unwrap_or(name);
                // the grammar's own syntax, which parses back to the same call
                if *sql_syntax {
                    let a = |i: usize| format!("({})", args[i].to_sql());
                    let word = |i: usize| match &args[i] {
                        Expr::Literal(Literal::String(w), _) => Some(w.clone()),
                        _ => None,
                    };
                    let form = match (bare, args.len()) {
                        ("timezone", 2) => Some(format!("({} AT TIME ZONE {})", a(1), a(0))),
                        ("extract", 2) => word(0).map(|f| format!("EXTRACT({} FROM {})", quote_id(&f), a(1))),
                        ("substring", 2) => Some(format!("SUBSTRING({} FROM {})", a(0), a(1))),
                        ("substring", 3) => Some(format!("SUBSTRING({} FROM {} FOR {})", a(0), a(1), a(2))),
                        ("position", 2) => Some(format!("POSITION({} IN {})", a(1), a(0))),
                        ("overlay", 3) => Some(format!("OVERLAY({} PLACING {} FROM {})", a(0), a(1), a(2))),
                        ("overlay", 4) => Some(format!("OVERLAY({} PLACING {} FROM {} FOR {})", a(0), a(1), a(2), a(3))),
                        ("btrim" | "ltrim" | "rtrim", 1 | 2) => {
                            let how = match bare {
                                "btrim" => "BOTH",
                                "ltrim" => "LEADING",
                                _ => "TRAILING",
                            };
                            Some(if args.len() == 2 { format!("TRIM({how} {} FROM {})", a(1), a(0)) } else { format!("TRIM({how} FROM {})", a(0)) })
                        }
                        ("normalize", 1) => Some(format!("NORMALIZE({})", a(0))),
                        ("normalize", 2) => word(1).map(|f| format!("NORMALIZE({}, {f})", a(0))),
                        ("is_normalized", 1) => Some(format!("({} IS NORMALIZED)", a(0))),
                        ("is_normalized", 2) => word(1).map(|f| format!("({} IS {f} NORMALIZED)", a(0))),
                        _ => None,
                    };
                    if let Some(f) = form {
                        return f;
                    }
                }
                // SQL value functions are written without parentheses
                if args.is_empty()
                    && !*star
                    && matches!(
                        bare,
                        "current_date" | "current_time" | "current_timestamp" | "localtime" | "localtimestamp" | "current_user" | "session_user" | "current_role" | "current_catalog" | "user"
                    )
                {
                    return bare.to_uppercase();
                }
                let mut inner = if *star { "*".to_string() } else { format!("{}{}", if *distinct { "DISTINCT " } else { "" }, list(args)) };
                if !order_by.is_empty() {
                    let keys: Vec<String> = order_by
                        .iter()
                        .map(|o| {
                            let mut k = o.expr.to_sql();
                            if o.desc {
                                k.push_str(" DESC");
                            }
                            match o.nulls_first {
                                Some(true) => k.push_str(" NULLS FIRST"),
                                Some(false) => k.push_str(" NULLS LAST"),
                                None => {}
                            }
                            k
                        })
                        .collect();
                    inner.push_str(&format!("{} ORDER BY {}", if *within { ") WITHIN GROUP (" } else { "" }, keys.join(", ")));
                }
                let schema = if name.starts_with("pg_catalog.") { "pg_catalog.".to_string() } else { crate::names::of_call(name).0.map(|s| format!("{}.", quote_id(s))).unwrap_or_default() };
                let mut s = format!("{schema}{}({inner})", quote_id(crate::names::of_call(name).1));
                if let Some(f) = filter {
                    s.push_str(&format!(" FILTER (WHERE {})", f.to_sql()));
                }
                s
            }
            Expr::Default => "DEFAULT".into(),
            Expr::CurrentOf(c) => format!("CURRENT OF {}", quote_id(c)),
            Expr::Variadic(e) => format!("VARIADIC {}", e.to_sql()),
            Expr::NamedArg { name, arg, .. } => format!("{} => {}", crate::pgcat::quote_identifier(name), arg.to_sql()),
            Expr::Over { func, window, ignore_nulls } => {
                let mut s = func.to_sql();
                match ignore_nulls {
                    Some(true) => s.push_str(" IGNORE NULLS"),
                    Some(false) => s.push_str(" RESPECT NULLS"),
                    None => {}
                }
                if let Some(w) = window {
                    s.push_str(" OVER ");
                    s.push_str(&w.to_sql());
                }
                s
            }
            Expr::Array(items, _) => format!("ARRAY[{}]", list(items)),
            Expr::Subscript { expr, subs } => {
                let part = |e: &Option<Expr>| e.as_ref().map(|e| e.to_sql()).unwrap_or_default();
                let subs: String = subs.iter().map(|s| if s.slice { format!("[{}:{}]", part(&s.lower), part(&s.upper)) } else { format!("[{}]", part(&s.upper)) }).collect();
                format!("({}){subs}", expr.to_sql())
            }
            Expr::Assembled { .. } => "NULL".into(),
            Expr::Assigned { expr, .. } => expr.to_sql(),
            Expr::Field { expr, name, .. } => format!("({}).{}", expr.to_sql(), if name == "*" { "*".into() } else { quote_id(name) }),
            Expr::AnyAll { op, left, right, all, .. } => format!("({} {} {} ({}))", left.to_sql(), operator_sql(op), if *all { "ALL" } else { "ANY" }, right.to_sql()),
            Expr::Row { items, .. } => format!("ROW({})", list(items)),
            Expr::Json(j, _) => j.to_sql(),
            Expr::Collate { expr, collation, .. } => format!("({} COLLATE {})", expr.to_sql(), quote_id(collation)),
            // subqueries are rejected in stored expressions
            Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::ScalarSubquery(..) | Expr::ArraySubquery(..) | Expr::AnyAllSubquery { .. } => "NULL".into(),
        }
    }
}

impl TypeName {
    pub fn resolve(&self) -> crate::error::PgResult<crate::types::DataType> {
        crate::types::DataType::from_sql_name_mods(&self.name, self.typmod, self.scale)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Integer(String),
    Float(String),
    String(String),
    /// B'...' / X'...': the digits behind a leading b or x (BCONST, XCONST)
    BitString(String),
}

/// A token location: the 0-based character offset of the token in the
/// query string, or -1 (the `location` fields of parsenodes.h). Locations
/// never take part in comparisons, as in equal().
#[derive(Debug, Clone, Copy)]
pub struct Loc(pub i32);

impl Loc {
    pub const NONE: Loc = Loc(-1);
    pub fn get(self) -> Option<usize> {
        (self.0 >= 0).then_some(self.0 as usize)
    }
}

impl Default for Loc {
    fn default() -> Self {
        Loc::NONE
    }
}

impl PartialEq for Loc {
    fn eq(&self, _: &Loc) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    /// WHERE CURRENT OF a cursor
    CurrentOf(String),
    Literal(Literal, Loc),
    /// a, t.a
    ColumnRef(Vec<String>, Loc),
    Param(usize, Loc),
    /// Binary operator: + - * / % || = <> < <= > >= AND OR, LIKE, ILIKE;
    /// `loc`: the operator
    BinaryOp { op: String, left: Box<Expr>, right: Box<Expr>, loc: Loc },
    UnaryOp { op: String, expr: Box<Expr>, loc: Loc },
    /// `loc`: the IS keyword
    IsNull { expr: Box<Expr>, negated: bool, loc: Loc },
    /// IS [NOT] TRUE/FALSE/UNKNOWN
    IsBool { expr: Box<Expr>, value: Option<bool>, negated: bool, loc: Loc },
    IsDistinctFrom { left: Box<Expr>, right: Box<Expr>, negated: bool, loc: Loc },
    /// `loc`: the BETWEEN keyword
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool, symmetric: bool, loc: Loc },
    /// `loc`: the IN keyword
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool, loc: Loc },
    InSubquery { expr: Box<Expr>, query: Box<SelectStmt>, negated: bool, loc: Loc },
    Exists { query: Box<SelectStmt>, negated: bool, loc: Loc },
    ScalarSubquery(Box<SelectStmt>, Loc),
    /// `loc`: the LIKE keyword
    Like { expr: Box<Expr>, pattern: Box<Expr>, case_insensitive: bool, negated: bool, loc: Loc },
    /// `loc`: the :: or the CAST keyword
    Cast { expr: Box<Expr>, type_name: TypeName, loc: Loc },
    /// `loc`: the CASE keyword
    Case { operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, else_expr: Option<Box<Expr>>, loc: Loc },
    /// a function call; `sql_syntax`: written by the grammar for SQL
    /// syntax such as SUBSTRING(... FROM ...) (COERCE_SQL_SYNTAX);
    /// `loc`: the function name
/// name => value, in the arguments of a call (NamedArgExpr)
    NamedArg { name: String, arg: Box<Expr>, loc: Loc },
    /// `within`: `order_by` is that of WITHIN GROUP
    Func { name: String, args: Vec<Expr>, star: bool, distinct: bool, filter: Option<Box<Expr>>, order_by: Vec<OrderItem>, sql_syntax: bool, within: bool, loc: Loc },
    /// VARIADIC arg: the last argument of a call, passed as the variadic
    /// array itself
    Variadic(Box<Expr>),
    /// a function call with OVER and/or RESPECT/IGNORE NULLS (FuncCall's
    /// over and ignore_nulls); `func` is the Expr::Func
    Over { func: Box<Expr>, window: Option<Box<WindowSpec>>, ignore_nulls: Option<bool> },
    /// DEFAULT keyword inside VALUES
    Default,
    /// ARRAY[a, b, c]; `loc`: the ARRAY keyword
    Array(Vec<Expr>, Loc),
    /// ARRAY(SELECT ...)
    ArraySubquery(Box<SelectStmt>, Loc),
    /// expr[index]
    /// all the subscripts in a row; behind the name of a column that is
    /// assigned to, `expr` is only there for its place
    Subscript { expr: Box<Expr>, subs: Vec<Sub<Expr>> },
    /// a value for a column (of the type and name) that is put together
    /// from the parts an INSERT gives: transformAssignmentIndirection()
    Assembled { ty: TypeName, column: String, parts: Vec<(Vec<Expr>, Expr)> },
    /// a value for a column, of its type: what a rule puts in the place of
    /// a column of NEW (see rules.rs)
    Assigned { expr: Box<Expr>, ty: DataType, column: String },
    /// (row).field, (row).*; behind the name of a column that is assigned to
    /// (in subscripts), `expr` is DEFAULT
    Field { expr: Box<Expr>, name: String, loc: Loc },
    /// expr op ANY/ALL (array expression); `loc`: the operator
    AnyAll { op: String, left: Box<Expr>, right: Box<Expr>, all: bool, loc: Loc },
    /// ROW(a, b, ...) or (a, b, ...); `explicit`: written with ROW
    Row { items: Vec<Expr>, explicit: bool, loc: Loc },
    /// expr op ANY/ALL (subquery)
    AnyAllSubquery { op: String, left: Box<Expr>, query: Box<SelectStmt>, all: bool, loc: Loc },
    /// expr COLLATE name; `loc`: the COLLATE keyword
    Collate { expr: Box<Expr>, collation: String, loc: Loc, name_loc: Loc },
    /// one of the forms of SQL/JSON
    Json(Box<crate::sqljson::JsonExpr>, Loc),
}

impl Expr {
    /// Visit the direct child expressions (not subqueries), mutably
    pub fn for_each_child_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        match self {
            Expr::Literal(..) | Expr::ColumnRef(..) | Expr::Param(..) | Expr::Default | Expr::CurrentOf(_) | Expr::Exists { .. } | Expr::ScalarSubquery(..) | Expr::ArraySubquery(..) => {}
            Expr::BinaryOp { left, right, .. } | Expr::IsDistinctFrom { left, right, .. } | Expr::AnyAll { left, right, .. } => {
                f(left);
                f(right);
            }
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::IsBool { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Assigned { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::InSubquery { expr, .. }
            | Expr::NamedArg { arg: expr, .. }
            | Expr::Variadic(expr) => f(expr),
            Expr::AnyAllSubquery { left, .. } => f(left),
            Expr::Between { expr, low, high, .. } => {
                f(expr);
                f(low);
                f(high);
            }
            Expr::InList { expr, list, .. } => {
                f(expr);
                list.iter_mut().for_each(f);
            }
            Expr::Like { expr, pattern, .. } => {
                f(expr);
                f(pattern);
            }
            Expr::Case { operand, whens, else_expr, .. } => {
                if let Some(o) = operand {
                    f(o);
                }
                for (w, t) in whens {
                    f(w);
                    f(t);
                }
                if let Some(e) = else_expr {
                    f(e);
                }
            }
            Expr::Func { args, filter, order_by, .. } => {
                args.iter_mut().for_each(&mut *f);
                if let Some(x) = filter {
                    f(x);
                }
                for o in order_by {
                    f(&mut o.expr);
                }
            }
            Expr::Over { func, window, .. } => {
                f(func);
                if let Some(w) = window {
                    w.partition_by.iter_mut().for_each(&mut *f);
                    for o in w.order_by.iter_mut() {
                        f(&mut o.expr);
                    }
                }
            }
            Expr::Array(items, _) | Expr::Row { items, .. } => items.iter_mut().for_each(f),
            Expr::Json(j, _) => j.for_each_child_mut(f),
            Expr::Field { expr, .. } => f(expr),
            Expr::Assembled { parts, .. } => parts.iter_mut().for_each(|(p, v)| {
                p.iter_mut().for_each(&mut *f);
                f(v);
            }),
            Expr::Subscript { expr, subs } => {
                f(expr);
                subs.iter_mut().flat_map(|s| s.each_mut()).for_each(f);
            }
        }
    }
}

fn leftmost(a: Option<usize>, b: Option<usize>) -> Option<usize> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (x, None) => x,
        (None, y) => y,
    }
}

impl Expr {
    /// nodeFuncs.c exprLocation() for raw parse trees: the leftmost
    /// location of the construct
    pub fn location(&self) -> Option<usize> {
        match self {
            Expr::Literal(_, l) | Expr::ColumnRef(_, l) | Expr::Param(_, l) | Expr::Array(_, l) | Expr::Json(_, l) | Expr::Case { loc: l, .. } | Expr::Row { loc: l, .. } => l.get(),
            Expr::BinaryOp { left, loc, .. } | Expr::AnyAll { left, loc, .. } | Expr::IsDistinctFrom { left, loc, .. } => leftmost(loc.get(), left.location()),
            Expr::AnyAllSubquery { left, loc, .. } => leftmost(loc.get(), left.location()),
            Expr::UnaryOp { expr, loc, .. }
            | Expr::IsNull { expr, loc, .. }
            | Expr::IsBool { expr, loc, .. }
            | Expr::Between { expr, loc, .. }
            | Expr::InList { expr, loc, .. }
            | Expr::InSubquery { expr, loc, .. }
            | Expr::Like { expr, loc, .. }
            | Expr::Cast { expr, loc, .. }
            | Expr::Collate { expr, loc, .. } => leftmost(loc.get(), expr.location()),
            Expr::Func { args, loc, .. } => args.iter().fold(loc.get(), |acc, a| leftmost(acc, a.location())),
            Expr::NamedArg { loc, .. } => loc.get(),
            Expr::Variadic(e) | Expr::Subscript { expr: e, .. } | Expr::Field { expr: e, .. } | Expr::Assigned { expr: e, .. } => e.location(),
            Expr::Assembled { parts, .. } => parts.first().and_then(|p| p.1.location()),
            Expr::Over { func, .. } => func.location(),
            Expr::ScalarSubquery(_, l) | Expr::ArraySubquery(_, l) | Expr::Exists { loc: l, .. } => l.get(),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ReindexKind {
    Index,
    Table,
    Schema,
    System,
    Database,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ReindexStmt {
    pub kind: ReindexKind,
    /// DATABASE and SYSTEM may have none
    pub name: Option<String>,
    pub verbose: bool,
    pub concurrently: bool,
    pub tablespace: Option<String>,
}

/// CreateCastStmt
#[derive(Debug, Clone, PartialEq)]
pub struct CastStmt {
    pub source: TypeName,
    pub target: TypeName,
    pub func: Option<FunctionRef>,
    pub inout: bool,
    /// castcontext: 'i', 'a' or 'e'
    pub context: char,
}

/// RepackStmt
#[derive(Debug, Clone, PartialEq)]
pub struct ClusterStmt {
    pub repack: bool,
    pub table: Option<String>,
    pub index: Option<String>,
    /// by an index, the one of last time if it is not named
    pub using: bool,
}
