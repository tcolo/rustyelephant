//! The built-in function table, keyed by pg_proc.prosrc: the role of
//! PostgreSQL's fmgrtab (src/backend/utils/Gen_fmgrtab.pl output), mapping
//! the C function name of an internal-language built-in to rustyelephant's
//! implementation of it.
//!
//! Function resolution (pgcat::parse_func) picks the pg_proc row; the binder
//! coerces the arguments to its declared types and looks its prosrc up here.
//! A built-in that is not listed is reported as not implemented yet.

use crate::adt::float::FloatOp;
use crate::adt::varbit::BitOp;
use crate::adt::bytea::ByteaOp;
use crate::adt::hashfn::HashOp;
use crate::numeric::NumOp;
use crate::adt::int::IntOp;
use crate::adt::regexp::RegexpOp;
use crate::adt::varlena::TextOp;
use crate::plan::RandomOp;
use crate::datetime_ops::DtOp;
use crate::plan::ScalarFunc;
use crate::syscat::CatFunc;

/// How the binder prepares the arguments of a built-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgMode {
    /// coerce each argument to its declared type
    Declared,
    /// convert every argument to text with its output function (the
    /// "any" arguments of concat(), and bpchar inputs whose trailing
    /// blanks the C function ignores)
    Text,
}

/// The executor node that runs a built-in.
#[derive(Debug, Clone, Copy)]
pub enum Impl {
    Scalar(ScalarFunc),
    /// catalog, array, json and settings functions (syscat::call)
    Cat(CatFunc),
}

#[derive(Debug, Clone, Copy)]
pub struct Builtin {
    pub func: Impl,
    pub args: ArgMode,
}

use ArgMode::*;
use ScalarFunc as F;

/// (prosrc, implementation, argument handling)
static TABLE: &[(&str, ScalarFunc, ArgMode)] = &[
    // bytea.c, encode.c (and the bytea functions of oracle_compat.c,
    // like.c, mbutils.c and cryptohashfuncs.c)
    ("byteacat", F::Bytea(ByteaOp::Cat), Declared),
    ("byteaoctetlen", F::Bytea(ByteaOp::OctetLength), Declared),
    ("bytea_substr", F::Bytea(ByteaOp::Substr), Declared),
    ("bytea_substr_no_len", F::Bytea(ByteaOp::SubstrNoLen), Declared),
    ("byteaoverlay", F::Bytea(ByteaOp::Overlay), Declared),
    ("byteaoverlay_no_len", F::Bytea(ByteaOp::OverlayNoLen), Declared),
    ("byteapos", F::Bytea(ByteaOp::Position), Declared),
    ("byteaGetByte", F::Bytea(ByteaOp::GetByte), Declared),
    ("byteaSetByte", F::Bytea(ByteaOp::SetByte), Declared),
    ("byteaGetBit", F::Bytea(ByteaOp::GetBit), Declared),
    ("byteaSetBit", F::Bytea(ByteaOp::SetBit), Declared),
    ("bytea_bit_count", F::Bytea(ByteaOp::BitCount), Declared),
    ("bytea_reverse", F::Bytea(ByteaOp::Reverse), Declared),
    ("byteatrim", F::Bytea(ByteaOp::Btrim), Declared),
    ("bytealtrim", F::Bytea(ByteaOp::Ltrim), Declared),
    ("byteartrim", F::Bytea(ByteaOp::Rtrim), Declared),
    ("bytealike", F::Bytea(ByteaOp::Like), Declared),
    ("byteanlike", F::Bytea(ByteaOp::NotLike), Declared),
    ("like_escape_bytea", F::Bytea(ByteaOp::LikeEscape), Declared),
    ("binary_encode", F::Bytea(ByteaOp::Encode), Declared),
    ("binary_decode", F::Bytea(ByteaOp::Decode), Declared),
    ("pg_convert_from", F::Bytea(ByteaOp::ConvertFrom), Declared),
    ("pg_convert_to", F::Bytea(ByteaOp::ConvertTo), Declared),
    ("pg_convert", F::Bytea(ByteaOp::Convert), Declared),
    ("length_in_encoding", F::Bytea(ByteaOp::LengthInEncoding), Declared),
    ("md5_bytea", F::Bytea(ByteaOp::Md5), Declared),
    ("sha224_bytea", F::Bytea(ByteaOp::Sha224), Declared),
    ("sha256_bytea", F::Bytea(ByteaOp::Sha256), Declared),
    ("sha384_bytea", F::Bytea(ByteaOp::Sha384), Declared),
    ("sha512_bytea", F::Bytea(ByteaOp::Sha512), Declared),
    ("crc32_bytea", F::Bytea(ByteaOp::Crc32), Declared),
    ("crc32c_bytea", F::Bytea(ByteaOp::Crc32c), Declared),
    ("bytea_int2", F::Bytea(ByteaOp::ToInt2), Declared),
    ("bytea_int4", F::Bytea(ByteaOp::ToInt4), Declared),
    ("bytea_int8", F::Bytea(ByteaOp::ToInt8), Declared),
    ("int2_bytea", F::Bytea(ByteaOp::FromInt2), Declared),
    ("int4_bytea", F::Bytea(ByteaOp::FromInt4), Declared),
    ("int8_bytea", F::Bytea(ByteaOp::FromInt8), Declared),
    ("bytea_larger", F::Bytea(ByteaOp::Larger), Declared),
    ("bytea_smaller", F::Bytea(ByteaOp::Smaller), Declared),
    ("byteacmp", F::Bytea(ByteaOp::Cmp), Declared),
    // varbit.c
    ("bitcat", F::Bit(BitOp::Cat), Declared),
    ("bit_and", F::Bit(BitOp::And), Declared),
    ("bit_or", F::Bit(BitOp::Or), Declared),
    ("bitxor", F::Bit(BitOp::Xor), Declared),
    ("bitnot", F::Bit(BitOp::Not), Declared),
    ("bitshiftleft", F::Bit(BitOp::ShiftLeft), Declared),
    ("bitshiftright", F::Bit(BitOp::ShiftRight), Declared),
    ("bitlength", F::Bit(BitOp::Length), Declared),
    ("bitoctetlength", F::Bit(BitOp::OctetLength), Declared),
    ("bit_bit_count", F::Bit(BitOp::BitCount), Declared),
    ("bitgetbit", F::Bit(BitOp::GetBit), Declared),
    ("bitsetbit", F::Bit(BitOp::SetBit), Declared),
    ("bitsubstr", F::Bit(BitOp::Substr), Declared),
    ("bitsubstr_no_len", F::Bit(BitOp::SubstrNoLen), Declared),
    ("bitoverlay", F::Bit(BitOp::Overlay), Declared),
    ("bitoverlay_no_len", F::Bit(BitOp::OverlayNoLen), Declared),
    ("bitposition", F::Bit(BitOp::Position), Declared),
    ("bitcmp", F::Bit(BitOp::Cmp), Declared),
    // int.c, int8.c
    ("int2and", F::Int(IntOp::And), Declared),
    ("int4and", F::Int(IntOp::And), Declared),
    ("int8and", F::Int(IntOp::And), Declared),
    ("int2or", F::Int(IntOp::Or), Declared),
    ("int4or", F::Int(IntOp::Or), Declared),
    ("int8or", F::Int(IntOp::Or), Declared),
    ("int2xor", F::Int(IntOp::Xor), Declared),
    ("int4xor", F::Int(IntOp::Xor), Declared),
    ("int8xor", F::Int(IntOp::Xor), Declared),
    ("int2not", F::Int(IntOp::Not), Declared),
    ("int4not", F::Int(IntOp::Not), Declared),
    ("int8not", F::Int(IntOp::Not), Declared),
    ("int2shl", F::Int(IntOp::Shl), Declared),
    ("int4shl", F::Int(IntOp::Shl), Declared),
    ("int8shl", F::Int(IntOp::Shl), Declared),
    ("int2shr", F::Int(IntOp::Shr), Declared),
    ("int4shr", F::Int(IntOp::Shr), Declared),
    ("int8shr", F::Int(IntOp::Shr), Declared),
    ("int4gcd", F::Int(IntOp::Gcd), Declared),
    ("int8gcd", F::Int(IntOp::Gcd), Declared),
    ("int4lcm", F::Int(IntOp::Lcm), Declared),
    ("int8lcm", F::Int(IntOp::Lcm), Declared),
    ("int2larger", F::Int(IntOp::Larger), Declared),
    ("int4larger", F::Int(IntOp::Larger), Declared),
    ("int8larger", F::Int(IntOp::Larger), Declared),
    ("int2smaller", F::Int(IntOp::Smaller), Declared),
    ("int4smaller", F::Int(IntOp::Smaller), Declared),
    ("int8smaller", F::Int(IntOp::Smaller), Declared),
    ("numeric_fac", F::Int(IntOp::Fac), Declared),
    // timestamp.c, date.c, formatting.c
    ("now", F::Dt(DtOp::Now), Declared),
    ("statement_timestamp", F::Dt(DtOp::StatementTimestamp), Declared),
    ("clock_timestamp", F::Dt(DtOp::ClockTimestamp), Declared),
    ("extract_date", F::Dt(DtOp::Extract(0)), Declared),
    ("extract_time", F::Dt(DtOp::Extract(1)), Declared),
    ("extract_timestamp", F::Dt(DtOp::Extract(2)), Declared),
    ("extract_timestamptz", F::Dt(DtOp::Extract(3)), Declared),
    ("extract_interval", F::Dt(DtOp::Extract(4)), Declared),
    ("time_part", F::Dt(DtOp::DatePart(1)), Declared),
    ("timestamp_part", F::Dt(DtOp::DatePart(2)), Declared),
    ("timestamptz_part", F::Dt(DtOp::DatePart(3)), Declared),
    ("interval_part", F::Dt(DtOp::DatePart(4)), Declared),
    ("timestamp_trunc", F::Dt(DtOp::DateTrunc(2)), Declared),
    ("timestamptz_trunc", F::Dt(DtOp::DateTrunc(3)), Declared),
    ("interval_trunc", F::Dt(DtOp::DateTrunc(4)), Declared),
    ("timestamptz_trunc_zone", F::Dt(DtOp::DateTruncZone), Declared),
    ("timestamp_age", F::Dt(DtOp::Age2), Declared),
    ("timestamptz_age", F::Dt(DtOp::AgeTz2), Declared),
    ("make_date", F::Dt(DtOp::MakeDate), Declared),
    ("make_time", F::Dt(DtOp::MakeTime), Declared),
    ("make_timestamp", F::Dt(DtOp::MakeTimestamp), Declared),
    ("make_timestamptz", F::Dt(DtOp::MakeTimestampTz), Declared),
    ("make_timestamptz_at_timezone", F::Dt(DtOp::MakeTimestampTz), Declared),
    ("make_interval", F::Dt(DtOp::MakeInterval), Declared),
    ("interval_justify_days", F::Dt(DtOp::JustifyDays), Declared),
    ("interval_justify_hours", F::Dt(DtOp::JustifyHours), Declared),
    ("interval_justify_interval", F::Dt(DtOp::JustifyInterval), Declared),
    ("date_finite", F::Dt(DtOp::IsFinite(0)), Declared),
    ("timestamp_finite", F::Dt(DtOp::IsFinite(2)), Declared),
    ("interval_finite", F::Dt(DtOp::IsFinite(4)), Declared),
    ("timestamp_zone", F::Dt(DtOp::AtTimeZone(0)), Declared),
    ("timestamptz_zone", F::Dt(DtOp::AtTimeZone(1)), Declared),
    ("timestamp_izone", F::Dt(DtOp::AtTimeZone(2)), Declared),
    ("timestamptz_izone", F::Dt(DtOp::AtTimeZone(3)), Declared),
    ("timestamp_to_char", F::Dt(DtOp::ToChar(2)), Declared),
    ("timestamptz_to_char", F::Dt(DtOp::ToChar(3)), Declared),
    ("interval_to_char", F::Dt(DtOp::ToChar(4)), Declared),
    ("float8_timestamptz", F::Dt(DtOp::ToTimestampEpoch), Declared),
    ("to_timestamp", F::Dt(DtOp::ToTimestampFmt), Declared),
    ("to_date", F::Dt(DtOp::ToDate), Declared),
    ("numeric_to_char", F::Text(TextOp::ToChar(0)), Declared),
    ("int4_to_char", F::Text(TextOp::ToChar(1)), Declared),
    ("int8_to_char", F::Text(TextOp::ToChar(2)), Declared),
    ("float4_to_char", F::Text(TextOp::ToChar(3)), Declared),
    ("float8_to_char", F::Text(TextOp::ToChar(4)), Declared),
    ("numeric_to_number", F::Text(TextOp::ToNumber), Declared),
    // varlena.c, oracle_compat.c
    ("lower", F::Lower, Declared),
    ("upper", F::Upper, Declared),
    ("initcap", F::InitCap, Declared),
    ("textlen", F::Length, Declared),
    ("bpcharlen", F::Length, Text),
    ("text_reverse", F::Reverse, Declared),
    ("md5_text", F::Md5, Declared),
    ("ascii", F::Ascii, Declared),
    ("btrim", F::Btrim, Declared),
    ("btrim1", F::Btrim, Declared),
    ("ltrim", F::Ltrim, Declared),
    ("ltrim1", F::Ltrim, Declared),
    ("rtrim", F::Rtrim, Declared),
    ("rtrim1", F::Rtrim, Declared),
    ("text_substr", F::Substr, Declared),
    ("text_substr_no_len", F::Substr, Declared),
    ("replace_text", F::Replace, Declared),
    ("textpos", F::Strpos, Declared),
    ("text_left", F::Left, Declared),
    ("text_right", F::Right, Declared),
    ("repeat", F::Repeat, Declared),
    ("lpad", F::Lpad, Declared),
    ("rpad", F::Rpad, Declared),
    ("split_part", F::SplitPart, Declared),
    ("text_concat", F::Concat, Text),
    ("text_concat_ws", F::ConcatWs, Text),
    ("chr", F::Text(TextOp::Chr), Declared),
    ("textoverlay", F::Text(TextOp::Overlay), Declared),
    ("textoverlay_no_len", F::Text(TextOp::Overlay), Declared),
    ("translate", F::Text(TextOp::Translate), Declared),
    ("text_starts_with", F::Text(TextOp::StartsWith), Declared),
    ("text_to_array", F::Text(TextOp::TextToArray), Declared),
    ("text_to_array_null", F::Text(TextOp::TextToArray), Declared),
    ("text_format", F::Text(TextOp::Format { variadic: false }), Text),
    ("text_format_nv", F::Text(TextOp::Format { variadic: false }), Text),
    ("to_hex32", F::Text(TextOp::ToHex32), Declared),
    ("to_hex64", F::Text(TextOp::ToHex64), Declared),
    ("to_bin32", F::Text(TextOp::ToBin32), Declared),
    ("to_bin64", F::Text(TextOp::ToBin64), Declared),
    ("to_oct32", F::Text(TextOp::ToOct32), Declared),
    ("to_oct64", F::Text(TextOp::ToOct64), Declared),
    ("unistr", F::Text(TextOp::Unistr), Declared),
    ("textoctetlen", F::Text(TextOp::OctetLength), Declared),
    ("parse_ident", F::Text(TextOp::ParseIdent), Declared),
    // like.c, like_match.c
    ("like_escape", F::Text(TextOp::LikeEscape), Declared),
    // regexp.c
    ("textregexsubstr", F::Regexp(RegexpOp::Substr), Declared),
    ("textregexreplace_noopt", F::Regexp(RegexpOp::ReplaceNoOpt), Declared),
    ("textregexreplace", F::Regexp(RegexpOp::Replace), Declared),
    ("textregexreplace_extended", F::Regexp(RegexpOp::ReplaceExtended), Declared),
    ("textregexreplace_extended_no_n", F::Regexp(RegexpOp::ReplaceExtended), Declared),
    ("textregexreplace_extended_no_flags", F::Regexp(RegexpOp::ReplaceExtended), Declared),
    ("regexp_count", F::Regexp(RegexpOp::Count), Declared),
    ("regexp_count_no_start", F::Regexp(RegexpOp::Count), Declared),
    ("regexp_count_no_flags", F::Regexp(RegexpOp::Count), Declared),
    ("regexp_instr", F::Regexp(RegexpOp::Instr), Declared),
    ("regexp_instr_no_start", F::Regexp(RegexpOp::Instr), Declared),
    ("regexp_instr_no_n", F::Regexp(RegexpOp::Instr), Declared),
    ("regexp_instr_no_endoption", F::Regexp(RegexpOp::Instr), Declared),
    ("regexp_instr_no_flags", F::Regexp(RegexpOp::Instr), Declared),
    ("regexp_instr_no_subexpr", F::Regexp(RegexpOp::Instr), Declared),
    ("regexp_like", F::Regexp(RegexpOp::Like), Declared),
    ("regexp_like_no_flags", F::Regexp(RegexpOp::Like), Declared),
    ("regexp_match", F::Regexp(RegexpOp::Match), Declared),
    ("regexp_match_no_flags", F::Regexp(RegexpOp::Match), Declared),
    ("regexp_split_to_array", F::Regexp(RegexpOp::SplitToArray), Declared),
    ("regexp_split_to_array_no_flags", F::Regexp(RegexpOp::SplitToArray), Declared),
    ("regexp_substr", F::Regexp(RegexpOp::Substring), Declared),
    ("regexp_substr_no_start", F::Regexp(RegexpOp::Substring), Declared),
    ("regexp_substr_no_n", F::Regexp(RegexpOp::Substring), Declared),
    ("regexp_substr_no_flags", F::Regexp(RegexpOp::Substring), Declared),
    ("regexp_substr_no_subexpr", F::Regexp(RegexpOp::Substring), Declared),
    ("similar_to_escape_1", F::Regexp(RegexpOp::SimilarToEscape), Declared),
    ("similar_to_escape_2", F::Regexp(RegexpOp::SimilarToEscape), Declared),
    ("similar_escape", F::Regexp(RegexpOp::SimilarEscape), Declared),
    // float.c, int.c, int8.c, numeric.c
    ("dround", F::Float(FloatOp::Round), Declared),
    ("numeric_round", F::Round, Declared),
    ("dtrunc", F::Float(FloatOp::Trunc), Declared),
    ("numeric_trunc", F::Trunc, Declared),
    ("dfloor", F::Float(FloatOp::Floor), Declared),
    ("numeric_floor", F::Floor, Declared),
    ("dceil", F::Float(FloatOp::Ceil), Declared),
    ("numeric_ceil", F::Ceil, Declared),
    ("dsign", F::Float(FloatOp::Sign), Declared),
    ("numeric_sign", F::Sign, Declared),
    ("int2abs", F::Abs, Declared),
    ("int4abs", F::Abs, Declared),
    ("int8abs", F::Abs, Declared),
    ("float4abs", F::Abs, Declared),
    ("float8abs", F::Abs, Declared),
    ("numeric_abs", F::Abs, Declared),
    ("int2mod", F::Mod, Declared),
    ("int4mod", F::Mod, Declared),
    ("int8mod", F::Mod, Declared),
    ("numeric_mod", F::Mod, Declared),
    ("dsqrt", F::Float(FloatOp::Sqrt), Declared),
    ("numeric_sqrt", F::Sqrt, Declared),
    ("dexp", F::Float(FloatOp::Exp), Declared),
    ("numeric_exp", F::Exp, Declared),
    ("dlog1", F::Float(FloatOp::Ln), Declared),
    ("numeric_ln", F::Ln, Declared),
    ("dlog10", F::Float(FloatOp::Log10), Declared),
    ("numeric_log", F::Log, Declared),
    ("dpow", F::Float(FloatOp::Pow), Declared),
    ("numeric_power", F::Power, Declared),
    ("drandom", F::Random(RandomOp::Double), Declared),
    ("dpi", F::Pi, Declared),
    // hashfunc.c, varlena.c, numeric.c: hash support functions
    ("hashint2", F::Hash(HashOp::Int32), Declared),
    ("hashint4", F::Hash(HashOp::Int32), Declared),
    ("hashoid", F::Hash(HashOp::Int32), Declared),
    ("hashchar", F::Hash(HashOp::Int32), Declared),
    ("hashbool", F::Hash(HashOp::Int32), Declared),
    ("hashint8", F::Hash(HashOp::Int8), Declared),
    ("hashfloat4", F::Hash(HashOp::Float4), Declared),
    ("hashfloat8", F::Hash(HashOp::Float8), Declared),
    ("hashtext", F::Hash(HashOp::Text), Declared),
    ("hashname", F::Hash(HashOp::Text), Declared),
    ("hash_numeric", F::Hash(HashOp::Numeric), Declared),
    // numeric.c
    ("numeric_scale", F::Num(NumOp::Scale), Declared),
    ("numeric_min_scale", F::Num(NumOp::MinScale), Declared),
    ("numeric_trim_scale", F::Num(NumOp::TrimScale), Declared),
    ("numeric_div_trunc", F::Num(NumOp::DivTrunc), Declared),
    ("numeric_gcd", F::Num(NumOp::Gcd), Declared),
    ("numeric_lcm", F::Num(NumOp::Lcm), Declared),
    ("numeric_inc", F::Num(NumOp::Inc), Declared),
    ("width_bucket_numeric", F::Num(NumOp::WidthBucket), Declared),
    // float.c
    ("dcbrt", F::Float(FloatOp::Cbrt), Declared),
    ("dacos", F::Float(FloatOp::Acos), Declared),
    ("dasin", F::Float(FloatOp::Asin), Declared),
    ("datan", F::Float(FloatOp::Atan), Declared),
    ("datan2", F::Float(FloatOp::Atan2), Declared),
    ("dcos", F::Float(FloatOp::Cos), Declared),
    ("dcot", F::Float(FloatOp::Cot), Declared),
    ("dsin", F::Float(FloatOp::Sin), Declared),
    ("dtan", F::Float(FloatOp::Tan), Declared),
    ("dacosd", F::Float(FloatOp::Acosd), Declared),
    ("dasind", F::Float(FloatOp::Asind), Declared),
    ("datand", F::Float(FloatOp::Atand), Declared),
    ("datan2d", F::Float(FloatOp::Atan2d), Declared),
    ("dcosd", F::Float(FloatOp::Cosd), Declared),
    ("dcotd", F::Float(FloatOp::Cotd), Declared),
    ("dsind", F::Float(FloatOp::Sind), Declared),
    ("dtand", F::Float(FloatOp::Tand), Declared),
    ("degrees", F::Float(FloatOp::Degrees), Declared),
    ("radians", F::Float(FloatOp::Radians), Declared),
    ("dsinh", F::Float(FloatOp::Sinh), Declared),
    ("dcosh", F::Float(FloatOp::Cosh), Declared),
    ("dtanh", F::Float(FloatOp::Tanh), Declared),
    ("dasinh", F::Float(FloatOp::Asinh), Declared),
    ("dacosh", F::Float(FloatOp::Acosh), Declared),
    ("datanh", F::Float(FloatOp::Atanh), Declared),
    ("derf", F::Float(FloatOp::Erf), Declared),
    ("derfc", F::Float(FloatOp::Erfc), Declared),
    ("dgamma", F::Float(FloatOp::Gamma), Declared),
    ("dlgamma", F::Float(FloatOp::Lgamma), Declared),
    ("width_bucket_float8", F::Float(FloatOp::WidthBucket), Declared),
    // pseudorandomfuncs.c
    ("drandom_normal", F::Random(RandomOp::Normal), Declared),
    ("int4random", F::Random(RandomOp::IntRange), Declared),
    ("int8random", F::Random(RandomOp::IntRange), Declared),
    ("setseed", F::Random(RandomOp::Setseed), Declared),
    // misc.c, name.c, version.c
    ("pgsql_version", F::Version, Declared),
    ("current_user", F::CurrentUser, Declared),
    ("session_user", F::CurrentUser, Declared),
    ("current_database", F::CurrentDatabase, Declared),
    ("current_schema", F::CurrentSchema, Declared),
];

use CatFunc as C;

/// Catalog, array, json and settings functions (ruleutils.c, acl.c,
/// namespace.c, regproc.c, arrayfuncs.c, array_userfuncs.c, json.c, guc.c,
/// quote.c, dbsize.c, ...)
static CAT_TABLE: &[(&str, CatFunc, ArgMode)] = &[
    ("pg_get_userbyid", C::GetUserById, Declared),
    ("pg_table_is_visible", C::TableIsVisible, Declared),
    ("pg_type_is_visible", C::TypeIsVisible, Declared),
    ("pg_function_is_visible", C::TypeIsVisible, Declared),
    ("pg_collation_is_visible", C::TypeIsVisible, Declared),
    ("format_type", C::FormatType, Declared),
    ("pg_get_expr", C::GetExpr, Declared),
    ("pg_get_expr_ext", C::GetExpr, Declared),
    ("pg_get_indexdef", C::GetIndexDef, Declared),
    ("pg_get_indexdef_ext", C::GetIndexDef, Declared),
    ("pg_get_constraintdef", C::GetConstraintDef, Declared),
    ("pg_get_constraintdef_ext", C::GetConstraintDef, Declared),
    ("pg_get_serial_sequence", C::GetSerialSequence, Declared),
    ("PG_encoding_to_char", C::EncodingToChar, Declared),
    ("pg_relation_is_publishable", C::RelationIsPublishable, Declared),
    // no views, triggers, statistics objects, user functions or partitioning
    ("pg_get_statisticsobjdef_columns", C::AlwaysNull, Declared),
    ("pg_get_ruledef", C::GetRuleDef, Declared),
    ("pg_get_ruledef_ext", C::GetRuleDef, Declared),
    ("pg_get_viewdef", C::GetViewDef { by_name: false }, Declared),
    ("pg_get_viewdef_ext", C::GetViewDef { by_name: false }, Declared),
    ("pg_get_viewdef_wrap", C::GetViewDef { by_name: false }, Declared),
    ("pg_get_viewdef_name", C::GetViewDef { by_name: true }, Declared),
    ("pg_get_viewdef_name_ext", C::GetViewDef { by_name: true }, Declared),
    ("pg_get_triggerdef", C::AlwaysNull, Declared),
    ("pg_get_triggerdef_ext", C::AlwaysNull, Declared),
    ("pg_get_functiondef", C::AlwaysNull, Declared),
    ("pg_get_partkeydef", C::AlwaysNull, Declared),
    ("pg_partition_root", C::AlwaysNull, Declared),
    ("to_regclass", C::ToReg(crate::types::RegKind::Class), Declared),
    ("to_regtype", C::ToReg(crate::types::RegKind::Type), Declared),
    ("to_regnamespace", C::ToReg(crate::types::RegKind::Namespace), Declared),
    ("to_regrole", C::ToReg(crate::types::RegKind::Role), Declared),
    ("current_schemas", C::CurrentSchemas, Declared),
    ("pg_is_in_recovery", C::AlwaysFalse, Declared),
    ("acldefault_sql", C::AclDefault, Declared),
    ("pg_export_snapshot", C::ExportSnapshot, Declared),
    // no tablespaces besides the built-in ones
    ("pg_tablespace_location", C::AlwaysNull, Declared),
    // sequence.c
    ("nextval_oid", C::NextVal, Declared),
    ("currval_oid", C::CurrVal, Declared),
    ("setval_oid", C::SetVal, Declared),
    ("setval3_oid", C::SetVal, Declared),
    ("lastval", C::LastVal, Declared),
    ("array_to_text", C::ArrayToString, Declared),
    ("array_to_text_null", C::ArrayToString, Declared),
    ("array_upper", C::ArrayUpper, Declared),
    ("array_lower", C::ArrayLower, Declared),
    ("array_length", C::ArrayLength, Declared),
    ("array_cardinality", C::Cardinality, Declared),
    ("array_cat", C::ArrayCat, Declared),
    ("array_append", C::ArrayAppend, Declared),
    ("array_prepend", C::ArrayPrepend, Declared),
    ("array_position", C::ArrayPosition, Declared),
    ("array_remove", C::ArrayRemove, Declared),
    ("pg_backend_pid", C::PgBackendPid, Declared),
    ("pg_table_size", C::RelationSize, Declared),
    ("pg_relation_size", C::RelationSize, Declared),
    ("pg_total_relation_size", C::RelationSize, Declared),
    ("pg_indexes_size", C::RelationSize, Declared),
    ("json_build_object", C::JsonBuildObject, Declared),
    ("json_build_object_noargs", C::JsonBuildObject, Declared),
    ("json_build_array", C::JsonBuildArray, Declared),
    ("json_build_array_noargs", C::JsonBuildArray, Declared),
    ("set_config_by_name", C::SetConfig, Declared),
    ("pg_isolation_test_session_is_blocked", C::IsolationTestSessionIsBlocked, Declared),
    ("show_config_by_name", C::CurrentSetting, Declared),
    ("show_config_by_name_missing_ok", C::CurrentSetting, Declared),
    ("quote_ident", C::QuoteIdent, Declared),
    ("quote_literal", C::QuoteLiteral, Declared),
    ("quote_nullable", C::QuoteNullable, Declared),
    ("pg_size_pretty", C::SizePretty, Declared),
];

/// The implementation of a built-in, by its prosrc.
pub fn lookup(prosrc: &str) -> Option<Builtin> {
    if let Some((_, func, args)) = TABLE.iter().find(|(s, _, _)| *s == prosrc) {
        return Some(Builtin { func: Impl::Scalar(*func), args: *args });
    }
    if let Some((_, func, args)) = CAT_TABLE.iter().find(|(s, _, _)| *s == prosrc) {
        return Some(Builtin { func: Impl::Cat(*func), args: *args });
    }
    // acl.c: has_*_privilege_* and pg_has_role_*; there are no privileges
    // to check (every session is a superuser)
    if (prosrc.starts_with("has_") && prosrc.contains("_privilege")) || prosrc.starts_with("pg_has_role_") {
        return Some(Builtin { func: Impl::Cat(C::AlwaysTrue), args: ArgMode::Declared });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_is_an_internal_builtin() {
        for src in TABLE.iter().map(|x| x.0).chain(CAT_TABLE.iter().map(|x| x.0)) {
            assert!(
                crate::pgcat::data::PROCS.iter().any(|p| p.src == src && p.lang == 'i'),
                "{src} is not the prosrc of an internal-language pg_proc row"
            );
        }
    }
}
