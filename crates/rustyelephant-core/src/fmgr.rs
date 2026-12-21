//! The built-in function table, keyed by pg_proc.prosrc: the role of
//! PostgreSQL's fmgrtab (src/backend/utils/Gen_fmgrtab.pl output), mapping
//! the C function name of an internal-language built-in to rustyelephant's
//! implementation of it.
//!
//! Function resolution (pgcat::parse_func) picks the pg_proc row; the binder
//! coerces the arguments to its declared types and looks its prosrc up here.
//! A built-in that is not listed is reported as not implemented yet.

use crate::plan::ScalarFunc;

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

#[derive(Debug, Clone, Copy)]
pub struct Builtin {
    pub func: ScalarFunc,
    pub args: ArgMode,
}

use ArgMode::*;
use ScalarFunc as F;

/// (prosrc, implementation, argument handling)
static TABLE: &[(&str, ScalarFunc, ArgMode)] = &[
    // varlena.c, oracle_compat.c
    ("lower", F::Lower, Declared),
    ("upper", F::Upper, Declared),
    ("initcap", F::InitCap, Declared),
    ("textlen", F::Length, Declared),
    ("bpcharlen", F::Length, Text),
    ("text_reverse", F::Reverse, Declared),
    ("md5_text", F::Md5, Declared),
    ("ascii", F::Ascii, Declared),
    ("chr", F::Chr, Declared),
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
    // float.c, int.c, int8.c, numeric.c
    ("dround", F::Round, Declared),
    ("numeric_round", F::Round, Declared),
    ("dtrunc", F::Trunc, Declared),
    ("numeric_trunc", F::Trunc, Declared),
    ("dfloor", F::Floor, Declared),
    ("numeric_floor", F::Floor, Declared),
    ("dceil", F::Ceil, Declared),
    ("numeric_ceil", F::Ceil, Declared),
    ("dsign", F::Sign, Declared),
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
    ("dsqrt", F::Sqrt, Declared),
    ("numeric_sqrt", F::Sqrt, Declared),
    ("dexp", F::Exp, Declared),
    ("numeric_exp", F::Exp, Declared),
    ("dlog1", F::Ln, Declared),
    ("numeric_ln", F::Ln, Declared),
    ("dlog10", F::Log10, Declared),
    ("numeric_log", F::Log, Declared),
    ("dpow", F::Power, Declared),
    ("numeric_power", F::Power, Declared),
    ("drandom", F::Random, Declared),
    ("dpi", F::Pi, Declared),
    // misc.c, name.c, version.c
    ("pgsql_version", F::Version, Declared),
    ("current_user", F::CurrentUser, Declared),
    ("session_user", F::CurrentUser, Declared),
    ("current_database", F::CurrentDatabase, Declared),
    ("current_schema", F::CurrentSchema, Declared),
];

/// The implementation of a built-in, by its prosrc.
pub fn lookup(prosrc: &str) -> Option<Builtin> {
    TABLE.iter().find(|(s, _, _)| *s == prosrc).map(|(_, func, args)| Builtin { func: *func, args: *args })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_entry_is_an_internal_builtin() {
        for (src, _, _) in TABLE {
            assert!(
                crate::pgcat::data::PROCS.iter().any(|p| p.src == *src && p.lang == 'i'),
                "{src} is not the prosrc of an internal-language pg_proc row"
            );
        }
    }
}
