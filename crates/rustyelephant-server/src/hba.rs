//! Client authentication: pg_hba.conf (libpq/hba.c, in part) and the
//! exchanges of libpq/auth.c: trust, reject, scram-sha-256, md5, password.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use std::net::IpAddr;
use std::path::Path;

use pgwire::error::{ErrorInfo, PgWireError};
use pgwire::messages::startup::{Authentication, PasswordMessageFamily};
use rustyelephant_core::roles::Login;
use rustyelephant_core::types::{ArrayVal, DataType, Datum};
use rustyelephant_core::scram::Exchange;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Method {
    Trust,
    Reject,
    Scram,
    Md5,
    Password,
}

#[derive(Debug, Clone, PartialEq)]
enum Address {
    All,
    SameHost,
    Net(IpAddr, u8),
}

/// One line. There are no Unix sockets here: `local` lines never fit
#[derive(Debug, Clone, PartialEq)]
struct Entry {
    local: bool,
    /// hostssl, hostgssenc: there are no encrypted connections
    encrypted: bool,
    databases: Vec<(String, bool)>,
    users: Vec<(String, bool)>,
    address: Address,
    method: Method,
}

/// next_token(): the fields of a line, each a list of names and whether
/// they were quoted
fn fields(line: &str) -> Result<Vec<Vec<(String, bool)>>, String> {
    let mut out = Vec::new();
    let mut it = line.chars().peekable();
    loop {
        while it.next_if(|c| c.is_whitespace()).is_some() {}
        if it.peek().is_none_or(|c| *c == '#') {
            return Ok(out);
        }
        let mut list = Vec::new();
        loop {
            let (mut word, mut quoted, mut inside) = (String::new(), false, false);
            while let Some(&c) = it.peek() {
                if !inside && (c.is_whitespace() || c == ',' || c == '#') {
                    break;
                }
                it.next();
                match c {
                    '"' if inside && it.peek() == Some(&'"') => {
                        it.next();
                        word.push('"');
                    }
                    '"' => {
                        inside = !inside;
                        quoted = true;
                    }
                    c => word.push(c),
                }
            }
            if inside {
                return Err("unterminated quoted string".into());
            }
            list.push((word, quoted));
            if it.next_if(|c| *c == ',').is_none() {
                break;
            }
            while it.next_if(|c| c.is_whitespace()).is_some() {}
        }
        out.push(list);
    }
}

fn one(f: Option<&Vec<(String, bool)>>, what: &str) -> Result<String, String> {
    match f.map(Vec::as_slice) {
        None => Err(format!("end-of-line before {what} specification")),
        Some([(w, _)]) => Ok(w.clone()),
        Some(_) => Err(format!("multiple values specified for {what}")),
    }
}

/// parse_hba_line()
fn entry(line: &str) -> Result<Option<Entry>, String> {
    let f = fields(line)?;
    let Some(kind) = f.first() else { return Ok(None) };
    let kind = one(Some(kind), "connection type")?;
    if !["local", "host", "hostssl", "hostnossl", "hostgssenc", "hostnogssenc"].contains(&kind.as_str()) {
        return Err(format!("invalid connection type \"{kind}\""));
    }
    let databases = f.get(1).cloned().ok_or("end-of-line before database specification")?;
    let users = f.get(2).cloned().ok_or("end-of-line before role specification")?;
    if let Some((w, _)) = databases.iter().chain(&users).find(|w| !w.1 && (w.0.starts_with('@') || w.0.starts_with('/'))) {
        return Err(format!("files and regular expressions (\"{w}\") are not supported yet"));
    }
    let mut at = 3;
    let address = if kind == "local" {
        Address::All
    } else {
        let a = one(f.get(at), "IP address")?;
        at += 1;
        match a.as_str() {
            "all" => Address::All,
            "samehost" => Address::SameHost,
            "samenet" => return Err("the address \"samenet\" is not supported yet".into()),
            _ => {
                let (ip, bits) = a.split_once('/').map_or((a.as_str(), None), |(i, b)| (i, Some(b)));
                let ip: IpAddr = ip.parse().map_err(|_| format!("invalid IP address \"{a}\" (host names are not supported yet)"))?;
                let max = if ip.is_ipv4() { 32 } else { 128 };
                let bits = match bits {
                    Some(b) => b.parse::<u8>().ok().filter(|b| *b <= max).ok_or_else(|| format!("invalid CIDR mask in address \"{a}\""))?,
                    None => {
                        let m = one(f.get(at), "netmask")?;
                        at += 1;
                        let mask: IpAddr = m.parse().map_err(|_| format!("invalid IP mask \"{m}\""))?;
                        if mask.is_ipv4() != ip.is_ipv4() {
                            return Err("IP address and mask do not match".into());
                        }
                        let v = bits_of(mask);
                        let ones = v.leading_ones().min(max as u32) as u8;
                        if v.count_ones() != ones as u32 {
                            return Err(format!("invalid IP mask \"{m}\""));
                        }
                        ones
                    }
                };
                Address::Net(ip, bits)
            }
        }
    };
    let m = one(f.get(at), "authentication method")?;
    let method = match m.as_str() {
        "trust" => Method::Trust,
        "reject" => Method::Reject,
        "scram-sha-256" => Method::Scram,
        "md5" => Method::Md5,
        "password" => Method::Password,
        "peer" | "ident" | "gss" | "sspi" | "pam" | "bsd" | "ldap" | "cert" | "radius" | "oauth" => return Err(format!("authentication method \"{m}\" is not supported yet")),
        _ => return Err(format!("invalid authentication method \"{m}\"")),
    };
    if let Some(o) = f.get(at + 1) {
        return Err(format!("authentication option \"{}\" is not supported yet", o[0].0));
    }
    Ok(Some(Entry { local: kind == "local", encrypted: kind == "hostssl" || kind == "hostgssenc", databases, users, address, method }))
}

/// The address in the upper bits
fn bits_of(ip: IpAddr) -> u128 {
    match ip {
        IpAddr::V4(a) => (u32::from(a) as u128) << 96,
        IpAddr::V6(a) => u128::from(a),
    }
}

/// The rules in effect: those of the file, or `trust` if there is none
#[derive(Debug, Clone, Default)]
pub struct Rules(Option<Vec<Entry>>);

impl Rules {
    pub fn read(dir: Option<&Path>) -> Result<Rules, String> {
        let Some(path) = dir.map(|d| d.join("pg_hba.conf")) else { return Ok(Rules(None)) };
        match std::fs::read_to_string(&path) {
            Ok(s) => Rules::parse(&s).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Rules(None)),
            // a file that cannot be read must not let everybody in
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn parse(text: &str) -> Result<Rules, String> {
        let mut out = Vec::new();
        for (i, l) in text.lines().enumerate() {
            out.extend(entry(l).map_err(|e| format!("line {}: {e}", i + 1))?);
        }
        Ok(Rules(Some(out)))
    }

    pub fn trusts_all(&self) -> bool {
        self.0.is_none()
    }

    /// check_hba(): the method of the first line that fits
    pub fn method(&self, ip: IpAddr, database: &str, user: &str, login: Option<&Login>) -> Option<Method> {
        let Some(list) = &self.0 else { return Some(Method::Trust) };
        let ip = ip.to_canonical();
        let member = |g: &str| login.is_some_and(|l| l.name == g || l.member_of.iter().any(|m| m == g));
        let db = |(w, q): &(String, bool)| match w.as_str() {
            "all" if !q => true,
            "sameuser" if !q => database == user,
            "samerole" | "samegroup" if !q => member(database),
            "replication" if !q => false,
            w => w == database,
        };
        let who = |(w, q): &(String, bool)| match w.strip_prefix('+') {
            Some(g) if !q => member(g),
            _ => w == "all" && !q || w == user,
        };
        let from = |a: &Address| match a {
            Address::All => true,
            Address::SameHost => ip.is_loopback(),
            Address::Net(net, bits) => net.is_ipv4() == ip.is_ipv4() && (*bits == 0 || (bits_of(*net) ^ bits_of(ip)) >> (128 - *bits as u32) == 0),
        };
        list.iter().find(|e| !e.local && !e.encrypted && from(&e.address) && e.databases.iter().any(db) && e.users.iter().any(who)).map(|e| e.method)
    }
}

/// The lines of the file, for pg_hba_file_rules
pub fn listing(dir: Option<&Path>) -> Vec<Vec<Datum>> {
    let Some(path) = dir.map(|d| d.canonicalize().unwrap_or_else(|_| d.to_path_buf()).join("pg_hba.conf")) else { return vec![] };
    let Ok(text) = std::fs::read_to_string(&path) else { return vec![] };
    let t = |s: &str| Datum::Text(s.to_string());
    let list = |v: &[(String, bool)]| ArrayVal::new(v.iter().map(|x| t(&x.0)).collect(), &DataType::Text);
    let (mut out, mut n) = (vec![], 0);
    for (i, l) in text.lines().enumerate() {
        let mut r = vec![Datum::Null; 11];
        (r[1], r[2]) = (t(&path.display().to_string()), Datum::Int4(i as i32 + 1));
        match entry(l) {
            Ok(None) => continue,
            Err(e) => r[10] = t(&e),
            Ok(Some(e)) => {
                n += 1;
                r[0] = Datum::Int4(n);
                r[3] = t(&fields(l).ok().and_then(|f| f.first()?.first().map(|w| w.0.clone())).unwrap_or_default());
                (r[4], r[5]) = (list(&e.databases), list(&e.users));
                match &e.address {
                    _ if e.local => {}
                    Address::All => r[6] = t("all"),
                    Address::SameHost => r[6] = t("samehost"),
                    Address::Net(ip, bits) => {
                        r[6] = t(&ip.to_string());
                        let mask = |of: u32| if *bits == 0 { 0 } else { u128::MAX << (of - *bits as u32) };
                        r[7] = t(&match ip {
                            IpAddr::V4(_) => std::net::Ipv4Addr::from(mask(32) as u32).to_string(),
                            IpAddr::V6(_) => std::net::Ipv6Addr::from(mask(128)).to_string(),
                        });
                    }
                }
                r[8] = t(match e.method {
                    Method::Trust => "trust",
                    Method::Reject => "reject",
                    Method::Scram => "scram-sha-256",
                    Method::Md5 => "md5",
                    Method::Password => "password",
                });
            }
        }
        out.push(r);
    }
    out
}

/// Where an exchange with the client is
pub enum Step {
    Password,
    Md5([u8; 4]),
    SaslStart,
    Sasl(Exchange),
    Done,
}

pub struct Exchanging {
    pub step: Step,
    user: String,
    stored: Option<String>,
}

pub enum Reply {
    /// the client is who it says
    In(Option<Authentication>),
    Ask(Authentication),
}

pub fn fatal(code: &str, message: String) -> PgWireError {
    PgWireError::UserError(Box::new(ErrorInfo::new("FATAL".into(), code.into(), message)))
}

impl Exchanging {
    /// The first message to the client
    pub fn start(method: Method, user: &str, stored: Option<String>) -> (Exchanging, Authentication) {
        let scram = method == Method::Scram || method == Method::Md5 && !stored.as_ref().is_some_and(|s| s.starts_with("md5"));
        let (step, ask) = if method == Method::Password {
            (Step::Password, Authentication::CleartextPassword)
        } else if scram {
            (Step::SaslStart, Authentication::SASL(vec!["SCRAM-SHA-256".into()]))
        } else {
            let salt = rustyelephant_core::scram::random::<4>();
            (Step::Md5(salt), Authentication::MD5Password(salt.to_vec()))
        };
        (Exchanging { step, user: user.to_string(), stored }, ask)
    }

    fn failed(&self) -> PgWireError {
        fatal("28P01", format!("password authentication failed for user \"{}\"", self.user))
    }

    /// The client's answer. `key` makes the salts of roles without a password
    pub fn answer(&mut self, m: PasswordMessageFamily, key: &[u8]) -> Result<Reply, PgWireError> {
        let protocol = |e: rustyelephant_core::PgError| {
            let mut i = ErrorInfo::new("FATAL".into(), e.sqlstate.to_string(), e.message);
            i.detail = e.detail;
            PgWireError::UserError(Box::new(i))
        };
        let text = |b: &[u8]| String::from_utf8(b.to_vec()).map_err(|_| fatal("08P01", "malformed SCRAM message".into()));
        match std::mem::replace(&mut self.step, Step::Done) {
            Step::Password => {
                let p = m.into_password()?.password;
                match &self.stored {
                    Some(s) if !p.is_empty() && rustyelephant_core::scram::verify(&self.user, s, &p) => Ok(Reply::In(None)),
                    _ => Err(self.failed()),
                }
            }
            Step::Md5(salt) => {
                let p = m.into_password()?.password;
                match &self.stored {
                    Some(s) if rustyelephant_core::scram::verify_md5(s, &salt, &p) => Ok(Reply::In(None)),
                    _ => Err(self.failed()),
                }
            }
            Step::SaslStart => {
                let m = m.into_sasl_initial_response()?;
                if m.auth_method != "SCRAM-SHA-256" {
                    return Err(fatal("08P01", "client selected an invalid SASL authentication mechanism".into()));
                }
                let mut x = Exchange::new(&self.user, self.stored.as_deref(), key);
                let r = x.first(&text(m.data.as_deref().unwrap_or_default())?).map_err(protocol)?;
                self.step = Step::Sasl(x);
                Ok(Reply::Ask(Authentication::SASLContinue(r.into())))
            }
            Step::Sasl(x) => {
                let m = m.into_sasl_response()?;
                match x.last(&text(&m.data)?).map_err(protocol)? {
                    Some(r) => Ok(Reply::In(Some(Authentication::SASLFinal(r.into())))),
                    None => Err(self.failed()),
                }
            }
            Step::Done => Err(fatal("08P01", "unexpected password message".into())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules() {
        let r = Rules::parse("# comment\nlocal all all trust\nhost all joe 127.0.0.1/32 scram-sha-256 # x\nhost \"all\" jim all trust\nhost app,all +staff 10.0.0.0 255.0.0.0 password\nhostssl all all all trust\nhost all all ::1/128 reject\n").unwrap();
        let at = |ip: &str, db: &str, u: &str| {
            let l = Login { oid: 1, name: u.into(), superuser: false, password: None, limit: -1, settings: vec![], member_of: if u == "ann" { vec!["staff".into()] } else { vec![] } };
            r.method(ip.parse().unwrap(), db, u, Some(&l))
        };
        assert_eq!(at("127.0.0.1", "x", "joe"), Some(Method::Scram));
        assert_eq!(at("::ffff:127.0.0.1", "x", "joe"), Some(Method::Scram));
        assert_eq!(at("127.0.0.2", "x", "joe"), None);
        assert_eq!(at("1.2.3.4", "x", "jim"), None);
        assert_eq!(at("1.2.3.4", "all", "jim"), Some(Method::Trust));
        assert_eq!(at("10.9.9.9", "x", "ann"), Some(Method::Password));
        assert_eq!(at("11.9.9.9", "x", "ann"), None);
        assert_eq!(at("::1", "x", "bob"), Some(Method::Reject));
        for bad in ["host all all 1.2.3.4/33 trust", "host all all trust", "hosts a b c d", "host all all all peer", "host all all all trust x=1", "host \"all all all trust", "host all all 1.2.3.4 255.0.255.0 trust"] {
            assert!(Rules::parse(bad).is_err(), "{bad}");
        }
    }
}
