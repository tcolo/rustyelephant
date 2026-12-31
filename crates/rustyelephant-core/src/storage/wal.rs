//! Row-level write-ahead log (OrioleDB include/recovery/wal.h, simplified).
//!
//! Records are framed as [len u32][crc32c u32][payload]. A transaction's
//! row changes are written as one group together with its commit record
//! and synced before the commit is acknowledged, so the log only ever
//! contains committed work, in commit (CSN) order. A torn tail fails the
//! CRC check and is ignored during recovery.
//!
//! Portions Copyright (c) 2021-2026, Oriole DB Inc.
//! Portions Copyright (c) 2025-2026, Supabase Inc.

use super::btree::{Oxid, TreeId};
use super::codec::{self, Key, Reader};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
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

/// What a transaction has done so far, as its commit record will have it
#[derive(Debug, Default)]
pub struct OpLog {
    /// the tree of each, if it changed a row, and where it ends: in which
    /// piece, and there
    ops: Vec<(Option<TreeId>, u32, u32)>,
    pieces: Vec<Vec<u8>>,
}

const PIECE: usize = 1 << 16;

impl OpLog {
    fn add(&mut self, tree: Option<TreeId>, f: impl FnOnce(&mut Vec<u8>)) {
        // (a large piece grows no more: that would copy it)
        if self.pieces.last().is_none_or(|p| p.len() > PIECE / 4 * 3) {
            self.pieces.push(Vec::with_capacity(if self.pieces.is_empty() { 0 } else { PIECE }));
        }
        let p = self.pieces.last_mut().expect("just made");
        f(p);
        let end = p.len() as u32;
        self.ops.push((tree, self.pieces.len() as u32 - 1, end));
    }

    pub fn put(&mut self, tree: TreeId, key: &Key, row: &Row) {
        self.add(Some(tree), |p| encode_put(p, tree, key, row));
    }

    pub fn push(&mut self, op: WalOp) {
        let tree = if let WalOp::Put { tree, .. } | WalOp::Delete { tree, .. } = &op { Some(*tree) } else { None };
        self.add(tree, |p| encode_op(p, &op));
    }

    pub fn len(&self) -> usize {
        self.ops.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }

    pub fn truncate(&mut self, n: usize) {
        self.ops.truncate(n);
        match self.ops.last() {
            Some(&(_, piece, end)) => {
                self.pieces.truncate(piece as usize + 1);
                self.pieces[piece as usize].truncate(end as usize);
            }
            None => self.pieces.clear(),
        }
    }

    /// The trees in which rows were changed, from the `since`-th change on
    pub fn trees(&self, since: usize) -> impl Iterator<Item = TreeId> {
        self.ops[since..].iter().filter_map(|o| o.0)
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
        R_COMMIT => {
            let oxid = r.u64()?;
            let csn = r.u64()?;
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
            WalRecord::Commit { oxid, csn, ops }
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

/// Read every valid record; returns them with the end offset of the last one.
pub fn read_all(path: &Path) -> PgResult<(Vec<WalRecord>, u64)> {
    let mut data = Vec::new();
    match File::open(path) {
        Ok(mut f) => {
            f.read_to_end(&mut data).map_err(io_err)?;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], 0)),
        Err(e) => return Err(io_err(e)),
    }
    let mut recs = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= data.len() {
        let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
        let crc = u32::from_le_bytes(data[pos + 4..pos + 8].try_into().unwrap());
        if pos + 8 + len > data.len() {
            break;
        }
        let payload = &data[pos + 8..pos + 8 + len];
        if codec::crc32c(payload) != crc {
            break;
        }
        match decode_payload(payload) {
            Some(r) => recs.push(r),
            None => break,
        }
        pos += 8 + len;
    }
    Ok((recs, pos as u64))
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
    /// fsync on commit (synchronous_commit = on)
    pub sync: bool,
}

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

    /// The log before `at` is not needed any more: there is a checkpoint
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
        Ok(WalWriter { file: Arc::new(file), pending: Vec::new(), size: valid_end, start, sync: true })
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

    /// Buffer a record (written out with the next flush).
    pub fn append(&mut self, rec: &WalRecord) {
        let b = encode(rec);
        note(b.len());
        self.size += b.len() as u64;
        self.pending.extend_from_slice(&b);
    }

    /// A commit record, written at once, but not synced; if that fails,
    /// nothing of it is left
    pub fn commit(&mut self, oxid: Oxid, csn: u64, ops: &OpLog) -> PgResult<()> {
        self.flush(false)?;
        let mut p = vec![0; 8];
        p.push(R_COMMIT);
        codec::put_u64(&mut p, oxid);
        codec::put_u64(&mut p, csn);
        codec::put_u32(&mut p, ops.len() as u32);
        let len = p.len() - 8 + ops.pieces.iter().map(Vec::len).sum::<usize>();
        let n = u32::try_from(len).map_err(|_| PgError::new("54000", "the changes of the transaction are too large for one log record").with_detail("Up to 4 GB are possible."))?;
        let crc = !ops.pieces.iter().fold(codec::crc32c_more(!0, &p[8..]), |crc, x| codec::crc32c_more(crc, x));
        p[..4].copy_from_slice(&n.to_le_bytes());
        p[4..8].copy_from_slice(&crc.to_le_bytes());
        let mut write = || {
            // (one write for a small one)
            match &ops.pieces[..] {
                [x] => {
                    p.extend_from_slice(x);
                    (&*self.file).write_all(&p)
                }
                many => std::iter::once(&p).chain(many).try_for_each(|x| (&*self.file).write_all(x)),
            }
        };
        if let Err(e) = write() {
            let _ = self.file.set_len(self.size);
            let _ = (&*self.file).seek(SeekFrom::Start(self.size));
            return Err(io_err(e));
        }
        note(len + 8);
        self.size += len as u64 + 8;
        Ok(())
    }

    /// Write buffered records; with `durable` also fdatasync.
    pub fn flush(&mut self, durable: bool) -> PgResult<()> {
        if !self.pending.is_empty() {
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
            log.truncate(ops.len());
            assert_eq!(log.trees(0).count(), n as usize);
            w.commit(n as u64, 5, &log).unwrap();
            all.push(WalRecord::Commit { oxid: n as u64, csn: 5, ops });
            w.append(&WalRecord::Oid { next: 1 });
            all.push(WalRecord::Oid { next: 1 });
        }
        w.flush(false).unwrap();
        assert_eq!(read_all(&path).unwrap(), (all, w.size));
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
        // simulate a torn write: half a record at the end
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        let partial = encode(&recs[1]);
        f.write_all(&partial[..partial.len() / 2]).unwrap();
        let (back, end) = read_all(&path).unwrap();
        assert_eq!(back, recs);
        assert_eq!(end, w.size);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
