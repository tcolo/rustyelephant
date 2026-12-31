//! Large values, after the design of OrioleDB's TOAST.
//!
//! A row that is larger than a quarter of a page has its largest values
//! compressed. If that is not enough, they go to the TOAST tree of the
//! table, in chunks. The keys there are
//!
//!   primary key | column | version | number of the chunk
//!
//! and the row keeps where they are ([`Stored`]). The chunks are written and
//! deleted through the undo log and the WAL as rows are, before their row,
//! so they roll back with it and are recovered with it. Chunks never change:
//! an update of the value writes a new version and deletes the old one,
//! whose chunks stay in their pages for as long as a snapshot can see the
//! old row. So a row that is seen has its chunks, without a look at who may
//! see those. An update that leaves a large value as it is leaves its chunks
//! alone.
//!
//! Nothing of this is seen outside of the storage: what reads rows puts the
//! values back.
//!
//! Which values are compressed or moved is decided as in PostgreSQL's
//! src/backend/access/heap/heaptoast.c.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//! Portions Copyright (c) 2021-2026, Oriole DB Inc.
//! Portions Copyright (c) 2025-2026, Supabase Inc.

use super::btree::{LeafTuple, MAX_TUPLE, TreeId, Walk};
use super::codec::{self, Key, KeyRange};
use super::{Inner, Row, Storage, Txn, WriteMode, pglz};
use crate::error::{PgError, PgResult};
use crate::types::Datum;
use std::path::PathBuf;
use std::sync::Arc;

/// The bit that makes the id of a table's tree that of its TOAST tree. That
/// tree is made with the first value that needs it, and is dropped with the
/// table
pub const TOAST: TreeId = 1 << 31;
/// TOAST_TUPLE_TARGET: rows up to this size stay as they are
const TARGET: usize = 2032;
/// Four of them, with a short key, fill a page
const CHUNK: usize = 1980;
/// Smaller values are not worth it
const LEAST: usize = 32;

/// A value that is not in its row as it is
#[derive(Debug, Clone, PartialEq)]
pub struct Stored {
    /// the length of what encode_datum() made of it
    pub raw: u32,
    /// it is compressed
    pub pglz: bool,
    pub at: Place,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Place {
    Row(Vec<u8>),
    Chunks { version: u32, size: u32 },
}

/// How a table wants its large values stored
#[derive(Debug, Clone, PartialEq)]
pub struct Rules {
    /// attstorage of each column
    pub storage: Vec<char>,
    /// toast_tuple_target
    pub target: Option<usize>,
}

/// The largest row in PostgreSQL (MaxHeapTupleSize)
const PLAIN_MAX: usize = 8160;

fn missing(tree: TreeId) -> PgError {
    PgError::new("XX001", format!("a large value of the table with the oid {tree} is damaged"))
}

fn is_stored(d: &Datum) -> bool {
    matches!(d, Datum::Stored(_))
}

/// The chunks of a column's value: of all its versions, or of one
fn prefix(key: &[Datum], col: usize, version: Option<u32>) -> Key {
    let mut k = Vec::with_capacity(key.len() + 3);
    k.extend_from_slice(key);
    k.push(Datum::Int2(col as i16));
    k.extend(version.map(|v| Datum::Int4(v as i32)));
    k
}

fn range(p: Key) -> KeyRange {
    KeyRange { lo: Some((p.clone(), true)), hi: Some((p, true)), ..Default::default() }
}

/// How much memory the large values of a row take when they are put back
pub fn weight(row: &Row, keep: Option<&[bool]>) -> usize {
    row.iter().enumerate().map(|(i, d)| if let Datum::Stored(s) = d && keep.is_none_or(|k| k.get(i) != Some(&false)) { s.raw as usize } else { 0 }).sum()
}

/// A row without the large values that are not read
pub fn without(row: &Row, keep: Option<&[bool]>) -> Row {
    let mut r = row.clone();
    if let Some(k) = keep {
        r.iter_mut().enumerate().filter(|(i, d)| is_stored(d) && k.get(*i) == Some(&false)).for_each(|(_, d)| *d = Datum::Null);
    }
    r
}

/// The encoded value
fn raw(bt: &mut dyn Walk, tree: TreeId, key: &[Datum], col: usize, s: &Stored) -> PgResult<Vec<u8>> {
    let read;
    let bytes = match &s.at {
        Place::Row(b) => b,
        Place::Chunks { version, size } => {
            if !bt.here().has_tree(tree | TOAST) {
                return Err(missing(tree));
            }
            let mut b = Vec::with_capacity(*size as usize);
            let mut next = 0;
            bt.for_each_range(tree | TOAST, &range(prefix(key, col, Some(*version))), &mut |t| {
                if let (Some(Datum::Int4(n)), Some(Datum::Bytea(d))) = (t.key.last(), t.row.first())
                    && *n == next
                {
                    next += 1;
                    b.extend_from_slice(d);
                }
            })?;
            if b.len() != *size as usize {
                return Err(missing(tree));
            }
            read = b;
            &read
        }
    };
    if !s.pglz {
        return Ok(bytes.clone());
    }
    pglz::decompress(bytes, s.raw as usize).ok_or_else(|| missing(tree))
}

/// Put the large values of a row back (of the columns `cols`, if given)
pub(super) fn whole(bt: &mut dyn Walk, tree: TreeId, key: &[Datum], row: &mut Row, cols: Option<&[usize]>) -> PgResult<()> {
    for i in 0..row.len() {
        if let Datum::Stored(s) = &row[i]
            && cols.is_none_or(|c| c.contains(&i))
        {
            let s = s.clone();
            let raw = raw(bt, tree, key, i, &s)?;
            row[i] = codec::decode_datum(&mut codec::Reader::new(&raw)).ok_or_else(|| missing(tree))?;
        }
    }
    Ok(())
}

pub(super) fn whole_rows<'r>(bt: &mut dyn Walk, tree: TreeId, rows: impl Iterator<Item = (&'r Key, &'r mut Row)>) -> PgResult<()> {
    for (k, r) in rows {
        if r.iter().any(is_stored) {
            whole(bt, tree, k, r, None)?;
        }
    }
    Ok(())
}

impl Inner {
    pub(super) fn whole(&mut self, tree: TreeId, key: &[Datum], row: &mut Row, cols: Option<&[usize]>) -> PgResult<()> {
        whole(&mut self.bt, tree, key, row, cols)
    }

    /// Remove a tree and its TOAST tree from memory; their files
    pub(super) fn drop_trees(&mut self, tree: TreeId) -> Vec<(TreeId, PathBuf)> {
        [tree, tree | TOAST].into_iter().filter_map(|t| Some((t, self.bt.drop_tree(t)?))).collect()
    }
}

impl Storage {
    /// heap_toast_insert_or_update(): make a row fit that is about to be
    /// written; `old` is the one it replaces
    pub(super) fn toast(&self, g: &mut Inner, txn: &Txn, tree: TreeId, key: &Key, row: &mut Row, old: Option<&Row>, rules: &Option<Rules>) -> PgResult<()> {
        // what has not changed stays where it is
        if let Some(old) = old {
            for (i, o) in old.iter().enumerate() {
                if let Datum::Stored(s) = o
                    && let Some(d) = row.get_mut(i)
                    && !d.is_null()
                {
                    let mut new = Vec::new();
                    codec::encode_datum(&mut new, d);
                    if new.len() == s.raw as usize && raw(&mut g.bt, tree, key, i, s)? == new {
                        *d = o.clone();
                    }
                }
            }
        }
        let size = |d: &Datum| codec::encoded_len(std::slice::from_ref(d)) - 2;
        let mut total = codec::encoded_len(key) + codec::encoded_len(row);
        let target = rules.as_ref().and_then(|r| r.target).unwrap_or(TARGET);
        if total > target {
            let how = |i: usize| rules.as_ref().and_then(|r| r.storage.get(i).copied()).unwrap_or('x');
            let mut sizes: Vec<usize> = row.iter().map(size).collect();
            let mut tried = vec![false; row.len()];
            let largest = |sizes: &[usize], ok: &dyn Fn(usize) -> bool| (0..sizes.len()).filter(|&i| sizes[i] > LEAST && ok(i)).max_by_key(|&i| (sizes[i], std::cmp::Reverse(i)));
            let inside = |d: &Datum| !matches!(d, Datum::Stored(s) if matches!(s.at, Place::Chunks { .. }));
            // EXTENDED and EXTERNAL: compress them, the largest first; what
            // is still larger than the whole row may be goes out at once.
            // Then move the largest out. MAIN is only compressed, as long as
            // the row fits then
            for (kinds, most) in [("xe", target), ("m", MAX_TUPLE - 16)] {
                let first = kinds == "xe";
                let goal = target;
                while total > goal {
                    let Some(i) = largest(&sizes, &|i| !tried[i] && !is_stored(&row[i]) && kinds.contains(how(i))) else { break };
                    tried[i] = true;
                    let mut raw = Vec::with_capacity(sizes[i]);
                    codec::encode_datum(&mut raw, &row[i]);
                    let small = if how(i) == 'e' { None } else { pglz::compress(&raw) };
                    if small.is_none() && (raw.len() <= target || !first) {
                        continue;
                    }
                    let s = Stored { raw: raw.len() as u32, pglz: small.is_some(), at: Place::Row(small.unwrap_or(raw)) };
                    row[i] = Datum::Stored(Arc::new(s));
                    if first && size(&row[i]) > target {
                        self.move_out(g, txn, tree, key, i, &mut row[i])?;
                    }
                    let now = size(&row[i]);
                    total = total + now - sizes[i];
                    sizes[i] = now;
                }
                while total > most {
                    let Some(i) = largest(&sizes, &|i| inside(&row[i]) && kinds.contains(how(i))) else { break };
                    self.move_out(g, txn, tree, key, i, &mut row[i])?;
                    let now = size(&row[i]);
                    total = total + now - sizes[i];
                    if now == sizes[i] {
                        break;
                    }
                    sizes[i] = now;
                }
            }
            // PLAIN stays in the row in PostgreSQL, where that can fill a
            // page; here it can only fill half of one
            if total > PLAIN_MAX {
                return Err(PgError::new("54000", format!("row is too big: size {total}, maximum size {PLAIN_MAX}")));
            }
            while total > MAX_TUPLE - 16 {
                let Some(i) = largest(&sizes, &|i| inside(&row[i])) else { break };
                self.move_out(g, txn, tree, key, i, &mut row[i])?;
                let now = size(&row[i]);
                total = total + now - sizes[i];
                if now == sizes[i] {
                    break;
                }
                sizes[i] = now;
            }
        }
        if let Some(old) = old {
            for (i, o) in old.iter().enumerate() {
                if row.get(i) != Some(o) {
                    self.delete_chunks(g, txn, tree, key, i, o)?;
                }
            }
        }
        Ok(())
    }

    /// Write a value to the TOAST tree
    fn move_out(&self, g: &mut Inner, txn: &Txn, tree: TreeId, key: &Key, col: usize, d: &mut Datum) -> PgResult<()> {
        let (raw, pglz, bytes) = match &*d {
            Datum::Stored(s) if let Place::Row(b) = &s.at => (s.raw, s.pglz, b.clone()),
            _ => {
                let mut b = Vec::new();
                codec::encode_datum(&mut b, d);
                (b.len() as u32, false, b)
            }
        };
        let toast = tree | TOAST;
        let long = codec::encoded_len(key);
        let chunk = CHUNK.min(MAX_TUPLE.saturating_sub(long + 32));
        if chunk < 100 {
            // (the key alone does not leave room for anything)
            return Ok(());
        }
        // Other transactions may have made the tree, or be about to use it:
        // it stays if this one is rolled back
        if !g.bt.has_tree(toast) {
            g.bt.create_tree(toast)?;
        }
        // the version after those that are still there
        let mut version = 0;
        g.bt.for_each_back(toast, &range(prefix(key, col, None)), false, &mut |t| {
            if let Some(Datum::Int4(v)) = t.key.get(key.len() + 1) {
                version = *v as u32 + 1;
            }
            false
        })?;
        for (n, c) in bytes.chunks(chunk).enumerate() {
            let mut k = prefix(key, col, Some(version));
            k.push(Datum::Int4(n as i32));
            self.write_in(g, txn, toast, k, WriteMode::Insert, Some(vec![Datum::Bytea(Arc::new(c.to_vec()))]), None)?;
        }
        *d = Datum::Stored(Arc::new(Stored { raw, pglz, at: Place::Chunks { version, size: bytes.len() as u32 } }));
        Ok(())
    }

    /// Delete a value's chunks, if it has some
    pub(super) fn delete_chunks(&self, g: &mut Inner, txn: &Txn, tree: TreeId, key: &Key, col: usize, d: &Datum) -> PgResult<()> {
        let Datum::Stored(s) = d else { return Ok(()) };
        let Place::Chunks { version, .. } = s.at else { return Ok(()) };
        let mut keys = vec![];
        g.bt.for_each_range(tree | TOAST, &range(prefix(key, col, Some(version))), &mut |t: &LeafTuple| keys.push(t.key.clone()))?;
        for k in keys {
            self.write_in(g, txn, tree | TOAST, k, WriteMode::Delete, None, None)?;
        }
        Ok(())
    }
}
