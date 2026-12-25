//! The parameters of utils/misc/guc_parameters.dat (pgcat/rows/pg_settings.tsv,
//! written by tools/gen_settings.py): what they may be set to, and how they
//! are shown (guc.c, guc_funcs.c). A session keeps the ones that were set as
//! SHOW shows them.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{READ_ALL_SETTINGS, Security};
use crate::analyze::SessionInfo;
use crate::catalog::Row;
use crate::error::{PgError, PgResult, code};
use crate::pg_err;
use crate::types::{ArrayVal, DataType, Datum};
use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};

/// config_generic
#[derive(Debug)]
pub struct Guc {
    pub name: &'static str,
    /// the name in lower case
    pub key: String,
    unit: Option<&'static str>,
    category: &'static str,
    short: Option<&'static str>,
    extra: Option<&'static str>,
    pub context: &'static str,
    vartype: &'static str,
    min: Option<&'static str>,
    max: Option<&'static str>,
    values: Option<Vec<&'static str>>,
    boot: Option<&'static str>,
    pub flags: Vec<&'static str>,
}

static ALL: LazyLock<Vec<Guc>> = LazyLock::new(|| {
    let some = |s: &'static str| (s != "\\N").then_some(s);
    let list = |s: &'static str| -> Vec<&'static str> { s.trim_matches(['{', '}']).split(',').filter(|x| !x.is_empty()).map(|x| x.trim_matches('"')).collect() };
    include_str!("pgcat/rows/pg_settings.tsv")
        .lines()
        .map(|l| {
            // (COPY's escapes: only backslashes are there)
            let f: Vec<&'static str> = l.split('\t').map(|f| if f.contains("\\\\") { &*Box::leak(f.replace("\\\\", "\\").into_boxed_str()) } else { f }).collect();
            Guc { name: f[0], key: f[0].to_lowercase(), unit: some(f[1]), category: f[2], short: some(f[3]), extra: some(f[4]), context: f[5], vartype: f[6], min: some(f[7]), max: some(f[8]), values: some(f[9]).map(list), boot: some(f[10]), flags: list(f[11]) }
        })
        .collect()
});

static BY_KEY: LazyLock<HashMap<&'static str, &'static Guc>> = LazyLock::new(|| ALL.iter().map(|g| (g.key.as_str(), g)).collect());

pub fn find(name: &str) -> Option<&'static Guc> {
    BY_KEY.get(name.to_lowercase().as_str()).copied()
}

/// What the server was started with, as SHOW shows it, and where that is from
static SERVER: LazyLock<Mutex<BTreeMap<String, (String, &'static str)>>> = LazyLock::new(Default::default);

/// The server says what one of its parameters is
pub fn server_has(name: &str, value: String, source: &'static str) {
    SERVER.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(), (value, source));
}

/// -c NAME=VALUE of the command line
pub fn server_option(option: &str) -> PgResult<()> {
    let Some((name, value)) = option.split_once('=') else { return pg_err!(code::SYNTAX_ERROR, "-c {option} requires a value") };
    let name = name.trim().replace('-', "_").to_lowercase();
    match find(&name) {
        None => pg_err!(code::UNDEFINED_OBJECT, "unrecognized configuration parameter \"{name}\""),
        Some(g) if g.context == "internal" => pg_err!("55P02", "parameter \"{}\" cannot be changed", g.name),
        Some(_) => {
            let v = crate::engine::check_setting(&name, value)?;
            server_has(&name, v, "command line");
            Ok(())
        }
    }
}

/// memory_unit_conversion_table and time_unit_conversion_table: the units
/// that a value may have, largest first, in the parameter's own
fn units(base: &str) -> &'static [(&'static str, f64)] {
    match base {
        "B" => &[("TB", 1099511627776.0), ("GB", 1073741824.0), ("MB", 1048576.0), ("kB", 1024.0), ("B", 1.0)],
        "kB" => &[("TB", 1073741824.0), ("GB", 1048576.0), ("MB", 1024.0), ("kB", 1.0), ("B", 1.0 / 1024.0)],
        "8kB" => &[("TB", 134217728.0), ("GB", 131072.0), ("MB", 128.0), ("kB", 1.0 / 8.0), ("B", 1.0 / 8192.0)],
        "MB" => &[("TB", 1048576.0), ("GB", 1024.0), ("MB", 1.0), ("kB", 1.0 / 1024.0), ("B", 1.0 / 1048576.0)],
        "ms" => &[("d", 86400000.0), ("h", 3600000.0), ("min", 60000.0), ("s", 1000.0), ("ms", 1.0), ("us", 0.001)],
        "s" => &[("d", 86400.0), ("h", 3600.0), ("min", 60.0), ("s", 1.0), ("ms", 0.001), ("us", 0.000001)],
        _ => &[("d", 1440.0), ("h", 60.0), ("min", 1.0), ("s", 1.0 / 60.0), ("ms", 1.0 / 60000.0), ("us", 1.0 / 60000000.0)],
    }
}

const MEMORY_HINT: &str = "Valid units for this parameter are \"B\", \"kB\", \"MB\", \"GB\", and \"TB\".";
const TIME_HINT: &str = "Valid units for this parameter are \"us\", \"ms\", \"s\", \"min\", \"h\", and \"d\".";

/// The number at the start (strtol() with base 0, strtod()), and the rest
fn number(s: &str) -> Option<(f64, &str)> {
    let t = s.trim_start();
    let (neg, digits) = match t.as_bytes().first()? {
        b'-' => (true, &t[1..]),
        b'+' => (false, &t[1..]),
        _ => (false, t),
    };
    let sign = if neg { -1.0 } else { 1.0 };
    let radix = |d: &str, r: u32| {
        let end = d.find(|c: char| !c.is_digit(r)).unwrap_or(d.len());
        u64::from_str_radix(&d[..end], r).ok().map(|n| (n as f64, end))
    };
    if let Some(h) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X"))
        && let Some((n, end)) = radix(h, 16)
    {
        return Some((sign * n, &h[end..]));
    }
    let b = digits.as_bytes();
    let run = |mut i: usize| {
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        i
    };
    let whole = run(0);
    let mut end = whole;
    if b.get(end) == Some(&b'.') {
        end = run(end + 1);
    }
    if end == 0 || &digits[..end] == "." {
        return None;
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let e = end + 1 + matches!(b.get(end + 1), Some(b'+' | b'-')) as usize;
        if run(e) > e {
            end = run(e);
        }
    }
    // (a leading 0 is for octal numbers)
    if end == whole && whole > 1 && b[0] == b'0' {
        let (n, end) = radix(digits, 8)?;
        return Some((sign * n, &digits[end..]));
    }
    Some((sign * digits[..end].parse::<f64>().ok()?, &digits[end..]))
}

/// printf's %g
pub fn g(v: f64) -> String {
    if v == 0.0 || !v.is_finite() {
        return if v == 0.0 { "0".into() } else { format!("{v}") };
    }
    let e = format!("{v:.5e}");
    let (m, x) = e.split_once('e').unwrap_or((&e, "0"));
    let x: i32 = x.parse().unwrap_or(0);
    let trim = |s: String| if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if (-4..6).contains(&x) { trim(format!("{v:.*}", (5 - x) as usize)) } else { format!("{}e{}{:02}", trim(m.to_string()), if x < 0 { '-' } else { '+' }, x.abs()) }
}

impl Guc {
    pub fn is(&self, flag: &str) -> bool {
        self.flags.contains(&flag)
    }

    fn invalid(&self, value: &str) -> PgError {
        PgError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"{}\": \"{value}\"", self.name))
    }

    /// parse_int(), parse_real(): the value in the parameter's unit
    fn parse_number(&self, value: &str) -> PgResult<f64> {
        let Some((mut v, rest)) = number(value) else { return Err(self.invalid(value)) };
        let rest = rest.trim();
        if !rest.is_empty() {
            let Some(base) = self.unit else { return Err(self.invalid(value)) };
            let table = units(base);
            let Some(k) = table.iter().position(|u| u.0 == rest) else {
                return Err(self.invalid(value).with_hint(if base.ends_with('B') { MEMORY_HINT } else { TIME_HINT }));
            };
            v *= table[k].1;
            // a fraction is rounded to the next smaller unit
            if let Some((_, next)) = table.get(k + 1) {
                v = (v / next).round_ties_even() * next;
            }
        }
        if self.vartype == "integer" {
            v = v.round_ties_even();
            if v > i32::MAX as f64 || v < i32::MIN as f64 {
                return Err(self.invalid(value).with_hint("Value exceeds integer range."));
            }
        }
        Ok(v)
    }

    /// parse_and_validate_value(): how SHOW shows it
    pub fn check(&self, value: &str) -> PgResult<String> {
        Ok(match self.vartype {
            "bool" => match crate::roles::parse_bool(value) {
                Some(b) => if b { "on" } else { "off" }.into(),
                None => return pg_err!(code::INVALID_PARAMETER_VALUE, "parameter \"{}\" requires a Boolean value", self.name),
            },
            "integer" | "real" => {
                let v = self.parse_number(value)?;
                let bound = |b: Option<&str>, other: f64| b.and_then(|b| b.parse::<f64>().ok()).unwrap_or(other);
                // (they are printed with six digits)
                let (min, max) = (bound(self.min, f64::MIN), bound(self.max, f64::MAX));
                if v < min || (v > max && self.max != Some("1.79769e+308")) {
                    let u = self.unit.map_or(String::new(), |u| format!(" {u}"));
                    let v = if self.vartype == "real" { g(v) } else { v.to_string() };
                    return pg_err!(code::INVALID_PARAMETER_VALUE, "{v}{u} is outside the valid range for parameter \"{}\" ({}{u} .. {}{u})", self.name, self.min.unwrap_or_default(), self.max.unwrap_or_default());
                }
                self.with_unit(v)
            }
            "enum" => {
                let values = self.values.as_deref().unwrap_or_default();
                if let Some(v) = values.iter().find(|v| v.eq_ignore_ascii_case(value)) {
                    return Ok(v.to_string());
                }
                // the hidden spellings
                let other = crate::roles::parse_bool(value).filter(|_| value.len() > 1 || value.parse::<u8>().is_ok()).map(|b| if b { "on" } else { "off" });
                match other.filter(|o| values.contains(o)) {
                    Some(o) => o.to_string(),
                    None if value.eq_ignore_ascii_case("debug") && values.contains(&"debug2") => "debug2".into(),
                    None => return Err(self.invalid(value).with_hint(format!("Available values: {}.", values.join(", ")))),
                }
            }
            _ => value.to_string(),
        })
    }

    /// ShowGUCOption(): in the largest unit that fits
    fn with_unit(&self, v: f64) -> String {
        let real = self.vartype == "real";
        let show = |v: f64| if real { g(v) } else { v.to_string() };
        let Some(base) = self.unit.filter(|_| v > 0.0) else { return show(v) };
        let table = units(base);
        let fits = |x: f64| if real { (x.round_ties_even() / x - 1.0).abs() <= 1e-8 } else { x.fract() == 0.0 };
        let (u, m) = table.iter().find(|u| (!real && u.1 <= 1.0) || fits(v / u.1)).unwrap_or(&table[table.len() - 1]);
        format!("{}{u}", show(v / m))
    }

    /// show_data_directory_mode(), show_log_file_mode() ...
    fn octal(&self) -> bool {
        matches!(self.name, "data_directory_mode" | "log_file_mode" | "unix_socket_permissions")
    }

    /// Without the unit, from what SHOW shows
    fn bare(&self, shown: &str) -> String {
        match self.vartype {
            "integer" | "real" if self.unit.is_some() => self.parse_number(shown).map_or_else(|_| shown.to_string(), |v| if self.vartype == "real" { g(v) } else { v.to_string() }),
            _ => shown.to_string(),
        }
    }

    /// A value as SHOW shows it, in the parameter's own unit
    pub fn number(&self, shown: &str) -> Option<f64> {
        self.parse_number(shown).ok()
    }

    pub fn default_number(&self) -> Option<f64> {
        self.number(&self.default().0)
    }

    /// The value it has unless somebody sets it, and where that is from
    pub fn default(&self) -> (String, &'static str) {
        if let Some((v, s)) = SERVER.lock().unwrap_or_else(|e| e.into_inner()).get(&self.key) {
            return (v.clone(), s);
        }
        if let Some(v) = DEFAULTS.get(&self.key) {
            return (v.clone(), if self.key.starts_with("transaction_") { "override" } else { "default" });
        }
        let boot = self.boot.unwrap_or_default();
        if self.octal() {
            return (format!("{:04o}", boot.parse::<u32>().unwrap_or(0)), "default");
        }
        (self.parse_number(boot).ok().filter(|_| matches!(self.vartype, "integer" | "real")).map_or_else(|| boot.to_string(), |v| self.with_unit(v)), "default")
    }
}

/// What this server has instead of PostgreSQL's defaults
static DEFAULTS: LazyLock<BTreeMap<String, String>> = LazyLock::new(|| {
    let mut m = crate::engine::default_settings();
    m.insert("data_checksums".into(), "on".into());
    // there is no Unix socket
    m.insert("unix_socket_directories".into(), "".into());
    m.insert("timezone_abbreviations".into(), "Default".into());
    m.insert("archive_command".into(), "(disabled)".into());
    m
});

/// The value of a parameter that the session has not set
pub fn default(name: &str) -> Option<String> {
    find(name).map(|g| g.default().0)
}

/// GetConfigOptionByName(): may this role see it?
pub fn examine(g: &Guc, sec: &Security, role: u32) -> PgResult<()> {
    if visible(g, sec, role) {
        return Ok(());
    }
    Err(PgError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to examine \"{}\"", g.name)).with_detail("Only roles with privileges of the \"pg_read_all_settings\" role may examine this parameter."))
}

/// ConfigOptionIsVisible()
fn visible(g: &Guc, sec: &Security, role: u32) -> bool {
    !g.is("SUPERUSER_ONLY") || sec.has_privs_of(role, READ_ALL_SETTINGS)
}

/// set_config_with_handle(): may it be changed now?
pub fn check_context(name: &str) -> PgResult<()> {
    let Some(g) = find(name) else { return Ok(()) };
    let why = match g.context {
        "internal" => "cannot be changed",
        "postmaster" => "cannot be changed without restarting the server",
        "sighup" => "cannot be changed now",
        "backend" | "superuser-backend" => "cannot be set after connection start",
        _ => return Ok(()),
    };
    Err(PgError::new("55P02", format!("parameter \"{}\" {why}", g.name)))
}

/// SHOW ALL: name, value and description
pub fn show_all(sec: &Security, sess: &SessionInfo) -> Vec<Row> {
    let text = |s: &str| Datum::Text(s.to_string());
    ALL.iter()
        .filter(|g| !g.is("NO_SHOW_ALL") && visible(g, sec, sess.me.role))
        .map(|g| vec![text(g.name), text(&sess.setting(&g.key).unwrap_or_default()), g.short.map_or(Datum::Null, text)])
        .collect()
}

/// show_all_settings()
pub fn settings(sec: &Security, sess: &SessionInfo) -> Vec<Row> {
    let text = |s: &str| Datum::Text(s.to_string());
    let maybe = |s: Option<&str>| s.map_or(Datum::Null, |s| Datum::Text(s.to_string()));
    let mut out = Vec::with_capacity(ALL.len());
    for g in ALL.iter().filter(|g| visible(g, sec, sess.me.role)) {
        let (mut reset, mut source) = g.default();
        if let Some((v, s)) = sess.reset_to.get(&g.key) {
            (reset, source) = (v.clone(), s);
        }
        let now = sess.setting(&g.key).unwrap_or_else(|| reset.clone());
        if now != reset {
            source = "session";
        }
        if g.name == "archive_command" {
            reset.clear();
        }
        let of_null = |v: &str| if v.is_empty() && g.vartype == "string" && g.boot.is_none() { Datum::Null } else { text(&g.bare(v)) };
        out.push(vec![
            text(g.name),
            text(&g.bare(&now)),
            maybe(g.unit),
            text(g.category),
            maybe(g.short),
            maybe(g.extra),
            text(g.context),
            text(g.vartype),
            text(source),
            maybe(g.min),
            maybe(g.max),
            g.values.as_ref().map_or(Datum::Null, |v| ArrayVal::new(v.iter().map(|v| text(v)).collect(), &DataType::Text)),
            maybe(g.boot),
            if g.octal() { maybe(g.boot) } else { of_null(&reset) },
            Datum::Null,
            Datum::Null,
            Datum::Bool(false),
        ]);
    }
    out
}

/// pg_settings_get_flags()
pub fn flags(name: &str) -> Datum {
    match find(name) {
        Some(g) => ArrayVal::new(g.flags.iter().filter(|f| **f != "SUPERUSER_ONLY").map(|f| Datum::Text(f.to_string())).collect(), &DataType::Text),
        None => Datum::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values() {
        let ok = |n: &str, v: &str| find(n).unwrap().check(v).unwrap();
        assert_eq!(ok("maintenance_work_mem", "65536"), "64MB");
        assert_eq!(ok("maintenance_work_mem", "1.5GB"), "1536MB");
        assert_eq!(ok("vacuum_cost_delay", "0.5"), "500us");
        assert_eq!(ok("checkpoint_timeout", "0x3c"), "1min");
        assert_eq!(ok("synchronous_commit", "TRUE"), "on");
        assert_eq!(find("work_mem").unwrap().bare("4MB"), "4096");
        assert!(find("maintenance_work_mem").unwrap().check("1 XB").is_err());
        assert_eq!((g(1e-5).as_str(), g(1.79769e308).as_str(), g(100000.0).as_str(), g(0.1).as_str()), ("1e-05", "1.79769e+308", "100000", "0.1"));
    }

    #[test]
    fn every_default_is_valid() {
        for g in ALL.iter().filter(|g| g.vartype != "string" && !g.octal()) {
            let (v, _) = g.default();
            assert_eq!(g.check(&v).unwrap_or_else(|e| panic!("{}: {}", g.name, e.message)), v, "{}", g.name);
        }
    }
}
