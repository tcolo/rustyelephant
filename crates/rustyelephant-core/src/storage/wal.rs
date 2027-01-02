//! Row-level write-ahead log (OrioleDB include/recovery/wal.h, simplified).
//!
//! Records are framed as [len u32][crc32c u32][payload]. A transaction's
//! row changes are written as one group together with its commit record
//! and synced before the commit is acknowledged, so the log only ever
//! contains committed work, in commit (CSN) order. That of a very large
//! transaction is split: parts, directly followed by the commit record with
//! the rest. A torn tail fails the CRC check and is ignored during recovery,
//! as are parts without their commit.
//!
//! Portions Copyright (c) 2021-2026, Oriole DB Inc.
//! Portions Copyright (c) 2025-2026, Supabase Inc.

use super::btree::{Oxid, TreeId};
use super::codec::{self, Key, Reader};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use crate::spill::Scratch;
use std::borrow::Cow;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

#[derive(Debug, Clone, PartialEq)]
pub enum WalOp {
    /// insert or update: the new version of the row with this key
    Put { tree: TreeId, key: Key, row: Row },
    Delete { tree: TreeId, key: Key },
    CreateTree { tree: TreeId },
    DropTree { tree: TreeId },
}

#[derive(Debug, Clone, PartialEq)]
pub enum WalRecord {
    Commit { oxid: Oxid, csn: u64, ops: Vec<WalOp> },
    /// what comes first of a commit that is too large for one record
    Part { oxid: Oxid, ops: Vec<WalOp> },
    /// non-transactional sequence advance (like nextval())
    Seq { tree: TreeId, col: u16, value: i64 },
    /// OID counter advance
    Oid { next: u32 },
    /// the full state of a sequence (nextval(), setval(), ALTER SEQUENCE)
    SeqSet { tree: TreeId, col: u16, last: i64, log_cnt: i64, called: bool },
}

const R_COMMIT: u8 = 1;
const R_SEQ: u8 = 2;
const R_OID: u8 = 3;
const R_SEQSET: u8 = 4;
const R_PART: u8 = 5;
const OP_PUT: u8 = 1;
const OP_DELETE: u8 = 2;
const OP_CREATE: u8 = 3;
const OP_DROP: u8 = 4;

fn encode_op(p: &mut Vec<u8>, op: &WalOp) {
    match op {
        WalOp::Put { tree, key, row } => encode_put(p, *tree, key, row),
        WalOp::Delete { tree, key } => {
            p.push(OP_DELETE);
            codec::put_u32(p, *tree);
            codec::encode_row(p, key);
        }
        WalOp::CreateTree { tree } => {
            p.push(OP_CREATE);
            codec::put_u32(p, *tree);
        }
        WalOp::DropTree { tree } => {
            p.push(OP_DROP);
            codec::put_u32(p, *tree);
        }
    }
}

fn encode_put(p: &mut Vec<u8>, tree: TreeId, key: &Key, row: &Row) {
    p.push(OP_PUT);
    codec::put_u32(p, tree);
    codec::encode_row(p, key);
    codec::encode_row(p, row);
}

/// What a transaction has done so far, as its commit record will have it.
/// What is above a limit goes to a temporary file, the oldest first
#[derive(Debug, Default)]
pub struct OpLog {
    pieces: Vec<Piece>,
    /// operations in all of them
    len: usize,
    file: Option<Scratch>,
    /// so many of the pieces are there, and where they end
    filed: usize,
    end: u64,
}

#[derive(Debug, Default)]
struct Piece {
    /// so many operations come before it
    first: usize,
    /// so many it has
    n: usize,
    /// the tree of each, if it changed a row, and where it ends
    ops: Vec<(Option<TreeId>, u32)>,
    data: Vec<u8>,
    /// once it is in the file: where, how long the data are (the ends and
    /// the trees follow), and which trees it has
    at: u64,
    size: u32,
    trees: Vec<TreeId>,
}

const PIECE: usize = 1 << 16;
/// So much of it may be in memory
const IN_MEMORY: usize = 16 << 20;
/// The largest record of a commit. More than that are several: parts, and
/// then the commit
const RECORD: usize = 32 << 20;

impl OpLog {
    fn add(&mut self, tree: Option<TreeId>, f: impl FnOnce(&mut Vec<u8>)) {
        // (a large piece grows no more: that would copy it)
        if self.pieces.len() == self.filed || self.pieces.last().is_none_or(|p| p.data.len() > PIECE / 4 * 3) {
            self.pieces.push(Piece { first: self.len, data: Vec::with_capacity(if self.pieces.is_empty() { 0 } else { PIECE }), ..Default::default() });
        }
        let p = self.pieces.last_mut().expect("just made");
        f(&mut p.data);
        p.ops.push((tree, p.data.len() as u32));
        p.n += 1;
        self.len += 1;
    }

    pub fn put(&mut self, tree: TreeId, key: &Key, row: &Row) {
        self.add(Some(tree), |p| encode_put(p, tree, key, row));
    }

    pub fn push(&mut self, op: WalOp) {
        let tree = if let WalOp::Put { tree, .. } | WalOp::Delete { tree, .. } = &op { Some(*tree) } else { None };
        self.add(tree, |p| encode_op(p, &op));
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Write to the file what does not need to be in memory
    pub fn spill(&mut self) -> PgResult<()> {
        self.spill_to(IN_MEMORY)
    }

    fn spill_to(&mut self, most: usize) -> PgResult<()> {
        if (self.pieces.len() - self.filed) * PIECE <= most {
            return Ok(());
        }
        if self.file.is_none() {
            self.file = Some(Scratch::create()?);
        }
        let file = self.file.as_ref().expect("just made");
        let last = self.pieces.len() - 1;
        for p in &mut self.pieces[self.filed..last] {
            let size = p.data.len() as u32;
            for (tree, end) in &p.ops {
                codec::put_u32(&mut p.data, *end);
                p.data.push(tree.is_some() as u8);
                codec::put_u32(&mut p.data, tree.unwrap_or(0));
            }
            if let Err(e) = file.write_at(&p.data, self.end) {
                p.data.truncate(size as usize);
                return Err(e);
            }
            p.at = self.end;
            p.size = size;
            self.end += p.data.len() as u64;
            p.trees = p.ops.iter().filter_map(|o| o.0).collect();
            p.trees.sort_unstable();
            p.trees.dedup();
            p.trees.shrink_to_fit();
            (p.data, p.ops) = (vec![], vec![]);
            self.filed += 1;
        }
        Ok(())
    }

    /// Of a piece in the file: its operations
    fn read_ops(&self, p: &Piece) -> PgResult<Vec<(Option<TreeId>, u32)>> {
        let mut b = vec![0; p.n * 9];
        self.file.as_ref().expect("a piece is there").read_at(&mut b, p.at + p.size as u64)?;
        let mut r = Reader::new(&b);
        let op = |r: &mut Reader| {
            let (end, some, tree) = (r.u32()?, r.u8()?, r.u32()?);
            Some(((some != 0).then_some(tree), end))
        };
        Ok((0..p.n).filter_map(|_| op(&mut r)).collect())
    }

    fn read_data(&self, p: &Piece) -> PgResult<Vec<u8>> {
        let mut b = vec![0; p.size as usize];
        self.file.as_ref().expect("a piece is there").read_at(&mut b, p.at)?;
        Ok(b)
    }

    /// Only the first `n` stay
    pub fn truncate(&mut self, n: usize) -> PgResult<()> {
        while self.pieces.last().is_some_and(|p| p.first >= n) {
            let p = self.pieces.pop().expect("seen");
            if self.filed > self.pieces.len() {
                self.filed = self.pieces.len();
                self.end = p.at;
            }
        }
        self.len = self.len.min(n);
        let Some(p) = self.pieces.last() else {
            // (and with it the file)
            *self = OpLog::default();
            return Ok(());
        };
        if p.first + p.n <= n {
            return Ok(());
        }
        if self.filed == self.pieces.len() {
            let (data, ops) = (self.read_data(p)?, self.read_ops(p)?);
            self.filed -= 1;
            let p = self.pieces.last_mut().expect("seen");
            self.end = p.at;
            (p.data, p.ops, p.trees) = (data, ops, vec![]);
        }
        let p = self.pieces.last_mut().expect("seen");
        p.n = n - p.first;
        p.ops.truncate(p.n);
        p.data.truncate(p.ops.last().map_or(0, |o| o.1 as usize));
        Ok(())
    }

    /// The trees in which rows were changed, from the `since`-th change on
    pub fn trees(&self, since: usize) -> PgResult<BTreeSet<TreeId>> {
        let mut out = BTreeSet::new();
        let from = self.pieces.partition_point(|p| p.first + p.n <= since);
        for (i, p) in self.pieces.iter().enumerate().skip(from) {
            let skip = since.saturating_sub(p.first);
            match i < self.filed {
                true if skip == 0 => out.extend(p.trees.iter().copied()),
                true => out.extend(self.read_ops(p)?[skip..].iter().filter_map(|o| o.0)),
                false => out.extend(p.ops[skip..].iter().filter_map(|o| o.0)),
            }
        }
        Ok(out)
    }
}

/// Records and bytes written since the server started (pg_stat_wal)
pub static WRITTEN: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

fn note(bytes: usize) {
    WRITTEN[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    WRITTEN[1].fetch_add(bytes as u64, std::sync::atomic::Ordering::Relaxed);
}

pub fn encode(rec: &WalRecord) -> Vec<u8> {
    let mut p = Vec::new();
    match rec {
        WalRecord::Commit { oxid, csn, ops } => {
            p.push(R_COMMIT);
            codec::put_u64(&mut p, *oxid);
            codec::put_u64(&mut p, *csn);
            codec::put_u32(&mut p, ops.len() as u32);
            ops.iter().for_each(|op| encode_op(&mut p, op));
        }
        WalRecord::Part { oxid, ops } => {
            p.push(R_PART);
            codec::put_u64(&mut p, *oxid);
            codec::put_u32(&mut p, ops.len() as u32);
            ops.iter().for_each(|op| encode_op(&mut p, op));
        }
        WalRecord::Seq { tree, col, value } => {
            p.push(R_SEQ);
            codec::put_u32(&mut p, *tree);
            codec::put_u16(&mut p, *col);
            codec::put_u64(&mut p, *value as u64);
        }
        WalRecord::Oid { next } => {
            p.push(R_OID);
            codec::put_u32(&mut p, *next);
        }
        WalRecord::SeqSet { tree, col, last, log_cnt, called } => {
            p.push(R_SEQSET);
            codec::put_u32(&mut p, *tree);
            codec::put_u16(&mut p, *col);
            codec::put_u64(&mut p, *last as u64);
            codec::put_u64(&mut p, *log_cnt as u64);
            p.push(*called as u8);
        }
    }
    let mut out = Vec::with_capacity(p.len() + 8);
    codec::put_u32(&mut out, p.len() as u32);
    codec::put_u32(&mut out, codec::crc32c(&p));
    out.extend_from_slice(&p);
    out
}

fn decode_payload(p: &[u8]) -> Option<WalRecord> {
    let mut r = Reader::new(p);
    let rec = match r.u8()? {
        kind @ (R_COMMIT | R_PART) => {
            let oxid = r.u64()?;
            let csn = if kind == R_COMMIT { r.u64()? } else { 0 };
            let n = r.u32()? as usize;
            let mut ops = Vec::with_capacity(n.min(1 << 16));
            for _ in 0..n {
                ops.push(match r.u8()? {
                    OP_PUT => WalOp::Put { tree: r.u32()?, key: codec::decode_row(&mut r)?, row: codec::decode_row(&mut r)? },
                    OP_DELETE => WalOp::Delete { tree: r.u32()?, key: codec::decode_row(&mut r)? },
                    OP_CREATE => WalOp::CreateTree { tree: r.u32()? },
                    OP_DROP => WalOp::DropTree { tree: r.u32()? },
                    _ => return None,
                });
            }
            if kind == R_COMMIT { WalRecord::Commit { oxid, csn, ops } } else { WalRecord::Part { oxid, ops } }
        }
        R_SEQ => WalRecord::Seq { tree: r.u32()?, col: r.u16()?, value: r.u64()? as i64 },
        R_OID => WalRecord::Oid { next: r.u32()? },
        R_SEQSET => WalRecord::SeqSet { tree: r.u32()?, col: r.u16()?, last: r.u64()? as i64, log_cnt: r.u64()? as i64, called: r.u8()? != 0 },
        _ => return None,
    };
    if !r.done() {
        return None;
    }
    Some(rec)
}

/// Goes through the records of a file
pub struct WalReader {
    file: Option<BufReader<File>>,
    /// where the next record starts, and the file ends
    pos: u64,
    size: u64,
}

impl WalReader {
    pub fn open(path: &Path) -> PgResult<WalReader> {
        match File::open(path) {
            Ok(f) => {
                let size = f.metadata().map_err(io_err)?.len();
                Ok(WalReader { file: Some(BufReader::with_capacity(1 << 20, f)), pos: 0, size })
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WalReader { file: None, pos: 0, size: 0 }),
            Err(e) => Err(io_err(e)),
        }
    }

    /// The next record as it is. None: there is no whole one any more
    fn payload(&mut self) -> PgResult<Option<Vec<u8>>> {
        let Some(f) = self.file.as_mut().filter(|_| self.pos + 8 <= self.size) else { return Ok(None) };
        let mut head = [0; 8];
        f.read_exact(&mut head).map_err(io_err)?;
        let [len, crc] = [0, 4].map(|i| u32::from_le_bytes(head[i..i + 4].try_into().expect("4 bytes")));
        // (none is empty: this is what WalWriter::prepare() has written)
        if len == 0 || self.pos + 8 + len as u64 > self.size {
            return Ok(None);
        }
        let mut p = vec![0; len as usize];
        f.read_exact(&mut p).map_err(io_err)?;
        if codec::crc32c(&p) != crc {
            return Ok(None);
        }
        self.pos += 8 + len as u64;
        Ok(Some(p))
    }
}

/// Where the valid records of a file end, without parts whose commit is not
/// there
pub fn valid_end(path: &Path) -> PgResult<u64> {
    let (mut r, mut end) = (WalReader::open(path)?, 0);
    while let Some(p) = r.payload()? {
        if p.first() != Some(&R_PART) {
            end = r.pos;
        }
    }
    Ok(end)
}

/// Is there something after the end that is more than what was written ahead?
pub fn torn(path: &Path, end: u64) -> PgResult<bool> {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_err(e)),
    };
    f.seek(SeekFrom::Start(end)).map_err(io_err)?;
    let mut b = vec![0; 1 << 16];
    loop {
        match f.read(&mut b).map_err(io_err)? {
            0 => return Ok(false),
            n if b[..n].iter().any(|x| *x != 0) => return Ok(true),
            _ => {}
        }
    }
}

/// Read the records up to valid_end(), one after the other
pub fn replay(path: &Path, end: u64, f: &mut dyn FnMut(WalRecord) -> PgResult<()>) -> PgResult<()> {
    let mut r = WalReader::open(path)?;
    while r.pos < end {
        let at = r.pos;
        let rec = r.payload()?.and_then(|p| decode_payload(&p));
        f(rec.ok_or_else(|| PgError::new("XX001", format!("invalid record at {at} in {}", path.display())))?)?;
    }
    Ok(())
}

#[cfg(test)]
pub fn read_all(path: &Path) -> PgResult<(Vec<WalRecord>, u64)> {
    let (end, mut all) = (valid_end(path)?, vec![]);
    replay(path, end, &mut |r| {
        all.push(r);
        Ok(())
    })?;
    Ok((all, end))
}

fn io_err(e: std::io::Error) -> PgError {
    PgError::new("58030", format!("could not write to WAL: {e}"))
}

pub struct WalWriter {
    file: Arc<File>,
    pending: Vec<u8>,
    pub size: u64,
    /// where the file begins in the log as a whole (a checkpoint begins a
    /// new file)
    start: u64,
    /// how long the file is: zeros follow the last record
    ready: u64,
    /// fsync on commit (synchronous_commit = on)
    pub sync: bool,
}

/// So much of the file is written ahead (XLogFileInit())
const AHEAD: u64 = 256 << 10;

/// XLogFlush(): how far the log is on disk. Commits that come while one
/// waits for the disk wait for the next time together, and one of them does
/// it for all (group commit)
#[derive(Default)]
pub struct Synced {
    state: Mutex<SyncState>,
    cv: Condvar,
}

#[derive(Default)]
struct SyncState {
    /// what has been written to a file
    written: u64,
    done: u64,
    busy: bool,
    /// nobody knows what is on disk after a failure: it stays one until the
    /// next checkpoint, which begins a new file
    failed: Option<PgError>,
}

impl Synced {
    fn lock(&self) -> MutexGuard<'_, SyncState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Wait until the log is on disk up to `to`; returns how far it is
    pub fn wait(&self, file: &File, to: u64) -> PgResult<u64> {
        let mut s = self.lock();
        loop {
            if s.done >= to {
                return Ok(s.done);
            }
            if let Some(e) = &s.failed {
                return Err(e.clone());
            }
            if s.busy {
                s = self.cv.wait(s).unwrap_or_else(|p| p.into_inner());
                continue;
            }
            s.busy = true;
            let written = s.written;
            drop(s);
            let r = file.sync_data();
            s = self.lock();
            s.busy = false;
            match r {
                Ok(()) => s.done = s.done.max(written),
                Err(e) => s.failed = Some(io_err(e)),
            }
            self.cv.notify_all();
        }
    }

    /// How far it is written, if not all of that is on disk
    pub fn behind(&self) -> Option<u64> {
        let s = self.lock();
        (s.done < s.written).then_some(s.written)
    }

    pub fn has_failed(&self) -> bool {
        self.lock().failed.is_some()
    }

    /// The log before `at` is on disk, or not needed any more: there is a
    /// checkpoint. A new file begins
    pub fn begin(&self, at: u64) {
        let mut s = self.lock();
        (s.written, s.done, s.failed) = (at, at, None);
        self.cv.notify_all();
    }
}

impl WalWriter {
    /// Open for appending; anything after `valid_end` (a torn tail) is cut off.
    pub fn open(path: &Path, valid_end: u64, start: u64) -> PgResult<WalWriter> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(io_err)?;
        file.set_len(valid_end).map_err(io_err)?;
        file.seek(SeekFrom::Start(valid_end)).map_err(io_err)?;
        Ok(WalWriter { file: Arc::new(file), pending: Vec::new(), size: valid_end, start, ready: valid_end, sync: true })
    }

    /// It goes on where another file of the log ends
    pub fn begin_at(&mut self, start: u64) {
        self.start = start;
    }

    /// The end of the log (GetXLogInsertRecPtr())
    pub fn end(&self) -> u64 {
        self.start + self.size
    }

    pub fn file(&self) -> Arc<File> {
        self.file.clone()
    }

    /// A commit has been written: Synced::wait() is about it
    pub fn written(&self, s: &Synced) {
        s.lock().written = self.end();
    }

    /// The next `n` bytes are about to be written at `at`. To sync a file that
    /// has become longer takes the file system a commit of its own, so that
    /// it becomes longer by a large piece at a time. (A large record is not
    /// written twice for that)
    fn prepare(&mut self, at: u64, n: usize) -> std::io::Result<()> {
        let end = at + n as u64;
        if self.sync && end > self.ready && n as u64 <= AHEAD / 8 {
            static ZEROS: [u8; AHEAD as usize] = [0; AHEAD as usize];
            let mut f = &*self.file;
            // (without space for that, there may still be some for the record)
            if f.seek(SeekFrom::Start(self.ready)).and_then(|_| f.write_all(&ZEROS)).is_ok() {
                self.ready += AHEAD;
            }
            f.seek(SeekFrom::Start(at))?;
        }
        self.ready = self.ready.max(end);
        Ok(())
    }

    /// Buffer a record (written out with the next flush).
    pub fn append(&mut self, rec: &WalRecord) {
        let b = encode(rec);
        note(b.len());
        self.size += b.len() as u64;
        self.pending.extend_from_slice(&b);
    }

    /// A commit record, and its parts before it, written at once, but not
    /// synced; if that fails, nothing of it is left
    pub fn commit(&mut self, oxid: Oxid, csn: u64, ops: &OpLog) -> PgResult<()> {
        self.flush(false)?;
        let before = self.size;
        self.commit_in(oxid, csn, ops, RECORD).inspect_err(|_| {
            (self.size, self.ready) = (before, before);
            let _ = self.file.set_len(before);
            let _ = (&*self.file).seek(SeekFrom::Start(before));
        })
    }

    fn commit_in(&mut self, oxid: Oxid, csn: u64, ops: &OpLog, most: usize) -> PgResult<()> {
        let size = |i: usize| if i < ops.filed { ops.pieces[i].size as usize } else { ops.pieces[i].data.len() };
        let mut from = 0;
        loop {
            // (a single piece can be larger: a row is)
            let (mut to, mut len) = (from, 0);
            while to < ops.pieces.len() && (to == from || len + size(to) <= most) {
                len += size(to);
                to += 1;
            }
            let last = to == ops.pieces.len();
            let mut p = vec![0; 8];
            p.push(if last { R_COMMIT } else { R_PART });
            codec::put_u64(&mut p, oxid);
            if last {
                codec::put_u64(&mut p, csn);
            }
            codec::put_u32(&mut p, ops.pieces[from..to].iter().map(|x| x.n as u32).sum());
            let len = p.len() - 8 + len;
            let n = u32::try_from(len).map_err(|_| PgError::new("54000", "a change is too large for a log record"))?;
            let data = (from..to).map(|i| Ok(if i < ops.filed { Cow::Owned(ops.read_data(&ops.pieces[i])?) } else { Cow::Borrowed(&ops.pieces[i].data[..]) })).collect::<PgResult<Vec<Cow<[u8]>>>>()?;
            let crc = !data.iter().fold(codec::crc32c_more(!0, &p[8..]), |crc, x| codec::crc32c_more(crc, x));
            p[..4].copy_from_slice(&n.to_le_bytes());
            p[4..8].copy_from_slice(&crc.to_le_bytes());
            self.prepare(self.size, len + 8).map_err(io_err)?;
            // (one write for a small one)
            match &data[..] {
                [x] => {
                    p.extend_from_slice(x);
                    (&*self.file).write_all(&p)
                }
                many => std::iter::once(&p[..]).chain(many.iter().map(|x| &x[..])).try_for_each(|x| (&*self.file).write_all(x)),
            }
            .map_err(io_err)?;
            note(len + 8);
            self.size += len as u64 + 8;
            if last {
                return Ok(());
            }
            from = to;
        }
    }

    /// Write buffered records; with `durable` also fdatasync.
    pub fn flush(&mut self, durable: bool) -> PgResult<()> {
        if !self.pending.is_empty() {
            self.prepare(self.size - self.pending.len() as u64, self.pending.len()).map_err(io_err)?;
            (&*self.file).write_all(&self.pending).map_err(io_err)?;
            self.pending.clear();
        }
        if durable && self.sync {
            self.file.sync_data().map_err(io_err)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Datum;

    /// what a transaction logs piece by piece is the same record
    #[test]
    fn commit_in_pieces() {
        let path = std::env::temp_dir().join(format!("re-wal-pieces-{}", std::process::id()));
        let mut w = WalWriter::open(&path, 0, 0).unwrap();
        let mut all = vec![];
        for n in [1, 3, 5000] {
            let mut log = OpLog::default();
            let ops: Vec<WalOp> = (0..n).map(|i| WalOp::Put { tree: 7, key: vec![Datum::Int4(i)], row: vec![Datum::Int4(i), Datum::Text("x".repeat(i as usize % 100))] }).chain([WalOp::DropTree { tree: 9 }]).collect();
            for op in &ops {
                if let WalOp::Put { tree, key, row } = op { log.put(*tree, key, row) } else { log.push(op.clone()) }
            }
            for i in 0..n * 2 {
                log.put(8, &vec![Datum::Int4(i)], &vec![Datum::Null]);
            }
            log.truncate(ops.len()).unwrap();
            assert_eq!(log.trees(0).unwrap(), BTreeSet::from([7]));
            w.commit(n as u64, 5, &log).unwrap();
            all.push(WalRecord::Commit { oxid: n as u64, csn: 5, ops });
            w.append(&WalRecord::Oid { next: 1 });
            all.push(WalRecord::Oid { next: 1 });
        }
        w.flush(false).unwrap();
        assert_eq!(read_all(&path).unwrap(), (all, w.size));
        std::fs::remove_file(&path).unwrap();
    }

    /// the same operations, whether they were in a file meanwhile or not,
    /// and whatever was taken back
    #[test]
    fn spilled_operations() {
        let path = std::env::temp_dir().join(format!("re-wal-spilled-{}", std::process::id()));
        let op = |i: usize| match i % 9 {
            0 => WalOp::Delete { tree: 5, key: vec![Datum::Int4(i as i32)] },
            1 if i % 1000 == 1 => WalOp::CreateTree { tree: i as u32 },
            _ => WalOp::Put { tree: 6 + (i / 40000) as u32, key: vec![Datum::Int4(i as i32)], row: vec![Datum::Text("r".repeat(i % 90))] },
        };
        let (mut log, mut all) = (OpLog::default(), vec![]);
        for (to, back) in [(50000, 49999), (90000, 60001), (60001, 30000), (70000, 0), (100000, 99990), (120000, 120000)] {
            for i in all.len()..to {
                log.push(op(i));
                all.push(op(i));
                log.spill_to(PIECE * 4).unwrap();
            }
            assert!(log.filed > 10 || to < 70000);
            for since in [0, 1, 777, all.len() / 2, all.len() - 1, all.len()] {
                let want: BTreeSet<TreeId> = all[since..].iter().filter_map(|o| if let WalOp::Put { tree, .. } | WalOp::Delete { tree, .. } = o { Some(*tree) } else { None }).collect();
                assert_eq!(log.trees(since).unwrap(), want);
            }
            log.truncate(back).unwrap();
            all.truncate(back);
            assert_eq!(log.len(), back);
        }
        let mut w = WalWriter::open(&path, 0, 0).unwrap();
        w.append(&WalRecord::Oid { next: 3 });
        w.flush(false).unwrap();
        w.commit_in(8, 9, &log, 1 << 20).unwrap();
        let (recs, end) = read_all(&path).unwrap();
        assert_eq!(end, w.size);
        assert!(recs.len() > 4 && matches!(recs.last(), Some(WalRecord::Commit { oxid: 8, csn: 9, .. })));
        let back: Vec<WalOp> = recs.into_iter().flat_map(|r| if let WalRecord::Commit { ops, .. } | WalRecord::Part { ops, .. } = r { ops } else { vec![] }).collect();
        assert!(back == all);
        // parts without the commit are nothing
        OpenOptions::new().write(true).open(&path).unwrap().set_len(end - 1).unwrap();
        assert_eq!(read_all(&path).unwrap().0, vec![WalRecord::Oid { next: 3 }]);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn write_read_and_torn_tail() {
        let dir = std::env::temp_dir().join(format!("re-wal-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("1.wal");
        let _ = std::fs::remove_file(&path);
        let recs = vec![
            WalRecord::Oid { next: 16390 },
            WalRecord::Commit {
                oxid: 5,
                csn: 9,
                ops: vec![
                    WalOp::CreateTree { tree: 16384 },
                    WalOp::Put { tree: 16384, key: vec![Datum::Int4(1)], row: vec![Datum::Int4(1), Datum::Text("a".into())] },
                    WalOp::Delete { tree: 16384, key: vec![Datum::Int4(2)] },
                ],
            },
            WalRecord::Seq { tree: 16384, col: 0, value: 3 },
        ];
        let mut w = WalWriter::open(&path, 0, 0).unwrap();
        for r in &recs {
            w.append(r);
        }
        w.flush(true).unwrap();
        // (zeros follow)
        assert!(std::fs::metadata(&path).unwrap().len() >= w.size + AHEAD / 2);
        assert_eq!(read_all(&path).unwrap(), (recs.clone(), w.size));
        // simulate a torn write: half a record at the end, before the zeros
        // and without them
        let partial = encode(&recs[1]);
        for cut in [false, true] {
            let mut f = OpenOptions::new().write(true).open(&path).unwrap();
            if cut {
                f.set_len(w.size).unwrap();
            }
            f.seek(SeekFrom::Start(w.size)).unwrap();
            f.write_all(&partial[..partial.len() / 2]).unwrap();
            assert_eq!(read_all(&path).unwrap(), (recs.clone(), w.size));
        }
        // it goes on after the last whole record, across the end of what is
        // ready, and after a large one that is not written ahead
        let mut w = WalWriter::open(&path, w.size, 0).unwrap();
        let mut all = recs.clone();
        for i in 0..4000 {
            let text = "y".repeat(if i % 1500 == 1499 { AHEAD as usize * 2 } else { 200 });
            let rec = WalRecord::Commit { oxid: i, csn: i, ops: vec![WalOp::Put { tree: 1, key: vec![Datum::Int8(i as i64)], row: vec![Datum::Text(text)] }] };
            w.append(&rec);
            w.flush(false).unwrap();
            all.push(rec);
        }
        let (back, end) = read_all(&path).unwrap();
        assert!(back == all);
        assert_eq!(end, w.size);
        assert!(std::fs::metadata(&path).unwrap().len() <= end + AHEAD);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
