//! COPY: a port of commands/copy.c (ProcessCopyOptions, the column list),
//! copyfromparse.c (CopyReadLineText, CopyReadAttributesText /
//! CopyReadAttributesCSV, header handling, NextCopyFrom with ON_ERROR),
//! copyfrom.c (CopyFrom: defaults, WHERE, constraints, the error context)
//! and copyto.c (CopyAttributeOutText / CopyAttributeOutCSV, headers).
//!
//! The text and CSV formats are supported, to and from the client
//! (STDIN / STDOUT) and server-side files.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::{Binder, SessionInfo};
use crate::ast::{CopyArg, CopyOption, CopyStmt};
use crate::catalog::{Catalog, Row, Table};
use crate::error::{PgError, PgResult, code};
use crate::exec::{ExecCtx, eval};
use crate::pg_err;
use crate::plan::BExpr;
use crate::storage::{Storage, Txn};
use crate::types::Datum;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Csv,
    Binary,
    Json,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Header {
    False,
    True,
    Match,
    /// HEADER n: skip n lines
    Lines(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnError {
    Stop,
    Ignore,
    SetNull,
}

/// CopyFormatOptions
#[derive(Debug, Clone)]
pub struct Options {
    pub format: Format,
    pub delim: u8,
    pub null_print: String,
    pub default_print: Option<String>,
    pub header: Header,
    pub quote: u8,
    pub escape: u8,
    pub force_quote: Option<Vec<String>>,
    pub force_quote_all: bool,
    pub force_notnull: Option<Vec<String>>,
    pub force_notnull_all: bool,
    pub force_null: Option<Vec<String>>,
    pub force_null_all: bool,
    pub freeze: bool,
    pub on_error: OnError,
    pub verbose: bool,
    pub reject_limit: i64,
    /// the rows of JSON as the elements of one array
    pub force_array: bool,
    /// LATIN1 file encoding (else UTF8)
    pub latin1: bool,
}

fn opt_err(c: &'static str, m: impl Into<String>, o: &CopyOption) -> PgError {
    crate::analyze::errpos(PgError::new(c, m), o.loc.get())
}

/// defGetString()
fn def_string(o: &CopyOption) -> PgResult<String> {
    match &o.arg {
        CopyArg::Str(s) | CopyArg::Num(s) => Ok(s.clone()),
        CopyArg::Bool(b) => Ok(if *b { "true".into() } else { "false".into() }),
        CopyArg::None => pg_err!(code::SYNTAX_ERROR, "{} requires a parameter", o.name),
        CopyArg::Star => Ok("*".into()),
        CopyArg::List(_) => pg_err!(code::SYNTAX_ERROR, "{} requires a parameter", o.name),
    }
}

/// defGetBoolean()
fn def_bool(o: &CopyOption) -> PgResult<bool> {
    match &o.arg {
        CopyArg::None => Ok(true),
        CopyArg::Bool(b) => Ok(*b),
        CopyArg::Num(n) if n == "0" => Ok(false),
        CopyArg::Num(n) if n == "1" => Ok(true),
        CopyArg::Str(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "on" => Ok(true),
            "false" | "off" => Ok(false),
            _ => pg_err!(code::SYNTAX_ERROR, "{} requires a Boolean value", o.name),
        },
        _ => pg_err!(code::SYNTAX_ERROR, "{} requires a Boolean value", o.name),
    }
}

fn col_list(o: &CopyOption) -> PgResult<(Option<Vec<String>>, bool)> {
    match &o.arg {
        CopyArg::Star => Ok((None, true)),
        CopyArg::List(v) => Ok((Some(v.clone()), false)),
        _ => Err(opt_err(code::INVALID_PARAMETER_VALUE, format!("argument to option \"{}\" must be a list of column names", o.name), o)),
    }
}

/// ProcessCopyOptions()
pub fn process_options(opts: &[CopyOption], is_from: bool) -> PgResult<Options> {
    let mut format: Option<Format> = None;
    let mut freeze: Option<bool> = None;
    let mut delim: Option<String> = None;
    let mut null_print: Option<String> = None;
    let mut default_print: Option<String> = None;
    let mut header: Option<Header> = None;
    let mut quote: Option<String> = None;
    let mut escape: Option<String> = None;
    let mut fq: Option<(Option<Vec<String>>, bool)> = None;
    let mut fnn: Option<(Option<Vec<String>>, bool)> = None;
    let mut fnl: Option<(Option<Vec<String>>, bool)> = None;
    let mut encoding: Option<bool> = None;
    let mut on_error: Option<OnError> = None;
    let mut verbosity: Option<bool> = None;
    let mut reject_limit: Option<i64> = None;
    let mut force_array: Option<bool> = None;
    let conflict = |o: &CopyOption| opt_err(code::SYNTAX_ERROR, "conflicting or redundant options", o);
    for o in opts {
        match o.name.as_str() {
            "format" => {
                if format.is_some() {
                    return Err(conflict(o));
                }
                let f = def_string(o)?;
                format = Some(match f.as_str() {
                    "text" => Format::Text,
                    "csv" => Format::Csv,
                    "binary" => Format::Binary,
                    "json" => Format::Json,
                    _ => return Err(opt_err(code::INVALID_PARAMETER_VALUE, format!("COPY format \"{f}\" not recognized"), o)),
                });
            }
            "freeze" => {
                if freeze.is_some() {
                    return Err(conflict(o));
                }
                freeze = Some(def_bool(o)?);
            }
            "delimiter" => {
                if delim.is_some() {
                    return Err(conflict(o));
                }
                delim = Some(def_string(o)?);
            }
            "null" => {
                if null_print.is_some() {
                    return Err(conflict(o));
                }
                null_print = Some(def_string(o)?);
            }
            "default" => {
                if default_print.is_some() {
                    return Err(conflict(o));
                }
                default_print = Some(def_string(o)?);
            }
            "header" => {
                if header.is_some() {
                    return Err(conflict(o));
                }
                header = Some(header_option(o, is_from)?);
            }
            "quote" => {
                if quote.is_some() {
                    return Err(conflict(o));
                }
                quote = Some(def_string(o)?);
            }
            "escape" => {
                if escape.is_some() {
                    return Err(conflict(o));
                }
                escape = Some(def_string(o)?);
            }
            "force_quote" => {
                if fq.is_some() {
                    return Err(conflict(o));
                }
                fq = Some(col_list(o)?);
            }
            "force_not_null" => {
                if fnn.is_some() {
                    return Err(conflict(o));
                }
                fnn = Some(col_list(o)?);
            }
            "force_null" => {
                if fnl.is_some() {
                    return Err(conflict(o));
                }
                fnl = Some(col_list(o)?);
            }
            "encoding" => {
                if encoding.is_some() {
                    return Err(conflict(o));
                }
                let e = def_string(o)?.to_ascii_lowercase().replace(['-', '_'], "");
                encoding = Some(match e.as_str() {
                    "utf8" | "unicode" | "sqlascii" => false,
                    "latin1" | "iso88591" => true,
                    _ => return Err(opt_err(code::INVALID_PARAMETER_VALUE, format!("argument to option \"{}\" must be a valid encoding name", o.name), o)),
                });
            }
            "force_array" => {
                if force_array.is_some() {
                    return Err(conflict(o));
                }
                force_array = Some(def_bool(o)?);
            }
            "on_error" => {
                if on_error.is_some() {
                    return Err(conflict(o));
                }
                let s = def_string(o)?;
                if !is_from {
                    return Err(opt_err(code::INVALID_PARAMETER_VALUE, "COPY ON_ERROR cannot be used with COPY TO", o));
                }
                on_error = Some(match s.to_ascii_lowercase().as_str() {
                    "stop" => OnError::Stop,
                    "ignore" => OnError::Ignore,
                    "set_null" => OnError::SetNull,
                    _ => return Err(opt_err(code::INVALID_PARAMETER_VALUE, format!("COPY ON_ERROR \"{s}\" not recognized"), o)),
                });
            }
            "log_verbosity" => {
                if verbosity.is_some() {
                    return Err(conflict(o));
                }
                let s = def_string(o)?;
                verbosity = Some(match s.to_ascii_lowercase().as_str() {
                    "silent" | "default" => false,
                    "verbose" => true,
                    _ => return Err(opt_err(code::INVALID_PARAMETER_VALUE, format!("COPY LOG_VERBOSITY \"{s}\" not recognized"), o)),
                });
            }
            "reject_limit" => {
                if reject_limit.is_some() {
                    return Err(conflict(o));
                }
                let n = match &o.arg {
                    CopyArg::None => return pg_err!(code::SYNTAX_ERROR, "{} requires a numeric value", o.name),
                    a => {
                        let s = match a {
                            CopyArg::Str(s) | CopyArg::Num(s) => s.clone(),
                            _ => return pg_err!(code::SYNTAX_ERROR, "{} requires a numeric value", o.name),
                        };
                        crate::adt::numutils::pg_strtoint64(&s)?
                    }
                };
                if n <= 0 {
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "REJECT_LIMIT ({n}) must be greater than zero");
                }
                reject_limit = Some(n);
            }
            _ => return Err(opt_err(code::SYNTAX_ERROR, format!("option \"{}\" not recognized", o.name), o)),
        }
    }
    let format = format.unwrap_or(Format::Text);
    let mode = |f: Format| if f == Format::Binary { "BINARY" } else { "JSON" };
    let binlike = matches!(format, Format::Binary | Format::Json);
    if delim.is_some() && binlike {
        return pg_err!(code::SYNTAX_ERROR, "cannot specify DELIMITER in {} mode", mode(format));
    }
    if null_print.is_some() && binlike {
        return pg_err!(code::SYNTAX_ERROR, "cannot specify NULL in {} mode", mode(format));
    }
    if default_print.is_some() && binlike {
        return pg_err!(code::SYNTAX_ERROR, "cannot specify DEFAULT in {} mode", mode(format));
    }
    let csv = format == Format::Csv;
    let delim = delim.unwrap_or_else(|| if csv { ",".into() } else { "\t".into() });
    let null_print = null_print.unwrap_or_else(|| if csv { String::new() } else { "\\N".into() });
    let (quote_s, escape_s) = if csv {
        let q = quote.clone().unwrap_or_else(|| "\"".into());
        let e = escape.clone().unwrap_or_else(|| q.clone());
        (Some(q), Some(e))
    } else {
        (quote.clone(), escape.clone())
    };
    if delim.len() != 1 {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY delimiter must be a single one-byte character");
    }
    if delim.contains(['\r', '\n']) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY delimiter cannot be newline or carriage return");
    }
    if null_print.contains(['\r', '\n']) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY null representation cannot use newline or carriage return");
    }
    if let Some(d) = &default_print
        && d.contains(['\r', '\n']) {
            return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY default representation cannot use newline or carriage return");
        }
    if !csv && "\\.abcdefghijklmnopqrstuvwxyz0123456789".contains(delim.as_str()) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY delimiter cannot be \"{delim}\"");
    }
    let header = header.unwrap_or(Header::False);
    if header != Header::False && binlike {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot specify HEADER in {} mode", mode(format));
    }
    if !csv && quote.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY QUOTE requires CSV mode");
    }
    if csv && quote_s.as_ref().unwrap().len() != 1 {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY quote must be a single one-byte character");
    }
    if csv && delim.as_bytes()[0] == quote_s.as_ref().unwrap().as_bytes()[0] {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY delimiter and quote must be different");
    }
    if !csv && escape.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY ESCAPE requires CSV mode");
    }
    if csv && escape_s.as_ref().unwrap().len() != 1 {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY escape must be a single one-byte character");
    }
    if !csv && fq.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY FORCE_QUOTE requires CSV mode");
    }
    if fq.is_some() && is_from {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY FORCE_QUOTE cannot be used with COPY FROM");
    }
    if !csv && fnn.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY FORCE_NOT_NULL requires CSV mode");
    }
    if fnn.is_some() && !is_from {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY FORCE_NOT_NULL cannot be used with COPY TO");
    }
    if !csv && fnl.is_some() {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY FORCE_NULL requires CSV mode");
    }
    if fnl.is_some() && !is_from {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY FORCE_NULL cannot be used with COPY TO");
    }
    if null_print.contains(delim.as_str()) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY delimiter character must not appear in the NULL specification");
    }
    if csv && null_print.contains(quote_s.as_deref().unwrap()) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "CSV quote character must not appear in the NULL specification");
    }
    if freeze == Some(true) && !is_from {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY FREEZE cannot be used with COPY TO");
    }
    if format == Format::Json && is_from {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY FORMAT JSON is not supported for COPY FROM");
    }
    if format != Format::Json && force_array == Some(true) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY FORCE_ARRAY can only be used with JSON mode");
    }
    if let Some(d) = &default_print {
        if !is_from {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY DEFAULT cannot be used with COPY TO");
        }
        if d.contains(delim.as_str()) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY delimiter character must not appear in the DEFAULT specification");
        }
        if csv && d.contains(quote_s.as_deref().unwrap()) {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "CSV quote character must not appear in the DEFAULT specification");
        }
        if *d == null_print {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "NULL specification and DEFAULT specification cannot be the same");
        }
    }
    let on_error = on_error.unwrap_or(OnError::Stop);
    if format == Format::Binary && on_error != OnError::Stop {
        return pg_err!(code::SYNTAX_ERROR, "only ON_ERROR STOP is allowed in BINARY mode");
    }
    if reject_limit.is_some() && on_error != OnError::Ignore {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "COPY REJECT_LIMIT requires ON_ERROR to be set to IGNORE");
    }
    let (fq, fq_all) = fq.unwrap_or((None, false));
    let (fnn, fnn_all) = fnn.unwrap_or((None, false));
    let (fnl, fnl_all) = fnl.unwrap_or((None, false));
    Ok(Options {
        format,
        delim: delim.as_bytes()[0],
        null_print,
        default_print,
        header,
        quote: quote_s.map(|q| q.as_bytes()[0]).unwrap_or(b'"'),
        escape: escape_s.map(|e| e.as_bytes()[0]).unwrap_or(b'"'),
        force_quote: fq,
        force_quote_all: fq_all,
        force_notnull: fnn,
        force_notnull_all: fnn_all,
        force_null: fnl,
        force_null_all: fnl_all,
        freeze: freeze.unwrap_or(false),
        on_error,
        verbose: verbosity.unwrap_or(false),
        reject_limit: reject_limit.unwrap_or(0),
        force_array: force_array.unwrap_or(false),
        latin1: encoding.unwrap_or(false),
    })
}

/// defGetCopyHeaderOption()
fn header_option(o: &CopyOption, is_from: bool) -> PgResult<Header> {
    let ival: i64 = match &o.arg {
        CopyArg::None => return Ok(Header::True),
        CopyArg::Bool(b) => return Ok(if *b { Header::True } else { Header::False }),
        CopyArg::Num(n) => n.parse().unwrap_or(-1),
        CopyArg::Str(s) => match s.to_ascii_lowercase().as_str() {
            "true" | "on" => return Ok(Header::True),
            "false" | "off" => return Ok(Header::False),
            "match" => {
                if !is_from {
                    return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use \"{s}\" with HEADER in COPY TO");
                }
                return Ok(Header::Match);
            }
            _ => match s.trim().parse::<i32>() {
                Ok(v) => v as i64,
                Err(_) => {
                    return pg_err!(
                        code::SYNTAX_ERROR,
                        "{} requires a Boolean value, an integer value greater than or equal to zero, or the string \"match\"",
                        o.name
                    );
                }
            },
        },
        _ => return pg_err!(code::SYNTAX_ERROR, "{} requires a Boolean value, an integer value greater than or equal to zero, or the string \"match\"", o.name),
    };
    if ival < 0 {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "a negative integer value cannot be specified for {}", o.name);
    }
    if !is_from && ival > 1 {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "cannot use multi-line header in COPY TO");
    }
    Ok(match ival {
        0 => Header::False,
        1 => Header::True,
        n => Header::Lines(n),
    })
}

/// CopyGetAttnums(): the column list, or every column
pub fn attnums(t: &Table, cols: &[String]) -> PgResult<Vec<usize>> {
    if cols.is_empty() {
        return Ok((0..t.columns.len()).filter(|&i| t.columns[i].generated.is_none()).collect());
    }
    let mut out = Vec::new();
    for c in cols {
        let Some(i) = t.column_index(c) else {
            return pg_err!(code::UNDEFINED_COLUMN, "column \"{c}\" of relation \"{}\" does not exist", t.name);
        };
        if t.columns[i].generated.is_some() {
            return Err(PgError::new("42P10", format!("column \"{c}\" is a generated column")).with_detail("Generated columns cannot be used in COPY."));
        }
        if out.contains(&i) {
            return pg_err!(code::DUPLICATE_COLUMN, "column \"{c}\" specified more than once");
        }
        out.push(i);
    }
    Ok(out)
}

/// The FORCE_* column lists: the columns must be in the COPY
fn force_flags(t: Option<&Table>, names: &[String], attnums: &[usize], list: &Option<Vec<String>>, all: bool, what: &str) -> PgResult<Vec<bool>> {
    let mut flags = vec![all; attnums.len()];
    if let Some(l) = list {
        for n in l {
            let pos = match t {
                Some(t) => {
                    let Some(i) = t.column_index(n) else {
                        return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" of relation \"{}\" does not exist", t.name);
                    };
                    attnums.iter().position(|&a| a == i)
                }
                None => match names.iter().position(|x| x == n) {
                    Some(p) => Some(p),
                    None => return pg_err!(code::UNDEFINED_COLUMN, "column \"{n}\" does not exist"),
                },
            };
            match pos {
                Some(p) => flags[p] = true,
                None => return pg_err!(code::INVALID_COLUMN_REFERENCE, "{what} column \"{n}\" not referenced by COPY"),
            }
        }
    }
    Ok(flags)
}

// ----------------------------------------------------------------------
// COPY TO
// ----------------------------------------------------------------------

/// CopyAttributeOutText()
fn out_text(buf: &mut Vec<u8>, s: &str, delim: u8) {
    for &c in s.as_bytes() {
        if c < 0x20 {
            let e = match c {
                0x08 => Some(b'b'),
                0x0c => Some(b'f'),
                b'\n' => Some(b'n'),
                b'\r' => Some(b'r'),
                b'\t' => Some(b't'),
                0x0b => Some(b'v'),
                _ => None,
            };
            match e {
                Some(e) => {
                    buf.push(b'\\');
                    buf.push(e);
                }
                None if c == delim => {
                    buf.push(b'\\');
                    buf.push(c);
                }
                None => buf.push(c),
            }
        } else if c == b'\\' || c == delim {
            buf.push(b'\\');
            buf.push(c);
        } else {
            buf.push(c);
        }
    }
}

/// CopyAttributeOutCSV()
fn out_csv(buf: &mut Vec<u8>, s: &str, mut use_quote: bool, o: &Options, single_attr: bool) {
    if !use_quote && s == o.null_print {
        use_quote = true;
    }
    if !use_quote {
        if single_attr && s == "\\." {
            use_quote = true;
        } else {
            use_quote = s.bytes().any(|c| c == o.delim || c == o.quote || c == b'\n' || c == b'\r');
        }
    }
    if use_quote {
        buf.push(o.quote);
        for &c in s.as_bytes() {
            if c == o.quote || c == o.escape {
                buf.push(o.escape);
            }
            buf.push(c);
        }
        buf.push(o.quote);
    } else {
        buf.extend_from_slice(s.as_bytes());
    }
}

fn encode_out(o: &Options, line: Vec<u8>) -> PgResult<Vec<u8>> {
    if !o.latin1 {
        return Ok(line);
    }
    let s = String::from_utf8_lossy(&line);
    let mut out = Vec::with_capacity(s.len());
    for ch in s.chars() {
        let c = ch as u32;
        if c > 0xff {
            let mut b = [0u8; 4];
            let bytes = ch.encode_utf8(&mut b).as_bytes();
            let hex: Vec<String> = bytes.iter().map(|x| format!("0x{x:02x}")).collect();
            return Err(PgError::new("22P05", format!("character with byte sequence {} in encoding \"UTF8\" has no equivalent in encoding \"LATIN1\"", hex.join(" "))));
        }
        out.push(c as u8);
    }
    Ok(out)
}

/// What COPY TO writes, line by line
pub struct CopyOut {
    options: Options,
    names: Vec<String>,
    force_quote: Vec<bool>,
    /// of each column, for JSON
    types: Vec<crate::types::DataType>,
    /// json_row_delim_needed: there was a row before
    more: std::cell::Cell<bool>,
}

impl CopyOut {
    pub fn new(options: Options, names: Vec<String>, types: Vec<crate::types::DataType>, force_quote: Vec<bool>) -> PgResult<CopyOut> {
        if options.format == Format::Binary {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY BINARY is not implemented yet");
        }
        Ok(CopyOut { options, names, force_quote, types, more: Default::default() })
    }

    /// How many columns the client is told of: a line of JSON is one value
    /// (SendCopyBegin())
    pub fn width(&self) -> usize {
        if self.options.format == Format::Json { 1 } else { self.names.len() }
    }

    /// The line with the names of the columns, or that starts the array of
    /// JSON (CopyToTextLikeStart())
    pub fn header(&self) -> PgResult<Option<Vec<u8>>> {
        let o = &self.options;
        if o.force_array {
            return Ok(Some(b"[\n".to_vec()));
        }
        if o.header != Header::True {
            return Ok(None);
        }
        let mut line = Vec::new();
        for (k, n) in self.names.iter().enumerate() {
            if k > 0 {
                line.push(o.delim);
            }
            if o.format == Format::Csv {
                out_csv(&mut line, n, false, o, self.names.len() == 1);
            } else {
                out_text(&mut line, n, o.delim);
            }
        }
        line.push(b'\n');
        encode_out(o, line).map(Some)
    }

    /// CopyToJsonEnd()
    pub fn footer(&self) -> Option<Vec<u8>> {
        self.options.force_array.then(|| b"]\n".to_vec())
    }

    /// CopyToJsonOneRow()
    fn json(&self, r: &Row) -> PgResult<Vec<u8>> {
        use crate::adt::json::{escape_json, to_json};
        let mut line = String::new();
        if self.options.force_array {
            line.push(if self.more.replace(true) { ',' } else { ' ' });
        }
        line.push('{');
        for (k, ((d, n), ty)) in r.iter().zip(&self.names).zip(&self.types).enumerate() {
            if k > 0 {
                line.push(',');
            }
            escape_json(&mut line, n);
            line.push(':');
            to_json(&mut line, d, ty, false)?;
        }
        line.push_str("}\n");
        encode_out(&self.options, line.into_bytes())
    }

    /// CopyOneRowTo()
    pub fn line(&self, r: &Row) -> PgResult<Vec<u8>> {
        let o = &self.options;
        if o.format == Format::Json {
            return self.json(r);
        }
        let mut line = Vec::new();
        for (k, d) in r.iter().enumerate() {
            if k > 0 {
                line.push(o.delim);
            }
            match d.to_text() {
                None => line.extend_from_slice(o.null_print.as_bytes()),
                Some(s) => {
                    if o.format == Format::Csv {
                        out_csv(&mut line, &s, self.force_quote.get(k).copied().unwrap_or(false), o, self.names.len() == 1);
                    } else {
                        out_text(&mut line, &s, o.delim);
                    }
                }
            }
        }
        line.push(b'\n');
        encode_out(o, line)
    }
}

/// CopySendTextLikeEndOfRow(): what the server writes itself, to a file or a
/// program, has the line ends of its platform. The client always gets \n
pub fn platform_line(mut line: Vec<u8>, windows: bool) -> Vec<u8> {
    if windows && line.pop_if(|c| *c == b'\n').is_some() {
        line.extend_from_slice(b"\r\n");
    }
    line
}

#[test]
fn line_ends() {
    assert_eq!(platform_line(b"[1,\n2]\n".to_vec(), true), b"[1,\n2]\r\n");
    assert_eq!(platform_line(b"[1,\n2]\n".to_vec(), false), b"[1,\n2]\n");
}

/// Where the rows of a COPY TO come from
pub enum CopySource {
    Query(crate::plan::Query),
    /// some columns of a table, or of each partition
    Tables(Vec<(u32, Vec<usize>)>),
    Rows(Vec<Row>),
}

impl CopySource {
    /// Can the client have the rows as they come? (see dest.rs)
    pub fn only_reads(&self, storage: &Storage, txn: &Txn, cat: &Catalog) -> PgResult<bool> {
        match self {
            CopySource::Query(q) => crate::engine::TxnRows::new(storage, txn, cat).ready_to_stream(q),
            CopySource::Tables(l) => l.iter().try_for_each(|(oid, _)| storage.lock_for_read(txn, *oid)).map(|()| true),
            CopySource::Rows(_) => Ok(false),
        }
    }

    pub fn each(self, storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, params: &[Datum], f: &mut dyn FnMut(Row) -> PgResult<()>) -> PgResult<()> {
        match self {
            CopySource::Query(q) => {
                let src = crate::engine::TxnRows::new(storage, txn, cat);
                crate::exec::for_each_row(&q, &ExecCtx::new(cat, &src, params, info), f)
            }
            CopySource::Tables(l) => {
                for (oid, cols) in l {
                    let mut after = None;
                    loop {
                        let (rows, next) = storage.scan_first(txn, oid, after, 500, None)?;
                        for mut r in rows {
                            // (a column can be named once)
                            f(cols.iter().map(|&c| std::mem::replace(&mut r[c], Datum::Null)).collect())?;
                        }
                        if next.is_none() {
                            break;
                        }
                        after = next;
                    }
                }
                Ok(())
            }
            CopySource::Rows(rows) => rows.into_iter().try_for_each(f),
        }
    }
}

/// The column names of a COPY TO, its rows, and the columns of the table
pub fn copy_to_source(
    storage: &Storage,
    txn: &Txn,
    cat: &Catalog,
    info: &SessionInfo,
    st: &CopyStmt,
    ps: &crate::optimizer::Settings,
) -> PgResult<(Vec<(String, crate::types::DataType)>, CopySource, Option<Vec<usize>>)> {
    if let Some(q) = &st.query {
        let mut b = Binder::new(cat, info, &[]);
        let q = b.bind_select(q)?;
        b.check_rights()?;
        let q = crate::optimizer::optimize_query(q, cat, ps);
        let names = q.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
        return Ok((names, CopySource::Query(q), None));
    }
    let name = st.table.as_ref().unwrap();
    if cat.views.contains_key(name) {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot copy from view \"{name}\"")).with_hint("Try the COPY (SELECT ...) TO variant."));
    }
    let t = cat.tables.get(name).ok_or_else(|| cat.missing(name))?;
    if t.matview.as_ref().is_some_and(|m| !m.populated) {
        return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot copy from unpopulated materialized view \"{}\"", crate::names::bare(name))).with_hint("Use the REFRESH MATERIALIZED VIEW command."));
    }
    if t.foreign.is_some() {
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot copy from foreign table \"{}\"", crate::names::bare(name))).with_hint("Try the COPY (SELECT ...) TO variant."));
    }
    if let Some(f) = cat.inheritors(t).into_iter().find(|f| t.partitioned() && f.foreign.is_some()) {
        let n = crate::names::bare(&f.name);
        return Err(PgError::new(code::WRONG_OBJECT_TYPE, format!("cannot copy from foreign table \"{n}\""))
            .with_detail(format!("Partition \"{n}\" is a foreign table in partitioned table \"{}\".", crate::names::bare(name)))
            .with_hint("Try the COPY (SELECT ...) TO variant."));
    }
    let cols = attnums(t, &st.columns)?;
    if crate::policy::enabled(cat, info, None, t, false)? {
        // (`*` has the generated columns too)
        let cols: Vec<usize> = if st.columns.is_empty() { (0..t.columns.len()).collect() } else { cols };
        let q = crate::policy::copy_query(t, &cols);
        let (names, rows, _) = copy_to_source(storage, txn, cat, info, &CopyStmt { table: None, query: Some(Box::new(q)), ..st.clone() }, ps)?;
        return Ok((names, rows, Some(cols)));
    }
    let names = cols.iter().map(|&c| (t.columns[c].name.clone(), t.columns[c].ty.clone())).collect();
    // BeginCopyTo(): a partitioned table's rows are in its partitions, which
    // may have their columns in another order
    let of = if t.partitioned() { cat.inheritors(t).into_iter().filter(|p| !p.partitioned()).collect() } else { vec![t] };
    let place = |p: &Table| cols.iter().map(|&c| p.column_index(&t.columns[c].name).expect("a partition has every column")).collect();
    Ok((names, CopySource::Tables(of.into_iter().map(|p| (p.oid, place(p))).collect()), Some(cols)))
}

pub fn force_quote_flags(o: &Options, t: Option<&Table>, names: &[String], cols: &[usize]) -> PgResult<Vec<bool>> {
    force_flags(t, names, cols, &o.force_quote, o.force_quote_all, "FORCE_QUOTE")
}

// ----------------------------------------------------------------------
// COPY FROM: lines and fields
// ----------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Eol {
    Unknown,
    Nl,
    Cr,
    CrNl,
}

fn bad_format(m: impl Into<String>) -> PgError {
    PgError::new("22P04", m)
}

/// CopyReadLineText(): the lines of the input (without their newline),
/// each with the number of the line it starts on; the end-of-copy marker
/// ends the data in text mode
struct LineReader<'d> {
    data: &'d [u8],
    pos: usize,
    eol: Eol,
    csv: bool,
    quote: u8,
    escape: u8,
    /// cur_lineno
    lineno: u64,
    done: bool,
}

impl LineReader<'_> {
    fn next_line(&mut self) -> PgResult<Option<Vec<u8>>> {
        if self.done || self.pos >= self.data.len() {
            return Ok(None);
        }
        self.lineno += 1;
        let d = self.data;
        let start = self.pos;
        let mut i = self.pos;
        let mut in_quote = false;
        let mut last_was_esc = false;
        let escapec = if self.quote == self.escape { None } else { Some(self.escape) };
        loop {
            if i >= d.len() {
                // EOF without a newline: the last line
                self.pos = i;
                return Ok(Some(d[start..i].to_vec()));
            }
            let c = d[i];
            i += 1;
            if self.csv {
                if in_quote && Some(c) == escapec {
                    last_was_esc = !last_was_esc;
                }
                if c == self.quote && !last_was_esc {
                    in_quote = !in_quote;
                }
                if Some(c) != escapec {
                    last_was_esc = false;
                }
                if in_quote && c == (if self.eol == Eol::Nl { b'\n' } else { b'\r' }) {
                    self.lineno += 1;
                }
            }
            if c == b'\r' && (!self.csv || !in_quote) {
                let end = i - 1;
                if self.eol == Eol::Unknown || self.eol == Eol::CrNl {
                    if i < d.len() && d[i] == b'\n' {
                        i += 1;
                        self.eol = Eol::CrNl;
                    } else {
                        if self.eol == Eol::CrNl {
                            return Err(cr_error(self.csv));
                        }
                        self.eol = Eol::Cr;
                    }
                } else if self.eol == Eol::Nl {
                    return Err(cr_error(self.csv));
                }
                self.pos = i;
                return Ok(Some(d[start..end].to_vec()));
            }
            if c == b'\n' && (!self.csv || !in_quote) {
                if self.eol == Eol::Cr || self.eol == Eol::CrNl {
                    let (m, h) = if self.csv {
                        ("unquoted newline found in data", "Use quoted CSV field to represent newline.")
                    } else {
                        ("literal newline found in data", "Use \"\\n\" to represent newline.")
                    };
                    return Err(bad_format(m).with_hint(h));
                }
                self.eol = Eol::Nl;
                self.pos = i;
                return Ok(Some(d[start..i - 1].to_vec()));
            }
            if c == b'\\' && !self.csv {
                if i >= d.len() {
                    continue;
                }
                let c2 = d[i];
                if c2 == b'.' {
                    let backslash = i - 1;
                    i += 1;
                    // the end-of-copy marker
                    if self.eol == Eol::CrNl {
                        match d.get(i) {
                            Some(b'\n') => return Err(bad_format("end-of-copy marker does not match previous newline style")),
                            Some(b'\r') => i += 1,
                            None => {}
                            _ => return Err(bad_format("end-of-copy marker is not alone on its line")),
                        }
                    }
                    match d.get(i).copied() {
                        None => {}
                        Some(c3 @ (b'\r' | b'\n')) => {
                            if (self.eol == Eol::Nl && c3 != b'\n') || (self.eol == Eol::CrNl && c3 != b'\n') || (self.eol == Eol::Cr && c3 != b'\r') {
                                return Err(bad_format("end-of-copy marker does not match previous newline style"));
                            }
                        }
                        _ => return Err(bad_format("end-of-copy marker is not alone on its line")),
                    }
                    if backslash != start {
                        return Err(bad_format("end-of-copy marker is not alone on its line"));
                    }
                    self.done = true;
                    self.lineno -= 1;
                    return Ok(None);
                }
                i += 1;
            }
        }
    }
}

fn cr_error(csv: bool) -> PgError {
    let (m, h) = if csv {
        ("unquoted carriage return found in data", "Use quoted CSV field to represent carriage return.")
    } else {
        ("literal carriage return found in data", "Use \"\\r\" to represent carriage return.")
    };
    bad_format(m).with_hint(h)
}

/// A field of a line: None is NULL; `default` marks the DEFAULT string
struct Field {
    value: Option<Vec<u8>>,
    default: bool,
}

/// CopyReadAttributesText()
fn split_text(line: &[u8], o: &Options) -> Vec<Field> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let start = i;
        let mut val = Vec::new();
        let mut found_delim = false;
        while i < line.len() {
            let c = line[i];
            i += 1;
            if c == o.delim {
                found_delim = true;
                break;
            }
            if c == b'\\' {
                if i >= line.len() {
                    // a trailing backslash is dropped
                    break;
                }
                let c2 = line[i];
                i += 1;
                let v = match c2 {
                    b'0'..=b'7' => {
                        let mut v = (c2 - b'0') as u32;
                        for _ in 0..2 {
                            if i < line.len() && (b'0'..=b'7').contains(&line[i]) {
                                v = (v << 3) + (line[i] - b'0') as u32;
                                i += 1;
                            } else {
                                break;
                            }
                        }
                        (v & 0xff) as u8
                    }
                    b'x' => {
                        if i < line.len() && line[i].is_ascii_hexdigit() {
                            let mut v = (line[i] as char).to_digit(16).unwrap();
                            i += 1;
                            if i < line.len() && line[i].is_ascii_hexdigit() {
                                v = (v << 4) + (line[i] as char).to_digit(16).unwrap();
                                i += 1;
                            }
                            (v & 0xff) as u8
                        } else {
                            b'x'
                        }
                    }
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    other => other,
                };
                val.push(v);
                continue;
            }
            val.push(c);
        }
        let end = if found_delim { i - 1 } else { i };
        let raw = &line[start..end.max(start)];
        let field = if raw == o.null_print.as_bytes() {
            Field { value: None, default: false }
        } else if o.default_print.as_ref().is_some_and(|d| raw == d.as_bytes()) {
            Field { value: Some(val), default: true }
        } else {
            Field { value: Some(val), default: false }
        };
        out.push(field);
        if !found_delim {
            break;
        }
    }
    out
}

/// CopyReadAttributesCSV()
fn split_csv(line: &[u8], o: &Options) -> PgResult<Vec<Field>> {
    let mut out = Vec::new();
    let mut i = 0;
    loop {
        let start = i;
        let mut val = Vec::new();
        let mut found_delim = false;
        let mut saw_quote = false;
        'field: loop {
            loop {
                if i >= line.len() {
                    break 'field;
                }
                let c = line[i];
                i += 1;
                if c == o.delim {
                    found_delim = true;
                    break 'field;
                }
                if c == o.quote {
                    saw_quote = true;
                    break;
                }
                val.push(c);
            }
            loop {
                if i >= line.len() {
                    return Err(bad_format("unterminated CSV quoted field"));
                }
                let c = line[i];
                i += 1;
                if c == o.escape && i < line.len() && (line[i] == o.escape || line[i] == o.quote) {
                    val.push(line[i]);
                    i += 1;
                    continue;
                }
                if c == o.quote {
                    break;
                }
                val.push(c);
            }
        }
        let end = if found_delim { i - 1 } else { i };
        let raw = &line[start..end.max(start)];
        let field = if !saw_quote && raw == o.null_print.as_bytes() {
            Field { value: None, default: false }
        } else if o.default_print.as_ref().is_some_and(|d| raw == d.as_bytes()) {
            Field { value: Some(val), default: true }
        } else {
            Field { value: Some(val), default: false }
        };
        out.push(field);
        if !found_delim {
            break;
        }
    }
    Ok(out)
}

/// pg_verifymbstr(): a field's bytes as UTF-8 (after LATIN1 conversion)
fn decode(bytes: Vec<u8>, latin1: bool) -> PgResult<String> {
    if latin1 {
        return Ok(bytes.iter().map(|&b| b as char).collect());
    }
    if bytes.contains(&0) {
        return Err(PgError::new("22021", "invalid byte sequence for encoding \"UTF8\": 0x00"));
    }
    String::from_utf8(bytes).map_err(|e| {
        let b = e.as_bytes();
        let at = e.utf8_error().valid_up_to();
        let n = e.utf8_error().error_len().unwrap_or(b.len() - at).max(1);
        // report_invalid_encoding(): the bytes of the bad character
        let want = match b[at] {
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => 1,
        };
        let take = want.max(n).min(b.len() - at);
        let hex: Vec<String> = b[at..at + take].iter().map(|x| format!("0x{x:02x}")).collect();
        PgError::new("22021", format!("invalid byte sequence for encoding \"UTF8\": {}", hex.join(" ")))
    })
}

/// CopyLimitPrintoutLength()
fn limit_printout(s: &str) -> String {
    const MAX: usize = 100;
    if s.len() <= MAX {
        return s.to_string();
    }
    let mut n = MAX;
    while !s.is_char_boundary(n) {
        n -= 1;
    }
    format!("{}...", &s[..n])
}

fn with_context(mut e: PgError, ctx: String) -> PgError {
    e.context = Some(match e.context.take() {
        Some(c) => format!("{c}\n{ctx}"),
        None => ctx,
    });
    // (that in a query of a trigger stays)
    if e.internal_query().is_none() {
        e.position = None;
    }
    e
}

/// The parsed rows of a COPY FROM: per row, its line number and line
/// text and, per COPY column, the value text (None: NULL) or DEFAULT
pub struct ParsedRow {
    pub lineno: u64,
    pub line: String,
    pub values: Vec<Option<Datum>>,
    /// DEFAULT markers
    pub defaults: Vec<bool>,
}

/// NextCopyFrom() over all of the data: the converted rows, and the
/// number of rows skipped by ON_ERROR
#[allow(clippy::too_many_arguments)]
pub fn parse_rows(
    data: &[u8],
    o: &Options,
    t: &Table,
    cols: &[usize],
    cat: &Catalog,
    info: &SessionInfo,
    notices: &mut Vec<(&'static str, String)>,
) -> PgResult<(Vec<ParsedRow>, u64)> {
    if o.format == Format::Binary {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "COPY BINARY is not implemented yet");
    }
    let csv = o.format == Format::Csv;
    let names: Vec<String> = cols.iter().map(|&c| t.columns[c].name.clone()).collect();
    let fnn = force_flags(Some(t), &names, cols, &o.force_notnull, o.force_notnull_all, "FORCE_NOT_NULL")?;
    let fnl = force_flags(Some(t), &names, cols, &o.force_null, o.force_null_all, "FORCE_NULL")?;
    let mut rd = LineReader { data, pos: 0, eol: Eol::Unknown, csv, quote: o.quote, escape: o.escape, lineno: 0, done: false };
    let relname = t.name.clone();
    let line_ctx = |lineno: u64, line: Option<&str>| match line {
        Some(l) => format!("COPY {}, line {lineno}: \"{}\"", crate::names::bare(&relname), limit_printout(l)),
        None => format!("COPY {}, line {lineno}", crate::names::bare(&relname)),
    };
    let split = |line: &[u8]| -> PgResult<Vec<Field>> { if csv { split_csv(line, o) } else { Ok(split_text(line, o)) } };
    // the header lines
    let skip = match o.header {
        Header::False => 0,
        Header::True | Header::Match => 1,
        Header::Lines(n) => n,
    };
    for _ in 0..skip {
        let Some(line) = rd.next_line().map_err(|e| with_context(e, line_ctx(rd.lineno, None)))? else { break };
        if o.header == Header::Match {
            let text = String::from_utf8_lossy(&line).to_string();
            let ctx = |e: PgError| with_context(e, line_ctx(rd.lineno, Some(&text)));
            let fields = split(&line).map_err(ctx)?;
            if fields.len() != cols.len() {
                return Err(ctx(bad_format(format!("wrong number of fields in header line: got {}, expected {}", fields.len(), cols.len()))));
            }
            for (k, f) in fields.into_iter().enumerate() {
                let want = &names[k];
                match f.value {
                    None => {
                        return Err(ctx(bad_format(format!(
                            "column name mismatch in header line field {}: got null value (\"{}\"), expected \"{want}\"",
                            k + 1,
                            o.null_print
                        ))));
                    }
                    Some(v) => {
                        let got = decode(v, o.latin1).map_err(ctx)?;
                        if &got != want {
                            return Err(ctx(bad_format(format!("column name mismatch in header line field {}: got \"{got}\", expected \"{want}\"", k + 1))));
                        }
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    let mut skipped = 0u64;
    let mut set_null_rows = 0u64;
    let domains = cols.iter().map(|c| crate::domains::Checks::new(cat, info, &t.columns[*c].ty)).collect::<PgResult<Vec<_>>>()?;
    loop {
        let Some(line) = rd.next_line().map_err(|e| with_context(e, line_ctx(rd.lineno, None)))? else { break };
        let lineno = rd.lineno;
        let text = match decode(line.clone(), o.latin1) {
            Ok(s) => s,
            Err(e) => return Err(with_context(e, line_ctx(lineno, None))),
        };
        let ctx = |e: PgError| with_context(e, line_ctx(lineno, Some(&text)));
        let fields = split(&line).map_err(ctx)?;
        if !cols.is_empty() && fields.len() > cols.len() {
            return Err(ctx(bad_format("extra data after last expected column")));
        }
        if cols.is_empty() && !line.is_empty() {
            return Err(ctx(bad_format("extra data after last expected column")));
        }
        let mut values = Vec::with_capacity(cols.len());
        let mut defaults = Vec::with_capacity(cols.len());
        let mut skip_row = false;
        let mut row_set_null = false;
        let mut fields = fields.into_iter();
        for (k, &c) in cols.iter().enumerate() {
            let col = &t.columns[c];
            let Some(f) = fields.next() else {
                return Err(ctx(bad_format(format!("missing data for column \"{}\"", col.name))));
            };
            let mut value = match f.value {
                Some(v) => Some(decode(v, o.latin1).map_err(ctx)?),
                None => None,
            };
            if csv {
                if value.is_none() && fnn[k] {
                    value = Some(o.null_print.clone());
                } else if value.as_deref().is_some_and(|v| fnl[k] && v == o.null_print) {
                    value = None;
                }
            }
            if f.default {
                if !crate::syscat::has_default(col) {
                    return Err(ctx(bad_format("unexpected default marker in COPY data").with_detail(format!("Column \"{}\" has no default value.", col.name))));
                }
                values.push(None);
                defaults.push(true);
                continue;
            }
            // domain_in() sees NULLs too
            let checked = |d: Datum| match &domains[k] {
                Some(c) => c.run_alone(&d, cat, info).map(|_| d),
                None => Ok(d),
            };
            let d = match &value {
                None => checked(Datum::Null).map_err(|e| with_context(e, format!("COPY {}, line {lineno}, column {}: null input", crate::names::bare(&relname), col.name)))?,
                Some(s) => match crate::syscat::datum_in(cat, info, s, &col.ty).and_then(checked) {
                    Ok(d) => d,
                    Err(e) => {
                        let attctx = format!("COPY {}, line {lineno}, column {}: \"{}\"", crate::names::bare(&relname), col.name, limit_printout(s));
                        match o.on_error {
                            OnError::Stop => return Err(with_context(e, attctx)),
                            OnError::Ignore => {
                                if o.verbose {
                                    notices.push(("NOTICE", format!("skipping row due to data type incompatibility at line {lineno} for column \"{}\": \"{}\"", col.name, limit_printout(s))));
                                }
                                skip_row = true;
                                break;
                            }
                            OnError::SetNull => {
                                if col.not_null {
                                    // a NOT NULL column would refuse the NULL anyway
                                }
                                if o.verbose {
                                    notices.push(("NOTICE", format!("setting to null due to data type incompatibility at line {lineno} for column \"{}\": \"{}\"", col.name, limit_printout(s))));
                                }
                                row_set_null = true;
                                Datum::Null
                            }
                        }
                    }
                },
            };
            values.push(Some(d));
            defaults.push(false);
        }
        if skip_row {
            skipped += 1;
            if o.reject_limit > 0 && skipped as i64 > o.reject_limit {
                return Err(ctx(PgError::new(
                    code::INVALID_TEXT_REPRESENTATION,
                    format!("skipped more than REJECT_LIMIT ({}) rows due to data type incompatibility", o.reject_limit),
                )));
            }
            continue;
        }
        if row_set_null {
            set_null_rows += 1;
        }
        out.push(ParsedRow { lineno, line: text, values, defaults });
    }
    if skipped > 0 {
        notices.push((
            "NOTICE",
            if skipped == 1 { "1 row was skipped due to data type incompatibility".to_string() } else { format!("{skipped} rows were skipped due to data type incompatibility") },
        ));
    }
    if set_null_rows > 0 {
        notices.push((
            "NOTICE",
            if set_null_rows == 1 {
                "in 1 row, columns were set to null due to data type incompatibility".to_string()
            } else {
                format!("in {set_null_rows} rows, columns were set to null due to data type incompatibility")
            },
        ));
    }
    Ok((out, skipped))
}

/// The bound WHERE clause of a COPY FROM, over the table's row
pub fn bind_where(cat: &Catalog, info: &SessionInfo, t: &Table, e: &crate::ast::Expr) -> PgResult<BExpr> {
    if let Some(loc) = crate::ri::first_sublink(e) {
        return Err(crate::analyze::errpos(PgError::new(code::FEATURE_NOT_SUPPORTED, "cannot use subquery in COPY FROM WHERE condition"), loc));
    }
    let mut b = Binder::new(cat, info, &[]);
    b.push_table_scope(t, None);
    b.set_expr_kind("COPY FROM WHERE conditions");
    let w = b.bind_bool(e, "WHERE")?;
    if let Some(first) = t.columns.iter().find(|c| c.generated.is_some())
        && let Some((n, _)) = crate::generated::reference(t, e, "sv", true)
    {
        return Err(PgError::new("42P10", "generated columns are not supported in COPY FROM WHERE conditions").with_detail(crate::generated::detail(&n.unwrap_or(first.name.clone()))));
    }
    Ok(w)
}

/// The COPY FROM WHERE test of a built row
pub fn where_passes(e: &BExpr, row: &Row, ctx: &ExecCtx) -> PgResult<bool> {
    Ok(eval(e, row, ctx, None)? == Datum::Bool(true))
}

/// "COPY t, line n: "...""
pub fn row_context(t: &Table, r: &ParsedRow) -> String {
    format!("COPY {}, line {}: \"{}\"", crate::names::bare(&t.name), r.lineno, limit_printout(&r.line))
}

pub fn add_context(e: PgError, ctx: String) -> PgError {
    with_context(e, ctx)
}
