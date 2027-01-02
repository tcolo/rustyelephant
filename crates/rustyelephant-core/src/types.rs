//! Data types and datums. Mirrors the role of src/backend/utils/adt/*:
//! each type has an input function (text -> datum), an output function
//! (datum -> text), comparison and cast rules.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::datetime::Interval;
use crate::numeric::Numeric;
use crate::pg_err;
use std::cmp::Ordering;
use std::fmt;

/// SQL data types. `Unknown` is the type of an untyped string literal or
/// parameter, which is resolved from context exactly as in PostgreSQL
/// (see parse_coerce.c).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum DataType {
    Bool,
    Int2,
    Int4,
    Int8,
    Float4,
    Float8,
    /// the void pseudo-type (results of functions like setseed())
    Void,
    /// numeric(precision, scale); None = unconstrained
    Numeric(Option<(u32, i32)>),
    Text,
    Varchar(Option<u32>),
    Char(u32),
    Date,
    /// time(p) without time zone
    Time(Option<u32>),
    TimeTz(Option<u32>),
    /// timestamp(p) without time zone
    Timestamp(Option<u32>),
    /// timestamp(p) with time zone
    TimestampTz(Option<u32>),
    Interval,
    /// oid, and the reg* aliases that print as names
    Oid,
    Reg(RegKind),
    /// name: identifier type, at most 63 bytes
    Name,
    /// "char": a single byte
    QChar,
    /// pg_node_tree: stored expressions (kept as SQL text here)
    NodeTree,
    /// pg_ndistinct, pg_dependencies (their text) and pg_mcv_list (its
    /// bytes), by oid
    Statistics(u32),
    /// aclitem: a grant (kept as its text here)
    AclItem,
    /// one-dimensional array of the element type
    Array(Box<DataType>),
    /// int2vector / oidvector: zero-based vectors used in pg_index
    Int2Vector,
    OidVector,
    /// json: validated text
    Json,
    Jsonb,
    JsonPath,
    TsVector,
    TsQuery,
    /// record: an anonymous row (ROW(...))
    Record,
    /// bit(n); 0: no length modifier
    Bit(u32),
    /// bit varying(n)
    Varbit(Option<u32>),
    /// bytea: a byte string
    Bytea,
    /// point, lseg, path, box, polygon, line and circle
    Geo(crate::adt::geo::GeoType),
    /// uuid, inet, macaddr, money, xid and other small ones
    Basic(crate::adt::basic::BasicType),
    Unknown,
    /// the types that users make, by oid (see pgtype.rs)
    Enum(u32),
    Domain(u32),
    /// with input and output functions: a value looks like one of a
    /// built-in type (pgtype::form())
    Base(u32),
    /// also the row type of a table or view
    Composite(u32),
    /// built-in or a user's, by oid (see adt/rangetypes.rs)
    Range(u32),
    Multirange(u32),
}

/// The reg* object identifier types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RegKind {
    Class,
    Type,
    Proc,
    /// regprocedure
    Procedure,
    Namespace,
    Role,
    Oper,
    Operator,
    /// regconfig, regdictionary
    Config,
    Dictionary,
    Collation,
}

/// What a reg* value prints as
#[derive(Debug, Clone, PartialEq)]
pub enum RegName {
    /// its number
    Unknown,
    /// the name of the object of this kind, looked up when it is printed
    Of(RegKind),
    Shown(std::sync::Arc<str>),
}

impl RegKind {
    /// how it is stored
    pub fn code(self) -> u8 {
        match self {
            RegKind::Class => 1,
            RegKind::Type => 2,
            RegKind::Proc => 3,
            RegKind::Procedure => 4,
            RegKind::Namespace => 5,
            RegKind::Role => 6,
            RegKind::Oper => 7,
            RegKind::Operator => 8,
            RegKind::Config => 9,
            RegKind::Dictionary => 10,
            RegKind::Collation => 11,
        }
    }
    pub fn of_code(c: u8) -> Option<RegKind> {
        [RegKind::Class, RegKind::Type, RegKind::Proc, RegKind::Procedure, RegKind::Namespace, RegKind::Role, RegKind::Oper, RegKind::Operator, RegKind::Config, RegKind::Dictionary, RegKind::Collation].into_iter().find(|k| k.code() == c)
    }
}

impl RegKind {
    pub fn typname(self) -> &'static str {
        match self {
            RegKind::Class => "regclass",
            RegKind::Type => "regtype",
            RegKind::Proc => "regproc",
            RegKind::Procedure => "regprocedure",
            RegKind::Namespace => "regnamespace",
            RegKind::Role => "regrole",
            RegKind::Oper => "regoper",
            RegKind::Operator => "regoperator",
            RegKind::Config => "regconfig",
            RegKind::Dictionary => "regdictionary",
            RegKind::Collation => "regcollation",
        }
    }
}

/// A one-dimensional array value. `vector` marks int2vector/oidvector,
/// whose text form is space-separated.
#[derive(Debug, Clone, PartialEq)]
pub struct ArrayVal {
    pub lower: i32,
    pub items: Vec<Datum>,
    pub elem_oid: u32,
    pub vector: bool,
    /// the length and the lower bound of each dimension, if there are more
    /// than one; `items` has the elements in their order then
    pub dims: Option<Box<[(i32, i32)]>>,
}

impl ArrayVal {
    pub fn new(items: Vec<Datum>, elem: &DataType) -> Datum {
        Datum::Array(std::sync::Arc::new(ArrayVal { lower: 1, items, elem_oid: elem.oid(), vector: false, dims: None }))
    }
    pub fn get(&self, i: i64) -> Datum {
        let k = i - self.lower as i64;
        if k < 0 || self.dims.is_some() { Datum::Null } else { self.items.get(k as usize).cloned().unwrap_or(Datum::Null) }
    }
    pub fn upper(&self) -> i32 {
        self.lower + self.dims.as_ref().map_or(self.items.len() as i32, |d| d[0].0) - 1
    }
}

impl DataType {
    /// PostgreSQL type OID (pg_type.oid), used on the wire.
    pub fn oid(&self) -> u32 {
        match self {
            DataType::Bool => 16,
            DataType::Int2 => 21,
            DataType::Int4 => 23,
            DataType::Int8 => 20,
            DataType::Float4 => 700,
            DataType::Float8 => 701,
            DataType::Numeric(_) => 1700,
            DataType::Text => 25,
            DataType::Varchar(_) => 1043,
            DataType::Char(_) => 1042,
            DataType::Date => 1082,
            DataType::Time(_) => 1083,
            DataType::TimeTz(_) => 1266,
            DataType::Timestamp(_) => 1114,
            DataType::TimestampTz(_) => 1184,
            DataType::Interval => 1186,
            DataType::Oid => 26,
            DataType::Reg(k) => match k {
                RegKind::Class => 2205,
                RegKind::Type => 2206,
                RegKind::Proc => 24,
                RegKind::Procedure => 2202,
                RegKind::Namespace => 4089,
                RegKind::Role => 4096,
                RegKind::Oper => 2203,
                RegKind::Operator => 2204,
                RegKind::Config => 3734,
                RegKind::Collation => 4191,
                RegKind::Dictionary => 3769,
            },
            DataType::Name => 19,
            DataType::QChar => 18,
            DataType::NodeTree => 194,
            DataType::Statistics(o) => *o,
            DataType::AclItem => 1033,
            DataType::Int2Vector => 22,
            DataType::OidVector => 30,
            DataType::Array(e) => e.array_oid(),
            DataType::Json => 114,
            DataType::Jsonb => 3802,
            DataType::JsonPath => 4072,
            DataType::TsVector => 3614,
            DataType::TsQuery => 3615,
            DataType::Record => 2249,
            DataType::Bit(_) => 1560,
            DataType::Varbit(_) => 1562,
            DataType::Bytea => 17,
            DataType::Geo(g) => g.oid(),
            DataType::Basic(b) => b.oid(),
            DataType::Unknown => 705,
            DataType::Void => 2278,
            DataType::Enum(o) | DataType::Domain(o) | DataType::Base(o) | DataType::Composite(o) | DataType::Range(o) | DataType::Multirange(o) => *o,
        }
    }

    /// The DataType for a pg_type oid, without a typmod; None for types
    /// rustyelephant cannot hold values of (and for pseudo-types).
    pub fn from_oid(oid: u32) -> Option<DataType> {
        Some(match oid {
            16 => DataType::Bool,
            21 => DataType::Int2,
            23 => DataType::Int4,
            20 => DataType::Int8,
            700 => DataType::Float4,
            701 => DataType::Float8,
            1700 => DataType::Numeric(None),
            25 => DataType::Text,
            1043 => DataType::Varchar(None),
            1042 => DataType::Char(0),
            1082 => DataType::Date,
            1083 => DataType::Time(None),
            1266 => DataType::TimeTz(None),
            1114 => DataType::Timestamp(None),
            1184 => DataType::TimestampTz(None),
            1186 => DataType::Interval,
            26 => DataType::Oid,
            2205 => DataType::Reg(RegKind::Class),
            2206 => DataType::Reg(RegKind::Type),
            24 => DataType::Reg(RegKind::Proc),
            2202 => DataType::Reg(RegKind::Procedure),
            4089 => DataType::Reg(RegKind::Namespace),
            4096 => DataType::Reg(RegKind::Role),
            2203 => DataType::Reg(RegKind::Oper),
            2204 => DataType::Reg(RegKind::Operator),
            3734 => DataType::Reg(RegKind::Config),
            4191 => DataType::Reg(RegKind::Collation),
            3769 => DataType::Reg(RegKind::Dictionary),
            19 => DataType::Name,
            18 => DataType::QChar,
            194 => DataType::NodeTree,
            3361 | 3402 | 5017 => DataType::Statistics(oid),
            1033 => DataType::AclItem,
            22 => DataType::Int2Vector,
            30 => DataType::OidVector,
            114 => DataType::Json,
            3802 => DataType::Jsonb,
            4072 => DataType::JsonPath,
            3614 => DataType::TsVector,
            3615 => DataType::TsQuery,
            2249 => DataType::Record,
            1560 => DataType::Bit(0),
            1562 => DataType::Varbit(None),
            17 => DataType::Bytea,
            705 => DataType::Unknown,
            2278 => DataType::Void,
            _ if crate::pgtype::kept(oid) => return crate::pgtype::data_type(oid),
            _ => {
                if let Some(t) = crate::adt::rangetypes::builtin(oid) {
                    return Some(t);
                }
                if let Some(g) = crate::adt::geo::GeoType::from_oid(oid) {
                    return Some(DataType::Geo(g));
                }
                if let Some(b) = crate::adt::basic::BasicType::from_oid(oid) {
                    return Some(DataType::Basic(b));
                }
                let elem = crate::pgcat::get_element_type(oid);
                if elem == 0 {
                    return None;
                }
                let e = DataType::from_oid(elem)?;
                if matches!(e, DataType::Array(_)) || e == DataType::Unknown {
                    return None;
                }
                DataType::Array(Box::new(e))
            }
        })
    }

    /// pg_type.typarray of this type (0 if it has none).
    pub fn array_oid(&self) -> u32 {
        match self {
            DataType::Bool => 1000,
            DataType::Int2 => 1005,
            DataType::Int4 => 1007,
            DataType::Int8 => 1016,
            DataType::Float4 => 1021,
            DataType::Float8 => 1022,
            DataType::Numeric(_) => 1231,
            DataType::Text => 1009,
            DataType::Varchar(_) => 1015,
            DataType::Char(_) => 1014,
            DataType::Date => 1182,
            DataType::Time(_) => 1183,
            DataType::TimeTz(_) => 1270,
            DataType::Timestamp(_) => 1115,
            DataType::TimestampTz(_) => 1185,
            DataType::Interval => 1187,
            DataType::Oid => 1028,
            DataType::Reg(k) => match k {
                RegKind::Class => 2210,
                RegKind::Type => 2211,
                RegKind::Proc => 1008,
                RegKind::Procedure => 2207,
                RegKind::Namespace => 4090,
                RegKind::Role => 4097,
                RegKind::Oper => 2208,
                RegKind::Operator => 2209,
                RegKind::Config => 3735,
                RegKind::Collation => 4192,
                RegKind::Dictionary => 3770,
            },
            DataType::Name => 1003,
            DataType::QChar => 1002,
            DataType::Int2Vector => 1006,
            DataType::OidVector => 1013,
            DataType::Json => 199,
            DataType::Jsonb => 3807,
            DataType::JsonPath => 4073,
            DataType::TsVector => 3643,
            DataType::TsQuery => 3645,
            DataType::Record => 2287,
            DataType::Bit(_) => 1561,
            DataType::Varbit(_) => 1563,
            DataType::Bytea => 1001,
            DataType::Geo(g) => g.array_oid(),
            DataType::Basic(b) => b.array_oid(),
            DataType::AclItem => 1034,
            DataType::NodeTree | DataType::Statistics(_) | DataType::Array(_) | DataType::Unknown | DataType::Void => 0,
            DataType::Range(o) | DataType::Multirange(o) if *o < crate::pgcat::FIRST_NORMAL_OID => crate::pgcat::get_array_type(*o),
            DataType::Enum(o) | DataType::Domain(o) | DataType::Base(o) | DataType::Composite(o) | DataType::Range(o) | DataType::Multirange(o) => crate::pgtype::array_oid(*o),
        }
    }

    /// Element type of an array or vector type.
    pub fn elem_type(&self) -> Option<DataType> {
        match self {
            DataType::Array(e) => Some((**e).clone()),
            DataType::Int2Vector => Some(DataType::Int2),
            DataType::OidVector => Some(DataType::Oid),
            _ => None,
        }
    }

    pub fn is_array(&self) -> bool {
        self.elem_type().is_some()
    }

    /// oid or one of the reg* types
    pub fn is_oidlike(&self) -> bool {
        matches!(self, DataType::Oid | DataType::Reg(_))
    }

    /// Name as `format_type()` would print it.
    pub fn name(&self) -> String {
        match self {
            DataType::Bool => "boolean".into(),
            DataType::Int2 => "smallint".into(),
            DataType::Int4 => "integer".into(),
            DataType::Int8 => "bigint".into(),
            DataType::Float4 => "real".into(),
            DataType::Float8 => "double precision".into(),
            DataType::Numeric(None) => "numeric".into(),
            DataType::Numeric(Some((p, s))) => format!("numeric({p},{s})"),
            DataType::Text => "text".into(),
            DataType::Varchar(None) => "character varying".into(),
            DataType::Varchar(Some(n)) => format!("character varying({n})"),
            // Char(0): bpchar without a length modifier
            DataType::Char(0) => "character".into(),
            DataType::Char(n) => format!("character({n})"),
            DataType::Date => "date".into(),
            DataType::Time(None) => "time without time zone".into(),
            DataType::TimeTz(None) => "time with time zone".into(),
            DataType::TimeTz(Some(p)) => format!("time({p}) with time zone"),
            DataType::Time(Some(p)) => format!("time({p}) without time zone"),
            DataType::Timestamp(None) => "timestamp without time zone".into(),
            DataType::Timestamp(Some(p)) => format!("timestamp({p}) without time zone"),
            DataType::TimestampTz(None) => "timestamp with time zone".into(),
            DataType::TimestampTz(Some(p)) => format!("timestamp({p}) with time zone"),
            DataType::Interval => "interval".into(),
            DataType::Oid => "oid".into(),
            DataType::Reg(k) => k.typname().into(),
            DataType::Name => "name".into(),
            DataType::QChar => "\"char\"".into(),
            DataType::NodeTree => "pg_node_tree".into(),
            DataType::Statistics(_) => self.typname().into(),
            DataType::AclItem => "aclitem".into(),
            DataType::Int2Vector => "int2vector".into(),
            DataType::OidVector => "oidvector".into(),
            DataType::Array(e) => format!("{}[]", e.name()),
            DataType::Json => "json".into(),
            DataType::Jsonb => "jsonb".into(),
            DataType::JsonPath => "jsonpath".into(),
            DataType::TsVector => "tsvector".into(),
            DataType::TsQuery => "tsquery".into(),
            DataType::Record => "record".into(),
            DataType::Bit(0) => "bit".into(),
            DataType::Bit(n) => format!("bit({n})"),
            DataType::Varbit(None) => "bit varying".into(),
            DataType::Varbit(Some(n)) => format!("bit varying({n})"),
            DataType::Bytea => "bytea".into(),
            DataType::Geo(g) => g.name().into(),
            DataType::Basic(b) => b.name().into(),
            DataType::Unknown => "unknown".into(),
            DataType::Void => "void".into(),
            DataType::Enum(o) | DataType::Domain(o) | DataType::Base(o) | DataType::Composite(o) => crate::pgtype::format(*o).unwrap_or_else(|| "???".into()),
            DataType::Range(o) | DataType::Multirange(o) => crate::pgcat::format_type_be(*o),
        }
    }

    /// The type in SQL that is stored: users' types by their oids
    pub fn stored(&self) -> String {
        match self {
            DataType::Range(o) | DataType::Multirange(o) if *o < crate::pgcat::FIRST_NORMAL_OID => self.name(),
            DataType::Enum(o) | DataType::Domain(o) | DataType::Base(o) | DataType::Composite(o) | DataType::Range(o) | DataType::Multirange(o) => format!("\"{}\"", crate::pgtype::token(*o)),
            DataType::Array(e) => format!("{}[]", e.stored()),
            t => t.name(),
        }
    }

    /// Short internal name (typname), used for output column labels of casts.
    pub fn typname(&self) -> &'static str {
        match self {
            DataType::Bool => "bool",
            DataType::Int2 => "int2",
            DataType::Int4 => "int4",
            DataType::Int8 => "int8",
            DataType::Float4 => "float4",
            DataType::Float8 => "float8",
            DataType::Numeric(_) => "numeric",
            DataType::Text => "text",
            DataType::Varchar(_) => "varchar",
            DataType::Char(_) => "bpchar",
            DataType::Date => "date",
            DataType::Time(_) => "time",
            DataType::TimeTz(_) => "timetz",
            DataType::Timestamp(_) => "timestamp",
            DataType::TimestampTz(_) => "timestamptz",
            DataType::Interval => "interval",
            DataType::Oid => "oid",
            DataType::Reg(k) => k.typname(),
            DataType::Name => "name",
            DataType::QChar => "char",
            DataType::NodeTree => "pg_node_tree",
            DataType::Statistics(3361) => "pg_ndistinct",
            DataType::Statistics(3402) => "pg_dependencies",
            DataType::Statistics(_) => "pg_mcv_list",
            DataType::AclItem => "aclitem",
            DataType::Int2Vector => "int2vector",
            DataType::OidVector => "oidvector",
            DataType::Array(e) => array_typname(e),
            DataType::Json => "json",
            DataType::Jsonb => "jsonb",
            DataType::JsonPath => "jsonpath",
            DataType::TsVector => "tsvector",
            DataType::TsQuery => "tsquery",
            DataType::Record => "record",
            DataType::Bit(_) => "bit",
            DataType::Varbit(_) => "varbit",
            DataType::Bytea => "bytea",
            DataType::Geo(g) => g.name(),
            DataType::Basic(b) => b.name(),
            DataType::Unknown => "unknown",
            DataType::Void => "void",
            DataType::Enum(o) | DataType::Domain(o) | DataType::Base(o) | DataType::Composite(o) | DataType::Range(o) | DataType::Multirange(o) => crate::pgcat::type_row(*o).map_or("???", |r| r.name),
        }
    }

    /// Resolve a type name as written in SQL (see TypeName handling in gram.y).
    pub fn from_sql_name(name: &str, typmod: Option<u32>) -> PgResult<DataType> {
        Self::from_sql_name_mods(name, typmod, None)
    }

    pub fn from_sql_name_mods(name: &str, typmod: Option<u32>, scale: Option<i32>) -> PgResult<DataType> {
        let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
        if let Some(inner) = name.strip_suffix("[]") {
            let e = Self::from_sql_name_mods(inner, typmod, scale)?;
            if e.is_array() && !matches!(e, DataType::Int2Vector | DataType::OidVector) {
                return pg_err!(code::FEATURE_NOT_SUPPORTED, "multidimensional arrays are not implemented yet");
            }
            return Ok(DataType::Array(Box::new(e)));
        }
        if let Some(oid) = crate::pgtype::token_oid(name) {
            let Some(t) = crate::pgtype::data_type(oid) else {
                return match crate::pgtype::get(oid) {
                    Some(t) => pg_err!(code::UNDEFINED_OBJECT, "type \"{}\" is only a shell", crate::names::dotted(&t.key)),
                    None => pg_err!(code::UNDEFINED_OBJECT, "type with OID {oid} does not exist"),
                };
            };
            if typmod.is_some() {
                return pg_err!(code::SYNTAX_ERROR, "type modifier is not allowed for type \"{}\"", t.typname());
            }
            return Ok(t);
        }
        if let Some(inner) = name.strip_prefix('_') {
            // internal array type names: _int4, _text, ...
            if let Ok(e) = Self::from_sql_name_mods(inner, typmod, scale) {
                if !e.is_array() && e.typname() == inner {
                    return Ok(DataType::Array(Box::new(e)));
                }
            }
        }
        Ok(match name {
            "oid" => DataType::Oid,
            "regclass" => DataType::Reg(RegKind::Class),
            "record" => DataType::Record,
            "regtype" => DataType::Reg(RegKind::Type),
            // a cursor's name
            "refcursor" => DataType::Text,
            "regproc" => DataType::Reg(RegKind::Proc),
            "regprocedure" => DataType::Reg(RegKind::Procedure),
            "regnamespace" => DataType::Reg(RegKind::Namespace),
            "regrole" => DataType::Reg(RegKind::Role),
            "regoper" => DataType::Reg(RegKind::Oper),
            "regoperator" => DataType::Reg(RegKind::Operator),
            "regconfig" => DataType::Reg(RegKind::Config),
            "regcollation" => DataType::Reg(RegKind::Collation),
            "regdictionary" => DataType::Reg(RegKind::Dictionary),
            "name" => DataType::Name,
            "\"char\"" => DataType::QChar,
            "pg_node_tree" => DataType::NodeTree,
            "pg_ndistinct" => DataType::Statistics(3361),
            "pg_dependencies" => DataType::Statistics(3402),
            "pg_mcv_list" => DataType::Statistics(5017),
            "aclitem" => DataType::AclItem,
            "int2vector" => DataType::Int2Vector,
            "oidvector" => DataType::OidVector,
            "json" => DataType::Json,
            "jsonb" => DataType::Jsonb,
            "jsonpath" => DataType::JsonPath,
            "tsvector" => DataType::TsVector,
            "tsquery" => DataType::TsQuery,
            "bool" | "boolean" => DataType::Bool,
            "int2" | "smallint" => DataType::Int2,
            "int" | "int4" | "integer" => DataType::Int4,
            "int8" | "bigint" => DataType::Int8,
            "float4" | "real" => DataType::Float4,
            "float8" | "double precision" | "float" => DataType::Float8,
            "numeric" | "decimal" => match typmod {
                None => DataType::Numeric(None),
                Some(p) => {
                    let sc = scale.unwrap_or(0);
                    if !(1..=crate::numeric::NUMERIC_MAX_PRECISION).contains(&p) {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "NUMERIC precision {p} must be between 1 and {}", crate::numeric::NUMERIC_MAX_PRECISION);
                    }
                    if !(-1000..=1000).contains(&sc) {
                        return pg_err!(code::INVALID_PARAMETER_VALUE, "NUMERIC scale {sc} must be between -1000 and 1000");
                    }
                    DataType::Numeric(Some((p, sc)))
                }
            },
            "text" => DataType::Text,
            "bytea" => DataType::Bytea,
            "varchar" | "character varying" => DataType::Varchar(typmod),
            // "character" defaults to character(1); the bare type name
            // bpchar has no length limit
            "char" | "character" => DataType::Char(typmod.unwrap_or(1)),
            "bpchar" => DataType::Char(typmod.unwrap_or(0)),
            // BIT defaults to bit(1); the type name "bit" has no length
            "bit" | "\"bit\"" | "varbit" | "bit varying" => {
                if typmod == Some(0) {
                    let t = if name.starts_with('v') || name.contains("varying") { "varbit" } else { "bit" };
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "length for type {t} must be at least 1");
                }
                // MaxAttrSize * BITS_PER_BYTE
                if typmod.is_some_and(|n| n as i64 > 83_886_080) {
                    let t = if name.starts_with('v') || name.contains("varying") { "varbit" } else { "bit" };
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "length for type {t} cannot exceed 83886080");
                }
                match name {
                    "bit" => DataType::Bit(typmod.unwrap_or(1)),
                    "\"bit\"" => DataType::Bit(typmod.unwrap_or(0)),
                    _ => DataType::Varbit(typmod),
                }
            }
            "date" => DataType::Date,
            "time" | "time without time zone" => DataType::Time(check_prec(typmod)?),
            "timestamp" | "timestamp without time zone" => DataType::Timestamp(check_prec(typmod)?),
            "timestamptz" | "timestamp with time zone" => DataType::TimestampTz(check_prec(typmod)?),
            "interval" => DataType::Interval,
            "timetz" | "time with time zone" => DataType::TimeTz(check_prec(typmod)?),
            _ => match crate::pgcat::type_named(name).and_then(|t| crate::adt::rangetypes::builtin(t.oid).or_else(|| crate::adt::geo::GeoType::from_oid(t.oid).map(DataType::Geo)).or_else(|| crate::adt::basic::BasicType::from_oid(t.oid).map(DataType::Basic))) {
                Some(_) if typmod.is_some() => return pg_err!(code::SYNTAX_ERROR, "type modifier is not allowed for type \"{name}\""),
                Some(t) => t,
                None => return pg_err!(code::UNDEFINED_OBJECT, "type \"{name}\" does not exist"),
            },
        })
    }

    pub fn is_integer(&self) -> bool {
        matches!(self, DataType::Int2 | DataType::Int4 | DataType::Int8)
    }
    pub fn is_float(&self) -> bool {
        matches!(self, DataType::Float4 | DataType::Float8)
    }
    /// numeric category (pg_type.typcategory = 'N')
    pub fn is_numeric(&self) -> bool {
        self.is_integer() || self.is_float() || self.is_decimal()
    }
    pub fn is_decimal(&self) -> bool {
        matches!(self, DataType::Numeric(_))
    }
    /// date, timestamp, timestamptz (pg_type category 'D', ordered by preference)
    pub fn datetime_rank(&self) -> Option<u8> {
        match self {
            DataType::Date => Some(1),
            DataType::Timestamp(_) => Some(2),
            DataType::TimestampTz(_) => Some(3),
            _ => None,
        }
    }
    pub fn is_datetime(&self) -> bool {
        matches!(self, DataType::Date | DataType::Time(_) | DataType::TimeTz(_) | DataType::Timestamp(_) | DataType::TimestampTz(_) | DataType::Interval)
    }
    /// Same type ignoring typmods (precision, length).
    pub fn same_base(&self, o: &DataType) -> bool {
        match (self, o) {
            (DataType::Enum(_) | DataType::Domain(_) | DataType::Base(_) | DataType::Composite(_) | DataType::Range(_) | DataType::Multirange(_), _) => self == o,
            _ => std::mem::discriminant(self) == std::mem::discriminant(o),
        }
    }

    pub fn is_string(&self) -> bool {
        matches!(self, DataType::Text | DataType::Varchar(_) | DataType::Char(_) | DataType::Name | DataType::QChar | DataType::NodeTree)
    }

    /// Category + preference like pg_type.typcategory/typispreferred.
    /// Higher rank wins when promoting numeric operands.
    fn numeric_rank(&self) -> u8 {
        match self {
            DataType::Int2 => 1,
            DataType::Int4 => 2,
            DataType::Int8 => 3,
            DataType::Numeric(_) => 4,
            DataType::Float4 => 5,
            DataType::Float8 => 6,
            _ => 0,
        }
    }

    /// Common type for two numeric operands (implicit cast resolution).
    pub fn numeric_common(a: &DataType, b: &DataType) -> DataType {
        let t = if a.numeric_rank() >= b.numeric_rank() { a } else { b };
        match t {
            DataType::Numeric(_) => DataType::Numeric(None),
            other => other.clone(),
        }
    }
}

fn array_typname(e: &DataType) -> &'static str {
    match e {
        DataType::Bool => "_bool",
        DataType::Int2 => "_int2",
        DataType::Int4 => "_int4",
        DataType::Int8 => "_int8",
        DataType::Float4 => "_float4",
        DataType::Float8 => "_float8",
        DataType::Numeric(_) => "_numeric",
        DataType::Text => "_text",
        DataType::Varchar(_) => "_varchar",
        DataType::Char(_) => "_bpchar",
        DataType::Date => "_date",
        DataType::Time(_) => "_time",
        DataType::TimeTz(_) => "_timetz",
        DataType::Timestamp(_) => "_timestamp",
        DataType::TimestampTz(_) => "_timestamptz",
        DataType::Interval => "_interval",
        DataType::Oid => "_oid",
        DataType::Reg(RegKind::Class) => "_regclass",
        DataType::Reg(RegKind::Type) => "_regtype",
        DataType::Reg(RegKind::Proc) => "_regproc",
        DataType::Reg(RegKind::Namespace) => "_regnamespace",
        DataType::Reg(RegKind::Role) => "_regrole",
        DataType::Reg(RegKind::Oper) => "_regoper",
        DataType::Reg(RegKind::Operator) => "_regoperator",
        DataType::Reg(RegKind::Config) => "_regconfig",
        DataType::Reg(RegKind::Collation) => "_regcollation",
        DataType::Reg(RegKind::Dictionary) => "_regdictionary",
        DataType::Name => "_name",
        DataType::QChar => "_char",
        DataType::AclItem => "_aclitem",
        DataType::Int2Vector => "_int2vector",
        DataType::Json => "_json",
        DataType::Jsonb => "_jsonb",
        DataType::JsonPath => "_jsonpath",
        DataType::TsVector => "_tsvector",
        DataType::TsQuery => "_tsquery",
        DataType::Bit(_) => "_bit",
        DataType::Varbit(_) => "_varbit",
        DataType::Bytea => "_bytea",
        DataType::Geo(g) => g.array_name(),
        DataType::Basic(b) => b.array_name(),
        DataType::OidVector => "_oidvector",
        DataType::Enum(_) | DataType::Domain(_) | DataType::Base(_) | DataType::Composite(_) | DataType::Range(_) | DataType::Multirange(_) => crate::pgcat::type_row(e.array_oid()).map_or("???", |r| r.name),
        _ => "anyarray",
    }
}

impl fmt::Display for DataType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name())
    }
}

/// A single value. `Null` carries no type; the type lives in the plan.
#[derive(Debug, Clone, PartialEq)]
pub enum Datum {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    Numeric(Numeric),
    Text(String),
    /// days since 2000-01-01
    Date(i32),
    /// microseconds since midnight
    Time(i64),
    /// the time, and its offset in seconds east of UTC
    TimeTz(i64, i32),
    /// microseconds since 2000-01-01 (no zone)
    Timestamp(i64),
    /// microseconds since 2000-01-01 UTC
    TimestampTz(i64),
    Interval(Interval),
    Oid(u32),
    /// reg* value: the oid plus the name it prints as (None: no such object)
    Reg(u32, RegName),
    Array(std::sync::Arc<ArrayVal>),
    /// a record: its field values, with their names and types
    Record(std::sync::Arc<RecordVal>),
    /// bit / bit varying
    Bit(std::sync::Arc<crate::adt::varbit::VarBit>),
    /// bytea
    Bytea(std::sync::Arc<Vec<u8>>),
    Geo(std::sync::Arc<crate::adt::geo::Geo>),
    Basic(crate::adt::basic::Basic),
    /// jsonb (json is Text)
    Jsonb(std::sync::Arc<crate::adt::json::Jb>),
    JsonPath(std::sync::Arc<crate::adt::jsonpath::JsonPath>),
    TsVector(std::sync::Arc<crate::adt::tsvector::TsVector>),
    TsQuery(std::sync::Arc<crate::adt::tsquery::TsQuery>),
    /// a value of an enum: its pg_enum oid, and where it is in the order
    Enum(u32, f64),
    Range(std::sync::Arc<crate::adt::rangetypes::RangeVal>),
    Multirange(std::sync::Arc<crate::adt::rangetypes::MultirangeVal>),
    /// a large value as the storage keeps it, which nothing else sees
    Stored(std::sync::Arc<crate::storage::toast::Stored>),
}

/// The names and types of a record's fields
pub type RowDesc = std::sync::Arc<Vec<(String, DataType)>>;

/// A record value describes itself, as PostgreSQL's composite datums do
/// (through their row type and typmod)
#[derive(Debug, Clone, PartialEq)]
pub struct RecordVal {
    pub vals: Vec<Datum>,
    /// the oid of its composite type; 0: an anonymous record
    pub typ: u32,
    /// that of an anonymous record
    fields: RowDesc,
}

impl RecordVal {
    pub fn new(vals: Vec<Datum>, desc: RowDesc) -> Self {
        RecordVal { vals, typ: 0, fields: desc }
    }
    pub fn datum(vals: Vec<Datum>, desc: RowDesc) -> Datum {
        Datum::Record(std::sync::Arc::new(RecordVal::new(vals, desc)))
    }
    /// A value of a composite type; typ 0: of an unknown record type
    pub fn of_type(vals: Vec<Datum>, typ: u32) -> Datum {
        Datum::Record(std::sync::Arc::new(RecordVal { vals, typ, fields: Default::default() }))
    }
    pub fn desc(&self) -> RowDesc {
        if self.typ == 0 { self.fields.clone() } else { crate::pgtype::row_desc(self.typ).unwrap_or_default() }
    }
    /// A row of NULLs of a composite type
    pub fn nulls(typ: u32) -> RecordVal {
        RecordVal { vals: vec![Datum::Null; crate::pgtype::row_desc(typ).map_or(0, |d| d.len())], typ, fields: Default::default() }
    }
    /// Other values of the same type
    pub fn with(&self, vals: Vec<Datum>) -> Datum {
        Datum::Record(std::sync::Arc::new(RecordVal { vals, typ: self.typ, fields: self.fields.clone() }))
    }
    pub fn anonymous(&self) -> RecordVal {
        RecordVal::new(self.vals.clone(), self.desc())
    }
}

impl Datum {
    pub fn is_null(&self) -> bool {
        matches!(self, Datum::Null)
    }

    pub fn as_oid(&self) -> Option<u32> {
        match self {
            Datum::Oid(o) | Datum::Reg(o, _) => Some(*o),
            Datum::Int2(v) => Some(*v as u32),
            Datum::Int4(v) => Some(*v as u32),
            Datum::Int8(v) => Some(*v as u32),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Datum::Int2(v) => Some(*v as i64),
            Datum::Int4(v) => Some(*v as i64),
            Datum::Int8(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Datum::Float4(v) => Some(*v as f64),
            Datum::Float8(v) => Some(*v),
            Datum::Numeric(n) => Some(n.to_f64()),
            other => other.as_i64().map(|v| v as f64),
        }
    }

    /// Numeric value of any number datum (int -> numeric is exact).
    pub fn as_numeric(&self) -> Option<Numeric> {
        match self {
            Datum::Numeric(n) => Some(n.clone()),
            // float4_numeric / float8_numeric
            Datum::Float4(v) => crate::adt::float::float_to_numeric(*v as f64, true).ok(),
            Datum::Float8(v) => crate::adt::float::float_to_numeric(*v, false).ok(),
            other => other.as_i64().map(Numeric::from_i64),
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Datum::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Type output function (e.g. int4out, float8out, boolout).
    /// Returns None for NULL.
    pub fn to_text(&self) -> Option<String> {
        Some(match self {
            Datum::Null => return None,
            Datum::Stored(_) => unreachable!("a large value is read by the storage"),
            Datum::Bool(b) => if *b { "t" } else { "f" }.to_string(),
            Datum::Int2(v) => v.to_string(),
            Datum::Int4(v) => v.to_string(),
            Datum::Int8(v) => v.to_string(),
            Datum::Float4(v) => crate::adt::float::float4out(*v),
            Datum::Float8(v) => crate::adt::float::float8out(*v),
            Datum::Numeric(n) => n.to_string(),
            Datum::Text(s) => s.clone(),
            Datum::Date(d) => crate::datetime::date_out(*d),
            Datum::Time(t) => crate::datetime::time_out(*t),
            Datum::TimeTz(t, z) => crate::datetime::timetz_out(*t, *z),
            Datum::Timestamp(t) => crate::datetime::timestamp_out(*t),
            Datum::TimestampTz(t) => crate::datetime::timestamptz_out(*t),
            Datum::Interval(v) => crate::datetime::interval_out(v),
            Datum::Oid(o) => o.to_string(),
            Datum::Reg(o, name) => match name {
                RegName::Shown(n) => n.to_string(),
                // regoperout() and regoperatorout() have a zero
                RegName::Of(RegKind::Oper | RegKind::Operator) if *o == 0 => "0".into(),
                _ if *o == 0 => "-".into(),
                RegName::Of(k) => crate::syscat::reg_out(*k, *o).unwrap_or_else(|| o.to_string()),
                RegName::Unknown => o.to_string(),
            },
            Datum::Array(a) => array_out(a),
            Datum::Record(r) => record_out(&r.vals),
            Datum::Bit(v) => crate::adt::varbit::varbit_out(v),
            Datum::Bytea(v) => crate::adt::bytea::byteaout(v),
            Datum::Geo(g) => crate::adt::geo::output(g),
            Datum::Basic(b) => crate::adt::basic::output(b),
            Datum::Jsonb(j) => j.to_text(),
            Datum::JsonPath(p) => p.to_string(),
            Datum::TsVector(v) => crate::adt::tsvector::tsvector_out(v),
            // (a query that was checked can be written)
            Datum::TsQuery(q) => crate::adt::tsquery::text(&q.items).unwrap_or_default(),
            Datum::Range(r) => crate::adt::rangetypes::range_out(r),
            Datum::Multirange(m) => crate::adt::rangetypes::multirange_out(m),
            Datum::Enum(o, _) => crate::pgtype::enum_label(*o).map_or_else(|| o.to_string(), |l| l.1),
        })
    }
}

/// record_out(): (a,b,"c d",) -- NULL fields are empty, and a field is
/// quoted when empty or holding a quote, backslash, parenthesis, comma or
/// white space
pub fn record_out(fields: &[Datum]) -> String {
    let mut out = String::from("(");
    for (i, d) in fields.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let Some(v) = d.to_text() else { continue };
        let quote = v.is_empty() || v.chars().any(|c| matches!(c, '"' | '\\' | '(' | ')' | ',') || c.is_ascii_whitespace());
        if quote {
            out.push('"');
            for c in v.chars() {
                if c == '"' || c == '\\' {
                    out.push(c);
                }
                out.push(c);
            }
            out.push('"');
        } else {
            out.push_str(&v);
        }
    }
    out.push(')');
    out
}

/// pg_type.typdelim of an element type
fn delimiter(elem: u32) -> char {
    if elem == crate::adt::geo::GeoType::Box.oid() { ';' } else { ',' }
}

/// array_out(): {a,b,"c d",NULL}; vectors print space-separated.
pub fn array_out(a: &ArrayVal) -> String {
    if a.vector {
        return a.items.iter().map(|d| d.to_text().unwrap_or_default()).collect::<Vec<_>>().join(" ");
    }
    let delim = delimiter(a.elem_oid);
    let mut out = String::new();
    let dims = a.dimensions();
    if dims.iter().any(|d| d.1 != 1) {
        dims.iter().for_each(|d| out.push_str(&format!("[{}:{}]", d.1, d.1 + d.0 - 1)));
        out.push('=');
    }
    if dims.is_empty() {
        out.push_str("{}");
    }
    // how many elements there are in the arrays of each level
    let sizes: Vec<usize> = (0..dims.len()).map(|k| dims[k..].iter().map(|d| d.0 as usize).product()).collect();
    for (i, d) in a.items.iter().enumerate() {
        if i > 0 {
            out.push(delim);
        }
        sizes.iter().filter(|n| i % **n == 0).for_each(|_| out.push('{'));
        match d.to_text() {
            None => out.push_str("NULL"),
            Some(t) => {
                let quote = t.is_empty()
                    || t.eq_ignore_ascii_case("null")
                    || t.chars().any(|c| matches!(c, '{' | '}' | '"' | '\\') || c == delim || c.is_ascii_whitespace());
                if quote {
                    out.push('"');
                    for c in t.chars() {
                        if c == '"' || c == '\\' {
                            out.push('\\');
                        }
                        out.push(c);
                    }
                    out.push('"');
                } else {
                    out.push_str(&t);
                }
            }
        }
        sizes.iter().filter(|n| (i + 1) % **n == 0).for_each(|_| out.push('}'));
    }
    out
}

/// array_in(): ReadArrayDimensions(), ReadArrayStr() and
/// ReadArrayToken() of arrayfuncs.c
pub fn array_in(s: &str, elem: &DataType, elem_in: &mut dyn FnMut(&str) -> PgResult<Datum>) -> PgResult<Datum> {
    let delim = delimiter(elem.oid());
    let bad = |detail: &str| PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("malformed array literal: \"{s}\"")).with_detail(detail);
    let eof = || bad("Unexpected end of input.");
    let space = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}');
    let mut p = s;
    // ReadDimensionInt()
    let int = |p: &mut &str| -> PgResult<Option<i32>> {
        let sign = p.starts_with(['+', '-']) as usize;
        let digits = p[sign..].bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return Ok(None);
        }
        let (n, rest) = p.split_at(sign + digits);
        *p = rest;
        n.parse().map(Some).map_err(|_| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "array bound is out of integer range"))
    };
    let mut dims: Vec<(i32, i32)> = vec![];
    loop {
        p = p.trim_start_matches(space);
        let Some(rest) = p.strip_prefix('[') else { break };
        p = rest;
        if dims.len() >= 6 {
            return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions exceeds the maximum allowed (6)");
        }
        let Some(first) = int(&mut p)? else { return Err(bad("\"[\" must introduce explicitly-specified array dimensions.")) };
        let (lower, upper) = match p.strip_prefix(':') {
            Some(rest) => {
                p = rest;
                (first, int(&mut p)?.ok_or_else(|| bad("Missing array dimension value."))?)
            }
            None => (1, first),
        };
        p = p.strip_prefix(']').ok_or_else(|| bad("Missing \"]\" after array dimensions."))?;
        if upper == i32::MAX {
            return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "array upper bound is too large: {upper}");
        }
        if upper < lower {
            return pg_err!("2202E", "upper bound cannot be less than lower bound");
        }
        dims.push((lower, upper));
    }
    if dims.is_empty() {
        if !p.starts_with('{') {
            return Err(bad("Array value must start with \"{\" or dimension information."));
        }
    } else {
        p = p.strip_prefix('=').ok_or_else(|| bad("Missing \"=\" after array dimensions."))?.trim_start_matches(space);
        if !p.starts_with('{') {
            return Err(bad("Array contents must start with \"{\"."));
        }
    }
    let mismatch = || bad(if dims.is_empty() { "Multidimensional arrays must have sub-arrays with matching dimensions." } else { "Specified array dimensions do not match array contents." });
    let mut items = Vec::new();
    // per level: the length, once known, and the elements so far
    let mut lens: Vec<Option<i64>> = dims.iter().map(|(l, u)| Some(*u as i64 - *l as i64 + 1)).collect();
    let mut counts: Vec<i64> = vec![];
    let mut frozen = !dims.is_empty();
    let mut expect_delim = false;
    loop {
        p = p.trim_start_matches(space);
        let c = p.chars().next().ok_or_else(eof)?;
        match c {
            '{' => {
                p = &p[1..];
                if expect_delim {
                    return Err(bad("Unexpected \"{\" character."));
                }
                if counts.len() >= 6 {
                    return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "number of array dimensions exceeds the maximum allowed (6)");
                }
                counts.push(0);
                if counts.len() > lens.len() {
                    if frozen {
                        return Err(mismatch());
                    }
                    lens.push(None);
                }
            }
            '}' => {
                p = &p[1..];
                let n = counts.pop().expect("a level");
                if n > 0 && !expect_delim {
                    return Err(bad("Unexpected \"}\" character."));
                }
                if let Some(outer) = counts.last_mut() {
                    *outer += 1;
                }
                match &mut lens[counts.len()] {
                    Some(l) if *l != n => return Err(mismatch()),
                    l => *l = Some(n),
                }
                expect_delim = true;
                if counts.is_empty() {
                    break;
                }
            }
            c if c == delim => {
                p = &p[1..];
                if !expect_delim {
                    return Err(bad("Unexpected \",\" character."));
                }
                expect_delim = false;
            }
            _ => {
                let mut val = String::new();
                let mut null = false;
                let mut it = p.char_indices().peekable();
                if c == '"' {
                    it.next();
                    loop {
                        match it.next().ok_or_else(eof)?.1 {
                            '\\' => val.push(it.next().ok_or_else(eof)?.1),
                            '"' => break,
                            c => val.push(c),
                        }
                    }
                    while it.next_if(|(_, c)| space(*c)).is_some() {}
                    match it.peek().ok_or_else(eof)?.1 {
                        '{' | '}' => {}
                        c if c == delim => {}
                        _ => return Err(bad("Incorrectly quoted array element.")),
                    }
                } else {
                    // without the white space at the end
                    let (mut len, mut escapes) = (0, false);
                    loop {
                        match it.peek().ok_or_else(eof)?.1 {
                            '{' => return Err(bad("Unexpected \"{\" character.")),
                            '"' => return Err(bad("Incorrectly quoted array element.")),
                            '\\' => {
                                it.next();
                                val.push(it.next().ok_or_else(eof)?.1);
                                len = val.len();
                                escapes = true;
                            }
                            '}' => break,
                            c if c == delim => break,
                            c => {
                                it.next();
                                val.push(c);
                                if !space(c) {
                                    len = val.len();
                                }
                            }
                        }
                    }
                    val.truncate(len);
                    null = !escapes && val.eq_ignore_ascii_case("null");
                }
                p = &p[it.peek().ok_or_else(eof)?.0..];
                if expect_delim {
                    return Err(bad("Unexpected array element."));
                }
                items.push(if null { Datum::Null } else { elem_in(&val)? });
                // elements make this the innermost level
                frozen = true;
                if counts.len() != lens.len() {
                    return Err(mismatch());
                }
                *counts.last_mut().expect("a level") += 1;
                expect_delim = true;
            }
        }
    }
    if !p.trim_start_matches(space).is_empty() {
        return Err(bad("Junk after closing right brace."));
    }
    let bounds: Vec<(i32, i32)> = lens.iter().enumerate().map(|(k, l)| (l.unwrap_or(0) as i32, dims.get(k).map_or(1, |d| d.0))).collect();
    if items.is_empty() {
        return Ok(ArrayVal::new(items, elem));
    }
    Ok(Datum::Array(std::sync::Arc::new(ArrayVal::with_dims(items, &bounds, elem.oid()))))
}

/// int2vector / oidvector input: space-separated, zero-based.
pub fn vector_in(s: &str, ty: &DataType) -> PgResult<Datum> {
    let elem = ty.elem_type().unwrap();
    let mut items = Vec::new();
    for w in s.split_whitespace() {
        items.push(datum_from_text(w, &elem)?);
    }
    Ok(Datum::Array(std::sync::Arc::new(ArrayVal { lower: 0, items, elem_oid: elem.oid(), vector: true, dims: None })))
}

fn oid_in(s: &str, ty: &DataType) -> PgResult<u32> {
    let t = s.trim();
    let v: i64 = t.parse().map_err(|_| {
        PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("invalid input syntax for type {}: \"{}\"", ty.name(), s))
    })?;
    if !(-2147483648..=4294967295).contains(&v) {
        return pg_err!(code::NUMERIC_VALUE_OUT_OF_RANGE, "value \"{s}\" is out of range for type oid");
    }
    Ok(v as u32)
}

/// float8out (adt::float)
pub fn float_out(v: f64) -> String {
    crate::adt::float::float8out(v)
}

/// float4out (adt::float)
pub fn float4_out(v: f32) -> String {
    crate::adt::float::float4out(v)
}

/// Type input functions (int4in, boolin, float8in, ...).
pub fn datum_from_text(s: &str, ty: &DataType) -> PgResult<Datum> {
    let bad = || {
        PgError::new(
            code::INVALID_TEXT_REPRESENTATION,
            format!("invalid input syntax for type {}: \"{}\"", ty.name(), s),
        )
    };
    let t = s.trim();
    Ok(match ty {
        DataType::Bool => match t.to_ascii_lowercase().as_str() {
            "t" | "true" | "yes" | "y" | "on" | "1" => Datum::Bool(true),
            "f" | "false" | "no" | "n" | "off" | "0" => Datum::Bool(false),
            _ => return Err(bad()),
        },
        // int2in / int4in / int8in: pg_strtoint*_safe() (numutils.c)
        DataType::Int2 => Datum::Int2(crate::adt::numutils::pg_strtoint16(s)?),
        DataType::Int4 => Datum::Int4(crate::adt::numutils::pg_strtoint32(s)?),
        DataType::Int8 => Datum::Int8(crate::adt::numutils::pg_strtoint64(s)?),
        // float4in / float8in
        DataType::Float4 => Datum::Float4(crate::adt::float::float4in(s)?),
        DataType::Float8 => Datum::Float8(crate::adt::float::float8in(s)?),
        DataType::Numeric(m) => {
            let n = Numeric::parse(s)?;
            match m {
                Some((p, sc)) => Datum::Numeric(n.apply_typmod(*p, *sc)?),
                None => Datum::Numeric(n),
            }
        }
        DataType::Text | DataType::Unknown => Datum::Text(s.to_string()),
        // void_in accepts anything
        DataType::Void => Datum::Text(String::new()),
        DataType::Date => Datum::Date(crate::datetime::date_in(s)?),
        DataType::Time(p) => Datum::Time(round_prec(crate::datetime::time_in(s)?, *p)),
        DataType::TimeTz(p) => {
            let (t, z) = crate::datetime::timetz_in(s)?;
            Datum::TimeTz(round_prec(t, *p), z)
        }
        DataType::Timestamp(p) => Datum::Timestamp(round_prec(crate::datetime::timestamp_in(s)?, *p)),
        DataType::TimestampTz(p) => Datum::TimestampTz(round_prec(crate::datetime::timestamptz_in(s)?, *p)),
        DataType::Interval => Datum::Interval(crate::datetime::interval_in(s)?),
        DataType::Oid => Datum::Oid(oid_in(s, ty)?),
        DataType::Reg(k) => match crate::syscat::current_catalog() {
            Some(cat) => Datum::Reg(crate::syscat::reg_in_path(&cat, *k, s)?, RegName::Of(*k)),
            None => Datum::Reg(oid_in(s, ty)?, RegName::Of(*k)),
        },
        DataType::Name => {
            let mut n = s.to_string();
            while n.len() > 63 {
                n.pop();
            }
            Datum::Text(n)
        }
        DataType::QChar => Datum::Text(s.chars().next().map(|c| c.to_string()).unwrap_or_default()),
        DataType::NodeTree | DataType::AclItem => Datum::Text(s.to_string()),
        DataType::Statistics(5017) => return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot accept a value of type pg_mcv_list"),
        DataType::Statistics(o) => {
            let deps = *o == 3402;
            Datum::Text(crate::adt::mvstats::text(&crate::adt::mvstats::items(s, deps)?, deps))
        }
        DataType::Int2Vector | DataType::OidVector => vector_in(s, ty)?,
        DataType::Record => return pg_err!(code::FEATURE_NOT_SUPPORTED, "input of anonymous composite types is not implemented"),
        DataType::Bit(n) => crate::adt::varbit::datum(crate::adt::varbit::bit_in(s, if *n == 0 { -1 } else { *n as i32 })?),
        DataType::Varbit(n) => crate::adt::varbit::datum(crate::adt::varbit::varbit_in(s, n.map_or(-1, |n| n as i32))?),
        DataType::Bytea => crate::adt::bytea::datum(crate::adt::bytea::byteain(s)?),
        DataType::Geo(g) => crate::adt::geo::datum(crate::adt::geo::input(*g, s)?),
        DataType::Basic(b) => crate::adt::basic::input(*b, s)?,
        DataType::Json => crate::adt::json::json_in(s)?,
        DataType::Jsonb => crate::adt::json::datum(crate::adt::json::jsonb_in(s)?),
        DataType::JsonPath => crate::adt::jsonpath::jsonpath_in(s)?,
        DataType::TsVector => crate::adt::tsvector::datum(crate::adt::tsvector::tsvector_in(s)?),
        DataType::TsQuery => {
            let mut notices = vec![];
            let q = crate::adt::tsquery::tsquery_in(s, &mut notices)?;
            notices.into_iter().for_each(crate::tsearch::notice);
            q
        }
        DataType::Array(e) => array_in(s, e, &mut |v| datum_from_text(v, e))?,
        DataType::Varchar(n) => Datum::Text(check_length(s, *n, false)?),
        DataType::Char(n) => Datum::Text(check_length(s, Some(*n).filter(|n| *n > 0), true)?),
        DataType::Enum(o) => crate::pgtype::enum_in(*o, s)?,
        // (whoever makes the value checks the constraints)
        DataType::Domain(_) => datum_from_text(s, &crate::pgtype::base_type(ty))?,
        DataType::Base(_) => datum_from_text(s, &crate::pgtype::form(ty))?,
        DataType::Composite(o) => crate::adt::rowtypes::record_in(s, *o, &mut datum_from_text)?,
        DataType::Range(o) | DataType::Multirange(o) => {
            let sub = crate::adt::rangetypes::subtype(ty).ok_or_else(|| PgError::new(code::FEATURE_NOT_SUPPORTED, format!("the subtype of {} is not implemented yet", ty.name())))?;
            let mut elem_in = |v: &str| datum_from_text(v, &sub);
            if matches!(ty, DataType::Range(_)) { crate::adt::rangetypes::range_in(s, *o, &mut elem_in)? } else { crate::adt::rangetypes::multirange_in(s, *o, &mut elem_in)? }
        }
    })
}

/// The start of a string, in at most `max` bytes (pg_mbcliplen())
pub fn clip(s: &str, max: usize) -> &str {
    &s[..(0..=max.min(s.len())).rev().find(|i| s.is_char_boundary(*i)).unwrap_or(0)]
}

fn check_prec(p: Option<u32>) -> PgResult<Option<u32>> {
    match p {
        Some(p) if p > 6 => Ok(Some(6)), // PostgreSQL warns and reduces to 6
        other => Ok(other),
    }
}

/// AdjustTimestampForTypmod(): round microseconds to `p` fractional digits.
pub fn round_prec(t: i64, p: Option<u32>) -> i64 {
    let Some(p) = p else { return t };
    if p >= 6 || t == i64::MIN || t == i64::MAX {
        return t;
    }
    let scale = 10i64.pow(6 - p);
    let half = scale / 2;
    if t >= 0 { (t + half) / scale * scale } else { -((-t + half) / scale * scale) }
}

/// varchar(n)/char(n) length check (varchar_input / bpchar_input).
fn check_length(s: &str, n: Option<u32>, pad: bool) -> PgResult<String> {
    let Some(n) = n else { return Ok(s.to_string()) };
    let len = s.chars().count();
    let n = n as usize;
    if len > n {
        // trailing spaces may be truncated silently, like PostgreSQL
        let trimmed: String = s.chars().take(n).collect();
        if s.chars().skip(n).all(|c| c == ' ') {
            return Ok(trimmed);
        }
        let tyname = if pad { "character" } else { "character varying" };
        return pg_err!(code::STRING_DATA_RIGHT_TRUNCATION, "value too long for type {tyname}({n})");
    }
    if pad && len < n {
        let mut out = s.to_string();
        out.extend(std::iter::repeat_n(' ', n - len));
        return Ok(out);
    }
    Ok(s.to_string())
}

/// Can the bytes of one of these be those of the other (of the same size)?
pub fn same_bits(a: &DataType, b: &DataType) -> bool {
    use DataType as T;
    matches!((a, b), (T::Int4, T::Float4) | (T::Float4, T::Int4) | (T::Int8, T::Float8) | (T::Float8, T::Int8))
}

/// Cast a datum to a target type. `explicit` = CAST/:: (vs assignment).
pub fn cast_datum(d: Datum, from: &DataType, to: &DataType, explicit: bool) -> PgResult<Datum> {
    if d.is_null() {
        return Ok(Datum::Null);
    }
    if let (DataType::Domain(_), _) | (_, DataType::Domain(_)) = (from, to) {
        return cast_datum(d, &crate::pgtype::base_type(from), &crate::pgtype::base_type(to), explicit);
    }
    if from == to && !matches!(to, DataType::Varchar(Some(_)) | DataType::Char(_) | DataType::Numeric(Some(_)) | DataType::Bit(_) | DataType::Varbit(Some(_))) {
        return Ok(d);
    }
    // ConvertRowtypeExpr: by the names of the columns
    if let (DataType::Composite(a), DataType::Composite(b), Datum::Record(r)) = (from, to, &d)
        && a != b
        && crate::pgtype::is_row_of(*a, *b)
        && let (Some(have), Some(want)) = (crate::pgtype::row_desc(*a), crate::pgtype::row_desc(*b))
    {
        let vals = want.iter().map(|w| have.iter().position(|h| h.0 == w.0).and_then(|i| r.vals.get(i).cloned()).unwrap_or(Datum::Null)).collect();
        return Ok(RecordVal::of_type(vals, *b));
    }
    if crate::pgcat::user_cast(from.oid(), to.oid()).is_some_and(|c| c.method == 'f') {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "the function of the cast from {from} to {to} cannot be called here yet");
    }
    if let (DataType::Base(_), _) | (_, DataType::Base(_)) = (from, to) {
        let binary = from != to && crate::pgcat::cast_row(from.oid(), to.oid()).is_some_and(|c| c.method == 'b');
        let (a, b) = (crate::pgtype::form(from), crate::pgtype::form(to));
        return match (&d, &b) {
            _ if !binary => datum_from_text(&d.to_text().unwrap_or_default(), &b),
            (Datum::Int4(v), DataType::Float4) => Ok(Datum::Float4(f32::from_bits(*v as u32))),
            (Datum::Float4(v), DataType::Int4) => Ok(Datum::Int4(v.to_bits() as i32)),
            (Datum::Int8(v), DataType::Float8) => Ok(Datum::Float8(f64::from_bits(*v as u64))),
            (Datum::Float8(v), DataType::Int8) => Ok(Datum::Int8(v.to_bits() as i64)),
            _ if a.same_base(&b) => Ok(d),
            _ => cast_datum(d, &a, &b, explicit),
        };
    }
    // the casts of the small types are functions, or change nothing
    if (matches!(d, Datum::Basic(_)) || matches!(to, DataType::Basic(_))) && !from.is_string() && *from != DataType::Unknown {
        use crate::adt::basic::{Basic, Inet};
        // (varchar and char use the cast to text)
        let target = if matches!(to, DataType::Varchar(_) | DataType::Char(_)) { 25 } else { to.oid() };
        let f = crate::pgcat::cast_row(from.oid(), target).and_then(|c| crate::pgcat::proc_row(c.func)).and_then(|p| crate::adt::basic::find(p.src));
        return match (f, &d) {
            (Some(f), _) if target != to.oid() => cast_datum(crate::adt::basic::call(f, &[d])?, &DataType::Text, to, explicit),
            (Some(f), _) => crate::adt::basic::call(f, &[d]),
            // cidr to inet
            (None, Datum::Basic(Basic::Inet(i))) if to.oid() == 869 => Ok(Datum::Basic(Basic::Inet(Inet { cidr: false, ..*i }))),
            // int8 and oid8 are the same bits
            (None, _) if to.oid() == 6437 && from.is_integer() => Ok(Datum::Basic(Basic::Oid8(d.as_i64().unwrap_or(0) as u64))),
            (None, Datum::Basic(Basic::Oid8(v))) if *to == DataType::Int8 => Ok(Datum::Int8(*v as i64)),
            (None, _) if to.is_string() => cast_datum(Datum::Text(d.to_text().unwrap_or_default()), &DataType::Text, to, explicit),
            _ => cannot_cast(from, to),
        };
    }
    // Anything -> string types: via output function (I/O conversion cast).
    if to.is_string() {
        // bool -> text is the booltext() cast function, not boolout
        let s = match d {
            Datum::Bool(b) => if b { "true" } else { "false" }.to_string(),
            _ => d.to_text().unwrap_or_default(),
        };
        let s = if matches!(from, DataType::Char(_)) { s.trim_end_matches(' ').to_string() } else { s };
        return match to {
            DataType::Varchar(Some(n)) if explicit => Ok(Datum::Text(s.chars().take(*n as usize).collect())),
            DataType::Char(n) if explicit && *n > 0 => {
                let mut t: String = s.chars().take(*n as usize).collect();
                let l = t.chars().count();
                t.extend(std::iter::repeat_n(' ', *n as usize - l));
                Ok(Datum::Text(t))
            }
            _ => datum_from_text(&s, to),
        };
    }
    // String / unknown -> anything: via input function.
    if from.is_string() || matches!(from, DataType::Unknown) {
        let s = d.to_text().unwrap_or_default();
        return datum_from_text(&s, to);
    }
    // json to jsonb and back (I/O conversions), and the jsonb casts
    match (&d, to) {
        (Datum::Jsonb(j), DataType::Json) => return Ok(Datum::Text(j.to_text())),
        (Datum::Jsonb(j), _) if *to != DataType::Jsonb => return crate::adt::json::cast_jsonb(j, to),
        (Datum::Text(s), DataType::Jsonb | DataType::JsonPath) => return datum_from_text(s, to),
        _ => {}
    }
    // the casts between geometric types are functions
    if matches!(d, Datum::Geo(_)) || matches!(to, DataType::Geo(_)) {
        let f = crate::pgcat::cast_row(from.oid(), to.oid()).and_then(|c| crate::pgcat::proc_row(c.func)).and_then(|p| crate::adt::geo::find(p.src));
        return match f {
            Some(f) => crate::adt::geo::call(f, &[d]),
            None => pg_err!(code::CANNOT_COERCE, "cannot cast type {} to {}", from.name(), to.name()),
        };
    }
    if from.is_datetime() || to.is_datetime() {
        return cast_datetime(d, from, to);
    }
    // the bit types: length coercions (bit(), varbit()) and the integer
    // casts (bitfromint4/8, bittoint4/8)
    {
        use crate::adt::varbit as vb;
        let tm = |n: u32| if n == 0 { -1 } else { n as i32 };
        match (&d, to) {
            (Datum::Bit(v), DataType::Bit(n)) => return Ok(vb::datum(vb::bit_coerce(v, tm(*n), explicit)?)),
            (Datum::Bit(v), DataType::Varbit(n)) => return Ok(vb::datum(vb::varbit_coerce(v, n.map_or(-1, |n| n as i32), explicit)?)),
            (Datum::Bit(v), DataType::Int4) => return Ok(Datum::Int4(vb::to_int4(v)?)),
            (Datum::Bit(v), DataType::Int8) => return Ok(Datum::Int8(vb::to_int8(v)?)),
            (Datum::Int4(a), DataType::Bit(n)) => return Ok(vb::datum(vb::from_int4(*a, tm(*n)))),
            (Datum::Int8(a), DataType::Bit(n)) => return Ok(vb::datum(vb::from_int8(*a, tm(*n)))),
            _ => {}
        }
    }
    // bytea and the integers (bytea_int2/4/8, int2/4/8_bytea): big-endian
    {
        use crate::adt::bytea as by;
        match (&d, to) {
            (Datum::Bytea(v), DataType::Int2) => return Ok(Datum::Int2(by::to_int(v, 2)? as i16)),
            (Datum::Bytea(v), DataType::Int4) => return Ok(Datum::Int4(by::to_int(v, 4)? as i32)),
            (Datum::Bytea(v), DataType::Int8) => return Ok(Datum::Int8(by::to_int(v, 8)?)),
            (Datum::Int2(a), DataType::Bytea) => return Ok(by::datum(a.to_be_bytes().to_vec())),
            (Datum::Int4(a), DataType::Bytea) => return Ok(by::datum(a.to_be_bytes().to_vec())),
            (Datum::Int8(a), DataType::Bytea) => return Ok(by::datum(a.to_be_bytes().to_vec())),
            _ => {}
        }
    }
    match (&d, to) {
        (Datum::Range(_), DataType::Multirange(_)) => return crate::adt::rangetypes::call(crate::adt::rangetypes::RangeOp::MakeMulti, &[d], to),
        (Datum::Record(r), DataType::Record) => return Ok(Datum::Record(r.clone())),
        (Datum::Record(r), DataType::Composite(o)) => return crate::adt::rowtypes::convert(r, *o, explicit),
        _ => {}
    }
    match to {
        DataType::Oid => return d.as_oid().map(Datum::Oid).ok_or_else(|| cannot_cast_err(from, to)),
        DataType::Reg(k) => {
            return match d {
                Datum::Reg(..) if from == to => Ok(d),
                _ => d.as_oid().map(|o| Datum::Reg(o, RegName::Of(*k))).ok_or_else(|| cannot_cast_err(from, to)),
            };
        }
        DataType::Array(e) => {
            let fe = from.elem_type().ok_or_else(|| cannot_cast_err(from, to))?;
            let Datum::Array(a) = d else { return cannot_cast(from, to) };
            let mut items = Vec::with_capacity(a.items.len());
            for it in &a.items {
                items.push(cast_datum(it.clone(), &fe, e, explicit)?);
            }
            return Ok(Datum::Array(std::sync::Arc::new(a.like(items, e.oid()))));
        }
        _ => {}
    }
    if from.is_oidlike() && to.is_integer() {
        let v = d.as_oid().unwrap() as i64;
        return Ok(match to {
            DataType::Int8 => Datum::Int8(v),
            DataType::Int4 => Datum::Int4(v as u32 as i32),
            _ => return cannot_cast(from, to),
        });
    }
    let range = || {
        let what = match to {
            DataType::Int2 => "smallint",
            DataType::Int8 => "bigint",
            _ => "integer",
        };
        PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, format!("{what} out of range"))
    };
    match to {
        DataType::Numeric(m) => {
            let n = match &d {
                Datum::Bool(_) => return cannot_cast(from, to),
                _ => d.as_numeric().ok_or_else(|| cannot_cast_err(from, to))?,
            };
            let n = match m {
                Some((p, sc)) => n.apply_typmod(*p, *sc)?,
                None => n,
            };
            Ok(Datum::Numeric(n))
        }
        DataType::Int2 | DataType::Int4 | DataType::Int8 => {
            let v: i64 = if let Some(i) = d.as_i64() {
                i
            } else if let Datum::Numeric(n) = &d {
                // numeric -> int rounds half away from zero
                if n.is_nan() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot convert NaN to {}", to.name());
                }
                if !n.is_finite() {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot convert infinity to {}", to.name());
                }
                n.to_i64().ok_or_else(range)?
            } else if let Some(f) = d.as_f64() {
                // float -> int rounds half to even like rint()
                if f.is_nan() || f.is_infinite() {
                    return Err(range());
                }
                let r = f.round_ties_even();
                if r < i64::MIN as f64 || r >= i64::MAX as f64 {
                    return Err(range());
                }
                r as i64
            } else if let Datum::Bool(b) = d {
                if matches!(to, DataType::Int4) && explicit {
                    b as i64
                } else {
                    return cannot_cast(from, to);
                }
            } else {
                return cannot_cast(from, to);
            };
            Ok(match to {
                DataType::Int2 => Datum::Int2(i16::try_from(v).map_err(|_| range())?),
                DataType::Int4 => Datum::Int4(i32::try_from(v).map_err(|_| range())?),
                _ => Datum::Int8(v),
            })
        }
        DataType::Float4 | DataType::Float8 => {
            let single = matches!(to, DataType::Float4);
            // numeric_float4 / numeric_float8 go through the text form and
            // float4in / float8in
            if let Datum::Numeric(n) = &d {
                let t = n.to_string();
                return Ok(if single { Datum::Float4(crate::adt::float::float4in(&t)?) } else { Datum::Float8(crate::adt::float::float8in(&t)?) });
            }
            let f = d.as_f64().ok_or_else(|| cannot_cast_err(from, to))?;
            Ok(if single {
                // dtof() checks the narrowing; i4tof and friends cannot fail
                if let Datum::Float8(_) = d { Datum::Float4(crate::adt::float::dtof(f)?) } else { Datum::Float4(f as f32) }
            } else {
                Datum::Float8(f)
            })
        }
        DataType::Bool => match d {
            Datum::Int4(i) if explicit => Ok(Datum::Bool(i != 0)),
            Datum::Bool(_) => Ok(d),
            _ => cannot_cast(from, to),
        },
        _ => cannot_cast(from, to),
    }
}

fn cast_datetime(d: Datum, from: &DataType, to: &DataType) -> PgResult<Datum> {
    use crate::datetime::*;
    let tz = session_tz();
    let date_ts = |v: i32| match v {
        DATE_NOBEGIN => TS_NOBEGIN,
        DATE_NOEND => TS_NOEND,
        _ => v as i64 * USECS_PER_DAY,
    };
    let ts_date = |t: i64| -> PgResult<Datum> {
        Ok(Datum::Date(match t {
            TS_NOBEGIN => DATE_NOBEGIN,
            TS_NOEND => DATE_NOEND,
            _ => i32::try_from(t.div_euclid(USECS_PER_DAY)).map_err(|_| PgError::new("22008", "date out of range"))?,
        }))
    };
    Ok(match (&d, to) {
        (Datum::Date(v), DataType::Timestamp(_)) => Datum::Timestamp(date_ts(*v)),
        (Datum::Date(v), DataType::TimestampTz(_)) => Datum::TimestampTz(local_to_tz(date_ts(*v), &tz)),
        (Datum::Timestamp(t), DataType::TimestampTz(p)) => Datum::TimestampTz(round_prec(local_to_tz(*t, &tz), *p)),
        (Datum::Timestamp(t), DataType::Timestamp(p)) => Datum::Timestamp(round_prec(*t, *p)),
        (Datum::TimestampTz(t), DataType::TimestampTz(p)) => Datum::TimestampTz(round_prec(*t, *p)),
        (Datum::TimestampTz(t), DataType::Timestamp(p)) => Datum::Timestamp(round_prec(tz_to_local(*t, &tz).0, *p)),
        (Datum::Timestamp(t), DataType::Date) => ts_date(*t)?,
        (Datum::TimestampTz(t), DataType::Date) => ts_date(tz_to_local(*t, &tz).0)?,
        (Datum::Timestamp(t), DataType::Time(p)) => Datum::Time(round_prec(t.rem_euclid(USECS_PER_DAY), *p)),
        (Datum::TimestampTz(t), DataType::Time(p)) => Datum::Time(round_prec(tz_to_local(*t, &tz).0.rem_euclid(USECS_PER_DAY), *p)),
        (Datum::Time(t), DataType::Time(p)) => Datum::Time(round_prec(*t, *p)),
        (Datum::Time(t), DataType::TimeTz(p)) => {
            let (t, z) = crate::datetime::time_timetz(*t);
            Datum::TimeTz(round_prec(t, *p), z)
        }
        (Datum::TimeTz(t, z), DataType::TimeTz(p)) => Datum::TimeTz(round_prec(*t, *p), *z),
        (Datum::TimeTz(t, _), DataType::Time(p)) => Datum::Time(round_prec(*t, *p)),
        (Datum::TimestampTz(t), DataType::TimeTz(p)) => {
            let (local, z, _) = tz_to_local(*t, &tz);
            Datum::TimeTz(round_prec(local.rem_euclid(USECS_PER_DAY), *p), z)
        }
        (Datum::Time(t), DataType::Interval) => Datum::Interval(Interval { months: 0, days: 0, micros: *t }),
        (Datum::Interval(v), DataType::Time(_)) => {
            if !v.is_finite() {
                return Err(PgError::new(code::DATETIME_VALUE_OUT_OF_RANGE, "cannot convert infinite interval to time"));
            }
            Datum::Time(v.micros.rem_euclid(USECS_PER_DAY))
        }
        (Datum::Interval(_), DataType::Interval) | (Datum::Date(_), DataType::Date) => d,
        _ => return cannot_cast(from, to),
    })
}

fn cannot_cast_err(from: &DataType, to: &DataType) -> PgError {
    PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot cast type {from} to {to}"))
}
fn cannot_cast<T>(from: &DataType, to: &DataType) -> PgResult<T> {
    Err(cannot_cast_err(from, to))
}

/// Can `from` be implicitly / by assignment coerced to `to`?
/// (A simplified view of pg_cast castcontext 'i' and 'a'.)
pub fn can_coerce(from: &DataType, to: &DataType, assignment: bool) -> bool {
    use crate::pgcat::parse_coerce::CoercionContext as C;
    can_coerce_ctx(from, to, if assignment { C::Assignment } else { C::Implicit })
}

/// can_coerce_type() from the PostgreSQL 19 port, on rustyelephant types.
/// Types that differ only in typmod are the same pg_type (length coercion
/// is applied separately, as in PostgreSQL).
pub fn can_coerce_ctx(from: &DataType, to: &DataType, ccontext: crate::pgcat::parse_coerce::CoercionContext) -> bool {
    if from == to || matches!(from, DataType::Unknown) {
        return true;
    }
    let (f, t) = (from.oid(), to.oid());
    if f == 0 || t == 0 {
        return false;
    }
    crate::pgcat::parse_coerce::can_coerce_type(f, t, ccontext)
}

/// Comparison used by btree opclasses, ORDER BY, GROUP BY, DISTINCT.
/// NULLs sort last (ascending) as in PostgreSQL. Callers handle NULL
/// semantics for `=` themselves.
pub fn compare_datums(a: &Datum, b: &Datum) -> Ordering {
    match (a, b) {
        (Datum::Null, Datum::Null) => Ordering::Equal,
        (Datum::Null, _) => Ordering::Greater,
        (_, Datum::Null) => Ordering::Less,
        (Datum::Bool(x), Datum::Bool(y)) => x.cmp(y),
        (Datum::Bit(x), Datum::Bit(y)) => crate::adt::varbit::bit_cmp(x, y),
        // byteacmp: memcmp, then the shorter first
        (Datum::Bytea(x), Datum::Bytea(y)) => x.as_slice().cmp(y.as_slice()),
        (Datum::Text(x), Datum::Text(y)) => x.cmp(y),
        (Datum::Numeric(x), Datum::Numeric(y)) => x.cmp(y),
        (Datum::Date(x), Datum::Date(y)) => x.cmp(y),
        (Datum::Time(x), Datum::Time(y)) | (Datum::Timestamp(x), Datum::Timestamp(y)) | (Datum::TimestampTz(x), Datum::TimestampTz(y)) => x.cmp(y),
        (Datum::Interval(x), Datum::Interval(y)) => x.cmp_span(y),
        (Datum::TimeTz(x, a), Datum::TimeTz(y, b)) => crate::datetime::timetz_cmp((*x, *a), (*y, *b)),
        (Datum::Oid(x) | Datum::Reg(x, _), Datum::Oid(y) | Datum::Reg(y, _)) => x.cmp(y),
        (Datum::Array(x), Datum::Array(y)) => {
            for (p, q) in x.items.iter().zip(&y.items) {
                let c = compare_datums(p, q);
                if c != Ordering::Equal {
                    return c;
                }
            }
            x.items.len().cmp(&y.items.len()).then_with(|| if x.vector || y.vector { Ordering::Equal } else { crate::adt::arrays::cmp_dims(x, y) })
        }
        // record_cmp(): field by field, NULLs equal and last
        (Datum::Jsonb(x), Datum::Jsonb(y)) => crate::adt::json::cmp(x, y),
        (Datum::Basic(x), Datum::Basic(y)) => crate::adt::basic::cmp(x, y),
        (Datum::TsVector(x), Datum::TsVector(y)) => crate::adt::tsvector::cmp(x, y),
        (Datum::TsQuery(x), Datum::TsQuery(y)) => crate::adt::tsquery::cmp(x, y),
        (Datum::Enum(_, x), Datum::Enum(_, y)) => x.total_cmp(y),
        (Datum::Range(x), Datum::Range(y)) => crate::adt::rangetypes::range_cmp(x, y),
        // (only for the pages of indexes)
        (Datum::Geo(x), Datum::Geo(y)) => crate::adt::geo::cmp(x, y),
        (Datum::Multirange(x), Datum::Multirange(y)) => crate::adt::rangetypes::multirange_cmp(x, y),
        (Datum::Record(x), Datum::Record(y)) => {
            let (x, y) = (&x.vals, &y.vals);
            x.iter().zip(y.iter()).map(|(p, q)| compare_datums(p, q)).find(|c| *c != Ordering::Equal).unwrap_or_else(|| x.len().cmp(&y.len()))
        }
        _ => {
            if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
                return x.cmp(&y);
            }
            match (a.as_f64(), b.as_f64()) {
                // float8 btree ordering: NaN is greater than everything
                (Some(x), Some(y)) => match (x.is_nan(), y.is_nan()) {
                    (true, true) => Ordering::Equal,
                    (true, false) => Ordering::Greater,
                    (false, true) => Ordering::Less,
                    _ => x.partial_cmp(&y).unwrap(),
                },
                _ => Ordering::Equal,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn float_output_matches_postgres() {
        assert_eq!(float_out(1.0), "1");
        assert_eq!(float_out(0.1), "0.1");
        assert_eq!(float_out(1e20), "1e+20");
        assert_eq!(float_out(1.5e-7), "1.5e-07");
        assert_eq!(float_out(f64::INFINITY), "Infinity");
    }

    #[test]
    fn int4_input() {
        assert_eq!(datum_from_text(" 42 ", &DataType::Int4).unwrap(), Datum::Int4(42));
        assert_eq!(datum_from_text("abc", &DataType::Int4).unwrap_err().sqlstate, code::INVALID_TEXT_REPRESENTATION);
        assert_eq!(datum_from_text("99999999999", &DataType::Int4).unwrap_err().sqlstate, code::NUMERIC_VALUE_OUT_OF_RANGE);
    }

    #[test]
    fn varchar_length() {
        assert!(datum_from_text("abcdef", &DataType::Varchar(Some(3))).is_err());
        assert_eq!(datum_from_text("ab", &DataType::Char(4)).unwrap(), Datum::Text("ab  ".into()));
    }
}
