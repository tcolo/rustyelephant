//! Large objects: ports of src/backend/libpq/be-fsstubs.c,
//! src/backend/storage/large_object/inv_api.c and
//! src/backend/catalog/pg_largeobject.c (PostgreSQL 19.0).
//!
//! Each large object is a row of one tree (its owner and its privileges) and
//! its pages of 2 kB are rows of another one. These two have the oids of
//! pg_largeobject_metadata and pg_largeobject, and a query reads them like a
//! table with a primary key. So they are no part of the catalog that is kept
//! in memory: there can be many of them.
//!
//! What a transaction has open is kept with what it has done, and is gone
//! with it.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::{self, Acl, AclMode, Kind, Rights, SELECT, UPDATE};
use crate::analyze::SessionInfo;
use crate::ast::RoleSpec;
use crate::catalog::{Catalog, Column, Row, Table, UniqueConstraint};
use crate::engine::ExecResult;
use crate::error::{PgError, PgResult, code};
use crate::exec::ExecCtx;
use crate::pg_err;
use crate::storage::{CATALOG_TREE, KeyRange, LARGE_OBJECTS, LARGE_PAGES, Storage, Txn, WAIT_SQLSTATE, Write, WriteMode};
use crate::types::{DataType, Datum};
use std::sync::{Arc, LazyLock};

/// pg_largeobject's oid, which stands for large objects in the catalog
pub const CLASS: u32 = LARGE_PAGES;
/// LOBLKSIZE
const PAGE: usize = 2048;
/// MAX_LARGE_OBJECT_SIZE
const LARGEST: i64 = i32::MAX as i64 * PAGE as i64;
const INV_WRITE: i32 = 0x20000;
const INV_READ: i32 = 0x40000;
/// MaxAllocSize - VARHDRSZ
const MOST: i64 = 0x3fff_ffff - 4;

// ----------------------------------------------------------------------
// The two tables
// ----------------------------------------------------------------------

/// What queries read instead of the relations of the catalog. (Nobody can
/// write these names)
const OBJECTS: &str = "\u{1d}\u{6}\u{1e}pg_largeobject_metadata";
const PAGES: &str = "\u{1d}\u{6}\u{1e}pg_largeobject";

pub fn name_of(oid: u32) -> Option<&'static str> {
    match oid {
        LARGE_OBJECTS => Some(OBJECTS),
        LARGE_PAGES => Some(PAGES),
        _ => None,
    }
}

pub fn table(name: &str) -> Option<&'static Table> {
    static TABLES: LazyLock<[Table; 2]> = LazyLock::new(|| {
        let make = |name: &str, oid: u32, columns: &[(&str, DataType)], index: &str, key: Vec<usize>| {
            let column = |(n, ty): &(&str, DataType)| Column { collation: 0,
                name: n.to_string(),
                ty: ty.clone(),
                not_null: true,
                default: None,
                generated: None,
                serial: false,
                identity: None,
                seq: None,
                not_null_name: None,
                inh: Default::default(),
                large: Default::default(),
                tuning: Default::default(),
            };
            Table {
                name: name.to_string(),
                oid,
                columns: columns.iter().map(column).collect(),
                unique: vec![UniqueConstraint { name: index.to_string(), columns: key, primary: true, parent: 0, exclude: false, more: None, deferrable: false, deferred: false }],
                indexes: vec![],
                checks: vec![],
                fkeys: vec![],
                comments: Default::default(),
                parents: vec![],
                of_type: 0,
                partition_by: None,
                bound: None,
                pk_invalid: false,
                options: vec![],
                replident: 'n',
                unlogged: false, tablespace: 0,
                foreign: None,
                matview: None,
            }
        };
        let mut objects = make(OBJECTS, LARGE_OBJECTS, &[("oid", DataType::Oid), ("lomowner", DataType::Oid), ("lomacl", DataType::Text)], "pg_largeobject_metadata_oid_index", vec![0]);
        objects.columns[2].not_null = false;
        [objects, make(PAGES, LARGE_PAGES, &[("loid", DataType::Oid), ("pageno", DataType::Int4), ("data", DataType::Bytea)], "pg_largeobject_loid_pn_index", vec![0, 1])]
    });
    TABLES.iter().find(|t| t.name == name)
}

// ----------------------------------------------------------------------
// The open ones
// ----------------------------------------------------------------------

/// LargeObjectDesc
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Desc {
    oid: u32,
    offset: i64,
    writes: bool,
    /// what it reads, if it was opened only for that: a snapshot (see
    /// Storage::active_snapshot())
    at: Option<(u64, u64)>,
    /// which one it is, of all that the transaction opened
    number: u64,
}

/// The descriptors of a transaction
#[derive(Debug, Default)]
pub struct Open {
    list: Vec<Option<Desc>>,
    /// what was there before each change, for a statement that starts over
    log: Vec<(usize, Option<Desc>)>,
    /// how much of the log the last mark has
    marked: usize,
    opened: u64,
}

impl Open {
    fn set(&mut self, fd: usize, d: Option<Desc>) {
        if !self.log[self.marked..].iter().any(|l| l.0 == fd) {
            self.log.push((fd, self.list[fd]));
        }
        self.list[fd] = d;
    }

    /// newLOfd()
    fn add(&mut self, d: Desc) -> usize {
        let fd = self.list.iter().position(Option::is_none).unwrap_or_else(|| {
            self.list.push(None);
            self.list.len() - 1
        });
        self.opened += 1;
        self.set(fd, Some(Desc { number: self.opened, ..d }));
        fd
    }

    fn get(&self, fd: i32) -> PgResult<Desc> {
        let d = usize::try_from(fd).ok().and_then(|k| *self.list.get(k)?);
        d.ok_or_else(|| PgError::new(code::UNDEFINED_OBJECT, format!("invalid large-object descriptor: {fd}")))
    }

    pub fn mark(&mut self) -> usize {
        self.marked = self.log.len();
        self.marked
    }

    pub fn rollback_to(&mut self, mark: usize) {
        for (fd, d) in self.log.split_off(mark.min(self.log.len())).into_iter().rev() {
            self.list[fd] = d;
        }
        self.marked = self.marked.min(mark);
    }

    pub fn now(&self) -> Vec<Option<Desc>> {
        self.list.clone()
    }

    /// After rollback_to(): those that are still open go on where they were
    /// before it, and those that were closed stay so
    pub fn keep(&mut self, now: Vec<Option<Desc>>) {
        for (fd, d) in now.into_iter().enumerate() {
            if let Some(old) = self.list[fd]
                && old != d.unwrap_or(Desc { number: 0, ..old })
            {
                self.set(fd, d.filter(|d| d.number == old.number));
            }
        }
    }

    /// The oldest snapshot of them
    pub fn oldest(&self) -> Option<u64> {
        self.list.iter().flatten().filter_map(|d| d.at).map(|a| a.0).min()
    }
}

// ----------------------------------------------------------------------
// Rows
// ----------------------------------------------------------------------

/// A row of pg_largeobject_metadata
pub struct Meta {
    pub owner: u32,
    pub acl: Option<Acl>,
}

fn missing(oid: u32) -> PgError {
    PgError::new(code::UNDEFINED_OBJECT, format!("large object {oid} does not exist"))
}

fn key(oid: u32) -> Vec<Datum> {
    vec![Datum::Oid(oid)]
}

fn page_key(oid: u32, page: i64) -> Vec<Datum> {
    vec![Datum::Oid(oid), Datum::Int4(page as i32)]
}

fn meta_row(oid: u32, m: &Meta) -> Row {
    vec![Datum::Oid(oid), Datum::Oid(m.owner), m.acl.as_ref().map_or(Datum::Null, |a| Datum::Text(crate::roles::save_acl(a)))]
}

fn read_meta(r: &Row) -> Meta {
    Meta { owner: r[1].as_oid().unwrap_or(0), acl: if let Datum::Text(a) = &r[2] { crate::roles::load_acl(a) } else { None } }
}

/// The row of a large object, as of a snapshot
pub fn find(storage: &Storage, txn: &Txn, at: Option<(u64, u64)>, oid: u32) -> PgResult<Option<Meta>> {
    Ok(storage.as_of(txn, at, || storage.get(txn, LARGE_OBJECTS, &key(oid)))?.as_ref().map(read_meta))
}

fn page(storage: &Storage, txn: &Txn, oid: u32, n: i64) -> PgResult<Option<Vec<u8>>> {
    let r = storage.as_of(txn, None, || storage.get(txn, LARGE_PAGES, &page_key(oid, n)))?;
    Ok(r.map(data_of))
}

fn data_of(mut r: Row) -> Vec<u8> {
    match r.pop() {
        Some(Datum::Bytea(b)) => Arc::unwrap_or_clone(b),
        _ => vec![],
    }
}

/// Write a row on top of what is committed now, and not only of what the
/// statement sees (CatalogTupleInsert(), CatalogTupleUpdate() ...). If
/// another transaction has the row, this waits for it here: what was done to
/// the objects before must not be done again
fn write(storage: &Storage, txn: &Txn, tree: u32, key: &[Datum], mode: WriteMode, row: Option<Row>) -> PgResult<Write> {
    let look = || storage.as_of(txn, None, || storage.get(txn, tree, key));
    let before = if mode == WriteMode::Insert { None } else { look()? };
    loop {
        let r = storage.as_of(txn, None, || match &row {
            // pg_largeobject compresses its values, but has no TOAST table
            Some(r) => storage.write_row(txn, tree, key.to_vec(), mode, r.clone(), Some(crate::storage::toast::Rules { storage: vec!['p', 'p', 'm'], target: None })),
            None => storage.write(txn, tree, key.to_vec(), mode, None),
        });
        match r {
            Err(e) if e.sqlstate == WAIT_SQLSTATE => storage.wait(txn)?,
            r => return r,
        }
        if mode != WriteMode::Insert {
            match look()? {
                None => return pg_err!(code::INTERNAL_ERROR, "tuple concurrently deleted"),
                now if now != before => return pg_err!(code::INTERNAL_ERROR, "tuple concurrently updated"),
                _ => {}
            }
        }
    }
}

/// LargeObjectCreate()
fn create(storage: &Storage, txn: &Txn, cat: &Catalog, sess: &SessionInfo, oid: u32) -> PgResult<u32> {
    let oid = if oid != 0 {
        oid
    } else {
        // GetNewOidWithIndex()
        loop {
            let o = storage.alloc_oid();
            if find(storage, txn, None, o)?.is_none() {
                break o;
            }
        }
    };
    let owner = sess.me.role;
    let m = Meta { owner, acl: cat.sec.new_object(Kind::LargeObject, owner, 0)? };
    match write(storage, txn, LARGE_OBJECTS, &key(oid), WriteMode::Insert, Some(meta_row(oid, &m)))? {
        Write::Done => Ok(oid),
        _ => Err(PgError::new(code::UNIQUE_VIOLATION, "duplicate key value violates unique constraint \"pg_largeobject_metadata_oid_index\"").with_detail(format!("Key (oid)=({oid}) already exists."))),
    }
}

fn comment_key(oid: u32) -> String {
    format!("\u{5}large {oid}")
}

/// LargeObjectDrop(), and the comment
pub fn remove(storage: &Storage, txn: &Txn, oid: u32) -> PgResult<()> {
    let gone = write(storage, txn, LARGE_OBJECTS, &key(oid), WriteMode::Delete, None);
    match gone {
        Ok(Write::Done) => {}
        Ok(_) => return Err(missing(oid)),
        Err(e) if e.message == "tuple concurrently deleted" => return Err(missing(oid)),
        Err(e) => return Err(e),
    }
    set_comment(storage, txn, oid, None)?;
    drop_pages(storage, txn, oid, 0)
}

/// The pages from `from` on
fn drop_pages(storage: &Storage, txn: &Txn, oid: u32, from: i64) -> PgResult<()> {
    let mut range = KeyRange { lo: Some((page_key(oid, from), true)), hi: Some((key(oid), true)), ..Default::default() };
    loop {
        let (rows, next) = storage.as_of(txn, None, || storage.scan_some(txn, LARGE_PAGES, &range, false, 256, Some(&[true, true, false])))?;
        for (k, _) in rows {
            write(storage, txn, LARGE_PAGES, &k, WriteMode::Delete, None)?;
        }
        match next {
            Some(k) => range.lo = Some((k, false)),
            None => return Ok(()),
        }
    }
}

// ----------------------------------------------------------------------
// inv_api.c
// ----------------------------------------------------------------------

fn compatible(sess: &SessionInfo) -> bool {
    sess.setting("lo_compat_privileges").is_some_and(|v| v == "on")
}

/// pg_largeobject_aclcheck_snapshot()
fn may(cat: &Catalog, role: u32, m: &Meta, mode: AclMode) -> bool {
    let sec = &cat.sec;
    if sec.is_superuser(role) {
        return true;
    }
    let acl = m.acl.clone().unwrap_or_else(|| acl::default_acl(Kind::LargeObject, m.owner));
    sec.mask(&acl, role, m.owner, mode, false) != 0 || mode & SELECT != 0 && sec.has_privs_of(role, acl::READ_ALL_DATA) || mode & UPDATE != 0 && sec.has_privs_of(role, acl::WRITE_ALL_DATA)
}

/// inv_open()
fn open(storage: &Storage, txn: &Txn, cat: &Catalog, sess: &SessionInfo, oid: u32, flags: i32) -> PgResult<Desc> {
    let (writes, reads) = (flags & INV_WRITE != 0, flags & (INV_WRITE | INV_READ) != 0);
    if !reads {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid flags for opening a large object: {flags}");
    }
    let at = (!writes).then(|| storage.active_snapshot(txn));
    let m = find(storage, txn, at, oid)?.ok_or_else(|| missing(oid))?;
    if !compatible(sess) {
        for p in [Some(SELECT), writes.then_some(UPDATE)].into_iter().flatten() {
            if !may(cat, sess.me.role, &m, p) {
                return Err(acl::denied(Kind::LargeObject, &oid.to_string()));
            }
        }
    }
    Ok(Desc { oid, offset: 0, writes, at, number: 0 })
}

/// inv_getsize()
fn size(storage: &Storage, txn: &Txn, d: &Desc) -> PgResult<i64> {
    let mut range = KeyRange { lo: Some((key(d.oid), true)), hi: Some((key(d.oid), true)), ..Default::default() };
    loop {
        let (mut rows, next) = storage.as_of(txn, d.at, || storage.scan_some(txn, LARGE_PAGES, &range, true, 1, None))?;
        if let Some((_, r)) = rows.pop() {
            return Ok(r[1].as_i64().unwrap_or(0) * PAGE as i64 + data_of(r).len() as i64);
        }
        match next {
            Some(k) => range.hi = Some((k, false)),
            None => return Ok(0),
        }
    }
}

/// inv_seek()
fn seek(storage: &Storage, txn: &Txn, d: &mut Desc, offset: i64, whence: i32) -> PgResult<i64> {
    let from = match whence {
        0 => 0,
        1 => d.offset,
        2 => size(storage, txn, d)?,
        _ => return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid whence setting: {whence}"),
    };
    let new = from.wrapping_add(offset);
    if !(0..=LARGEST).contains(&new) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid large object seek target: {new}");
    }
    d.offset = new;
    Ok(new)
}

/// inv_read(): holes read as zeros
fn read(storage: &Storage, txn: &Txn, d: &mut Desc, len: usize) -> PgResult<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    if len == 0 {
        return Ok(out);
    }
    let mut range = KeyRange { lo: Some((page_key(d.oid, d.offset / PAGE as i64), true)), hi: Some((key(d.oid), true)), ..Default::default() };
    while out.len() < len {
        crate::interrupt::check_for_interrupts()?;
        let n = ((len - out.len()) / PAGE + 2).min(64);
        let (rows, next) = storage.as_of(txn, d.at, || storage.scan_some(txn, LARGE_PAGES, &range, false, n, None))?;
        for (_, r) in rows {
            let start = r[1].as_i64().unwrap_or(0) * PAGE as i64;
            if start > d.offset {
                let hole = ((start - d.offset) as usize).min(len - out.len());
                crate::memory::check_enlarge_len(out.len(), hole)?;
                out.resize(out.len() + hole, 0);
                d.offset += hole as i64;
            }
            let data = data_of(r);
            let skip = (d.offset - start) as usize;
            if out.len() < len && data.len() > skip {
                let part = &data[skip..data.len().min(skip + len - out.len())];
                out.extend_from_slice(part);
                d.offset += part.len() as i64;
            }
            if out.len() >= len {
                break;
            }
        }
        match next {
            Some(k) => range.lo = Some((k, false)),
            None => break,
        }
    }
    Ok(out)
}

fn put_page(storage: &Storage, txn: &Txn, oid: u32, n: i64, there: bool, data: Vec<u8>) -> PgResult<()> {
    let k = page_key(oid, n);
    let row = vec![k[0].clone(), k[1].clone(), Datum::Bytea(Arc::new(data))];
    match write(storage, txn, LARGE_PAGES, &k, if there { WriteMode::Update } else { WriteMode::Insert }, Some(row))? {
        Write::Done => Ok(()),
        _ => Err(PgError::new(code::UNIQUE_VIOLATION, "duplicate key value violates unique constraint \"pg_largeobject_loid_pn_index\"").with_detail(format!("Key (loid, pageno)=({oid}, {n}) already exists."))),
    }
}

/// inv_write()
fn write_at(storage: &Storage, txn: &Txn, d: &mut Desc, mut buf: &[u8]) -> PgResult<i32> {
    let len = buf.len();
    if len as i64 + d.offset > LARGEST {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid large object write request size: {len}");
    }
    while !buf.is_empty() {
        crate::interrupt::check_for_interrupts()?;
        let (n, off) = (d.offset / PAGE as i64, (d.offset % PAGE as i64) as usize);
        let part = buf.len().min(PAGE - off);
        let old = page(storage, txn, d.oid, n)?;
        let there = old.is_some();
        let mut data = old.unwrap_or_default();
        if data.len() < off + part {
            data.resize(off + part, 0);
        }
        data[off..off + part].copy_from_slice(&buf[..part]);
        put_page(storage, txn, d.oid, n, there, data)?;
        buf = &buf[part..];
        d.offset += part as i64;
    }
    Ok(len as i32)
}

/// inv_truncate(): the page with the new end is there even if it has nothing
fn truncate(storage: &Storage, txn: &Txn, d: &Desc, len: i64) -> PgResult<()> {
    if !(0..=LARGEST).contains(&len) {
        return pg_err!(code::INVALID_PARAMETER_VALUE, "invalid large object truncation target: {len}");
    }
    let (n, off) = (len / PAGE as i64, (len % PAGE as i64) as usize);
    let old = page(storage, txn, d.oid, n)?;
    let there = old.is_some();
    let mut data = old.unwrap_or_default();
    data.resize(off, 0);
    put_page(storage, txn, d.oid, n, there, data)?;
    drop_pages(storage, txn, d.oid, n + 1)
}

// ----------------------------------------------------------------------
// be-fsstubs.c
// ----------------------------------------------------------------------

/// errcode_for_file_access()
fn file_error(e: &std::io::Error, what: String) -> PgError {
    use std::io::ErrorKind as K;
    let code = match e.kind() {
        K::NotFound => "58P01",
        K::PermissionDenied | K::ReadOnlyFilesystem => code::INSUFFICIENT_PRIVILEGE,
        K::IsADirectory | K::NotADirectory | K::DirectoryNotEmpty => code::WRONG_OBJECT_TYPE,
        K::AlreadyExists => "58P02",
        K::StorageFull => "53100",
        _ => "58030",
    };
    PgError::new(code, format!("{what}: {}", crate::engine::io_message(e)))
}

/// The functions, by the names of those in C
pub fn call(f: &str, args: &[Datum], ctx: &ExecCtx) -> PgResult<Datum> {
    let (cat, sess) = (ctx.catalog, ctx.session);
    let Some((storage, txn)) = ctx.rows.transaction() else {
        return pg_err!(code::FEATURE_NOT_SUPPORTED, "large objects cannot be used here");
    };
    let int = |i: usize| args.get(i).and_then(Datum::as_i64).unwrap_or(0);
    let oid = |i: usize| args.get(i).and_then(Datum::as_oid).unwrap_or(0);
    let bytes = |i: usize| match args.get(i) {
        Some(Datum::Bytea(b)) => b.clone(),
        _ => Default::default(),
    };
    // PreventCommandIfReadOnly()
    let writes = |what: &str| -> PgResult<()> {
        if sess.settings.get("transaction_read_only").is_some_and(|v| v == "on") {
            return pg_err!("25006", "cannot execute {what} in a read-only transaction");
        }
        Ok(())
    };
    // (what it changes, the statement that calls it does not see)
    let change = |f: &mut dyn FnMut() -> PgResult<Datum>| {
        let c = storage.enter_statement(txn);
        let r = f();
        storage.leave_statement(txn, c);
        r
    };
    let opened = |fd: i64| txn.large(|l| l.get(fd as i32));
    let keep = |fd: i64, d: Desc| txn.large(|l| l.set(fd as usize, Some(d)));
    // (it was opened with INV_READ alone)
    let to_write = |fd: i64| {
        let d = opened(fd)?;
        if d.writes { Ok(d) } else { Err(PgError::new("55000", format!("large object descriptor {fd} was not opened for writing"))) }
    };
    let small = |v: i64, what: &str| match i32::try_from(v) {
        Ok(v) => Ok(Datum::Int4(v)),
        Err(_) => pg_err!("22003", "{what} result out of range for large-object descriptor {}", int(0)),
    };
    let open = |o: u32, flags: i32| open(storage, txn, cat, sess, o, flags);
    let import = |o: u32| {
        writes("lo_import()")?;
        let name = args[0].to_text().unwrap_or_default();
        let mut file = std::fs::File::open(&name).map_err(|e| file_error(&e, format!("could not open server file \"{name}\"")))?;
        change(&mut || {
            let o = create(storage, txn, cat, sess, o)?;
            let mut d = self::open(storage, txn, cat, sess, o, INV_WRITE)?;
            let mut buf = vec![0; 32 * PAGE];
            loop {
                use std::io::Read;
                // (whole pages)
                let mut n = 0;
                while n < buf.len() {
                    match file.read(&mut buf[n..]).map_err(|e| file_error(&e, format!("could not read server file \"{name}\"")))? {
                        0 => break,
                        k => n += k,
                    }
                }
                write_at(storage, txn, &mut d, &buf[..n])?;
                if n < buf.len() {
                    return Ok(Datum::Oid(o));
                }
            }
        })
    };
    // lo_get_fragment_internal()
    let fragment = |o: u32, offset: i64, n: Option<i64>| {
        let mut d = open(o, INV_READ)?;
        let left = (size(storage, txn, &d)? - offset).max(0);
        let len = n.map_or(left, |n| n.min(left));
        if len > MOST {
            return pg_err!(code::PROGRAM_LIMIT_EXCEEDED, "large object read request is too large");
        }
        seek(storage, txn, &mut d, offset, 0)?;
        Ok(Datum::Bytea(Arc::new(read(storage, txn, &mut d, len as usize)?)))
    };
    Ok(match f {
        "be_lo_open" => {
            if int(1) as i32 & INV_WRITE != 0 {
                writes("lo_open(INV_WRITE)")?;
            }
            let d = open(oid(0), int(1) as i32)?;
            Datum::Int4(txn.large(|l| l.add(d)) as i32)
        }
        "be_lo_close" => {
            opened(int(0))?;
            txn.large(|l| l.set(int(0) as usize, None));
            Datum::Int4(0)
        }
        "be_loread" => {
            let mut d = opened(int(0))?;
            let r = read(storage, txn, &mut d, int(1).max(0) as usize)?;
            keep(int(0), d);
            Datum::Bytea(Arc::new(r))
        }
        "be_lowrite" => {
            writes("lowrite()")?;
            let mut d = to_write(int(0))?;
            let n = change(&mut || write_at(storage, txn, &mut d, &bytes(1)).map(Datum::Int4))?;
            keep(int(0), d);
            n
        }
        "be_lo_lseek" | "be_lo_lseek64" => {
            let mut d = opened(int(0))?;
            let at = seek(storage, txn, &mut d, int(1), int(2) as i32)?;
            let r = if f == "be_lo_lseek" { small(at, "lo_lseek")? } else { Datum::Int8(at) };
            keep(int(0), d);
            r
        }
        "be_lo_tell" => small(opened(int(0))?.offset, "lo_tell")?,
        "be_lo_tell64" => Datum::Int8(opened(int(0))?.offset),
        "be_lo_creat" | "be_lo_create" => {
            let (name, o) = if f == "be_lo_creat" { ("lo_creat()", 0) } else { ("lo_create()", oid(0)) };
            writes(name)?;
            change(&mut || create(storage, txn, cat, sess, o).map(Datum::Oid))?
        }
        "be_lo_unlink" => {
            writes("lo_unlink()")?;
            let o = oid(0);
            let m = find(storage, txn, None, o)?.ok_or_else(|| missing(o))?;
            if !compatible(sess) && !owns(cat, sess, &m) {
                return Err(acl::not_owner(Kind::LargeObject, &o.to_string()));
            }
            txn.large(|l| {
                for fd in 0..l.list.len() {
                    if l.list[fd].is_some_and(|d| d.oid == o) {
                        l.set(fd, None);
                    }
                }
            });
            change(&mut || remove(storage, txn, o).map(|()| Datum::Int4(1)))?
        }
        "be_lo_import" => import(0)?,
        "be_lo_import_with_oid" => import(oid(1))?,
        "be_lo_export" => {
            use std::io::Write;
            let mut d = open(oid(0), INV_READ)?;
            let name = args[1].to_text().unwrap_or_default();
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o644);
            let mut file = options.open(&name).map_err(|e| file_error(&e, format!("could not create server file \"{name}\"")))?;
            loop {
                let part = read(storage, txn, &mut d, 64 * PAGE)?;
                if part.is_empty() {
                    break;
                }
                file.write_all(&part).map_err(|e| file_error(&e, format!("could not write server file \"{name}\"")))?;
            }
            Datum::Int4(1)
        }
        "be_lo_truncate" | "be_lo_truncate64" => {
            writes(if f == "be_lo_truncate" { "lo_truncate()" } else { "lo_truncate64()" })?;
            let d = to_write(int(0))?;
            change(&mut || truncate(storage, txn, &d, int(1)).map(|()| Datum::Int4(0)))?
        }
        "be_lo_get" => fragment(oid(0), 0, None)?,
        "be_lo_get_fragment" => {
            if int(2) < 0 {
                return pg_err!(code::INVALID_PARAMETER_VALUE, "requested length cannot be negative");
            }
            fragment(oid(0), int(1), Some(int(2)))?
        }
        "be_lo_from_bytea" => {
            writes("lo_from_bytea()")?;
            change(&mut || {
                let o = create(storage, txn, cat, sess, oid(0))?;
                let mut d = open(o, INV_WRITE)?;
                write_at(storage, txn, &mut d, &bytes(1))?;
                Ok(Datum::Oid(o))
            })?
        }
        "be_lo_put" => {
            writes("lo_put()")?;
            let mut d = open(oid(0), INV_WRITE)?;
            seek(storage, txn, &mut d, int(1), 0)?;
            change(&mut || write_at(storage, txn, &mut d, &bytes(2)).map(|_| Datum::Text(String::new())))?
        }
        // pg_largeobject_metadata.lomacl, as it is shown
        "lomacl" => crate::aclcat::shown(&cat.sec, crate::roles::load_acl(&args[0].to_text().unwrap_or_default()).as_ref()),
        _ => return pg_err!(code::UNDEFINED_FUNCTION, "function {f} is not one of large objects"),
    })
}

/// has_lo_priv_byid(); None: there is no such large object
pub fn has_privilege(ctx: &ExecCtx, role: u32, oid: u32, mode: AclMode) -> PgResult<Option<bool>> {
    let Some((storage, txn)) = ctx.rows.transaction() else { return Ok(None) };
    let at = (mode & UPDATE == 0).then(|| storage.active_snapshot(txn));
    Ok(find(storage, txn, at, oid)?.map(|m| compatible(ctx.session) || may(ctx.catalog, role, &m, mode)))
}

// ----------------------------------------------------------------------
// Owners, privileges and comments
// ----------------------------------------------------------------------

fn owns(cat: &Catalog, sess: &SessionInfo, m: &Meta) -> bool {
    cat.sec.is_superuser(sess.me.role) || cat.sec.has_privs_of(sess.me.role, m.owner)
}

/// The catalog with these large objects among the objects that have owners
/// and privileges: for the commands that do something about them
pub fn with_rights(cat: &Catalog, list: impl IntoIterator<Item = (u32, Meta)>) -> Catalog {
    let mut cat = cat.clone();
    let sec = Arc::make_mut(&mut cat.sec);
    for (oid, m) in list {
        sec.rights.insert((CLASS, oid), Rights { owner: m.owner, acl: m.acl, columns: Default::default() });
    }
    cat
}

/// Large objects by their oids
pub fn named(storage: &Storage, txn: &Txn, oids: &[u32]) -> PgResult<Vec<(u32, Meta)>> {
    oids.iter().map(|o| Ok((*o, find(storage, txn, None, *o)?.ok_or_else(|| missing(*o))?))).collect()
}

/// Those that have something to do with one of these roles
pub fn of_roles(storage: &Storage, txn: &Txn, roles: &[u32]) -> PgResult<Vec<(u32, Meta)>> {
    let mut out = Vec::new();
    let mut range = KeyRange::default();
    loop {
        let (rows, next) = storage.as_of(txn, None, || storage.scan_some(txn, LARGE_OBJECTS, &range, false, 1000, None))?;
        for (_, r) in rows {
            let m = read_meta(&r);
            if roles.contains(&m.owner) || m.acl.iter().flatten().any(|i| roles.contains(&i.grantee) || roles.contains(&i.grantor)) {
                out.push((r[0].as_oid().unwrap_or(0), m));
            }
        }
        match next {
            Some(k) => range.lo = Some((k, false)),
            None => return Ok(out),
        }
    }
}

/// For a function that looks at an object by its class and oid: the catalog
/// with that large object, if it is one
pub fn shown_to<'c>(ctx: &ExecCtx<'c>, class: u32, oid: u32) -> PgResult<std::borrow::Cow<'c, Catalog>> {
    use std::borrow::Cow;
    Ok(match ctx.rows.transaction() {
        Some((storage, txn)) if class == CLASS => match find(storage, txn, None, oid)? {
            Some(m) => Cow::Owned(with_rights(ctx.catalog, [(oid, m)])),
            None => Cow::Borrowed(ctx.catalog),
        },
        _ => Cow::Borrowed(ctx.catalog),
    })
}

/// The same for the arguments of pg_get_object_address() (`named`) and
/// pg_identify_object()
pub fn shown_by<'c>(ctx: &ExecCtx<'c>, named: bool, args: &[Datum]) -> PgResult<std::borrow::Cow<'c, Catalog>> {
    let (class, oid) = match (named, args) {
        (true, [Datum::Text(k), Datum::Array(a), ..]) if k == "large object" => (CLASS, a.items.first().and_then(Datum::to_text).and_then(|t| t.trim().parse().ok()).unwrap_or(0)),
        (false, [class, oid, ..]) => (class.as_oid().unwrap_or(0), oid.as_oid().unwrap_or(0)),
        _ => (0, 0),
    };
    shown_to(ctx, class, oid)
}

/// A new owner or new privileges
pub fn store(storage: &Storage, txn: &Txn, oid: u32, r: &Rights) -> PgResult<()> {
    let m = Meta { owner: r.owner, acl: r.acl.clone() };
    match write(storage, txn, LARGE_OBJECTS, &key(oid), WriteMode::Update, Some(meta_row(oid, &m)))? {
        Write::Done => Ok(()),
        _ => Err(missing(oid)),
    }
}

/// ALTER LARGE OBJECT ... OWNER TO (AlterObjectOwner_internal())
pub fn alter_owner(storage: &Storage, txn: &Txn, cat: &Catalog, sess: &SessionInfo, oid: u32, to: &RoleSpec) -> PgResult<ExecResult> {
    let new = crate::roles::role_oid(cat, sess, to)?;
    let m = find(storage, txn, None, oid)?.ok_or_else(|| missing(oid))?;
    if m.owner != new {
        if !owns(cat, sess, &m) {
            return Err(acl::not_owner(Kind::LargeObject, &oid.to_string()));
        }
        cat.sec.check_can_set_role(sess.me.role, new)?;
        storage.mark_ddl_shared(txn, new)?;
        let acl = m.acl.map(|a| acl::new_owner(&a, m.owner, new));
        store(storage, txn, oid, &Rights { owner: new, acl, columns: Default::default() })?;
    }
    Ok(ExecResult::command("ALTER LARGE OBJECT"))
}

fn set_comment(storage: &Storage, txn: &Txn, oid: u32, text: Option<&str>) -> PgResult<()> {
    let k = comment_key(oid);
    let at = vec![Datum::Text(k.clone())];
    if storage.as_of(txn, None, || storage.get(txn, CATALOG_TREE, &at))?.is_some() {
        write(storage, txn, CATALOG_TREE, &at, WriteMode::Delete, None)?;
    }
    match text {
        Some(t) => crate::engine::catalog_insert(storage, txn, &k, oid, t, "lo_comment"),
        None => Ok(()),
    }
}

/// COMMENT ON LARGE OBJECT
pub fn comment(storage: &Storage, txn: &Txn, cat: &Catalog, sess: &SessionInfo, oid: u32, text: Option<&str>) -> PgResult<ExecResult> {
    let m = find(storage, txn, None, oid)?.ok_or_else(|| missing(oid))?;
    if !owns(cat, sess, &m) {
        return Err(acl::not_owner(Kind::LargeObject, &oid.to_string()));
    }
    set_comment(storage, txn, oid, text.filter(|t| !t.is_empty()))?;
    Ok(ExecResult::command("COMMENT"))
}
