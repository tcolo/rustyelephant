//! Port of the number half of src/backend/utils/adt/formatting.c
//! (PostgreSQL 19.0): to_char(numeric | int4 | int8 | float4 | float8,
//! text) and to_number(text, text).
//!
//! The format picture is parsed by parse_format() into FormatNodes while
//! NUMDesc_prepare() collects the NUMDesc; NUM_processor() then writes (or,
//! for to_number, reads) the number. The C code walks char pointers; here
//! the same state lives in byte indexes into the number string and the
//! input/output buffer.
//!
//! Locale: the server runs with LC_NUMERIC and LC_MONETARY "C", whose
//! localeconv() has empty signs, decimal point ".", no thousands separator
//! and no currency symbol, so NUM_prepare_locale() always arrives at "-",
//! "+", ".", "," and " ".
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::error::{PgError, PgResult, code};
use crate::numeric::Numeric;
use crate::pg_err;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum K {
    Comma,
    Dec,
    Zero,
    Nine,
    B,
    C,
    D,
    E,
    Fm,
    G,
    L,
    Mi,
    Pl,
    Pr,
    Rn,
    RnLower,
    Sg,
    Sp,
    S,
    Th,
    ThLower,
    V,
}

/// NUM_keywords, in table order
const NUM_KEYWORDS: &[(&str, K)] = &[
    (",", K::Comma),
    (".", K::Dec),
    ("0", K::Zero),
    ("9", K::Nine),
    ("B", K::B),
    ("C", K::C),
    ("D", K::D),
    ("EEEE", K::E),
    ("FM", K::Fm),
    ("G", K::G),
    ("L", K::L),
    ("MI", K::Mi),
    ("PL", K::Pl),
    ("PR", K::Pr),
    ("RN", K::Rn),
    ("SG", K::Sg),
    ("SP", K::Sp),
    ("S", K::S),
    ("TH", K::Th),
    ("V", K::V),
    ("b", K::B),
    ("c", K::C),
    ("d", K::D),
    ("eeee", K::E),
    ("fm", K::Fm),
    ("g", K::G),
    ("l", K::L),
    ("mi", K::Mi),
    ("pl", K::Pl),
    ("pr", K::Pr),
    ("rn", K::RnLower),
    ("sg", K::Sg),
    ("sp", K::Sp),
    ("s", K::S),
    ("th", K::ThLower),
    ("v", K::V),
];

#[derive(Debug, Clone)]
enum Node {
    Action(K),
    /// a literal character (NODE_TYPE_CHAR / NODE_TYPE_SPACE)
    Char(String),
}

const F_DECIMAL: u32 = 1 << 1;
const F_LDECIMAL: u32 = 1 << 2;
const F_ZERO: u32 = 1 << 3;
const F_BLANK: u32 = 1 << 4;
const F_FILLMODE: u32 = 1 << 5;
const F_LSIGN: u32 = 1 << 6;
const F_BRACKET: u32 = 1 << 7;
const F_MINUS: u32 = 1 << 8;
const F_PLUS: u32 = 1 << 9;
const F_ROMAN: u32 = 1 << 10;
const F_MULTI: u32 = 1 << 11;
const F_PLUS_POST: u32 = 1 << 12;
const F_MINUS_POST: u32 = 1 << 13;
const F_EEEE: u32 = 1 << 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lsign {
    Pre,
    Post,
    None,
}

/// NUMDesc
#[derive(Debug, Clone, Copy)]
struct NumDesc {
    pre: i32,
    post: i32,
    lsign: Lsign,
    flag: u32,
    pre_lsign_num: i32,
    multi: i32,
    zero_start: i32,
    zero_end: i32,
}

impl NumDesc {
    fn has(&self, f: u32) -> bool {
        self.flag & f != 0
    }
}

fn syntax(msg: &str) -> PgError {
    PgError::new(code::SYNTAX_ERROR, msg)
}

/// NUMDesc_prepare()
fn numdesc_prepare(num: &mut NumDesc, k: K) -> PgResult<()> {
    if num.has(F_EEEE) && k != K::E {
        return Err(syntax("\"EEEE\" must be the last pattern used"));
    }
    match k {
        K::Nine => {
            if num.has(F_BRACKET) {
                return Err(syntax("\"9\" must be ahead of \"PR\""));
            }
            if num.has(F_MULTI) {
                num.multi += 1;
            } else if num.has(F_DECIMAL) {
                num.post += 1;
            } else {
                num.pre += 1;
            }
        }
        K::Zero => {
            if num.has(F_BRACKET) {
                return Err(syntax("\"0\" must be ahead of \"PR\""));
            }
            if !num.has(F_ZERO) && !num.has(F_DECIMAL) {
                num.flag |= F_ZERO;
                num.zero_start = num.pre + 1;
            }
            if !num.has(F_DECIMAL) {
                num.pre += 1;
            } else {
                num.post += 1;
            }
            num.zero_end = num.pre + num.post;
        }
        K::B => {
            if num.pre == 0 && num.post == 0 && !num.has(F_ZERO) {
                num.flag |= F_BLANK;
            }
        }
        K::D | K::Dec => {
            if k == K::D {
                num.flag |= F_LDECIMAL;
            }
            if num.has(F_DECIMAL) {
                return Err(syntax("multiple decimal points"));
            }
            if num.has(F_MULTI) {
                return Err(syntax("cannot use \"V\" and decimal point together"));
            }
            num.flag |= F_DECIMAL;
        }
        K::Fm => num.flag |= F_FILLMODE,
        K::S => {
            if num.has(F_LSIGN) {
                return Err(syntax("cannot use \"S\" twice"));
            }
            if num.has(F_PLUS) || num.has(F_MINUS) || num.has(F_BRACKET) {
                return Err(syntax("cannot use \"S\" and \"PL\"/\"MI\"/\"SG\"/\"PR\" together"));
            }
            if !num.has(F_DECIMAL) {
                num.lsign = Lsign::Pre;
                num.pre_lsign_num = num.pre;
                num.flag |= F_LSIGN;
            } else if num.lsign == Lsign::None {
                num.lsign = Lsign::Post;
                num.flag |= F_LSIGN;
            }
        }
        K::Mi => {
            if num.has(F_LSIGN) {
                return Err(syntax("cannot use \"S\" and \"MI\" together"));
            }
            num.flag |= F_MINUS;
            if num.has(F_DECIMAL) {
                num.flag |= F_MINUS_POST;
            }
        }
        K::Pl => {
            if num.has(F_LSIGN) {
                return Err(syntax("cannot use \"S\" and \"PL\" together"));
            }
            num.flag |= F_PLUS;
            if num.has(F_DECIMAL) {
                num.flag |= F_PLUS_POST;
            }
        }
        K::Sg => {
            if num.has(F_LSIGN) {
                return Err(syntax("cannot use \"S\" and \"SG\" together"));
            }
            num.flag |= F_MINUS | F_PLUS;
        }
        K::Pr => {
            if num.has(F_LSIGN) || num.has(F_PLUS) || num.has(F_MINUS) {
                return Err(syntax("cannot use \"PR\" and \"S\"/\"PL\"/\"MI\"/\"SG\" together"));
            }
            num.flag |= F_BRACKET;
        }
        K::Rn | K::RnLower => {
            if num.has(F_ROMAN) {
                return Err(syntax("cannot use \"RN\" twice"));
            }
            num.flag |= F_ROMAN;
        }
        K::V => {
            if num.has(F_DECIMAL) {
                return Err(syntax("cannot use \"V\" and decimal point together"));
            }
            num.flag |= F_MULTI;
        }
        K::E => {
            if num.has(F_EEEE) {
                return Err(syntax("cannot use \"EEEE\" twice"));
            }
            if num.flag & (F_BLANK | F_FILLMODE | F_LSIGN | F_BRACKET | F_MINUS | F_PLUS | F_ROMAN | F_MULTI) != 0 {
                return Err(syntax("\"EEEE\" is incompatible with other formats")
                    .with_detail("\"EEEE\" may only be used together with digit and decimal point patterns."));
            }
            num.flag |= F_EEEE;
        }
        K::L | K::G | K::C | K::Comma | K::Sp | K::Th | K::ThLower => {}
    }
    if num.has(F_ROMAN) && num.flag & !(F_ROMAN | F_FILLMODE) != 0 {
        return Err(syntax("\"RN\" is incompatible with other formats").with_detail("\"RN\" may only be used together with \"FM\"."));
    }
    Ok(())
}

/// parse_format() for NUM_FLAG: the nodes and the NUMDesc
fn parse_format(fmt: &str) -> PgResult<(Vec<Node>, NumDesc)> {
    let mut num = NumDesc { pre: 0, post: 0, lsign: Lsign::None, flag: 0, pre_lsign_num: 0, multi: 0, zero_start: 0, zero_end: 0 };
    let mut nodes = Vec::new();
    let mut s = fmt;
    while let Some(c) = s.chars().next() {
        // index_seq_search(): the keywords starting with this character, in
        // table order
        let kw = if (' '..='~').contains(&c) {
            NUM_KEYWORDS.iter().find(|(name, _)| name.starts_with(c) && s.starts_with(name))
        } else {
            None
        };
        if let Some((name, k)) = kw {
            nodes.push(Node::Action(*k));
            s = &s[name.len()..];
            numdesc_prepare(&mut num, *k)?;
            continue;
        }
        if c == '"' {
            // a double-quoted literal; backslash quotes the next character
            s = &s[1..];
            let mut it = s.char_indices().peekable();
            let mut consumed = s.len();
            while let Some((i, ch)) = it.next() {
                if ch == '"' {
                    consumed = i + 1;
                    break;
                }
                let ch = if ch == '\\' && it.peek().is_some() { it.next().unwrap().1 } else { ch };
                nodes.push(Node::Char(ch.to_string()));
            }
            s = &s[consumed..];
            continue;
        }
        // outside quotes a backslash is special only before a double quote
        if c == '\\' && s[1..].starts_with('"') {
            s = &s[1..];
        }
        let ch = s.chars().next().unwrap();
        nodes.push(Node::Char(ch.to_string()));
        s = &s[ch.len_utf8()..];
    }
    Ok((nodes, num))
}

const MAX_ROMAN_LEN: usize = 15;

/// int_to_roman(): upper case, not padded; '#' x 15 when out of range
fn int_to_roman(number: i32) -> String {
    const RM1: [&str; 9] = ["I", "II", "III", "IV", "V", "VI", "VII", "VIII", "IX"];
    const RM10: [&str; 9] = ["X", "XX", "XXX", "XL", "L", "LX", "LXX", "LXXX", "XC"];
    const RM100: [&str; 9] = ["C", "CC", "CCC", "CD", "D", "DC", "DCC", "DCCC", "CM"];
    if !(1..=3999).contains(&number) {
        return "#".repeat(MAX_ROMAN_LEN);
    }
    let digits = number.to_string();
    let mut len = digits.len();
    let mut out = String::new();
    for d in digits.bytes() {
        let num = d as i32 - ('0' as i32 + 1);
        if num >= 0 {
            match len {
                4 => out.push_str(&"M".repeat(num as usize + 1)),
                3 => out.push_str(RM100[num as usize]),
                2 => out.push_str(RM10[num as usize]),
                _ => out.push_str(RM1[num as usize]),
            }
        }
        len -= 1;
    }
    out
}

fn roman_val(c: u8) -> i32 {
    match c {
        b'I' => 1,
        b'V' => 5,
        b'X' => 10,
        b'L' => 50,
        b'C' => 100,
        b'D' => 500,
        b'M' => 1000,
        _ => 0,
    }
}

fn valid_sub_comb(c: u8, n: u8) -> bool {
    (c == b'I' && (n == b'V' || n == b'X')) || (c == b'X' && (n == b'L' || n == b'C')) || (c == b'C' && (n == b'D' || n == b'M'))
}

/// get_th(): the ordinal suffix of the number string
fn get_th(num: &[u8], upper: bool) -> PgResult<&'static str> {
    let len = num.len();
    let mut last = *num.last().unwrap_or(&0);
    if !last.is_ascii_digit() {
        return pg_err!(code::INVALID_TEXT_REPRESENTATION, "\"{}\" is not a number", String::from_utf8_lossy(num));
    }
    if len > 1 && num[len - 2] == b'1' {
        last = 0;
    }
    let i = match last {
        b'1' => 0,
        b'2' => 1,
        b'3' => 2,
        _ => 3,
    };
    Ok(if upper { ["ST", "ND", "RD", "TH"][i] } else { ["st", "nd", "rd", "th"][i] })
}

// localeconv() of the C locale, after NUM_prepare_locale()
const L_NEGATIVE_SIGN: &[u8] = b"-";
const L_POSITIVE_SIGN: &[u8] = b"+";
const DECIMAL: &[u8] = b".";
const L_THOUSANDS_SEP: &[u8] = b",";
const L_CURRENCY_SYMBOL: &[u8] = b" ";

/// NUMProc
struct Np<'a> {
    num: NumDesc,
    sign: u8,
    sign_wrote: bool,
    num_count: i32,
    num_in: bool,
    num_curr: i32,
    out_pre_spaces: i32,
    read_dec: bool,
    read_post: i32,
    read_pre: i32,
    /// the number string (to_char: the digits to write; to_number: the
    /// digits read, with the sign in the first byte)
    number: Vec<u8>,
    number_p: usize,
    /// to_char output
    out: Vec<u8>,
    /// to_number input
    inp: &'a [u8],
    inp_p: usize,
    last_relevant: Option<usize>,
}

impl Np<'_> {
    fn at_number_p(&self) -> u8 {
        self.number.get(self.number_p).copied().unwrap_or(0)
    }
    fn overload(&self) -> bool {
        self.inp_p >= self.inp.len()
    }
    fn amount(&self, s: usize) -> bool {
        self.inp_p as isize <= self.inp.len() as isize - s as isize
    }
    fn cur(&self) -> u8 {
        self.inp.get(self.inp_p).copied().unwrap_or(0)
    }
    fn starts(&self, pat: &[u8]) -> bool {
        self.inp[self.inp_p.min(self.inp.len())..].starts_with(pat)
    }
    /// IS_PREDEC_SPACE()
    fn predec_space(&self) -> bool {
        !self.num.has(F_ZERO) && self.number_p == 0 && self.number.first() == Some(&b'0') && self.num.post != 0
    }
    fn last_relevant_is_dot(&self) -> bool {
        self.last_relevant.is_some_and(|i| self.number.get(i) == Some(&b'.'))
    }

    /// NUM_numpart_to_char()
    fn numpart_to_char(&mut self, id: K) {
        if self.num.has(F_ROMAN) {
            return;
        }
        self.num_in = false;
        if !self.sign_wrote
            && (self.num_curr >= self.out_pre_spaces || (self.num.has(F_ZERO) && self.num.zero_start == self.num_curr))
            && (!self.predec_space() || self.last_relevant_is_dot())
        {
            if self.num.has(F_LSIGN) {
                if self.num.lsign == Lsign::Pre {
                    self.out.extend_from_slice(if self.sign == b'-' { L_NEGATIVE_SIGN } else { L_POSITIVE_SIGN });
                    self.sign_wrote = true;
                }
            } else if self.num.has(F_BRACKET) {
                self.out.push(if self.sign == b'+' { b' ' } else { b'<' });
                self.sign_wrote = true;
            } else if self.sign == b'+' {
                if !self.num.has(F_FILLMODE) {
                    self.out.push(b' ');
                }
                self.sign_wrote = true;
            } else if self.sign == b'-' {
                self.out.push(b'-');
                self.sign_wrote = true;
            }
        }
        if matches!(id, K::Nine | K::Zero | K::D | K::Dec) {
            if self.num_curr < self.out_pre_spaces && (self.num.zero_start > self.num_curr || !self.num.has(F_ZERO)) {
                if !self.num.has(F_FILLMODE) {
                    self.out.push(b' ');
                }
            } else if self.num.has(F_ZERO) && self.num_curr < self.out_pre_spaces && self.num.zero_start <= self.num_curr {
                self.out.push(b'0');
                self.num_in = true;
            } else {
                if self.at_number_p() == b'.' {
                    if !self.last_relevant_is_dot() || self.num.has(F_FILLMODE) {
                        self.out.extend_from_slice(DECIMAL);
                    }
                } else if self.last_relevant.is_some_and(|l| self.number_p > l) && id != K::Zero {
                    // digits after the last relevant one are not written
                } else if self.predec_space() {
                    if !self.num.has(F_FILLMODE) {
                        self.out.push(b' ');
                    } else if self.last_relevant_is_dot() {
                        self.out.push(b'0');
                    }
                } else if self.at_number_p() != 0 {
                    self.out.push(self.at_number_p());
                    self.num_in = true;
                }
                if self.at_number_p() != 0 {
                    self.number_p += 1;
                }
            }
            let mut end = self.num_count + if self.out_pre_spaces != 0 { 1 } else { 0 } + if self.num.has(F_DECIMAL) { 1 } else { 0 };
            if self.last_relevant.is_some_and(|l| l == self.number_p) {
                end = self.num_curr;
            }
            if self.num_curr + 1 == end {
                if self.sign_wrote && self.num.has(F_BRACKET) {
                    self.out.push(if self.sign == b'+' { b' ' } else { b'>' });
                } else if self.num.has(F_LSIGN) && self.num.lsign == Lsign::Post {
                    self.out.extend_from_slice(if self.sign == b'-' { L_NEGATIVE_SIGN } else { L_POSITIVE_SIGN });
                }
            }
        }
        self.num_curr += 1;
    }

    /// NUM_numpart_from_char()
    fn numpart_from_char(&mut self, id: K) {
        let mut isread = false;
        if self.overload() {
            return;
        }
        if self.cur() == b' ' {
            self.inp_p += 1;
        }
        if self.overload() {
            return;
        }
        // sign before the number
        if self.number[0] == b' ' && matches!(id, K::Zero | K::Nine) && self.read_pre + self.read_post == 0 {
            if self.num.has(F_LSIGN) && self.num.lsign == Lsign::Pre {
                if self.amount(L_NEGATIVE_SIGN.len()) && self.starts(L_NEGATIVE_SIGN) {
                    self.inp_p += L_NEGATIVE_SIGN.len();
                    self.number[0] = b'-';
                } else if self.amount(L_POSITIVE_SIGN.len()) && self.starts(L_POSITIVE_SIGN) {
                    self.inp_p += L_POSITIVE_SIGN.len();
                    self.number[0] = b'+';
                }
            } else if self.cur() == b'-' || (self.num.has(F_BRACKET) && self.cur() == b'<') {
                self.number[0] = b'-';
                self.inp_p += 1;
            } else if self.cur() == b'+' {
                self.number[0] = b'+';
                self.inp_p += 1;
            }
        }
        if self.overload() {
            return;
        }
        // a digit or the decimal point
        if self.cur().is_ascii_digit() {
            if self.read_dec && self.read_post == self.num.post {
                return;
            }
            self.number.push(self.cur());
            self.number_p += 1;
            if self.read_dec {
                self.read_post += 1;
            } else {
                self.read_pre += 1;
            }
            isread = true;
        } else if self.num.has(F_DECIMAL) && !self.read_dec {
            let x = DECIMAL.len();
            if self.amount(x) && self.starts(DECIMAL) {
                self.inp_p += x - 1;
                self.number.push(b'.');
                self.number_p += 1;
                self.read_dec = true;
                isread = true;
            }
        }
        if self.overload() {
            return;
        }
        // a sign behind the last digit
        if self.number[0] == b' ' && self.read_pre + self.read_post > 0 {
            if self.num.has(F_LSIGN) && isread && self.inp_p + 1 < self.inp.len() && !self.inp[self.inp_p + 1].is_ascii_digit() {
                let tmp = self.inp_p;
                self.inp_p += 1;
                if self.amount(L_NEGATIVE_SIGN.len()) && self.starts(L_NEGATIVE_SIGN) {
                    self.inp_p += L_NEGATIVE_SIGN.len() - 1;
                    self.number[0] = b'-';
                } else if self.amount(L_POSITIVE_SIGN.len()) && self.starts(L_POSITIVE_SIGN) {
                    self.inp_p += L_POSITIVE_SIGN.len() - 1;
                    self.number[0] = b'+';
                }
                if self.number[0] == b' ' {
                    self.inp_p = tmp;
                }
            } else if !isread && !self.num.has(F_LSIGN) && (self.num.has(F_PLUS) || self.num.has(F_MINUS)) && (self.cur() == b'-' || self.cur() == b'+') {
                self.number[0] = self.cur();
            }
        }
    }

    /// NUM_eat_non_data_chars()
    fn eat_non_data_chars(&mut self, n: usize) {
        for _ in 0..n {
            if self.overload() || b"0123456789.,+-".contains(&self.cur()) {
                break;
            }
            self.inp_p += mblen(self.cur());
        }
    }

    /// roman_to_int(): -1 for an invalid numeral
    fn roman_to_int(&mut self) -> i32 {
        while !self.overload() && self.cur().is_ascii_whitespace() {
            self.inp_p += 1;
        }
        let mut chars = Vec::new();
        while chars.len() < MAX_ROMAN_LEN && !self.overload() {
            let c = self.cur().to_ascii_uppercase();
            if roman_val(c) == 0 {
                break;
            }
            chars.push(c);
            self.inp_p += 1;
        }
        if chars.is_empty() {
            return -1;
        }
        let (mut result, mut repeat, mut v, mut l, mut d) = (0, 1, 0, 0, 0);
        let mut sub_seen = false;
        let mut last_sub = 0;
        let len = chars.len();
        let mut i = 0;
        while i < len {
            let c = chars[i];
            let cv = roman_val(c);
            if sub_seen && cv >= last_sub {
                return -1;
            }
            if (v > 0 && cv >= 5) || (l > 0 && cv >= 50) || (d > 0 && cv >= 500) {
                return -1;
            }
            match c {
                b'V' => v += 1,
                b'L' => l += 1,
                b'D' => d += 1,
                _ => {}
            }
            if i < len - 1 {
                let n = chars[i + 1];
                let nv = roman_val(n);
                if cv < nv {
                    if !valid_sub_comb(c, n) || repeat > 1 {
                        return -1;
                    }
                    if (v > 0 && nv >= 5) || (l > 0 && nv >= 50) || (d > 0 && nv >= 500) {
                        return -1;
                    }
                    match n {
                        b'V' => v += 1,
                        b'L' => l += 1,
                        b'D' => d += 1,
                        _ => {}
                    }
                    i += 1;
                    repeat = 1;
                    sub_seen = true;
                    last_sub = cv;
                    result += nv - cv;
                } else {
                    if c == n {
                        repeat += 1;
                        if repeat > 3 {
                            return -1;
                        }
                    } else {
                        repeat = 1;
                    }
                    result += cv;
                }
            } else {
                result += cv;
            }
            i += 1;
        }
        result
    }
}

/// the byte length of the UTF-8 character starting with `b`
fn mblen(b: u8) -> usize {
    match b {
        0xF0..=0xF7 => 4,
        0xE0..=0xEF => 3,
        0xC0..=0xDF => 2,
        _ => 1,
    }
}

/// get_last_relevant_decnum(): the last non-zero digit after the decimal
/// point, or the point itself
fn last_relevant_decnum(num: &[u8]) -> Option<usize> {
    let p = num.iter().position(|&c| c == b'.')?;
    let mut r = p;
    for (i, &c) in num.iter().enumerate().skip(p + 1) {
        if c != b'0' {
            r = i;
        }
    }
    Some(r)
}

/// NUM_processor() for to_char
fn processor_to_char(nodes: &[Node], mut num: NumDesc, number: Vec<u8>, out_pre_spaces: i32, sign: u8) -> PgResult<String> {
    if num.zero_start != 0 {
        num.zero_start -= 1;
    }
    if num.has(F_EEEE) {
        return Ok(String::from_utf8_lossy(&number).into_owned());
    }
    let mut np = Np {
        num,
        sign,
        sign_wrote: false,
        num_count: 0,
        num_in: false,
        num_curr: 0,
        out_pre_spaces: 0,
        read_dec: false,
        read_post: 0,
        read_pre: 0,
        number,
        number_p: 0,
        out: Vec::new(),
        inp: &[],
        inp_p: 0,
        last_relevant: None,
    };
    if np.num.has(F_PLUS) || np.num.has(F_MINUS) {
        np.sign_wrote = !(np.num.has(F_PLUS) && !np.num.has(F_MINUS));
    } else {
        if np.sign != b'-' && np.num.has(F_FILLMODE) {
            np.num.flag &= !F_BRACKET;
        }
        np.sign_wrote = np.sign == b'+' && np.num.has(F_FILLMODE) && !np.num.has(F_LSIGN);
        if np.num.lsign == Lsign::Pre && np.num.pre == np.num.pre_lsign_num {
            np.num.lsign = Lsign::Post;
        }
    }
    np.num_count = np.num.post + np.num.pre - 1;
    np.out_pre_spaces = out_pre_spaces;
    if np.num.has(F_FILLMODE) && np.num.has(F_DECIMAL) {
        np.last_relevant = last_relevant_decnum(&np.number);
        if let Some(lr) = np.last_relevant {
            if np.num.zero_end > np.out_pre_spaces {
                let last_zero = (np.number.len() - 1).min((np.num.zero_end - np.out_pre_spaces) as usize);
                if lr < last_zero {
                    np.last_relevant = Some(last_zero);
                }
            }
        }
    }
    if !np.sign_wrote && np.out_pre_spaces == 0 {
        np.num_count += 1;
    }
    for n in nodes {
        let k = match n {
            Node::Char(c) => {
                np.out.extend_from_slice(c.as_bytes());
                continue;
            }
            Node::Action(k) => *k,
        };
        match k {
            K::Nine | K::Zero | K::Dec | K::D => np.numpart_to_char(k),
            K::Comma => {
                if !np.num_in {
                    if !np.num.has(F_FILLMODE) {
                        np.out.push(b' ');
                    }
                } else {
                    np.out.push(b',');
                }
            }
            K::G => {
                if !np.num_in {
                    if !np.num.has(F_FILLMODE) {
                        np.out.extend(std::iter::repeat_n(b' ', L_THOUSANDS_SEP.len()));
                    }
                } else {
                    np.out.extend_from_slice(L_THOUSANDS_SEP);
                }
            }
            K::L => np.out.extend_from_slice(L_CURRENCY_SYMBOL),
            K::Rn | K::RnLower => {
                let s = String::from_utf8_lossy(&np.number[np.number_p..]).into_owned();
                let s = if k == K::RnLower { s.to_ascii_lowercase() } else { s };
                if np.num.has(F_FILLMODE) {
                    np.out.extend_from_slice(s.as_bytes());
                } else {
                    np.out.extend_from_slice(format!("{s:>15}").as_bytes());
                }
            }
            K::Th | K::ThLower => {
                if np.num.has(F_ROMAN) || np.number.first() == Some(&b'#') || np.sign == b'-' || np.num.has(F_DECIMAL) {
                    continue;
                }
                np.out.extend_from_slice(get_th(&np.number, k == K::Th)?.as_bytes());
            }
            K::Mi => {
                if np.sign == b'-' {
                    np.out.push(b'-');
                } else if !np.num.has(F_FILLMODE) {
                    np.out.push(b' ');
                }
            }
            K::Pl => {
                if np.sign == b'+' {
                    np.out.push(b'+');
                } else if !np.num.has(F_FILLMODE) {
                    np.out.push(b' ');
                }
            }
            K::Sg => np.out.push(np.sign),
            K::B | K::C | K::E | K::Fm | K::Pr | K::Sp | K::S | K::V => {}
        }
    }
    Ok(String::from_utf8_lossy(&np.out).into_owned())
}

/// NUM_processor() for to_number: the number string read (sign first) and
/// the NUMDesc after reading
fn processor_from_char(nodes: &[Node], mut num: NumDesc, input: &[u8]) -> PgResult<(String, NumDesc)> {
    if num.zero_start != 0 {
        num.zero_start -= 1;
    }
    if num.has(F_EEEE) {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "\"EEEE\" not supported for input");
    }
    let mut np = Np {
        num,
        sign: 0,
        sign_wrote: false,
        num_count: 0,
        num_in: false,
        num_curr: 0,
        out_pre_spaces: 0,
        read_dec: false,
        read_post: 0,
        read_pre: 0,
        number: vec![b' '],
        number_p: 1,
        out: Vec::new(),
        inp: input,
        inp_p: 0,
        last_relevant: None,
    };
    np.num_count = np.num.post + np.num.pre - 1;
    for n in nodes {
        if np.overload() {
            break;
        }
        let k = match n {
            Node::Char(_) => {
                np.inp_p += mblen(np.cur());
                continue;
            }
            Node::Action(k) => *k,
        };
        match k {
            K::Nine | K::Zero | K::Dec | K::D => np.numpart_from_char(k),
            K::Comma => {
                if !np.num_in && np.num.has(F_FILLMODE) {
                    continue;
                }
                if np.cur() != b',' {
                    continue;
                }
            }
            K::G => {
                if !np.num_in && np.num.has(F_FILLMODE) {
                    continue;
                }
                if np.amount(L_THOUSANDS_SEP.len()) && np.starts(L_THOUSANDS_SEP) {
                    np.inp_p += L_THOUSANDS_SEP.len() - 1;
                } else {
                    continue;
                }
            }
            K::L => {
                np.eat_non_data_chars(1);
                continue;
            }
            K::Rn | K::RnLower => {
                let r = np.roman_to_int();
                if r < 0 {
                    return pg_err!(code::INVALID_TEXT_REPRESENTATION, "invalid Roman numeral");
                }
                let s = r.to_string();
                np.number.truncate(np.number_p);
                np.number.extend_from_slice(s.as_bytes());
                np.number_p += s.len();
                np.num.pre = s.len() as i32;
                np.num.post = 0;
                continue;
            }
            K::Th | K::ThLower => {
                if np.num.has(F_ROMAN) || np.number[0] == b'#' || np.num.has(F_DECIMAL) {
                    continue;
                }
                np.eat_non_data_chars(2);
                continue;
            }
            K::Mi => {
                if np.cur() == b'-' {
                    np.number[0] = b'-';
                } else {
                    np.eat_non_data_chars(1);
                    continue;
                }
            }
            K::Pl => {
                if np.cur() == b'+' {
                    np.number[0] = b'+';
                } else {
                    np.eat_non_data_chars(1);
                    continue;
                }
            }
            K::Sg => {
                if np.cur() == b'-' || np.cur() == b'+' {
                    np.number[0] = np.cur();
                } else {
                    np.eat_non_data_chars(1);
                    continue;
                }
            }
            K::B | K::C | K::E | K::Fm | K::Pr | K::Sp | K::S | K::V => continue,
        }
        np.inp_p += 1;
    }
    if np.number_p > 0 && np.number[np.number_p - 1] == b'.' {
        np.number.truncate(np.number_p - 1);
    } else {
        np.number.truncate(np.number_p);
    }
    np.num.post = np.read_post;
    Ok((String::from_utf8_lossy(&np.number).into_owned(), np.num))
}

/// "#" overflow filler: pre '#'s, '.', post '#'s
fn hashes(pre: i32, post: i32) -> Vec<u8> {
    let mut v = vec![b'#'; (pre + post + 1).max(0) as usize];
    if pre >= 0 && (pre as usize) < v.len() {
        v[pre as usize] = b'.';
    }
    v
}

/// the EEEE filler for NaN and infinities
fn eeee_hashes(pre: i32, post: i32) -> Vec<u8> {
    let mut v = vec![b'#'; (pre + post + 6).max(0) as usize];
    if !v.is_empty() {
        v[0] = b' ';
    }
    if let Some(x) = v.get_mut((pre + 1) as usize) {
        *x = b'.';
    }
    v
}

/// printf("%+.*e"): sign always, two-digit exponent at least
fn c_sci(v: f64, prec: usize) -> String {
    let s = format!("{:.*e}", prec, v.abs());
    let (mant, exp) = s.split_once('e').unwrap();
    let e: i32 = exp.parse().unwrap();
    let sign = if v.is_sign_negative() { '-' } else { '+' };
    format!("{sign}{mant}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
}

/// printf("%.*f") as src/port/snprintf.c does it: non-finite values print
/// as NaN, Infinity and -Infinity
fn c_fixed(v: f64, prec: usize) -> String {
    if v.is_nan() {
        return "NaN".into();
    }
    if v.is_infinite() {
        return if v > 0.0 { "Infinity".into() } else { "-Infinity".into() };
    }
    format!("{v:.prec$}")
}

/// numeric_out_sci(): significand rounded to `scale` digits, e, exponent
fn numeric_out_sci(n: &Numeric, scale: i32) -> PgResult<String> {
    if n.is_nan() {
        return Ok("NaN".into());
    }
    if !n.is_finite() {
        return Ok(if n.is_negative() { "-Infinity".into() } else { "Infinity".into() });
    }
    let rscale = scale.max(0);
    let s = n.abs().to_string();
    let (ip, fp) = s.split_once('.').unwrap_or((&s, ""));
    let digits: String = format!("{ip}{fp}");
    // exponent: position of the first significant digit; the significand,
    // exactly, by moving the decimal point behind that digit
    let (exponent, sig_str) = match digits.bytes().position(|c| c != b'0') {
        None => (0, "0".to_string()),
        Some(first) => {
            let frac = digits[first + 1..].trim_end_matches('0');
            (ip.len() as i32 - 1 - first as i32, format!("{}.{frac}", &digits[first..first + 1]))
        }
    };
    let sig_str = if n.is_negative() { format!("-{sig_str}") } else { sig_str };
    let sig = Numeric::parse(&sig_str)?.round(rscale);
    Ok(format!("{sig}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs()))
}

/// The digits for the non-RN, non-EEEE path: sign, numstr, out_pre_spaces
fn split_sign(orgnum: String, num: &NumDesc) -> (u8, Vec<u8>, i32) {
    let (sign, numstr) = match orgnum.strip_prefix('-') {
        Some(r) => (b'-', r.as_bytes().to_vec()),
        None => (b'+', orgnum.into_bytes()),
    };
    let pre_len = numstr.iter().position(|&c| c == b'.').unwrap_or(numstr.len()) as i32;
    if pre_len < num.pre {
        (sign, numstr, num.pre - pre_len)
    } else if pre_len > num.pre {
        (sign, hashes(num.pre, num.post), 0)
    } else {
        (sign, numstr, 0)
    }
}

/// The value to_char() formats
pub enum ToCharArg {
    Numeric(Numeric),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
}

/// numeric_to_char, int4_to_char, int8_to_char, float4_to_char,
/// float8_to_char
pub fn to_char(value: ToCharArg, fmt: &str) -> PgResult<String> {
    if fmt.is_empty() {
        return Ok(String::new());
    }
    let (nodes, mut num) = parse_format(fmt)?;
    let mut out_pre_spaces = 0;
    let mut sign = 0u8;
    let numstr: Vec<u8> = if num.has(F_ROMAN) {
        let iv: i32 = match &value {
            ToCharArg::Numeric(n) => n.round(0).to_i64().and_then(|v| i32::try_from(v).ok()).unwrap_or(i32::MAX),
            ToCharArg::Int4(v) => *v,
            ToCharArg::Int8(v) => i32::try_from(*v).unwrap_or(i32::MAX),
            ToCharArg::Float4(v) => {
                let r = v.round_ties_even();
                if !r.is_nan() && r >= -2147483648.0 && r < 2147483648.0 { r as i32 } else { i32::MAX }
            }
            ToCharArg::Float8(v) => {
                let r = v.round_ties_even();
                if !r.is_nan() && r >= -2147483648.0 && r < 2147483648.0 { r as i32 } else { i32::MAX }
            }
        };
        int_to_roman(iv).into_bytes()
    } else if num.has(F_EEEE) {
        let lead_space = |s: String| -> Vec<u8> { if s.starts_with('-') { s.into_bytes() } else { format!(" {s}").into_bytes() } };
        let plus_space = |s: String| -> Vec<u8> {
            let mut b = s.into_bytes();
            if b.first() == Some(&b'+') {
                b[0] = b' ';
            }
            b
        };
        match &value {
            ToCharArg::Numeric(n) => {
                let o = numeric_out_sci(n, num.post)?;
                if !n.is_finite() { eeee_hashes(num.pre, num.post) } else { lead_space(o) }
            }
            ToCharArg::Int4(v) => plus_space(c_sci(*v as f64, num.post as usize)),
            ToCharArg::Int8(v) => lead_space(numeric_out_sci(&Numeric::from_i64(*v), num.post)?),
            ToCharArg::Float4(v) => {
                if !v.is_finite() { eeee_hashes(num.pre, num.post) } else { plus_space(c_sci(*v as f64, num.post as usize)) }
            }
            ToCharArg::Float8(v) => {
                if !v.is_finite() { eeee_hashes(num.pre, num.post) } else { plus_space(c_sci(*v, num.post as usize)) }
            }
        }
    } else {
        let orgnum = match &value {
            ToCharArg::Numeric(n) => {
                let mut val = n.clone();
                if num.has(F_MULTI) {
                    let x = Numeric::from_i64(10).power(&Numeric::from_i64(num.multi as i64))?;
                    val = val.mul(&x)?;
                    num.pre += num.multi;
                }
                val.round(num.post).to_string()
            }
            ToCharArg::Int4(v) => {
                let mut value = *v as i64;
                if num.has(F_MULTI) {
                    let multi = 10f64.powi(num.multi);
                    let m = if multi.is_finite() && multi < 2147483648.0 { multi as i64 } else { return pg_err!(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range") };
                    value = i32::try_from(value * m).map_err(|_| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"))? as i64;
                    num.pre += num.multi;
                }
                int_numstr(value, &num)
            }
            ToCharArg::Int8(v) => {
                let mut value = *v;
                if num.has(F_MULTI) {
                    let multi = 10f64.powi(num.multi);
                    let m = if multi.is_finite() && multi < 9223372036854775808.0 { multi as i64 } else { return pg_err!(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range") };
                    value = value.checked_mul(m).ok_or_else(|| PgError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"))?;
                    num.pre += num.multi;
                }
                int_numstr(value, &num)
            }
            ToCharArg::Float4(v) => {
                let mut val = *v;
                if num.has(F_MULTI) {
                    let multi = 10f64.powi(num.multi) as f32;
                    val = *v * multi;
                    num.pre += num.multi;
                }
                float_numstr(val as f64, &mut num, 6)
            }
            ToCharArg::Float8(v) => {
                let mut val = *v;
                if num.has(F_MULTI) {
                    val = *v * 10f64.powi(num.multi);
                    num.pre += num.multi;
                }
                float_numstr(val, &mut num, 15)
            }
        };
        let (s, n, sp) = split_sign(orgnum, &num);
        sign = s;
        out_pre_spaces = sp;
        n
    };
    processor_to_char(&nodes, num, numstr, out_pre_spaces, sign)
}

/// int4/int8: the digits, padded with post zeros after a decimal point
fn int_numstr(value: i64, num: &NumDesc) -> String {
    let mut s = value.to_string();
    if num.post > 0 {
        s.push('.');
        s.extend(std::iter::repeat_n('0', num.post as usize));
    }
    s
}

/// float4/float8: post digits cut to FLT_DIG/DBL_DIG significant digits
fn float_numstr(val: f64, num: &mut NumDesc, dig: i32) -> String {
    let pre_len = c_fixed(val.abs(), 0).len() as i32;
    if pre_len >= dig {
        num.post = 0;
    } else if pre_len + num.post > dig {
        num.post = dig - pre_len;
    }
    c_fixed(val, num.post as usize)
}

/// numeric_to_number(): to_number(text, fmt); None for an empty format
pub fn to_number(value: &str, fmt: &str) -> PgResult<Option<Numeric>> {
    if fmt.is_empty() {
        return Ok(None);
    }
    let (nodes, num) = parse_format(fmt)?;
    let (numstr, num) = processor_from_char(&nodes, num, value.as_bytes())?;
    let scale = num.post;
    let precision = num.pre + num.multi + scale;
    let mut result = Numeric::parse(&numstr)?.apply_typmod(precision.max(0) as u32, scale)?;
    if num.has(F_MULTI) {
        let x = Numeric::from_i64(10).power(&Numeric::from_i64(-(num.multi as i64)))?;
        result = result.mul(&x)?;
    }
    Ok(Some(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tc(v: ToCharArg, f: &str) -> String {
        to_char(v, f).unwrap()
    }

    #[test]
    fn basics() {
        assert_eq!(tc(ToCharArg::Int4(485), "999"), " 485");
        assert_eq!(tc(ToCharArg::Int4(-485), "999"), "-485");
        assert_eq!(tc(ToCharArg::Int4(485), "FM999th"), "485th");
        assert_eq!(tc(ToCharArg::Float8(0.1), "9.9"), "  .1");
        assert_eq!(tc(ToCharArg::Float8(0.1), "FM9.9"), ".1");
        assert_eq!(tc(ToCharArg::Int4(1234), "9,999"), " 1,234");
        assert_eq!(tc(ToCharArg::Int4(3999), "RN"), "      MMMCMXCIX");
        assert_eq!(tc(ToCharArg::Int4(12345), "999"), " ###");
        assert_eq!(to_number("12,454.8-", "99G999D9S").unwrap().unwrap().to_string(), "-12454.8");
        assert_eq!(int_to_roman(1994), "MCMXCIV");
    }
}
