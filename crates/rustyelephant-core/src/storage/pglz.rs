//! The compression of large values: a port of src/common/pg_lzcompress.c
//! (PostgreSQL 19.0), with its default strategy. The output is that of
//! PostgreSQL.
//!
//! Copyright (c) 1999-2026, PostgreSQL Global Development Group

const HISTORY_LISTS: usize = 8192;
const HISTORY_SIZE: usize = 4096;
const MAX_MATCH: usize = 273;
const NONE: u16 = 0;

/// PGLZ_HistEntry; `prev` 0: it is the first of its list
#[derive(Clone, Copy, Default)]
struct Entry {
    next: u16,
    prev: u16,
    hindex: u16,
    pos: u32,
}

struct History {
    start: [u16; HISTORY_LISTS],
    entries: [Entry; HISTORY_SIZE + 1],
    next: usize,
    recycle: bool,
    mask: usize,
}

thread_local! {
    static HISTORY: std::cell::RefCell<Box<History>> = std::cell::RefCell::new(Box::new(History { start: [0; HISTORY_LISTS], entries: [Entry::default(); HISTORY_SIZE + 1], next: 1, recycle: false, mask: 0 }));
}

impl History {
    /// pglz_hist_idx(), of signed characters as on x86
    fn index(&self, s: &[u8]) -> usize {
        let c = |i: usize| s[i] as i8 as i32;
        let h = if s.len() < 4 { c(0) } else { (c(0) << 6) ^ (c(1) << 4) ^ (c(2) << 2) ^ c(3) };
        h as usize & self.mask
    }

    fn add(&mut self, src: &[u8], pos: usize) {
        let h = self.index(&src[pos..]);
        let n = self.next;
        if self.recycle {
            let e = self.entries[n];
            if e.prev == NONE {
                self.start[e.hindex as usize] = e.next;
            } else {
                self.entries[e.prev as usize].next = e.next;
            }
            if e.next != NONE {
                self.entries[e.next as usize].prev = e.prev;
            }
        }
        let first = self.start[h];
        self.entries[n] = Entry { next: first, prev: NONE, hindex: h as u16, pos: pos as u32 };
        self.entries[first as usize].prev = n as u16;
        self.start[h] = n as u16;
        self.next += 1;
        if self.next > HISTORY_SIZE {
            self.next = 1;
            self.recycle = true;
        }
    }

    /// pglz_find_match(): the length and the offset
    fn find(&self, src: &[u8], at: usize) -> Option<(usize, usize)> {
        let (mut len, mut off) = (0, 0);
        let mut good = 128;
        let input = &src[at..];
        let most = input.len().min(MAX_MATCH);
        let mut e = self.start[self.index(input)];
        while e != NONE {
            let h = self.entries[e as usize];
            let pos = h.pos as usize;
            let this_off = at - pos;
            if this_off >= 0x0fff {
                break;
            }
            let old = &src[pos..];
            if len < 16 || input[..len] == old[..len] {
                let from = if len < 16 { 0 } else { len };
                let n = from + input[from..most].iter().zip(&old[from..]).take_while(|(a, b)| a == b).count();
                if n > len {
                    (len, off) = (n, this_off);
                }
            }
            e = h.next;
            if e != NONE {
                if len >= good {
                    break;
                }
                good -= good * 10 / 100;
            }
        }
        (len > 2).then_some((len, off))
    }
}

/// pglz_compress(), with PGLZ_strategy_default: None if it does not save a
/// quarter
pub fn compress(src: &[u8]) -> Option<Vec<u8>> {
    if src.len() < 32 || src.len() > i32::MAX as usize {
        return None;
    }
    HISTORY.with(|h| {
        let h = &mut **h.borrow_mut();
        let max = if src.len() > i32::MAX as usize / 100 { src.len() / 100 * 75 } else { src.len() * 75 / 100 };
        let lists = match src.len() {
            0..128 => 512,
            128..256 => 1024,
            256..512 => 2048,
            512..1024 => 4096,
            _ => HISTORY_LISTS,
        };
        h.mask = lists - 1;
        h.start[..lists].fill(NONE);
        h.next = 1;
        h.recycle = false;
        let mut out: Vec<u8> = Vec::with_capacity(max.min(1 << 20) + 4);
        // the control byte that is being filled, and its next bit
        let (mut ctrl, mut bit) = (0, 0u32);
        let mut found = false;
        let mut at = 0;
        while at < src.len() {
            if out.len() >= max || (!found && out.len() >= 1024) {
                return None;
            }
            let m = h.find(src, at);
            if bit & 7 == 0 {
                ctrl = out.len();
                out.push(0);
                bit = 0;
            }
            match m {
                Some((len, off)) => {
                    out[ctrl] |= 1 << bit;
                    let high = ((off & 0xf00) >> 4) as u8;
                    if len > 17 {
                        out.extend_from_slice(&[high | 0x0f, off as u8, (len - 18) as u8]);
                    } else {
                        out.extend_from_slice(&[high | (len - 3) as u8, off as u8]);
                    }
                    for p in at..at + len {
                        h.add(src, p);
                    }
                    at += len;
                    found = true;
                }
                None => {
                    out.push(src[at]);
                    h.add(src, at);
                    at += 1;
                }
            }
            bit += 1;
        }
        (out.len() < max).then_some(out)
    })
}

/// pglz_decompress(): None if the data is corrupt
pub fn decompress(src: &[u8], raw: usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(raw);
    let mut s = src.iter().copied();
    while out.len() < raw {
        let mut ctrl = s.next()?;
        for _ in 0..8 {
            if out.len() >= raw {
                break;
            }
            let b = s.next()?;
            if ctrl & 1 == 1 {
                let mut len = (b & 0x0f) as usize + 3;
                let off = ((b as usize & 0xf0) << 4) | s.next()? as usize;
                if len == 18 {
                    len += s.next()? as usize;
                }
                if off == 0 || off > out.len() {
                    return None;
                }
                let len = len.min(raw - out.len());
                let from = out.len() - off;
                if off >= len {
                    out.extend_from_within(from..from + len);
                } else {
                    // it repeats what it writes
                    (from..from + len).for_each(|i| out.push(out[i]));
                }
            } else {
                out.push(b);
            }
            ctrl >>= 1;
        }
    }
    s.next().is_none().then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn there_and_back() {
        let mut x = 7u32;
        let mut next = || {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x
        };
        for n in [0usize, 31, 32, 100, 200, 500, 1000, 5000, 100_000, 400_000] {
            for words in [1u32, 3, 40, 100_000] {
                let mut s = String::new();
                while s.len() < n {
                    s.push_str(&format!("{} ", next() % words));
                }
                let raw = &s.as_bytes()[..n];
                if let Some(c) = compress(raw) {
                    assert!(c.len() < n * 3 / 4 + 1);
                    assert_eq!(decompress(&c, n).as_deref(), Some(raw));
                    assert_eq!(decompress(&c[..c.len() - 1], n), None);
                } else {
                    assert!(n < 32 || words > 3, "{n} {words}");
                }
            }
        }
        let noise: Vec<u8> = (0..10_000).map(|_| next() as u8).collect();
        assert_eq!(compress(&noise), None);
    }
}
