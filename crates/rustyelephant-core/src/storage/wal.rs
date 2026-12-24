//! Row-level write-ahead log (OrioleDB include/recovery/wal.h, simplified).
//!
//! Records are framed as [len u32][crc32c u32][payload]. A transaction's
//! row changes are written as one group together with its commit record
//! and synced before the commit is acknowledged, so the log only ever
//! contains committed work, in commit (CSN) order. A torn tail fails the
//! CRC check and is ignored during recovery.

use super::btree::{Oxid, TreeId};
use super::codec::{self, Key, Reader};
use crate::catalog::Row;
use crate::error::{PgError, PgResult};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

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
    /// rows went to a columnar file (see `cold`), those dead in it excepted
    Freeze { tree: TreeId, file: super::cold::FileInfo },
    /// a row of a file is in the tree again
    Thaw { tree: TreeId, no: u64, at: u64, key: Key, row: Row },
    /// all rows of a file are, and the file is not used any more
    Melt { tree: TreeId, no: u64 },
}

const R_COMMIT: u8 = 1;
const R_SEQ: u8 = 2;
const R_OID: u8 = 3;
const R_SEQSET: u8 = 4;
const R_FREEZE: u8 = 5;
const R_THAW: u8 = 6;
const R_MELT: u8 = 7;
const OP_PUT: u8 = 1;
const OP_DELETE: u8 = 2;
const OP_CREATE: u8 = 3;
const OP_DROP: u8 = 4;

pub fn encode(rec: &WalRecord) -> Vec<u8> {
    let mut p = Vec::new();
    match rec {
        WalRecord::Commit { oxid, csn, ops } => {
            p.push(R_COMMIT);
            codec::put_u64(&mut p, *oxid);
            codec::put_u64(&mut p, *csn);
            codec::put_u32(&mut p, ops.len() as u32);
            for op in ops {
                match op {
                    WalOp::Put { tree, key, row } => {
                        p.push(OP_PUT);
                        codec::put_u32(&mut p, *tree);
                        codec::encode_row(&mut p, key);
                        codec::encode_row(&mut p, row);
                    }
                    WalOp::Delete { tree, key } => {
                        p.push(OP_DELETE);
                        codec::put_u32(&mut p, *tree);
                        codec::encode_row(&mut p, key);
                    }
                    WalOp::CreateTree { tree } => {
                        p.push(OP_CREATE);
                        codec::put_u32(&mut p, *tree);
                    }
                    WalOp::DropTree { tree } => {
                        p.push(OP_DROP);
                        codec::put_u32(&mut p, *tree);
                    }
                }
            }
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
        WalRecord::Freeze { tree, file } => {
            p.push(R_FREEZE);
            codec::put_u32(&mut p, *tree);
            file.encode(&mut p);
        }
        WalRecord::Thaw { tree, no, at, key, row } => {
            p.push(R_THAW);
            codec::put_u32(&mut p, *tree);
            codec::put_u64(&mut p, *no);
            codec::put_u64(&mut p, *at);
            codec::encode_row(&mut p, key);
            codec::encode_row(&mut p, row);
        }
        WalRecord::Melt { tree, no } => {
            p.push(R_MELT);
            codec::put_u32(&mut p, *tree);
            codec::put_u64(&mut p, *no);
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
        R_FREEZE => WalRecord::Freeze { tree: r.u32()?, file: super::cold::FileInfo::decode(&mut r)? },
        R_THAW => WalRecord::Thaw { tree: r.u32()?, no: r.u64()?, at: r.u64()?, key: codec::decode_row(&mut r)?, row: codec::decode_row(&mut r)? },
        R_MELT => WalRecord::Melt { tree: r.u32()?, no: r.u64()? },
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
    file: File,
    pending: Vec<u8>,
    pub size: u64,
    /// fsync on commit (synchronous_commit = on)
    pub sync: bool,
}

impl WalWriter {
    /// Open for appending; anything after `valid_end` (a torn tail) is cut off.
    pub fn open(path: &Path, valid_end: u64) -> PgResult<WalWriter> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(io_err)?;
        file.set_len(valid_end).map_err(io_err)?;
        file.seek(SeekFrom::Start(valid_end)).map_err(io_err)?;
        Ok(WalWriter { file, pending: Vec::new(), size: valid_end, sync: true })
    }

    /// Buffer a record (written out with the next flush).
    pub fn append(&mut self, rec: &WalRecord) {
        let b = encode(rec);
        self.size += b.len() as u64;
        self.pending.extend_from_slice(&b);
    }

    /// Write buffered records; with `durable` also fdatasync.
    pub fn flush(&mut self, durable: bool) -> PgResult<()> {
        if !self.pending.is_empty() {
            self.file.write_all(&self.pending).map_err(io_err)?;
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
        let mut w = WalWriter::open(&path, 0).unwrap();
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
