//! Passwords: ports of common/scram-common.c, the server's side of
//! libpq/auth-scram.c, and libpq/crypt.c. Without channel binding, which
//! needs TLS.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::adt::bytea::sha256;
use crate::error::{PgError, PgResult, code};
use crate::pg_err;

/// SCRAM_SHA_256_DEFAULT_ITERATIONS
const ITERATIONS: u32 = 4096;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 18;

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64(data: &[u8]) -> String {
    let mut out = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            out.push(if k <= c.len() { ALPHABET[(n >> (18 - 6 * k)) as usize & 63] as char } else { '=' });
        }
    }
    out
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if !s.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::new();
    for (i, c) in s.chunks(4).enumerate() {
        let pad = c.iter().rev().take_while(|b| **b == b'=').count();
        if pad > 2 || pad > 0 && (i + 1) * 4 != s.len() {
            return None;
        }
        let mut n = 0u32;
        for b in &c[..4 - pad] {
            n = n << 6 | ALPHABET.iter().position(|a| a == b)? as u32;
        }
        n <<= 6 * pad as u32;
        out.extend(&n.to_be_bytes()[1..4 - pad]);
    }
    Some(out)
}

/// pg_strong_random()
pub fn random<const N: usize>() -> [u8; N] {
    use std::io::Read;
    let mut b = [0u8; N];
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut b)).expect("could not generate random numbers");
    b
}

fn hmac(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let with = |pad: u8, m: &[u8]| {
        let mut v: Vec<u8> = k.iter().map(|b| b ^ pad).collect();
        v.extend(m);
        sha256(&v)
    };
    let inner = with(0x36, msg);
    with(0x5c, &inner).try_into().expect("32 bytes")
}

/// scram_SaltedPassword()
fn salted(password: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let key = password.as_bytes();
    let mut first = salt.to_vec();
    first.extend(1u32.to_be_bytes());
    let mut u = hmac(key, &first);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac(key, &u);
        out.iter_mut().zip(u).for_each(|(o, x)| *o ^= x);
    }
    out
}

/// What pg_authid keeps: SCRAM-SHA-256$iterations:salt$StoredKey:ServerKey
#[derive(Debug, Clone)]
pub struct Secret {
    pub iterations: u32,
    pub salt: Vec<u8>,
    stored: [u8; 32],
    server: [u8; 32],
}

impl Secret {
    /// parse_scram_secret()
    pub fn parse(s: &str) -> Option<Secret> {
        let rest = s.strip_prefix("SCRAM-SHA-256$")?;
        let (first, keys) = rest.split_once('$')?;
        let (iterations, salt) = first.split_once(':')?;
        let (stored, server) = keys.split_once(':')?;
        Some(Secret { iterations: iterations.parse().ok().filter(|i| *i > 0)?, salt: b64_decode(salt)?, stored: b64_decode(stored)?.try_into().ok()?, server: b64_decode(server)?.try_into().ok()? })
    }

    fn of(password: &str, salt: &[u8], iterations: u32) -> Secret {
        let s = salted(password, salt, iterations);
        let client = hmac(&s, b"Client Key");
        Secret { iterations, salt: salt.to_vec(), stored: sha256(&client).try_into().expect("32 bytes"), server: hmac(&s, b"Server Key") }
    }

    fn text(&self) -> String {
        format!("SCRAM-SHA-256${}:{}${}:{}", self.iterations, b64(&self.salt), b64(&self.stored), b64(&self.server))
    }
}

/// pg_be_scram_build_secret()
pub fn build_secret(password: &str, iterations: u32) -> String {
    Secret::of(password, &random::<SALT_LEN>(), iterations).text()
}

fn is_md5(s: &str) -> bool {
    s.len() == 35 && s.starts_with("md5") && s[3..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Is it a password in the form that is stored already?
pub fn is_encrypted(s: &str) -> bool {
    is_md5(s) || Secret::parse(s).is_some()
}

/// encrypt_password(): the stored form, and a warning. `method`: the
/// setting password_encryption
pub fn encrypt(role: &str, password: &str, method: &str, iterations: u32) -> PgResult<(String, Option<&'static str>)> {
    const OLD: &str = "setting an MD5-encrypted password";
    if is_md5(password) {
        return Ok((password.to_string(), Some(OLD)));
    }
    if is_encrypted(password) {
        if password.len() > 512 {
            return Err(PgError::new(code::PROGRAM_LIMIT_EXCEEDED, "encrypted password is too long").with_detail("Encrypted passwords must be no longer than 512 bytes."));
        }
        return Ok((password.to_string(), None));
    }
    match method {
        "md5" => Ok((format!("md5{}", crate::funcs::md5_hex(format!("{password}{role}").as_bytes())), Some(OLD))),
        _ => Ok((build_secret(password, iterations), None)),
    }
}

/// md5_crypt_verify(): the client's answer to an md5 challenge
pub fn verify_md5(stored: &str, salt: &[u8; 4], answer: &str) -> bool {
    let Some(inner) = stored.strip_prefix("md5").filter(|_| is_md5(stored)) else { return false };
    let mut b = inner.as_bytes().to_vec();
    b.extend(salt);
    same(answer.as_bytes(), format!("md5{}", crate::funcs::md5_hex(&b)).as_bytes())
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | x ^ y) == 0
}

/// plain_crypt_verify(): does the password fit the stored one?
pub fn verify(role: &str, stored: &str, password: &str) -> bool {
    if let Some(s) = Secret::parse(stored) {
        return same(&Secret::of(password, &s.salt, s.iterations).server, &s.server);
    }
    is_md5(stored) && same(stored.as_bytes(), format!("md5{}", crate::funcs::md5_hex(format!("{password}{role}").as_bytes())).as_bytes())
}

/// The exchange of messages with one client (scram_exchange())
pub struct Exchange {
    secret: Secret,
    /// there is no such role or password: go through the motions
    doomed: bool,
    header: String,
    first: String,
    nonce: String,
    server_first: String,
}

impl Exchange {
    /// `stored`: the role's password; None: there is none.
    /// `key`: of the server, for a made-up salt that is always the same
    pub fn new(role: &str, stored: Option<&str>, key: &[u8]) -> Exchange {
        let secret = stored.and_then(Secret::parse);
        let doomed = secret.is_none();
        // mock_scram_secret()
        let secret = secret.unwrap_or_else(|| {
            let salt = hmac(key, role.as_bytes());
            Secret { iterations: ITERATIONS, salt: salt[..SALT_LEN].to_vec(), stored: [0; 32], server: [0; 32] }
        });
        Exchange { secret, doomed, header: String::new(), first: String::new(), nonce: String::new(), server_first: String::new() }
    }

    fn malformed(detail: &str) -> PgError {
        PgError::new("08P01", "malformed SCRAM message").with_detail(detail)
    }

    /// client-first-message to server-first-message
    pub fn first(&mut self, msg: &str) -> PgResult<String> {
        let header_end = match msg.as_bytes().first() {
            Some(b'n' | b'y') => msg.match_indices(',').nth(1).map(|m| m.0 + 1),
            Some(b'p') => return Err(PgError::new("08P01", "client selected SCRAM-SHA-256 without channel binding, but the SCRAM message includes channel binding data")),
            _ => None,
        };
        let Some(end) = header_end else { return Err(Self::malformed("Unexpected channel-binding flag.")) };
        self.header = msg[..end].to_string();
        if msg[2..end - 1].starts_with("a=") {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "client uses authorization identity, but it is not supported");
        }
        self.first = msg[end..].to_string();
        // (the name in it is ignored: that of the startup packet counts)
        let mut parts = self.first.split(',');
        let name = parts.next().unwrap_or("");
        if name.starts_with("m=") {
            return pg_err!(code::FEATURE_NOT_SUPPORTED, "client requires an unsupported SCRAM extension");
        }
        let nonce = parts.next().and_then(|p| p.strip_prefix("r=")).filter(|n| !n.is_empty() && n.bytes().all(|b| (0x21..=0x7e).contains(&b)));
        let (true, Some(nonce)) = (name.starts_with("n="), nonce) else { return Err(Self::malformed("Expected attribute \"r\".")) };
        self.nonce = format!("{nonce}{}", b64(&random::<NONCE_LEN>()));
        self.server_first = format!("r={},s={},i={}", self.nonce, b64(&self.secret.salt), self.secret.iterations);
        Ok(self.server_first.clone())
    }

    /// client-final-message to server-final-message. None: a wrong password
    pub fn last(&self, msg: &str) -> PgResult<Option<String>> {
        let Some((without_proof, proof)) = msg.rsplit_once(",p=") else { return Err(Self::malformed("Expected attribute \"p\".")) };
        let mut parts = without_proof.split(',');
        let binding = parts.next().and_then(|p| p.strip_prefix("c=")).ok_or_else(|| Self::malformed("Expected attribute \"c\"."))?;
        if binding != b64(self.header.as_bytes()) {
            return Err(PgError::new("08P01", "unexpected SCRAM channel-binding attribute in client-final-message"));
        }
        if parts.next() != Some(&format!("r={}", self.nonce)) {
            return Err(PgError::new("08P01", "invalid SCRAM response").with_detail("Nonce does not match."));
        }
        let proof = b64_decode(proof).filter(|p| p.len() == 32).ok_or_else(|| Self::malformed("Malformed proof in client-final-message."))?;
        let auth = format!("{},{},{without_proof}", self.first, self.server_first);
        // verify_client_proof()
        let signature = hmac(&self.secret.stored, auth.as_bytes());
        let key: Vec<u8> = proof.iter().zip(signature).map(|(p, s)| p ^ s).collect();
        if !same(&sha256(&key), &self.secret.stored) || self.doomed {
            return Ok(None);
        }
        Ok(Some(format!("v={}", b64(&hmac(&self.secret.server, auth.as_bytes())))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64() {
        for (a, b) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(b64(a.as_bytes()), b);
            assert_eq!(b64_decode(b).unwrap(), a.as_bytes());
        }
        assert!(b64_decode("Zg=a").is_none() && b64_decode("Zg").is_none() && b64_decode("Z===").is_none());
    }

    /// RFC 7677, section 3
    #[test]
    fn rfc7677() {
        let salt = b64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let s = Secret::of("pencil", &salt, 4096);
        let nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let first = format!("r={nonce},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096");
        let e = Exchange { secret: s, doomed: false, header: "n,,".into(), first: "n=user,r=rOprNGfwEbeRWgbNEkqO".into(), nonce: nonce.into(), server_first: first };
        let ok = e.last(&format!("c=biws,r={nonce},p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=")).unwrap();
        assert_eq!(ok.unwrap(), "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
        assert!(e.last(&format!("c=biws,r={nonce},p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVA=")).unwrap().is_none());
    }

    #[test]
    fn stored() {
        let (s, _) = encrypt("joe", "secret", "scram-sha-256", 4096).unwrap();
        assert!(verify("joe", &s, "secret") && !verify("joe", &s, "Secret"));
        let (m, _) = encrypt("joe", "secret", "md5", 4096).unwrap();
        assert!(verify("joe", &m, "secret") && !verify("jim", &m, "secret"));
        assert!(is_encrypted(&s) && is_encrypted(&m) && !is_encrypted("secret"));
    }
}
