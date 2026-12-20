//! Raw parse tree, the counterpart of include/nodes/parsenodes.h
//! (SelectStmt, InsertStmt, ColumnRef, A_Expr, FuncCall, ...).

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    Select(Box<SelectStmt>),
    Insert(InsertStmt),
    Update(UpdateStmt),
    Delete(DeleteStmt),
    CreateTable(CreateTableStmt),
    DropTable { names: Vec<String>, if_exists: bool },
    CreateIndex(CreateIndexStmt),
    DropIndex { names: Vec<String>, if_exists: bool },
    Truncate { names: Vec<String> },
    Begin,
    Commit,
    Rollback,
    /// SET name = value / SET name TO value (accepted, mostly ignored)
    Set { name: String, value: String },
    /// SHOW name
    Show { name: String },
    /// CHECKPOINT
    Checkpoint,
    /// EXPLAIN statement
    Explain(Box<Statement>),
    /// DEALLOCATE [PREPARE] name|ALL, DISCARD ALL|PLANS|...: accepted (tag only)
    Utility { tag: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct SelectStmt {
    pub distinct: bool,
    pub targets: Vec<SelectItem>,
    pub from: Vec<FromItem>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
    /// UNION / INTERSECT / EXCEPT chain
    pub set_op: Option<(SetOp, bool /* all */, Box<SelectStmt>)>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    /// `*` or `t.*`
    Star(Option<String>),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub enum FromItem {
    Table { name: String, alias: Option<String>, col_aliases: Vec<String> },
    /// alias is empty for an unaliased subquery (allowed since PG 16)
    Subquery { query: Box<SelectStmt>, alias: String, col_aliases: Vec<String> },
    Join { kind: JoinKind, left: Box<FromItem>, right: Box<FromItem>, on: Option<Expr>, using: Vec<String> },
    /// set-returning function in FROM: generate_series(1, 3) AS g(x)
    Function { name: String, args: Vec<Expr>, alias: Option<String>, col_aliases: Vec<String>, ordinality: bool },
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct InsertStmt {
    pub table: String,
    pub columns: Vec<String>,
    pub source: InsertSource,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    Values(Vec<Vec<Expr>>),
    Select(Box<SelectStmt>),
    DefaultValues,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UpdateStmt {
    pub table: String,
    pub alias: Option<String>,
    pub assignments: Vec<(String, Expr)>,
    pub where_clause: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DeleteStmt {
    pub table: String,
    pub alias: Option<String>,
    pub where_clause: Option<Expr>,
    pub returning: Vec<SelectItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateTableStmt {
    pub name: String,
    pub if_not_exists: bool,
    pub columns: Vec<ColumnDef>,
    /// table-level PRIMARY KEY (cols) / UNIQUE (cols)
    pub constraints: Vec<TableConstraint>,
    /// the statement's SQL text, stored in the catalog
    pub source: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndexStmt {
    /// None: derive "<table>_<cols>_idx" like ChooseRelationName()
    pub name: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub unique: bool,
    pub if_not_exists: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub type_name: TypeName,
    pub not_null: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub default: Option<Expr>,
    /// serial/bigserial: an implicit sequence default
    pub serial: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    PrimaryKey(Vec<String>),
    Unique(Vec<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TypeName {
    pub name: String,
    pub typmod: Option<u32>,
    /// second modifier, e.g. the scale of numeric(p, s)
    pub scale: Option<i32>,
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
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Literal),
    /// a, t.a
    ColumnRef(Vec<String>),
    Param(usize),
    /// Binary operator: + - * / % || = <> < <= > >= AND OR, LIKE, ILIKE
    BinaryOp { op: String, left: Box<Expr>, right: Box<Expr> },
    UnaryOp { op: String, expr: Box<Expr> },
    IsNull { expr: Box<Expr>, negated: bool },
    /// IS [NOT] TRUE/FALSE/UNKNOWN
    IsBool { expr: Box<Expr>, value: Option<bool>, negated: bool },
    IsDistinctFrom { left: Box<Expr>, right: Box<Expr>, negated: bool },
    Between { expr: Box<Expr>, low: Box<Expr>, high: Box<Expr>, negated: bool },
    InList { expr: Box<Expr>, list: Vec<Expr>, negated: bool },
    InSubquery { expr: Box<Expr>, query: Box<SelectStmt>, negated: bool },
    Exists { query: Box<SelectStmt>, negated: bool },
    ScalarSubquery(Box<SelectStmt>),
    Like { expr: Box<Expr>, pattern: Box<Expr>, case_insensitive: bool, negated: bool },
    Cast { expr: Box<Expr>, type_name: TypeName },
    Case { operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, else_expr: Option<Box<Expr>> },
    Func { name: String, args: Vec<Expr>, star: bool, distinct: bool, filter: Option<Box<Expr>> },
    /// DEFAULT keyword inside VALUES
    Default,
    /// ARRAY[a, b, c]
    Array(Vec<Expr>),
    /// ARRAY(SELECT ...)
    ArraySubquery(Box<SelectStmt>),
    /// expr[index]
    Subscript { expr: Box<Expr>, index: Box<Expr> },
    /// expr op ANY/ALL (array expression)
    AnyAll { op: String, left: Box<Expr>, right: Box<Expr>, all: bool },
    /// expr op ANY/ALL (subquery)
    AnyAllSubquery { op: String, left: Box<Expr>, query: Box<SelectStmt>, all: bool },
    /// expr COLLATE name
    Collate { expr: Box<Expr>, collation: String },
}
