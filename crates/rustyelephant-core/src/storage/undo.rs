//! The undo log (OrioleDB src/transam/undo.c): the older versions of rows,
//! in the order in which they were replaced.
//!
//! What is above a limit goes to temporary files, the oldest first, in
//! segments. They need not outlive the server: the images that checkpoints
//! write hold committed versions only, so recovery has nothing to undo.
//!
//! Portions Copyright (c) 2021-2026, Oriole DB Inc.
//! Portions Copyright (c) 2025-2026, Supabase Inc.

use super::btree::{Oxid, TreeId, TupleHdr, UndoLoc};
use super::codec::{self, Key, Reader};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use crate::spill::Scratch;
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub struct UndoRec {
    /// transaction that replaced the version stored here
    pub writer: Oxid,
    pub tree: TreeId,
    pub key: Key,
    /// previous version; None = the key did not exist
    pub prev: Option<(TupleHdr, Row, u32)>,
    /// the row was deleted here
    pub deleted: bool,
    /// and goes on under another key
    pub moved: bool,
}

/// Records of a segment
const SEGMENT: usize = 4096;
/// A file is done with after so many bytes. It goes with its last segment
const FILE: u64 = 64 << 20;

enum Segment {
    Here { recs: VecDeque<UndoRec>, bytes: usize },
    /// where it is in the file, and where its records end there
    Filed { file: Arc<Scratch>, at: u64, ends: Vec<u32>, first_writer: Oxid },
}

impl Segment {
    fn len(&self) -> usize {
        match self {
            Segment::Here { recs, .. } => recs.len(),
            Segment::Filed { ends, .. } => ends.len(),
        }
    }
}

/// All segments but the first and the last one have SEGMENT records. Of the
/// first one, those that nobody needs are gone
pub struct Undo {
    base: UndoLoc,
    /// of the first segment
    gone: usize,
    segments: VecDeque<Segment>,
    /// about what the records in memory take
    bytes: usize,
    /// the file for the next segments, and where it ends
    file: Option<(Arc<Scratch>, u64)>,
}

thread_local! {
    /// A record could not be read: a version is looked up in the middle of a
    /// scan, which asks for this at its end
    static FAILED: RefCell<Option<PgError>> = const { RefCell::new(None) };
}

/// Could all records be read that this thread asked for?
pub fn check() -> PgResult<()> {
    match FAILED.take() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

fn weight(r: &UndoRec) -> usize {
    let row = |r: &Row| r.len() * 32 + codec::encoded_len(r);
    size_of::<UndoRec>() + row(&r.key) + r.prev.as_ref().map_or(0, |p| row(&p.1))
}

fn encode(b: &mut Vec<u8>, r: &UndoRec) {
    codec::put_u64(b, r.writer);
    codec::put_u32(b, r.tree);
    let prev = r.prev.as_ref();
    b.push(r.deleted as u8 | (r.moved as u8) << 1 | (prev.is_some() as u8) << 2 | (prev.is_some_and(|p| p.0.deleted) as u8) << 3);
    codec::encode_row(b, &r.key);
    if let Some((h, row, reserve)) = prev {
        codec::put_u64(b, h.xact);
        codec::put_u64(b, h.undo);
        codec::put_u32(b, *reserve);
        codec::encode_row(b, row);
    }
}

fn decode(r: &mut Reader) -> Option<UndoRec> {
    let (writer, tree, flags) = (r.u64()?, r.u32()?, r.u8()?);
    let key = codec::decode_row(r)?;
    let prev = if flags & 4 == 0 {
        None
    } else {
        let (xact, undo, reserve) = (r.u64()?, r.u64()?, r.u32()?);
        Some((TupleHdr { xact, deleted: flags & 8 != 0, undo }, codec::decode_row(r)?, reserve))
    };
    Some(UndoRec { writer, tree, key, prev, deleted: flags & 1 != 0, moved: flags & 2 != 0 })
}

fn broken() -> PgError {
    PgError::new("XX001", "invalid record in a temporary file of the undo log")
}

fn read_one(file: &Scratch, at: u64, ends: &[u32], i: usize) -> PgResult<UndoRec> {
    let from = if i == 0 { 0 } else { ends[i - 1] };
    let mut b = vec![0; (ends[i] - from) as usize];
    file.read_at(&mut b, at + from as u64)?;
    decode(&mut Reader::new(&b)).ok_or_else(broken)
}

fn read_segment(file: &Scratch, at: u64, ends: &[u32]) -> PgResult<VecDeque<UndoRec>> {
    let mut b = vec![0; ends.last().map_or(0, |e| *e as usize)];
    file.read_at(&mut b, at)?;
    let mut r = Reader::new(&b);
    ends.iter().map(|_| decode(&mut r).ok_or_else(broken)).collect()
}

/// What rollback has read of the log: a whole segment at a time
#[derive(Default)]
pub struct Back(Option<(UndoLoc, VecDeque<UndoRec>)>);

impl Undo {
    pub fn new() -> Undo {
        Undo { base: 1, gone: 0, segments: VecDeque::new(), bytes: 0, file: None }
    }

    /// Where the next record goes
    pub fn end(&self) -> UndoLoc {
        self.base + self.len() as u64
    }

    pub fn len(&self) -> usize {
        match (self.segments.len(), self.segments.back()) {
            (1.., Some(s)) if self.segments.len() > 1 => (self.segments.len() - 1) * SEGMENT - self.gone + s.len(),
            (_, Some(s)) => s.len(),
            _ => 0,
        }
    }

    pub fn push(&mut self, r: UndoRec) -> UndoLoc {
        let loc = self.end();
        let w = weight(&r);
        self.bytes += w;
        let gone = if self.segments.len() == 1 { self.gone } else { 0 };
        if let Some(Segment::Here { recs, bytes }) = self.segments.back_mut()
            && recs.len() + gone < SEGMENT
        {
            recs.push_back(r);
            *bytes += w;
        } else {
            if self.segments.is_empty() {
                self.gone = 0;
            }
            self.segments.push_back(Segment::Here { recs: VecDeque::from([r]), bytes: w });
        }
        loc
    }

    /// The last record was for nothing
    pub fn pop_back(&mut self) {
        if let Some(Segment::Here { recs, bytes }) = self.segments.back_mut()
            && let Some(r) = recs.pop_back()
        {
            let w = weight(&r);
            *bytes -= w;
            self.bytes -= w;
            if recs.is_empty() {
                self.segments.pop_back();
                if self.segments.is_empty() {
                    self.gone = 0;
                }
            }
        }
    }

    /// Its segment, and its place there
    fn place(&self, loc: UndoLoc) -> Option<(usize, usize)> {
        let at = loc.checked_sub(self.base)? as usize + self.gone;
        let (s, i) = (at / SEGMENT, at % SEGMENT);
        Some((s, if s == 0 { i - self.gone } else { i }))
    }

    /// None: nobody needs it any more, or it could not be read ([`check`])
    pub fn get(&self, loc: UndoLoc) -> Option<Cow<'_, UndoRec>> {
        let (s, i) = self.place(loc)?;
        match self.segments.get(s)? {
            Segment::Here { recs, .. } => recs.get(i).map(Cow::Borrowed),
            Segment::Filed { ends, .. } if i >= ends.len() => None,
            Segment::Filed { file, at, ends, .. } => match read_one(file, *at, ends, i) {
                Ok(r) => Some(Cow::Owned(r)),
                Err(e) => {
                    FAILED.set(Some(e));
                    None
                }
            },
        }
    }

    /// The same for one who goes backward through the log
    pub fn back(&self, loc: UndoLoc, b: &mut Back) -> PgResult<Option<UndoRec>> {
        let Some((s, i)) = self.place(loc) else { return Ok(None) };
        match self.segments.get(s) {
            Some(Segment::Filed { file, at, ends, .. }) => {
                let first = loc - i as u64;
                if b.0.as_ref().is_none_or(|(l, _)| *l != first) {
                    b.0 = Some((first, read_segment(file, *at, ends)?));
                }
                Ok(b.0.as_ref().and_then(|(_, recs)| recs.get(i)).cloned())
            }
            Some(Segment::Here { recs, .. }) => Ok(recs.get(i).cloned()),
            None => Ok(None),
        }
    }

    /// Who wrote the oldest record?
    pub fn first_writer(&self) -> Option<Oxid> {
        match self.segments.front()? {
            Segment::Here { recs, .. } => recs.front().map(|r| r.writer),
            Segment::Filed { first_writer, .. } => Some(*first_writer),
        }
    }

    /// Nobody needs the oldest record any more. Returns the row that was
    /// deleted there
    pub fn pop_front(&mut self) -> PgResult<Option<(TreeId, Key)>> {
        let mut r = Ok(None);
        if let Some(s) = self.segments.front_mut()
            && let Segment::Filed { file, at, ends, .. } = s
        {
            match read_segment(file, *at, ends) {
                Ok(recs) => {
                    let bytes = recs.iter().map(weight).sum();
                    self.bytes += bytes;
                    *s = Segment::Here { recs, bytes };
                }
                Err(e) => {
                    // (its rows stay in their pages until others clean them)
                    self.base += ends.len() as u64;
                    self.gone = 0;
                    self.segments.pop_front();
                    return Err(e);
                }
            }
        }
        if let Some(Segment::Here { recs, bytes }) = self.segments.front_mut()
            && let Some(rec) = recs.pop_front()
        {
            let w = weight(&rec);
            *bytes -= w;
            self.bytes -= w;
            self.base += 1;
            self.gone += 1;
            if recs.is_empty() {
                self.segments.pop_front();
                self.gone = 0;
            }
            if rec.deleted {
                r = Ok(Some((rec.tree, rec.key)));
            }
        }
        r
    }

    /// Write the oldest segments to a file, if there is more than `most` in
    /// memory
    pub fn spill(&mut self, most: usize) -> PgResult<()> {
        if self.bytes <= most {
            return Ok(());
        }
        let last = self.segments.len().saturating_sub(1);
        // (not the first one if it is being taken apart, nor the last one)
        for s in self.segments.range_mut((self.gone > 0) as usize..last.max((self.gone > 0) as usize)) {
            if self.bytes <= most / 2 {
                break;
            }
            let Segment::Here { recs, bytes } = s else { continue };
            let mut b = Vec::with_capacity(*bytes);
            let mut ends = Vec::with_capacity(recs.len());
            for r in recs.iter() {
                encode(&mut b, r);
                ends.push(b.len() as u32);
            }
            let (file, at) = match self.file.take() {
                Some((f, at)) if at < FILE => (f, at),
                _ => (Arc::new(Scratch::create()?), 0),
            };
            file.write_at(&b, at)?;
            self.file = Some((file.clone(), at + b.len() as u64));
            self.bytes -= *bytes;
            let first_writer = recs.front().map_or(0, |r| r.writer);
            *s = Segment::Filed { file, at, ends, first_writer };
        }
        Ok(())
    }

    /// Of how many bytes of records in files (for the tests)
    #[cfg(test)]
    pub fn filed(&self) -> usize {
        self.segments.iter().filter(|s| matches!(s, Segment::Filed { .. })).count()
    }
}

/// The records of one transaction, oldest first
#[derive(Debug, Default)]
pub struct Runs {
    /// where they start, and how many follow each other
    runs: Vec<(UndoLoc, u64)>,
    len: usize,
}

impl Runs {
    pub fn push(&mut self, loc: UndoLoc) {
        self.len += 1;
        match self.runs.last_mut() {
            Some((at, n)) if *at + *n == loc => *n += 1,
            _ => self.runs.push((loc, 1)),
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Those after the first `n`
    pub fn split_off(&mut self, n: usize) -> Runs {
        let mut out = Runs::default();
        while self.len > n {
            let (at, k) = self.runs.pop().expect("as many as it says");
            let take = k.min((self.len - n) as u64);
            if take < k {
                self.runs.push((at, k - take));
            }
            out.runs.push((at + k - take, take));
            out.len += take as usize;
            self.len -= take as usize;
        }
        out.runs.reverse();
        out
    }

    /// The youngest one first
    pub fn back(self) -> impl Iterator<Item = UndoLoc> {
        self.runs.into_iter().rev().flat_map(|(at, n)| (at..at + n).rev())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Datum;

    fn rec(i: u64) -> UndoRec {
        let row = vec![Datum::Int8(i as i64), Datum::Text("v".repeat(i as usize % 50))];
        let prev = (!i.is_multiple_of(3)).then(|| (TupleHdr { xact: i / 7, deleted: i % 5 == 1, undo: i / 2 }, row.clone(), i as u32 % 99));
        UndoRec { writer: i / 1000, tree: 7, key: vec![row[0].clone()], prev, deleted: i % 4 == 0, moved: i % 8 == 0 }
    }

    /// the same records from files, in any order, while others come and go
    #[test]
    fn records_in_files() {
        for start in [0, 1, 4095, 4096, 5000] {
            let mut u = Undo::new();
            (0..start).for_each(|i| { u.push(rec(i)); });
            for i in 0..start {
                assert_eq!(u.pop_front().unwrap().is_some(), i % 4 == 0);
            }
            assert_eq!((u.len(), u.end()), (0, start + 1));
            for i in start..start + 30000 {
                assert_eq!(u.push(rec(i)), i + 1);
                u.spill(1 << 20).unwrap();
                if i % 1000 == 0 {
                    u.push(rec(0));
                    u.pop_back();
                }
            }
            assert!(u.filed() >= 4);
            let end = start + 30000;
            for i in (start..end).rev().step_by(7).chain([start, end - 1]) {
                assert_eq!(*u.get(i + 1).unwrap(), rec(i));
            }
            let mut b = Back::default();
            for i in (start..end).rev() {
                assert_eq!(u.back(i + 1, &mut b).unwrap().unwrap(), rec(i));
            }
            assert!(u.get(start).is_none() && u.get(end + 1).is_none());
            for i in start..end {
                assert_eq!(u.first_writer(), Some(i / 1000));
                assert_eq!(u.pop_front().unwrap(), (i % 4 == 0).then(|| (7, rec(i).key)));
                assert!(u.get(i + 1).is_none());
                if i + 1 < end {
                    assert_eq!(*u.get(end).unwrap(), rec(end - 1));
                }
                if i % 997 == 0 {
                    u.spill(1 << 18).unwrap();
                }
            }
            assert_eq!((u.len(), u.bytes, u.segments.len()), (0, 0, 0));
        }
    }

    #[test]
    fn runs() {
        let mut r = Runs::default();
        [1, 2, 3, 7, 8, 20].into_iter().for_each(|l| r.push(l));
        assert_eq!(r.split_off(6).len(), 0);
        let s = r.split_off(2);
        assert_eq!((r.len(), s.len()), (2, 4));
        assert_eq!(s.back().collect::<Vec<_>>(), [20, 8, 7, 3]);
        r.push(3);
        assert_eq!(r.back().collect::<Vec<_>>(), [3, 2, 1]);
    }
}
