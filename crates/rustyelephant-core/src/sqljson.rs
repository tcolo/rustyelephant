//! SQL/JSON: the constructors JSON(), JSON_SCALAR(), JSON_SERIALIZE(),
//! JSON_OBJECT(), JSON_ARRAY(), JSON_OBJECTAGG() and JSON_ARRAYAGG(), the
//! IS JSON predicate, the query functions JSON_EXISTS(), JSON_QUERY() and
//! JSON_VALUE(), and JSON_TABLE() (PostgreSQL 19.0).
//!
//! Here are the parse nodes (parsenodes.h), the expression nodes
//! (primnodes.h) and what the executor does with them (execExprInterp.c,
//! jsonpath_exec.c). parser/sqljson.rs reads the syntax (gram.y),
//! parse_expr/sqljson.rs makes the expression nodes (parse_expr.c,
//! parse_jsontable.c), and ruleutils/sqljson.rs prints them.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::json::{self, Jb, datum};
use crate::adt::jsonpath::JsonPath;
use crate::adt::jsonpath_exec as path;
use crate::ast::{Expr, Loc, SelectStmt, TypeName};
use crate::exec::ExecCtx;
use crate::error::{PgError, PgResult, code};
use crate::nodes::Node;
use crate::types::{DataType, Datum};
use std::sync::Arc;

const DUPLICATE_KEY: &str = "22030";
const MORE_THAN_ONE_ITEM: &str = "22034";
const NO_ITEM: &str = "22035";
const SCALAR_REQUIRED: &str = "2203F";

// ----------------------------------------------------------------------
// Parse nodes
// ----------------------------------------------------------------------

/// JsonFormatType
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatType {
    #[default]
    Default,
    Json,
    Jsonb,
}

/// JsonEncoding
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encoding {
    #[default]
    Default,
    Utf8,
    Utf16,
    Utf32,
}

impl Encoding {
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf16 => "UTF16",
            Encoding::Utf32 => "UTF32",
            _ => "UTF8",
        }
    }
}

/// JsonFormat
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Format {
    pub ty: FormatType,
    pub encoding: Encoding,
    pub loc: Loc,
}

impl Format {
    pub fn of(ty: FormatType) -> Format {
        Format { ty, ..Default::default() }
    }

    /// get_json_format()
    pub fn to_sql(self) -> String {
        let mut s = match self.ty {
            FormatType::Default => return String::new(),
            FormatType::Json => " FORMAT JSON".to_string(),
            FormatType::Jsonb => " FORMAT JSONB".to_string(),
        };
        if self.encoding != Encoding::Default {
            s.push_str(&format!(" ENCODING {}", self.encoding.name()));
        }
        s
    }
}

/// JsonValueExpr before parse analysis
#[derive(Debug, Clone, PartialEq)]
pub struct Value {
    pub expr: Expr,
    pub format: Format,
}

impl Value {
    fn to_sql(&self) -> String {
        format!("{}{}", self.expr.to_sql(), self.format.to_sql())
    }
}

/// JsonOutput: RETURNING
#[derive(Debug, Clone, PartialEq)]
pub struct Output {
    pub ty: TypeName,
    pub format: Format,
}

/// JsonBehaviorType
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BehaviorType {
    Null,
    Error,
    Empty,
    True,
    False,
    Unknown,
    EmptyArray,
    EmptyObject,
    Default,
}

impl BehaviorType {
    pub fn name(self) -> &'static str {
        match self {
            BehaviorType::Null => "NULL",
            BehaviorType::Error => "ERROR",
            BehaviorType::Empty => "EMPTY",
            BehaviorType::True => "TRUE",
            BehaviorType::False => "FALSE",
            BehaviorType::Unknown => "UNKNOWN",
            BehaviorType::EmptyArray => "EMPTY ARRAY",
            BehaviorType::EmptyObject => "EMPTY OBJECT",
            BehaviorType::Default => "DEFAULT",
        }
    }
}

/// JsonBehavior
#[derive(Debug, Clone, PartialEq)]
pub struct Behavior {
    pub ty: BehaviorType,
    pub expr: Option<Expr>,
    pub loc: Loc,
}

impl Behavior {
    fn to_sql(&self, on: &str) -> String {
        match &self.expr {
            Some(e) => format!(" DEFAULT {} ON {on}", e.to_sql()),
            None => format!(" {} ON {on}", self.ty.name()),
        }
    }
}

/// JsonWrapper
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Wrapper {
    #[default]
    Unspec,
    None,
    Conditional,
    Unconditional,
}

/// JsonQuotes
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quotes {
    #[default]
    Unspec,
    Keep,
    Omit,
}

/// JsonValueType: IS JSON ...
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemType {
    Any,
    Object,
    Array,
    Scalar,
}

impl ItemType {
    pub fn name(self) -> &'static str {
        match self {
            ItemType::Any => "",
            ItemType::Object => " OBJECT",
            ItemType::Array => " ARRAY",
            ItemType::Scalar => " SCALAR",
        }
    }
}

/// JsonExprOp, of a function
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuncOp {
    Exists,
    Query,
    Value,
}

impl FuncOp {
    pub fn name(self) -> &'static str {
        match self {
            FuncOp::Exists => "JSON_EXISTS",
            FuncOp::Query => "JSON_QUERY",
            FuncOp::Value => "JSON_VALUE",
        }
    }
}

/// JsonFuncExpr
#[derive(Debug, Clone, PartialEq)]
pub struct Func {
    pub op: FuncOp,
    /// None: the item is a row of JSON_TABLE()
    pub item: Option<Value>,
    pub path: Expr,
    pub passing: Vec<(String, Value)>,
    pub output: Option<Output>,
    pub wrapper: Wrapper,
    pub quotes: Quotes,
    pub on_empty: Option<Behavior>,
    pub on_error: Option<Behavior>,
    /// of JSON_TABLE()
    pub column: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsonExpr {
    /// JsonObjectConstructor
    Object { pairs: Vec<(Expr, Value)>, absent: bool, unique: bool, output: Option<Output> },
    /// JsonArrayConstructor
    Array { items: Vec<Value>, absent: bool, output: Option<Output> },
    /// JsonArrayQueryConstructor; `agg`: the subquery that does it
    ArrayQuery { query: Box<SelectStmt>, format: Format, absent: bool, output: Option<Output>, agg: Expr },
    /// JsonObjectAgg, JsonArrayAgg; `call`: the call of the aggregate for
    /// json, perhaps over a window
    Agg { call: Expr, object: bool, absent: bool, unique: bool, output: Option<Output> },
    /// a value in the call of one of these aggregates
    AggValue { value: Value, object: bool },
    /// JsonParseExpr: JSON()
    Parse { value: Value, unique: bool },
    /// JsonScalarExpr
    Scalar(Expr),
    /// JsonSerializeExpr
    Serialize { value: Value, output: Option<Output> },
    /// JsonIsPredicate
    Is { expr: Expr, item: ItemType, unique: bool },
    Func(Func),
}

impl JsonExpr {
    /// FigureColname()
    pub fn colname(&self) -> Option<&'static str> {
        Some(match self {
            JsonExpr::Object { .. } => "json_object",
            JsonExpr::Array { .. } | JsonExpr::ArrayQuery { .. } => "json_array",
            JsonExpr::Agg { object: true, .. } => "json_objectagg",
            JsonExpr::Agg { .. } => "json_arrayagg",
            JsonExpr::Parse { .. } => "json",
            JsonExpr::Scalar(_) => "json_scalar",
            JsonExpr::Serialize { .. } => "json_serialize",
            JsonExpr::Func(f) => match f.op {
                FuncOp::Exists => "json_exists",
                FuncOp::Query => "json_query",
                FuncOp::Value => "json_value",
            },
            JsonExpr::Is { .. } | JsonExpr::AggValue { .. } => return None,
        })
    }

    pub fn for_each_child(&self, f: &mut dyn FnMut(&Expr)) {
        match self {
            JsonExpr::Object { pairs, .. } => pairs.iter().for_each(|(k, v)| {
                f(k);
                f(&v.expr);
            }),
            JsonExpr::Array { items, .. } => items.iter().for_each(|v| f(&v.expr)),
            JsonExpr::ArrayQuery { agg, .. } => f(agg),
            JsonExpr::Agg { call, .. } => f(call),
            JsonExpr::Parse { value, .. } | JsonExpr::Serialize { value, .. } | JsonExpr::AggValue { value, .. } => f(&value.expr),
            JsonExpr::Scalar(expr) | JsonExpr::Is { expr, .. } => f(expr),
            JsonExpr::Func(x) => {
                x.item.iter().for_each(|v| f(&v.expr));
                f(&x.path);
                x.passing.iter().for_each(|(_, v)| f(&v.expr));
                [&x.on_empty, &x.on_error].into_iter().flatten().flat_map(|b| &b.expr).for_each(f);
            }
        }
    }

    pub fn for_each_child_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        match self {
            JsonExpr::Object { pairs, .. } => pairs.iter_mut().for_each(|(k, v)| {
                f(k);
                f(&mut v.expr);
            }),
            JsonExpr::Array { items, .. } => items.iter_mut().for_each(|v| f(&mut v.expr)),
            JsonExpr::ArrayQuery { agg, .. } => f(agg),
            JsonExpr::Agg { call, .. } => f(call),
            JsonExpr::Parse { value, .. } | JsonExpr::Serialize { value, .. } | JsonExpr::AggValue { value, .. } => f(&mut value.expr),
            JsonExpr::Scalar(expr) | JsonExpr::Is { expr, .. } => f(expr),
            JsonExpr::Func(x) => {
                x.item.iter_mut().for_each(|v| f(&mut v.expr));
                f(&mut x.path);
                x.passing.iter_mut().for_each(|(_, v)| f(&mut v.expr));
                [&mut x.on_empty, &mut x.on_error].into_iter().flatten().flat_map(|b| &mut b.expr).for_each(f);
            }
        }
    }

    pub fn for_each_type_mut(&mut self, f: &mut dyn FnMut(&mut TypeName)) {
        match self {
            JsonExpr::Object { output, .. } | JsonExpr::Array { output, .. } | JsonExpr::ArrayQuery { output, .. } | JsonExpr::Agg { output, .. } | JsonExpr::Serialize { output, .. } | JsonExpr::Func(Func { output, .. }) => {
                output.iter_mut().for_each(|o| f(&mut o.ty))
            }
            _ => {}
        }
    }

    /// SQL text that parses back to this
    pub fn to_sql(&self) -> String {
        let options = |object: bool, absent: bool, unique: bool, output: &Option<Output>| {
            let mut s = String::new();
            match (object, absent) {
                (true, true) => s.push_str(" ABSENT ON NULL"),
                (false, false) => s.push_str(" NULL ON NULL"),
                _ => {}
            }
            if unique {
                s.push_str(" WITH UNIQUE KEYS");
            }
            s + &returning(output)
        };
        let returning = |o: &Option<Output>| returning(o);
        match self {
            JsonExpr::Object { pairs, absent, unique, output } => {
                let v: Vec<String> = pairs.iter().map(|(k, v)| format!("({}) : {}", k.to_sql(), v.to_sql())).collect();
                let o = if pairs.is_empty() { returning(output) } else { options(true, *absent, *unique, output) };
                format!("JSON_OBJECT({}{o})", v.join(", "))
            }
            JsonExpr::Array { items, absent, output } => {
                let v: Vec<String> = items.iter().map(Value::to_sql).collect();
                let o = if items.is_empty() { returning(output) } else { options(false, *absent, false, output) };
                format!("JSON_ARRAY({}{o})", v.join(", "))
            }
            // (subqueries are rejected in stored expressions)
            JsonExpr::ArrayQuery { .. } => "NULL".into(),
            JsonExpr::Agg { call, object, absent, unique, output } => {
                let (call, window) = match call {
                    Expr::Over { func, window, .. } => (&**func, window.as_ref()),
                    c => (c, None),
                };
                let Expr::Func { args, filter, order_by, .. } = call else { return "NULL".into() };
                let v: Vec<String> = args.iter().map(|a| a.to_sql()).collect();
                let mut s = format!("{}({}", if *object { "JSON_OBJECTAGG" } else { "JSON_ARRAYAGG" }, if *object { v.join(" : ") } else { v.join(", ") });
                if !order_by.is_empty() {
                    let keys: Vec<String> = order_by.iter().map(|o| format!("{}{}", o.expr.to_sql(), if o.desc { " DESC" } else { "" })).collect();
                    s.push_str(&format!(" ORDER BY {}", keys.join(", ")));
                }
                s.push_str(&options(*object, *absent, *unique, output));
                s.push(')');
                if let Some(f) = filter {
                    s.push_str(&format!(" FILTER (WHERE {})", f.to_sql()));
                }
                if let Some(w) = window {
                    s.push_str(&format!(" OVER {}", w.to_sql()));
                }
                s
            }
            JsonExpr::AggValue { value, .. } => value.to_sql(),
            JsonExpr::Parse { value, unique } => format!("JSON({}{})", value.to_sql(), if *unique { " WITH UNIQUE KEYS" } else { "" }),
            JsonExpr::Scalar(e) => format!("JSON_SCALAR({})", e.to_sql()),
            JsonExpr::Serialize { value, output } => format!("JSON_SERIALIZE({}{})", value.to_sql(), returning(output)),
            JsonExpr::Is { expr, item, unique } => format!("({} IS JSON{}{})", expr.to_sql(), item.name(), if *unique { " WITH UNIQUE KEYS" } else { "" }),
            JsonExpr::Func(f) => {
                let mut s = format!("{}({}, {}", f.op.name(), f.item.as_ref().map(Value::to_sql).unwrap_or_default(), f.path.to_sql());
                if !f.passing.is_empty() {
                    let v: Vec<String> = f.passing.iter().map(|(n, v)| format!("{} AS {}", v.to_sql(), crate::pgcat::quote_identifier(n))).collect();
                    s.push_str(&format!(" PASSING {}", v.join(", ")));
                }
                s.push_str(&returning(&f.output));
                s.push_str(match f.wrapper {
                    Wrapper::Unspec => "",
                    Wrapper::None => " WITHOUT WRAPPER",
                    Wrapper::Conditional => " WITH CONDITIONAL WRAPPER",
                    Wrapper::Unconditional => " WITH UNCONDITIONAL WRAPPER",
                });
                s.push_str(match f.quotes {
                    Quotes::Unspec => "",
                    Quotes::Keep => " KEEP QUOTES",
                    Quotes::Omit => " OMIT QUOTES",
                });
                if let Some(b) = &f.on_empty {
                    s.push_str(&b.to_sql("EMPTY"));
                }
                if let Some(b) = &f.on_error {
                    s.push_str(&b.to_sql("ERROR"));
                }
                s + ")"
            }
        }
    }
}

fn returning(o: &Option<Output>) -> String {
    o.as_ref().map(|o| format!(" RETURNING {}{}", o.ty.to_sql(), o.format.to_sql())).unwrap_or_default()
}

/// JsonTableColumnType
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Ordinality,
    Regular,
    Exists,
    Formatted,
    Nested,
}

/// JsonTableColumn
#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub kind: ColumnKind,
    /// "" of a nested one
    pub name: String,
    pub ty: Option<TypeName>,
    pub format: Format,
    pub path: Option<(String, Loc)>,
    /// of a nested one
    pub path_name: Option<(String, Loc)>,
    pub wrapper: Wrapper,
    pub quotes: Quotes,
    pub on_empty: Option<Behavior>,
    pub on_error: Option<Behavior>,
    pub columns: Vec<Column>,
    pub loc: Loc,
}

/// JsonTable
#[derive(Debug, Clone, PartialEq)]
pub struct JsonTable {
    pub item: Value,
    pub path: (String, Loc),
    pub path_name: Option<String>,
    pub passing: Vec<(String, Value)>,
    pub columns: Vec<Column>,
    pub on_error: Option<Behavior>,
    pub lateral: bool,
    pub alias: Option<String>,
    pub col_aliases: Vec<String>,
    pub loc: Loc,
}

impl JsonTable {
    pub const NAME: &'static str = "json_table";

    pub fn refname(&self) -> &str {
        self.alias.as_deref().unwrap_or(Self::NAME)
    }

    pub fn for_each_expr<'a>(&'a self, f: &mut dyn FnMut(&'a Expr)) {
        fn columns<'a>(v: &'a [Column], f: &mut dyn FnMut(&'a Expr)) {
            for c in v {
                [&c.on_empty, &c.on_error].into_iter().flatten().flat_map(|b| &b.expr).for_each(&mut *f);
                columns(&c.columns, f);
            }
        }
        f(&self.item.expr);
        self.passing.iter().for_each(|(_, v)| f(&v.expr));
        columns(&self.columns, f);
    }

    pub fn for_each_expr_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        fn columns(v: &mut [Column], f: &mut dyn FnMut(&mut Expr)) {
            for c in v {
                [&mut c.on_empty, &mut c.on_error].into_iter().flatten().flat_map(|b| &mut b.expr).for_each(&mut *f);
                columns(&mut c.columns, f);
            }
        }
        f(&mut self.item.expr);
        self.passing.iter_mut().for_each(|(_, v)| f(&mut v.expr));
        columns(&mut self.columns, f);
    }

    pub fn for_each_type_mut(&mut self, f: &mut dyn FnMut(&mut TypeName)) {
        fn columns(v: &mut [Column], f: &mut dyn FnMut(&mut TypeName)) {
            for c in v {
                c.ty.iter_mut().for_each(&mut *f);
                columns(&mut c.columns, f);
            }
        }
        columns(&mut self.columns, f);
    }
}

// ----------------------------------------------------------------------
// Expression nodes
// ----------------------------------------------------------------------

/// JsonReturning
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Returning {
    /// 0: nothing is said about it
    pub ty: u32,
    pub typmod: i32,
    pub format: Format,
}

/// JsonConstructorType
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CtorKind {
    Object,
    Array,
    ArrayQuery,
    ObjectAgg,
    ArrayAgg,
    Parse,
    Scalar,
    Serialize,
}

/// JsonBehavior after parse analysis
#[derive(Debug, Clone, PartialEq)]
pub struct BehaviorNode {
    pub ty: BehaviorType,
    pub expr: Option<Node>,
    /// its value is json, for the type that is wanted
    pub coerce: bool,
}

/// JsonExpr
#[derive(Debug, Clone, PartialEq)]
pub struct FuncNode {
    pub op: FuncOp,
    /// None: the item is a row of JSON_TABLE()
    pub item: Option<Node>,
    pub format: Format,
    pub path: Node,
    pub passing: Vec<(String, Node)>,
    pub returning: Returning,
    pub wrapper: Wrapper,
    pub omit_quotes: bool,
    pub on_empty: Option<BehaviorNode>,
    pub on_error: BehaviorNode,
    /// the result is made of json (json_populate_type()), or by the input
    /// function of the type
    pub use_json: bool,
    pub use_io: bool,
    pub column: Option<String>,
}

/// TableFunc of JSON_TABLE()
#[derive(Debug, Clone, PartialEq)]
pub struct TableNode {
    pub item: Node,
    pub passing: Vec<(String, Node)>,
    pub on_error: BehaviorType,
    /// None: FOR ORDINALITY
    pub cols: Vec<(String, DataType, Option<Node>)>,
    pub plan: TablePlan,
}

/// JsonTablePlan
#[derive(Debug, Clone, PartialEq)]
pub enum TablePlan {
    /// JsonTablePathScan; the columns `cols.0..cols.1` are its own
    Scan { path: Arc<JsonPath>, name: String, cols: (usize, usize), child: Option<Box<TablePlan>> },
    /// JsonTableSiblingJoin
    Join(Box<TablePlan>, Box<TablePlan>),
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsonNode {
    /// JsonValueExpr
    Value { raw: Node, formatted: Node, format: Format },
    /// JsonConstructorExpr. `coercion` is over a CaseTestExpr
    Ctor { kind: CtorKind, args: Vec<Node>, func: Option<Node>, coercion: Option<Node>, returning: Returning, unique: bool, absent: bool, format: Format },
    /// JsonIsPredicate
    Is { arg: Node, item: ItemType, unique: bool, base: u32 },
    Func(FuncNode),
    Table(TableNode),
}

impl BehaviorNode {
    fn map(self, f: &mut dyn FnMut(&Node) -> Option<Node>) -> BehaviorNode {
        BehaviorNode { expr: self.expr.map(|e| e.map(f)), ..self }
    }
}

impl JsonNode {
    pub fn map(self, f: &mut dyn FnMut(&Node) -> Option<Node>) -> JsonNode {
        let named = |v: Vec<(String, Node)>, f: &mut dyn FnMut(&Node) -> Option<Node>| v.into_iter().map(|(n, x)| (n, x.map(f))).collect::<Vec<_>>();
        match self {
            JsonNode::Value { raw, formatted, format } => JsonNode::Value { raw: raw.map(f), formatted: formatted.map(f), format },
            JsonNode::Ctor { kind, args, func, coercion, returning, unique, absent, format } => JsonNode::Ctor {
                kind,
                args: args.into_iter().map(|a| a.map(f)).collect(),
                func: func.map(|x| x.map(f)),
                coercion,
                returning,
                unique,
                absent,
                format,
            },
            JsonNode::Is { arg, item, unique, base } => JsonNode::Is { arg: arg.map(f), item, unique, base },
            JsonNode::Func(x) => JsonNode::Func(FuncNode {
                item: x.item.map(|i| i.map(f)),
                path: x.path.map(f),
                passing: named(x.passing, f),
                on_empty: x.on_empty.map(|b| b.map(f)),
                on_error: x.on_error.map(f),
                ..x
            }),
            JsonNode::Table(t) => {
                let item = t.item.map(f);
                let passing = named(t.passing, f);
                JsonNode::Table(TableNode { item, passing, cols: t.cols.into_iter().map(|(n, ty, e)| (n, ty, e.map(|e| e.map(f)))).collect(), ..t })
            }
        }
    }

    /// contain_mutable_functions_walker(), of the node itself
    pub fn is_mutable(&self) -> bool {
        match self {
            JsonNode::Ctor { args, .. } => args.iter().any(|a| {
                // to_json_is_immutable()
                let ty = DataType::from_oid(crate::nodes::expr_type(a));
                !matches!(
                    ty.map(|t| crate::pgtype::base_type(&t)),
                    Some(
                        DataType::Bool | DataType::Json | DataType::Jsonb | DataType::Int2 | DataType::Int4 | DataType::Int8 | DataType::Float4 | DataType::Float8 | DataType::Numeric(_)
                            | DataType::Text | DataType::Varchar(_) | DataType::Char(_) | DataType::Name | DataType::Unknown | DataType::Basic(_) | DataType::Time(_) | DataType::TimeTz(_)
                    )
                )
            }),
            JsonNode::Func(f) => match &f.path {
                Node::Const { value: Datum::JsonPath(p), .. } => {
                    let mut m = Mutable { vars: &f.passing, current: Zone::Other, lax: p.lax, mutable: false };
                    m.walk(&p.expr);
                    m.mutable
                }
                Node::Const { value, .. } => !value.is_null(),
                _ => true,
            },
            _ => false,
        }
    }

    /// exprType()
    pub fn ty(&self) -> u32 {
        match self {
            JsonNode::Value { formatted, .. } => crate::nodes::expr_type(formatted),
            JsonNode::Ctor { returning, .. } => returning.ty,
            JsonNode::Is { .. } => crate::pgcat::BOOLOID,
            JsonNode::Func(x) => x.returning.ty,
            JsonNode::Table(_) => crate::pgcat::RECORDOID,
        }
    }

    /// exprTypmod()
    pub fn typmod(&self) -> i32 {
        match self {
            JsonNode::Value { formatted, .. } => crate::nodes::expr_typmod(formatted),
            JsonNode::Ctor { returning, .. } => returning.typmod,
            JsonNode::Func(x) => x.returning.typmod,
            JsonNode::Is { .. } | JsonNode::Table(_) => -1,
        }
    }
}

/// JsonPathDatatypeStatus
#[derive(Clone, Copy, PartialEq)]
enum Zone {
    Other,
    Unknown,
    With,
    Without,
}

/// JsonPathMutableContext
struct Mutable<'a> {
    vars: &'a [(String, Node)],
    current: Zone,
    lax: bool,
    mutable: bool,
}

impl Mutable<'_> {
    /// jspIsMutableWalker()
    fn walk(&mut self, first: &crate::adt::jsonpath::Item) -> Zone {
        use crate::adt::jsonpath::{Kind, Method as M, Op};
        let mut status = Zone::Other;
        let mut next = Some(first);
        while let Some(item) = next.filter(|_| !self.mutable) {
            match &item.kind {
                Kind::Current => status = self.current,
                Kind::Filter(a) => {
                    let outer = std::mem::replace(&mut self.current, status);
                    self.walk(a);
                    self.current = outer;
                }
                Kind::Variable(name) => {
                    if let Some((_, n)) = self.vars.iter().find(|v| v.0 == *name) {
                        status = match crate::nodes::expr_type(n) {
                            1082 | 1083 | 1114 => Zone::Without,
                            1266 | 1184 => Zone::With,
                            _ => Zone::Other,
                        };
                    }
                }
                Kind::Binary(op, l, r) => {
                    let (l, r) = (self.walk(l), self.walk(r));
                    let compares = matches!(op, Op::Equal | Op::NotEqual | Op::Less | Op::Greater | Op::LessOrEqual | Op::GreaterOrEqual);
                    self.mutable |= compares && l != Zone::Other && r != Zone::Other && (l == Zone::Unknown || r == Zone::Unknown || l != r);
                }
                Kind::Not(a) | Kind::IsUnknown(a) | Kind::Exists(a) | Kind::Plus(a) | Kind::Minus(a) | Kind::LikeRegex { expr: a, .. } => {
                    self.walk(a);
                }
                Kind::IndexArray(l) => {
                    for (from, to) in l {
                        if let Some(t) = to {
                            self.walk(t);
                        }
                        self.walk(from);
                    }
                    if !self.lax {
                        status = Zone::Other;
                    }
                }
                Kind::AnyArray if self.lax => {}
                Kind::Any(0, _) | Kind::Root | Kind::Null | Kind::String(_) | Kind::Numeric(_) | Kind::Bool(_) => {}
                Kind::Method(M::Datetime, args) => {
                    status = match args.first().map(|a| &a.kind) {
                        None => Zone::Unknown,
                        Some(Kind::String(s)) => match crate::adt::formatting_dch::has_zone(s) {
                            true => Zone::With,
                            false => Zone::Without,
                        },
                        Some(_) => Zone::Other,
                    }
                }
                Kind::Method(M::Time | M::Date | M::Timestamp | M::TimeTz | M::TimestampTz, _) => {
                    status = Zone::Without;
                    self.mutable = true;
                }
                _ => status = Zone::Other,
            }
            next = item.next.as_deref();
        }
        status
    }
}

// ----------------------------------------------------------------------
// Execution
// ----------------------------------------------------------------------

/// What the executor does with the arguments of a BExpr::SqlJson
#[derive(Debug, Clone, PartialEq)]
pub enum JsonOp {
    /// keys as text and values as json or jsonb, in turn
    Object { jsonb: bool, absent: bool, unique: bool },
    Array { jsonb: bool, absent: bool },
    /// JSON(... WITH UNIQUE KEYS)
    Parse { jsonb: bool },
    Is { item: ItemType, unique: bool, base: u32 },
    /// the argument itself
    Same,
    Func(FuncSpec),
    Table(TableSpec),
}

/// JsonExprState. The arguments are the item, the path, the values of the
/// variables, and what to take ON EMPTY and ON ERROR, if there is that
#[derive(Debug, Clone, PartialEq)]
pub struct FuncSpec {
    pub op: FuncOp,
    /// the names and types of the variables
    pub vars: Vec<(String, DataType)>,
    pub ty: DataType,
    pub wrapper: Wrapper,
    pub omit_quotes: bool,
    pub use_json: bool,
    pub use_io: bool,
    pub on_empty: Option<Act>,
    pub on_error: Act,
    pub column: Option<String>,
}

/// A JsonBehavior: `value`: it is among the arguments
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Act {
    pub ty: BehaviorType,
    pub value: bool,
    pub coerce: bool,
}

/// The arguments are the item, the values of the variables, and the
/// expressions of the columns
#[derive(Debug, Clone, PartialEq)]
pub struct TableSpec {
    pub vars: Vec<(String, DataType)>,
    pub error: bool,
    /// None: FOR ORDINALITY
    pub cols: Vec<Option<usize>>,
    pub plan: TablePlan,
}

/// The value of an argument
pub type Eval<'a> = dyn Fn(usize) -> PgResult<Datum> + 'a;

/// SOFT_ERROR_OCCURRED(): an error of an input function or of a domain,
/// which ON ERROR catches
fn is_soft(e: &PgError) -> bool {
    e.sqlstate.starts_with("22") || matches!(e.sqlstate, "23502" | "23514" | "42601" | "42704" | "42P01" | "54000" | "0A000")
}

pub fn eval(op: &JsonOp, arg: &Eval, column: &dyn Fn(usize, &Datum) -> PgResult<Datum>, ctx: &ExecCtx, count: usize) -> PgResult<Datum> {
    match op {
        JsonOp::Object { jsonb, absent, unique } => {
            let vals = (0..count).map(arg).collect::<PgResult<Vec<_>>>()?;
            json::build_object_worker(&vals, *jsonb, *absent, *unique)
        }
        JsonOp::Array { jsonb, absent } => {
            let mut vals = (0..count).map(arg).collect::<PgResult<Vec<_>>>()?;
            if *absent {
                vals.retain(|v| !v.is_null());
            }
            Ok(json::build_array(&vals, *jsonb))
        }
        JsonOp::Parse { jsonb } => match arg(0)? {
            Datum::Text(s) => {
                // json_validate(), jsonb_from_text()
                let n = json::parse(&s, true)?;
                if !json::unique_keys(&n) {
                    return Err(PgError::new(DUPLICATE_KEY, "duplicate JSON object key value"));
                }
                if *jsonb { Ok(datum(json::jsonb_in(&s)?)) } else { Ok(Datum::Text(s)) }
            }
            _ => Ok(Datum::Null),
        },
        JsonOp::Same => arg(0),
        JsonOp::Is { item, unique, base } => Ok(match arg(0)? {
            Datum::Null => Datum::Null,
            d => Datum::Bool(is_json(&d, *item, *unique, *base)),
        }),
        JsonOp::Func(f) => func(f, None, arg, ctx),
        JsonOp::Table(t) => {
            let Datum::Jsonb(doc) = arg(0)? else { return Ok(Datum::Null) };
            let mut vars = Vec::new();
            for (i, (n, ty)) in t.vars.iter().enumerate() {
                vars.push((n.clone(), path::Var::new(arg(1 + i)?, ty)?));
            }
            let mut rows = Vec::new();
            let mut state = TableState::new(&t.plan, t.cols.len());
            state.reset(&doc, &vars, t.error)?;
            while state.next(&vars, t.error)? {
                crate::interrupt::check_for_interrupts()?;
                let mut row = vec![Datum::Null; t.cols.len()];
                state.row(&mut |i, item, ordinal| {
                    row[i] = match t.cols[i] {
                        Some(a) => column(a, item)?,
                        None => Datum::Int4(ordinal),
                    };
                    Ok(())
                })?;
                rows.push(crate::types::RecordVal::of_type(row, 0));
            }
            Ok(Datum::Array(Arc::new(crate::types::ArrayVal::with_dims(rows, &[], crate::pgcat::RECORDOID))))
        }
    }
}

/// ExecEvalJsonIsPredicate()
fn is_json(d: &Datum, item: ItemType, unique: bool, base: u32) -> bool {
    let fits = |object: bool, array: bool| match item {
        ItemType::Any => true,
        ItemType::Object => object,
        ItemType::Array => array,
        ItemType::Scalar => !object && !array,
    };
    match d {
        Datum::Jsonb(j) => fits(matches!(**j, Jb::Obj(_)), matches!(**j, Jb::Arr(_))),
        Datum::Text(s) => {
            // (json is valid; only its first token is looked at)
            let first = s.trim_start_matches([' ', '\t', '\n', '\r']).chars().next();
            if !fits(first == Some('{'), first == Some('[')) {
                return false;
            }
            if unique {
                return json::parse(s, true).is_ok_and(|n| json::unique_keys(&n));
            }
            base != crate::pgcat::TEXTOID || json::parse(s, false).is_ok()
        }
        _ => false,
    }
}

/// The value of an item for JSON_VALUE() (ExecGetJsonValueItemString())
enum Outcome {
    Value(Datum),
    Empty,
    Error,
}

/// ExecEvalJsonExprPath() and the steps after it (ExecInitJsonExpr()).
/// `item`: the row of JSON_TABLE()
pub fn func(f: &FuncSpec, item: Option<&Datum>, arg: &Eval, ctx: &ExecCtx) -> PgResult<Datum> {
    let throw = f.on_error.ty == BehaviorType::Error;
    let item = match item {
        Some(d) => d.clone(),
        None => arg(0)?,
    };
    let p = if item.is_null() { Datum::Null } else { arg(1)? };
    let coerced = |d: Datum| -> PgResult<Outcome> {
        if !f.use_json {
            return Ok(Outcome::Value(d));
        }
        let r = match (&d, f.op) {
            (Datum::Bool(b), FuncOp::Exists) if crate::pgtype::base_type(&f.ty) == DataType::Int4 => {
                json::in_domain(d.clone(), &f.ty, ctx).map(|_| Datum::Int4(*b as i32))
            }
            (Datum::Bool(b), FuncOp::Exists) => json::populate_type(&datum(Jb::Bool(*b)), &f.ty, false, ctx),
            _ => json::populate_type(&d, &f.ty, f.omit_quotes, ctx),
        };
        match r {
            Ok(d) => Ok(Outcome::Value(d)),
            Err(e) if throw || !is_soft(&e) => Err(e),
            Err(_) => Ok(Outcome::Error),
        }
    };
    let out = match (&item, &p) {
        (Datum::Jsonb(j), Datum::JsonPath(p)) => {
            let mut vars = Vec::with_capacity(f.vars.len());
            for (i, (n, ty)) in f.vars.iter().enumerate() {
                vars.push((n.clone(), path::Var::new(arg(2 + i)?, ty)?));
            }
            match find(f, j, p, &vars, throw)? {
                Outcome::Value(d) => coerced(d)?,
                o => o,
            }
        }
        _ => coerced(Datum::Null)?,
    };
    // the arguments with what to take instead
    let at = 2 + f.vars.len();
    let instead = |act: &Act, on: &str, i: usize| -> PgResult<Datum> {
        if !act.value {
            return Ok(Datum::Null);
        }
        let r = arg(i).and_then(|d| if act.coerce { json::populate_type(&d, &f.ty, f.omit_quotes, ctx) } else { Ok(d) });
        r.map_err(|e| {
            if (throw && on == "ON EMPTY") || !is_soft(&e) || (!act.coerce && !crate::analyze::is_input_error(&e) && !e.sqlstate.starts_with("23")) {
                return e;
            }
            PgError::new(code::DATATYPE_MISMATCH, format!("could not coerce {on} expression ({}) to the RETURNING type", act.ty.name())).with_detail(e.message)
        })
    };
    match out {
        Outcome::Value(d) => Ok(d),
        Outcome::Empty => match &f.on_empty {
            Some(a) if a.ty != BehaviorType::Error => instead(a, "ON EMPTY", at),
            _ => Err(PgError::new(
                NO_ITEM,
                match &f.column {
                    Some(c) => format!("no SQL/JSON item found for specified path of column \"{c}\""),
                    None => "no SQL/JSON item found for specified path".to_string(),
                },
            )),
        },
        Outcome::Error => instead(&f.on_error, "ON ERROR", at + f.on_empty.is_some_and(|a| a.value) as usize),
    }
}

/// JsonPathExists(), JsonPathQuery(), JsonPathValue()
fn find(f: &FuncSpec, j: &Jb, p: &JsonPath, vars: &[(String, path::Var)], throw: bool) -> PgResult<Outcome> {
    use path::Got as Item;
    if f.op == FuncOp::Exists {
        return Ok(match path::exists(p, vars, j, throw)? {
            Some(b) => Outcome::Value(Datum::Bool(b)),
            None => Outcome::Error,
        });
    }
    let Some(mut found) = path::items(p, vars, j, throw)? else { return Ok(Outcome::Error) };
    if found.is_empty() {
        return Ok(Outcome::Empty);
    }
    if f.op == FuncOp::Query {
        if f.wrapper == Wrapper::Unconditional || (f.wrapper == Wrapper::Conditional && found.len() > 1) {
            return Ok(Outcome::Value(datum(Jb::Arr(found.into_iter().map(Item::into_jb).collect()))));
        }
        if found.len() > 1 {
            if !throw {
                return Ok(Outcome::Error);
            }
            let m = match &f.column {
                Some(c) => format!("JSON path expression for column \"{c}\" must return single item when no wrapper is requested"),
                None => "JSON path expression in JSON_QUERY must return single item when no wrapper is requested".to_string(),
            };
            return Err(PgError::new(MORE_THAN_ONE_ITEM, m).with_hint("Use the WITH WRAPPER clause to wrap SQL/JSON items into an array."));
        }
        return Ok(Outcome::Value(datum(found.remove(0).into_jb())));
    }
    let single = |state: &'static str| {
        if !throw {
            return Ok(Outcome::Error);
        }
        Err(PgError::new(
            state,
            match &f.column {
                Some(c) => format!("JSON path expression for column \"{c}\" must return single scalar item"),
                None => "JSON path expression in JSON_VALUE must return single scalar item".to_string(),
            },
        ))
    };
    if found.len() > 1 {
        return single(MORE_THAN_ONE_ITEM);
    }
    let item = found.remove(0);
    if matches!(&item, Item::Json(Jb::Arr(_) | Jb::Obj(_))) {
        return single(SCALAR_REQUIRED);
    }
    if matches!(&item, Item::Json(Jb::Null)) {
        return Ok(Outcome::Value(Datum::Null));
    }
    if f.use_json {
        return Ok(Outcome::Value(datum(item.into_jb())));
    }
    let text = match (&f.ty, item) {
        (DataType::Json | DataType::Jsonb, item) => item.into_jb().to_text(),
        (_, Item::Json(Jb::Str(s))) => s,
        (_, Item::Json(Jb::Bool(b))) => if b { "t" } else { "f" }.to_string(),
        (_, Item::Json(j)) => j.to_text(),
        (_, Item::Other(d, _)) => d.to_text().unwrap_or_default(),
    };
    if !f.use_io {
        return Ok(Outcome::Value(Datum::Text(text)));
    }
    match crate::types::datum_from_text(&text, &f.ty) {
        Ok(d) => Ok(Outcome::Value(d)),
        Err(e) if throw || !is_soft(&e) => Err(e),
        Err(_) => Ok(Outcome::Error),
    }
}

/// JsonTablePlanState
struct TableState<'p> {
    plan: &'p TablePlan,
    found: std::vec::IntoIter<Jb>,
    current: Option<Datum>,
    ordinal: i32,
    /// the nested plan, or the two of a join
    nested: Vec<TableState<'p>>,
}

type Vars<'a> = &'a [(String, path::Var)];

impl<'p> TableState<'p> {
    /// JsonTableInitPlan()
    fn new(plan: &'p TablePlan, n: usize) -> TableState<'p> {
        let nested = match plan {
            TablePlan::Scan { child, .. } => child.iter().map(|c| TableState::new(c, n)).collect(),
            TablePlan::Join(l, r) => vec![TableState::new(l, n), TableState::new(r, n)],
        };
        TableState { plan, found: vec![].into_iter(), current: None, ordinal: 0, nested }
    }

    /// JsonTableResetRowPattern(), JsonTableResetNestedPlan()
    fn reset(&mut self, item: &Jb, vars: Vars, error: bool) -> PgResult<()> {
        match self.plan {
            TablePlan::Scan { path: p, .. } => {
                // (of the nested ones, no error is thrown but by the same rule)
                let found = path::items(p, vars, item, error)?.unwrap_or_default();
                self.found = found.into_iter().map(path::Got::into_jb).collect::<Vec<_>>().into_iter();
                self.current = None;
                self.ordinal = 0;
                Ok(())
            }
            TablePlan::Join(..) => self.nested.iter_mut().try_for_each(|n| n.reset(item, vars, error)),
        }
    }

    /// JsonTablePlanNextRow()
    fn next(&mut self, vars: Vars, error: bool) -> PgResult<bool> {
        if let TablePlan::Join(..) = self.plan {
            // JsonTablePlanJoinNextRow()
            return Ok(self.nested[0].next(vars, error)? || self.nested[1].next(vars, error)?);
        }
        // JsonTablePlanScanNextRow()
        if self.current.is_some()
            && let Some(n) = self.nested.first_mut()
            && n.next(vars, error)?
        {
            return Ok(true);
        }
        let Some(j) = self.found.next() else {
            self.current = None;
            return Ok(false);
        };
        if let Some(n) = self.nested.first_mut() {
            n.reset(&j, vars, error)?;
            n.next(vars, error)?;
        }
        self.current = Some(datum(j));
        self.ordinal += 1;
        Ok(true)
    }

    /// JsonTableGetValue(), for all the columns
    fn row(&self, f: &mut dyn FnMut(usize, &Datum, i32) -> PgResult<()>) -> PgResult<()> {
        if let (TablePlan::Scan { cols, .. }, Some(d)) = (self.plan, &self.current) {
            for i in cols.0..cols.1 {
                f(i, d, self.ordinal)?;
            }
        }
        self.nested.iter().try_for_each(|n| n.row(f))
    }
}
