//! ANALYZE: what the values of each column look like, a port of the standard
//! statistics of commands/analyze.c, and the sizes that pg_class shows.
//!
//! PostgreSQL's planner thinks in pages of heap files. There are none here:
//! rows are in the leaves of trees. The number of pages is the one that the
//! rows would fill in PostgreSQL, so that its cost constants keep their
//! meaning.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::analyze::SessionInfo;
use crate::catalog::{Catalog, Row, Table};
use crate::error::PgResult;
use crate::storage::{CATALOG_TREE, Storage, Txn, WriteMode, codec};
use crate::types::{ArrayVal, DataType, Datum, compare_datums};
use std::cmp::Ordering;
use std::sync::{Arc, OnceLock};

pub const KIND_MCV: i16 = 1;
pub const KIND_HISTOGRAM: i16 = 2;
pub const KIND_CORRELATION: i16 = 3;
/// STATISTIC_KIND_MCELEM and STATISTIC_KIND_DECHIST
pub const KIND_ELEMENTS: i16 = 4;
pub const KIND_DISTINCT_COUNTS: i16 = 5;
pub const KIND_RANGE_LENGTHS: i16 = 6;
pub const KIND_RANGE_BOUNDS: i16 = 7;

/// wider values are only counted
pub const WIDTH_THRESHOLD: usize = 1024;

/// A slot of a pg_statistic row
#[derive(Debug, Clone, PartialEq)]
pub struct Slot {
    pub kind: i16,
    /// "=" or "<"
    pub op: u32,
    pub numbers: Vec<f32>,
    pub values: Vec<Datum>,
}

/// A row of pg_statistic
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnStats {
    pub name: String,
    pub typ: u32,
    /// with the tables below this one
    pub inherited: bool,
    pub null_frac: f32,
    pub width: i32,
    pub distinct: f32,
    pub slots: Vec<Slot>,
}

impl ColumnStats {
    pub fn slot(&self, kind: i16) -> Option<&Slot> {
        self.slots.iter().find(|s| s.kind == kind)
    }
    pub fn correlation(&self) -> Option<f32> {
        self.slot(KIND_CORRELATION).and_then(|s| s.numbers.first().copied())
    }
}

/// What is known of a table
#[derive(Debug, Default)]
pub struct TableStats {
    /// reltuples; -1: never counted
    pub tuples: f32,
    /// relpages
    pub pages: i32,
    /// relallvisible: how many of them VACUUM has seen
    pub visible: i32,
    /// relallfrozen: only statistics from elsewhere have it
    pub frozen: i32,
    /// read when they are needed
    bytes: Arc<Vec<u8>>,
    columns: OnceLock<Vec<ColumnStats>>,
    extended: OnceLock<crate::statext::Found>,
}

impl TableStats {
    pub fn columns(&self) -> &[ColumnStats] {
        self.columns.get_or_init(|| {
            let mut r = codec::Reader::new(&self.bytes);
            let mut out = Vec::new();
            while !r.done() {
                match read_column(&mut r) {
                    Some(c) => out.push(c),
                    None => break,
                }
            }
            out
        })
    }

    /// What was found for an object of CREATE STATISTICS
    pub fn extended(&self, oid: u32, inherited: bool) -> Option<&Arc<crate::statext::Data>> {
        self.extended.get_or_init(|| crate::statext::read_all(self.columns())).get(&(oid, inherited))
    }

    /// The statistics of a column, if it still has the type that they are of
    pub fn column(&self, t: &Table, i: usize, inherited: bool) -> Option<&ColumnStats> {
        self.position(t, i, inherited).map(|p| &self.columns()[p])
    }

    /// Where they are among those of the table
    pub fn position(&self, t: &Table, i: usize, inherited: bool) -> Option<usize> {
        let c = t.columns.get(i)?;
        self.columns().iter().position(|s| s.name == c.name && s.typ == c.ty.oid() && s.inherited == inherited)
    }

    /// From its rows of the catalog, in their order
    pub fn load(rows: &[Row]) -> Option<TableStats> {
        let Datum::Text(sizes) = rows.first()?.get(2)? else { return None };
        let mut sizes = sizes.split(' ');
        let (tuples, pages, visible, frozen) = (sizes.next()?, sizes.next()?, sizes.next().unwrap_or("0"), sizes.next().unwrap_or("0"));
        let mut bytes = Vec::new();
        for r in rows {
            let Datum::Bytea(b) = r.get(4)? else { return None };
            bytes.extend_from_slice(b);
        }
        Some(TableStats { tuples: tuples.parse().ok()?, pages: pages.parse().ok()?, visible: visible.parse().ok()?, frozen: frozen.parse().ok()?, bytes: bytes.into(), columns: OnceLock::new(), extended: OnceLock::new() })
    }
}

fn write_column(out: &mut Vec<u8>, c: &ColumnStats) {
    let mut row = vec![Datum::Text(c.name.clone()), Datum::Oid(c.typ), Datum::Bool(c.inherited), Datum::Float4(c.null_frac), Datum::Int4(c.width), Datum::Float4(c.distinct)];
    for s in &c.slots {
        row.extend([Datum::Int2(s.kind), Datum::Oid(s.op), Datum::Int4(s.numbers.len() as i32), Datum::Int4(s.values.len() as i32)]);
        row.extend(s.numbers.iter().map(|n| Datum::Float4(*n)));
        row.extend(s.values.iter().cloned());
    }
    codec::encode_row(out, &row);
}

fn read_column(r: &mut codec::Reader) -> Option<ColumnStats> {
    let mut row = codec::decode_row(r)?.into_iter();
    let (Datum::Text(name), Datum::Oid(typ), Datum::Bool(inherited), Datum::Float4(null_frac), Datum::Int4(width), Datum::Float4(distinct)) = (row.next()?, row.next()?, row.next()?, row.next()?, row.next()?, row.next()?) else { return None };
    let mut slots = Vec::new();
    while let Some(k) = row.next() {
        let (Datum::Int2(kind), Datum::Oid(op), Datum::Int4(n), Datum::Int4(v)) = (k, row.next()?, row.next()?, row.next()?) else { return None };
        let numbers = (0..n).map(|_| if let Some(Datum::Float4(f)) = row.next() { Some(f) } else { None }).collect::<Option<Vec<_>>>()?;
        let values = (0..v).map(|_| row.next()).collect::<Option<Vec<_>>>()?;
        slots.push(Slot { kind, op, numbers, values });
    }
    Some(ColumnStats { name, typ, inherited, null_frac, width, distinct, slots })
}

/// Statistics are larger than a row can be: this much is in each
const PIECE: usize = 3000;

fn key(rel: u32, piece: usize) -> Vec<Datum> {
    vec![Datum::Text(format!("\u{1}stats {rel} {piece:05}"))]
}

fn store(storage: &Storage, txn: &Txn, rel: u32, tuples: f32, pages: i32, (visible, frozen): (i32, i32), bytes: Arc<Vec<u8>>) -> PgResult<()> {
    remove(storage, txn, rel)?;
    let none: &[u8] = &[];
    let pieces = if bytes.is_empty() { vec![none] } else { bytes.chunks(PIECE).collect() };
    for (i, p) in pieces.into_iter().enumerate() {
        let k = key(rel, i);
        let sizes = if i == 0 { format!("{tuples} {pages} {visible} {frozen}") } else { String::new() };
        let row = vec![k[0].clone(), Datum::Int8(rel as i64), Datum::Text(sizes), Datum::Text("stats".into()), Datum::Bytea(p.to_vec().into())];
        storage.write(txn, CATALOG_TREE, k, WriteMode::Insert, Some(row))?;
    }
    Ok(())
}

fn rows(storage: &Storage, txn: &Txn, rel: u32) -> PgResult<Vec<Row>> {
    let mut out = Vec::new();
    while let Some(r) = storage.get(txn, CATALOG_TREE, &key(rel, out.len()))? {
        out.push(r);
    }
    Ok(out)
}

pub fn remove(storage: &Storage, txn: &Txn, rel: u32) -> PgResult<()> {
    for i in 0..rows(storage, txn, rel)?.len() {
        storage.write(txn, CATALOG_TREE, key(rel, i), WriteMode::Delete, None)?;
    }
    Ok(())
}

fn of(storage: &Storage, txn: &Txn, rel: u32) -> PgResult<TableStats> {
    Ok(TableStats::load(&rows(storage, txn, rel)?).unwrap_or(TableStats { tuples: -1.0, ..Default::default() }))
}

/// The columns of pg_class with the size of a table
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Size {
    Tuples,
    Pages,
    Visible,
}

/// What an UPDATE of pg_class sets, if it is only sizes
pub fn sizes_assigned(cat: &Catalog, u: &crate::ast::UpdateStmt) -> Option<Vec<Size>> {
    if crate::names::bare(&u.table) != "pg_class" || cat.relation_exists(&u.table) || crate::syscat::lookup(&u.table).is_none_or(|d| d.schema != "pg_catalog") {
        return None;
    }
    let plain = u.with.is_none() && u.from.is_empty() && u.multi.is_empty() && u.returning.is_empty() && u.subscripts.iter().all(Vec::is_empty);
    let size = |name: &String| match name.as_str() {
        "reltuples" => Some(Size::Tuples),
        "relpages" => Some(Size::Pages),
        "relallvisible" => Some(Size::Visible),
        _ => None,
    };
    if plain { u.assignments.iter().map(|a| size(&a.0)).collect() } else { None }
}

/// The tables that it changes, each with the new values
pub fn sizes_query(u: &crate::ast::UpdateStmt) -> PgResult<crate::ast::Statement> {
    use crate::ast::{Expr, FromItem, SelectItem, Statement};
    let casts: String = u.assignments.iter().map(|a| if a.0 == "reltuples" { ", CAST(0 AS real)" } else { ", CAST(0 AS integer)" }).collect();
    let mut parsed = crate::parser::parse(&format!("SELECT oid{casts} FROM pg_catalog.pg_class"))?;
    let Some(Statement::Select(mut s)) = parsed.pop() else { unreachable!("it is one") };
    for (t, (_, e)) in s.targets.iter_mut().skip(1).zip(&u.assignments) {
        if let SelectItem::Expr { expr: Expr::Cast { expr, .. }, .. } = t {
            **expr = e.clone();
        }
    }
    if let Some(FromItem::Table { alias, .. }) = s.from.first_mut() {
        *alias = u.alias.clone();
    }
    s.where_clause = u.where_clause.clone();
    Ok(Statement::Select(s))
}

/// Set them for one table
pub fn set_sizes(storage: &Storage, txn: &Txn, cat: &Catalog, sizes: &[Size], row: &Row) -> PgResult<()> {
    let Some(Datum::Oid(oid)) = row.first() else { return Ok(()) };
    if !cat.tables.values().any(|t| t.oid == *oid) {
        return Ok(());
    }
    let mut s = of(storage, txn, *oid)?;
    for (size, v) in sizes.iter().zip(&row[1..]) {
        match (size, v) {
            (Size::Tuples, Datum::Float4(v)) => s.tuples = *v,
            (Size::Pages, v) if let Some(v) = v.as_i64() => s.pages = v as i32,
            (Size::Visible, v) if let Some(v) = v.as_i64() => s.visible = v as i32,
            _ => return crate::pg_err!("23502", "null value in column \"{}\" of relation \"pg_class\" violates not-null constraint", if *size == Size::Tuples { "reltuples" } else if *size == Size::Pages { "relpages" } else { "relallvisible" }),
        }
    }
    store(storage, txn, *oid, s.tuples, s.pages, (s.visible, s.frozen), s.bytes)
}

/// relation_statistics_update_internal(), for a table or an index
pub fn update_sizes(storage: &Storage, txn: &Txn, rel: u32, tuples: Option<f32>, pages: Option<i32>, visible: Option<i32>, frozen: Option<i32>) -> PgResult<()> {
    let s = of(storage, txn, rel)?;
    store(storage, txn, rel, tuples.unwrap_or(s.tuples), pages.unwrap_or(s.pages), (visible.unwrap_or(s.visible), frozen.unwrap_or(s.frozen)), s.bytes)
}

/// Statistics by their name
pub fn find(storage: &Storage, txn: &Txn, rel: u32, name: &str, inherited: bool) -> PgResult<Option<ColumnStats>> {
    Ok(of(storage, txn, rel)?.columns().iter().find(|c| c.name == name && c.inherited == inherited).cloned())
}

/// Some of the statistics are instead of others
pub fn replace(storage: &Storage, txn: &Txn, t: &Table, gone: &dyn Fn(&str, bool) -> bool, new: Vec<ColumnStats>) -> PgResult<()> {
    let s = of(storage, txn, t.oid)?;
    let mut all: Vec<ColumnStats> = s.columns().iter().filter(|c| !gone(&c.name, c.inherited)).cloned().chain(new).collect();
    all.sort_by_key(|c| (t.column_index(&c.name).unwrap_or(usize::MAX), c.inherited));
    let mut bytes = Vec::new();
    all.iter().for_each(|c| write_column(&mut bytes, c));
    store(storage, txn, t.oid, s.tuples, s.pages, (s.visible, s.frozen), bytes.into())
}

/// Some of the statistics are of something that is gone
pub fn forget(storage: &Storage, txn: &Txn, rel: u32, gone: &dyn Fn(&str) -> bool) -> PgResult<()> {
    let s = of(storage, txn, rel)?;
    if !s.columns().iter().any(|c| gone(&c.name)) {
        return Ok(());
    }
    let mut bytes = Vec::new();
    s.columns().iter().filter(|c| !gone(&c.name)).for_each(|c| write_column(&mut bytes, c));
    store(storage, txn, rel, s.tuples, s.pages, (s.visible, s.frozen), bytes.into())
}

/// A column has another name
pub fn rename_column(storage: &Storage, txn: &Txn, rel: u32, from: &str, to: &str) -> PgResult<()> {
    let s = of(storage, txn, rel)?;
    if !s.columns().iter().any(|c| c.name == from) {
        return Ok(());
    }
    let mut bytes = Vec::new();
    for c in s.columns() {
        let name = if c.name == from { to.to_string() } else { c.name.clone() };
        write_column(&mut bytes, &ColumnStats { name, ..c.clone() });
    }
    store(storage, txn, rel, s.tuples, s.pages, (s.visible, s.frozen), bytes.into())
}

/// TRUNCATE: the table is as if it was new, but the values that will be
/// there are thought to be like those that were
pub fn truncated(storage: &Storage, txn: &Txn, rel: u32) -> PgResult<()> {
    let s = of(storage, txn, rel)?;
    if s.tuples == -1.0 && s.pages == 0 { Ok(()) } else { store(storage, txn, rel, -1.0, 0, (0, 0), s.bytes) }
}

/// index_update_stats(), and VACUUM: the rows have been counted
pub fn counted(storage: &Storage, txn: &Txn, t: &Table, rows: &[(Vec<Datum>, Row)], vacuum: bool) -> PgResult<()> {
    // (without autovacuum the user may not expect that they change)
    if t.partitioned() || !vacuum && !(crate::autovacuum::active() && crate::autovacuum::enabled(t)) {
        return Ok(());
    }
    let s = of(storage, txn, t.oid)?;
    let (n, pages) = heap_size(t, rows.iter().map(|r| &r.1));
    let tuples = if n == 0 && s.tuples < 0.0 && !vacuum { -1.0 } else { n as f32 };
    let visible = if vacuum { pages } else { s.visible.min(pages) };
    if (tuples, pages, visible) == (s.tuples, s.pages, s.visible) { Ok(()) } else { store(storage, txn, t.oid, tuples, pages, (visible, s.frozen.min(visible)), s.bytes) }
}

// ----------------------------------------------------------------------
// The size that rows have in PostgreSQL
// ----------------------------------------------------------------------

fn align(n: usize, a: char) -> usize {
    let to = match a {
        'd' => 8,
        'i' => 4,
        's' => 2,
        _ => 1,
    };
    n.div_ceil(to) * to
}

/// VARSIZE of a value of variable length, with its header of four bytes
pub fn var_size(d: &Datum) -> usize {
    match d {
        Datum::Numeric(n) => {
            let s = n.to_string();
            let s = s.trim_start_matches('-');
            if !s.starts_with(|c: char| c.is_ascii_digit()) {
                return 6;
            }
            let (whole, part) = s.split_once('.').unwrap_or((s, ""));
            // digits in base 10000, without the zeros at both ends
            let (whole, scale) = (whole.trim_start_matches('0'), part.len());
            let mut groups: Vec<bool> = Vec::new();
            let head = whole.len() % 4;
            if head > 0 {
                groups.push(whole[..head].bytes().any(|c| c != b'0'));
            }
            groups.extend(whole.as_bytes()[head..].chunks(4).map(|g| g.iter().any(|c| *c != b'0')));
            let weight = groups.len();
            groups.extend(part.as_bytes().chunks(4).map(|g| g.iter().any(|c| *c != b'0')));
            let first = groups.iter().position(|g| *g).unwrap_or(groups.len());
            let digits = groups.iter().rposition(|g| *g).map_or(0, |l| l + 1 - first);
            let weight = weight as i64 - first as i64 - 1;
            4 + if scale <= 63 && (-64..=63).contains(&weight) { 2 } else { 4 } + 2 * digits
        }
        Datum::Text(s) => 4 + s.len(),
        Datum::Bytea(b) => 4 + b.len(),
        // compressed, or a TOAST pointer (18 bytes, once its header is short)
        Datum::Stored(s) => match &s.at {
            crate::storage::toast::Place::Row(b) => 8 + b.len(),
            crate::storage::toast::Place::Chunks { .. } => 21,
        },
        Datum::Geo(g) => crate::adt::geo::size(g),
        Datum::Basic(b) => crate::adt::basic::size(b).0 + if crate::adt::basic::size(b).1.is_none() { 4 } else { 0 },
        Datum::TsVector(v) => v.size(),
        Datum::TsQuery(q) => q.size(),
        Datum::Bit(_) => 8 + d.to_text().map_or(0, |s| s.len().div_ceil(8)),
        Datum::Array(a) => {
            if a.vector {
                return 24 + a.items.iter().map(|i| fixed_size(i).0).sum::<usize>();
            }
            if a.items.is_empty() {
                return 16;
            }
            let mut n = align(16 + 8 * a.ndim(), 'd');
            if a.items.iter().any(Datum::is_null) {
                n = align(n + a.items.len().div_ceil(8), 'd');
            }
            let row = crate::pgcat::type_row(a.elem_oid);
            let al = row.map_or('i', |r| r.align);
            for i in a.items.iter().filter(|i| !i.is_null()) {
                let size = match row.map_or(-1, |r| r.len) {
                    -1 => var_size(i),
                    len => len as usize,
                };
                n = align(align(n, al) + size, al);
            }
            n
        }
        // the type, the bounds and a byte of flags
        Datum::Range(r) => 8 + span_size(r.oid, r.span.iter(), 8) - 8 + 1,
        // the type and the number of ranges, their offsets and flags, bounds
        Datum::Multirange(m) => {
            let n = m.ranges.len();
            let head = 12 + 4 * n.saturating_sub(1) + n;
            let oid = crate::pgcat::get_multirange_range(m.oid);
            if n == 0 { align(12, 'd') } else { span_size(oid, m.ranges.iter(), align(head, range_align(oid))) }
        }
        Datum::Record(r) => {
            let mut n = 24;
            for v in r.vals.iter().filter(|v| !v.is_null()) {
                let (size, al) = fixed_size(v);
                n = align(n, al) + size;
            }
            n
        }
        Datum::Jsonb(j) => {
            use crate::adt::json::Jb;
            // convertToJsonb(): a scalar is in an array of one
            4 + match &**j {
                j @ (Jb::Arr(_) | Jb::Obj(_)) => json_size(j, 0),
                j => json_size(&Jb::Arr(vec![j.clone()]), 0),
            }
        }
        d => 4 + d.to_text().map_or(0, |s| s.len()),
    }
}

fn range_align(oid: u32) -> char {
    crate::pgcat::type_row(crate::pgcat::get_range_subtype(oid)).map_or('i', |r| r.align)
}

/// Where the bounds of ranges end that begin at an offset
fn span_size<'r>(oid: u32, spans: impl Iterator<Item = &'r (crate::adt::rangetypes::Bound, crate::adt::rangetypes::Bound)>, at: usize) -> usize {
    let row = crate::pgcat::type_row(crate::pgcat::get_range_subtype(oid));
    let (len, al) = row.map_or((-1, 'i'), |r| (r.len, r.align));
    spans.flat_map(|(l, u)| [&l.val, &u.val]).flatten().fold(at, |n, v| {
        let (size, al) = match len {
            -1 => match short(var_size(v)) {
                (n, true) => (n, 'c'),
                (n, false) => (n, al),
            },
            len => (len as usize, al),
        };
        align(n, al) + size
    })
}

/// convertJsonbValue(): the bytes that a value takes at an offset
pub fn json_size(j: &crate::adt::json::Jb, at: usize) -> usize {
    use crate::adt::json::Jb;
    let pad = at.next_multiple_of(4) - at;
    let all = |start: usize, items: &mut dyn Iterator<Item = &Jb>| items.fold(start, |n, x| n + json_size(x, n)) - at;
    match j {
        Jb::Null | Jb::Bool(_) => 0,
        Jb::Str(s) => s.len(),
        Jb::Num(n) => pad + var_size(&Datum::Numeric(n.clone())),
        Jb::Arr(v) => all(at + pad + 4 + 4 * v.len(), &mut v.iter()),
        Jb::Obj(v) => all(at + pad + 4 + 8 * v.len() + v.iter().map(|(k, _)| k.len()).sum::<usize>(), &mut v.iter().map(|(_, x)| x)),
    }
}

/// The size of a value whose type is not at hand
fn fixed_size(d: &Datum) -> (usize, char) {
    match d {
        Datum::Bool(_) => (1, 'c'),
        Datum::Int2(_) => (2, 's'),
        Datum::Int4(_) | Datum::Float4(_) | Datum::Date(_) | Datum::Oid(_) | Datum::Reg(..) | Datum::Enum(..) => (4, 'i'),
        Datum::Int8(_) | Datum::Float8(_) | Datum::Time(_) | Datum::Timestamp(_) | Datum::TimestampTz(_) => (8, 'd'),
        Datum::Interval(_) => (16, 'd'),
        Datum::TimeTz(..) => (12, 'd'),
        d => match short(var_size(d)) {
            (n, true) => (n, 'c'),
            (n, false) => (n, 'i'),
        },
    }
}

/// VARATT_CAN_MAKE_SHORT: with a header of one byte
fn short(size: usize) -> (usize, bool) {
    if size - 3 <= 127 { (size - 3, true) } else { (size, false) }
}

/// A value as it is in a heap tuple: its size and alignment
fn stored_size(d: &Datum, ty: &DataType) -> (usize, char) {
    let ty = crate::pgtype::base_type(ty);
    let row = crate::pgcat::type_row(ty.oid());
    match row.map_or(-1, |r| r.len) {
        -1 => {
            let mut n = var_size(d);
            if let (DataType::Char(w), Datum::Text(s)) = (&ty, d) {
                n += (*w as usize).saturating_sub(s.chars().count());
            }
            match short(n) {
                (n, true) => (n, 'c'),
                (n, false) => (n, row.map_or('i', |r| r.align)),
            }
        }
        len => (len.max(1) as usize, row.map_or('i', |r| r.align)),
    }
}

/// estimate_rel_size(): the rows that a table has now, the pages that they
/// would fill, how many rows the planner expects there, and the share of
/// the pages that VACUUM has seen (allvisfrac)
pub fn estimate_size(cat: &Catalog, t: &Table, exact: bool) -> (f64, f64, f64, f64) {
    let mut heap = Heap::default();
    let mut measure = |r: Option<&Row>| {
        if let Some(r) = r {
            heap.add(t, r);
        }
        (heap.rows as f64, heap.pages as f64)
    };
    let size = if t.partitioned() { None } else { cat.storage.0.as_ref().and_then(|s| s.size(t.oid, exact, &mut measure)) };
    let (rows, pages) = size.unwrap_or((0.0, 0.0));
    let mut pages = pages.ceil();
    let stats: Option<&TableStats> = cat.stats.get(&t.oid).map(|s| &**s);
    let known = stats.map_or(-1.0, |s| s.tuples as f64);
    if pages < 10.0 && known < 0.0 && !cat.children.contains_key(&t.oid) {
        pages = 10.0;
    }
    let counted = stats.map_or(0.0, |s| s.pages as f64);
    let density = if known >= 0.0 && counted > 0.0 {
        known / counted
    } else {
        let width = |i: usize| {
            let ty = &t.columns[i].ty;
            stats.and_then(|s| s.column(t, i, false).or_else(|| s.column(t, i, true))).map(|c| c.width).filter(|w| *w > 0).unwrap_or_else(|| crate::selfuncs::type_width(ty.oid(), crate::syscat::typmod_of(ty)))
        };
        (8168 / ((0..t.columns.len()).map(width).sum::<i32>() + 28)).max(1) as f64
    };
    let seen = if pages == 0.0 { 0.0 } else { (stats.map_or(0.0, |s| s.visible as f64) / pages).min(1.0) };
    (rows, pages, if pages == 0.0 { 0.0 } else { (density * pages).round_ties_even() }, seen)
}

/// pg_relation_size() and its relatives: the bytes that the rows of a table
/// would fill in PostgreSQL, those of its indexes here, or both
pub fn relation_size(cat: &Catalog, oid: u32, table: bool, indexes: bool) -> Option<i64> {
    let storage = cat.storage.0.as_ref()?;
    let index = |i: u32| storage.leaves(i).1 as i64 * 8192;
    let Some(t) = cat.tables.values().find(|t| t.oid == oid) else {
        return crate::syscat::is_index(cat, oid).then(|| if table { index(oid) } else { 0 });
    };
    if t.partitioned() {
        return Some(0);
    }
    let mut heap = Heap::default();
    let pages = storage.size(t.oid, false, &mut |r| {
        if let Some(r) = r {
            heap.add(t, r);
        }
        (heap.rows as f64, heap.pages as f64)
    });
    let own = if table { pages.map_or(0.0, |p| p.1.ceil()) as i64 * 8192 } else { 0 };
    Some(own + if indexes { t.indexes.iter().map(|i| index(i.oid)).sum() } else { 0 })
}

/// relpages of an index
pub fn index_pages(cat: &Catalog, t: &Table, oid: u32) -> i32 {
    match (cat.stats.get(&oid), &cat.storage.0) {
        (Some(s), _) => s.pages,
        (None, Some(storage)) if !t.partitioned() => storage.leaves(oid).1.max(1) as i32,
        _ => 0,
    }
}

/// How many rows there are, and the pages that they fill
pub(crate) fn heap_size<'r>(t: &Table, rows: impl Iterator<Item = &'r Row>) -> (usize, i32) {
    let mut h = Heap::default();
    rows.for_each(|r| h.add(t, r));
    (h.rows, h.pages)
}

/// The pages of a table as rows are added at its end
#[derive(Default)]
struct Heap {
    rows: usize,
    pages: i32,
    free: usize,
}

impl Heap {
    fn add(&mut self, t: &Table, r: &Row) {
        const EMPTY: usize = 8192 - 24;
        self.rows += 1;
        let mut size = 0usize;
        let mut nulls = false;
        for (c, d) in t.columns.iter().zip(r) {
            if d.is_null() {
                nulls = true;
                continue;
            }
            let (s, al) = stored_size(d, &c.ty);
            // (a large value moves to the TOAST table)
            size = if s > 2032 { size.next_multiple_of(4) + 18 } else { align(size, al) + s };
        }
        let head = align(23 + if nulls { t.columns.len().div_ceil(8) } else { 0 }, 'd');
        let size = align(head + size, 'd') + 4;
        if self.free < size {
            self.pages += 1;
            self.free = EMPTY;
        }
        self.free = self.free.saturating_sub(size);
    }
}

// ----------------------------------------------------------------------
// ANALYZE
// ----------------------------------------------------------------------

/// default_statistics_target
fn target(info: &SessionInfo) -> usize {
    info.settings.get("default_statistics_target").and_then(|v| v.parse().ok()).unwrap_or(100)
}

/// acquire_sample_rows(): some of the rows that are offered, in their order.
/// Each set of `wanted` rows is as likely as any other
struct Sample {
    wanted: usize,
    seen: usize,
    rows: Vec<(usize, Row)>,
    seed: u64,
}

impl Sample {
    fn new(wanted: usize) -> Sample {
        let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as u64) | 1;
        Sample { wanted, seen: 0, rows: Vec::new(), seed }
    }

    /// The place of the next row: at the end, instead of another one, or
    /// none
    fn place(&mut self) -> Option<usize> {
        self.seen += 1;
        if self.rows.len() < self.wanted {
            return Some(self.rows.len());
        }
        // xorshift64*
        self.seed ^= self.seed >> 12;
        self.seed ^= self.seed << 25;
        self.seed ^= self.seed >> 27;
        let u = (self.seed.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / (1u64 << 53) as f64;
        let k = (u * self.seen as f64) as usize;
        (k < self.wanted).then_some(k)
    }

    fn put(&mut self, at: usize, row: Row) {
        if at == self.rows.len() { self.rows.push((self.seen, row)) } else { self.rows[at] = (self.seen, row) }
    }

    fn done(mut self) -> Vec<Row> {
        self.rows.sort_by_key(|r| r.0);
        self.rows.into_iter().map(|r| r.1).collect()
    }

    /// The rows of a table: some at a time, so that others go on meanwhile
    fn scan(&mut self, storage: &Storage, txn: &Txn, t: &Table, map: Option<&[usize]>, pace: crate::autovacuum::Pace) -> PgResult<Heap> {
        let mut heap = Heap::default();
        let (mut after, mut balance) = (None, 0.0);
        loop {
            let (rows, next) = storage.scan_first(txn, t.oid, after, 500, None)?;
            let pages = heap.pages;
            for r in rows {
                heap.add(t, &r);
                if let Some(at) = self.place() {
                    self.put(at, match map {
                        Some(m) => m.iter().map(|&i| r[i].clone()).collect(),
                        None => r,
                    });
                }
            }
            pace.pause(heap.pages - pages, &mut balance)?;
            let Some(k) = next else { return Ok(heap) };
            after = Some(k);
        }
    }
}

/// The name under which the statistics of a table have those of an
/// expression in one of its indexes
pub fn index_column(index: u32, key: usize) -> String {
    format!("\u{1}{index}/{key}")
}

/// compute_index_stats()
fn expressions(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, rows: &[Row], total: f64, target: usize) -> PgResult<Vec<ColumnStats>> {
    let mut out = Vec::new();
    for i in t.indexes.iter().filter(|i| i.columns.contains(&crate::catalog::EXPR)) {
        let Ok(rule) = cat.index_rules.get(cat, t, i) else { continue };
        let mut found: Vec<Row> = Vec::new();
        for r in rows {
            found.extend(crate::indexing::values(storage, txn, (cat, info), t, i, r)?);
        }
        let share = if rows.is_empty() { 0.0 } else { found.len() as f64 / rows.len() as f64 };
        for k in (0..i.columns.len()).filter(|&k| i.columns[k] == crate::catalog::EXPR && !found.is_empty()) {
            crate::interrupt::check_for_interrupts()?;
            let target = i.more.as_ref().and_then(|m| m.options.get(k)?.target).map_or(target, |n| n as usize);
            out.extend(column(&index_column(i.oid, k), &rule.types[k], found.iter().map(|r| &r[k]), found.len(), total * share, target, false, true));
        }
    }
    Ok(out)
}

/// do_analyze_rel(): `columns`: only these (none: all). The number of rows
/// of the table itself
pub fn analyze(storage: &Storage, txn: &Txn, cat: &Catalog, info: &SessionInfo, t: &Table, columns: &[String], pace: crate::autovacuum::Pace) -> PgResult<Option<i64>> {
    // functions in the expressions of indexes run as the table's owner,
    // whoever analyzes it, and do not look into others' schemas
    // (SetUserIdAndSecContext(), RestrictSearchPath())
    let mut settings = (*info.settings).clone();
    settings.insert("search_path".into(), "pg_catalog, pg_temp".into());
    let owner = cat.sec.owner(crate::acl::CLASS_REL, t.oid);
    let own = SessionInfo { me: info.me.maintains_for(owner), user: cat.sec.role_name(owner), settings: Arc::new(settings), ..info.clone() };
    let info = &own;
    let _path = crate::names::keep();
    crate::names::enter(cat, info);
    let target = target(info);
    // (std_typanalyze() asks for 300 rows for each value to keep)
    let of_indexes = t.indexes.iter().filter_map(|i| i.more.as_ref()).flat_map(|m| m.options.iter().filter_map(|o| o.target));
    let most = t.columns.iter().map(|c| c.tuning.target.map_or(target, |n| n as usize)).chain(of_indexes.map(|n| n as usize)).max().unwrap_or(target);
    let wanted = (300 * most.max(crate::statext::largest_target(cat, t.oid, target))).max(100);
    let mut found: Vec<ColumnStats> = Vec::new();
    let old = of(storage, txn, t.oid)?;
    let (mut tuples, mut pages) = (0.0, 0);
    if !t.partitioned() {
        let mut s = Sample::new(wanted);
        let heap = s.scan(storage, txn, t, None, pace)?;
        (tuples, pages) = (heap.rows as f64, heap.pages);
        let rows = s.done();
        found.extend(columns_of(t, columns, &rows, tuples, target, false)?);
        if columns.is_empty() {
            found.extend(expressions(storage, txn, cat, info, t, &rows, tuples, target)?);
        }
        found.extend(crate::statext::build(storage, txn, cat, info, t, columns, &rows, tuples, target, false)?);
    }
    let family = cat.inheritors(t);
    if family.len() > 1 {
        // acquire_inherited_sample_rows()
        let mut s = Sample::new(wanted);
        for c in family.iter().filter(|c| !c.partitioned()) {
            s.scan(storage, txn, c, t.map_to(c).as_deref(), pace)?;
        }
        let n = s.seen as f64;
        let rows = s.done();
        found.extend(columns_of(t, columns, &rows, n, target, true)?);
        found.extend(crate::statext::build(storage, txn, cat, info, t, columns, &rows, n, target, true)?);
        if t.partitioned() {
            (tuples, pages) = (n, -1);
        }
    }
    let there = |n: &str| crate::statext::object_of(n).is_some_and(|oid| t.indexes.iter().any(|i| i.oid == oid) || crate::statext::of(cat, t.oid).any(|s| s.oid == oid));
    // what is known of other columns stays, and of those without rows now
    let keep = old.columns().iter().filter(|o| (t.column_index(&o.name).is_some() || there(&o.name)) && !found.iter().any(|f| f.name == o.name && f.inherited == o.inherited)).cloned().collect::<Vec<_>>();
    found.extend(keep);
    found.sort_by_key(|c| (t.column_index(&c.name).unwrap_or(usize::MAX), c.inherited));
    let mut bytes = Vec::new();
    found.iter().for_each(|c| write_column(&mut bytes, c));
    let visible = old.visible.min(pages.max(0));
    store(storage, txn, t.oid, tuples as f32, pages, (visible, old.frozen.min(visible)), bytes.into())?;
    // (what was said of the indexes)
    for i in crate::inherit::indexes(t) {
        remove(storage, txn, i.oid)?;
    }
    Ok((!t.partitioned()).then_some(tuples as i64))
}

fn columns_of(t: &Table, only: &[String], rows: &[Row], total: f64, target: usize, inherited: bool) -> PgResult<Vec<ColumnStats>> {
    let mut out = Vec::new();
    if rows.is_empty() {
        return Ok(out);
    }
    for (i, c) in t.columns.iter().enumerate() {
        // (virtual columns are not stored)
        if (!only.is_empty() && !only.contains(&c.name)) || c.generated == Some(crate::generated::VIRTUAL) {
            continue;
        }
        crate::interrupt::check_for_interrupts()?;
        // examine_attribute(): 0 is none
        let target = c.tuning.target.map_or(target, |n| n as usize);
        if target == 0 {
            continue;
        }
        let mut made = column(&c.name, &c.ty, rows.iter().map(|r| r.get(i).unwrap_or(&Datum::Null)), rows.len(), total, target, inherited, false);
        if let (Some(s), Some(n)) = (&mut made, c.tuning.distinct(inherited)) {
            s.distinct = n as _;
        }
        out.extend(made);
    }
    Ok(out)
}

/// compute_scalar_stats(), compute_distinct_stats() and
/// compute_trivial_stats(). `computed`: the values are not from a table,
/// where they have shorter headers
pub fn column<'v>(name: &str, ty: &DataType, values: impl Iterator<Item = &'v Datum> + Clone, sampled: usize, total: f64, target: usize, inherited: bool, computed: bool) -> Option<ColumnStats> {
    let mut s = scalar(name, ty, values.clone(), sampled, total, target, inherited, computed)?;
    // array_typanalyze()
    if let DataType::Array(elem) = crate::pgtype::base_type(ty) {
        let elem = crate::pgtype::base_type(&elem);
        let hashed = || matches!(crate::opclasscmds::default_class(crate::opclasscmds::HASH, elem.oid()), Ok(Some(_)));
        if crate::analyze::has_order(&elem)
            && hashed()
            && let Ok(eq) = crate::pgcat::parse_oper::oper("=", elem.oid(), elem.oid())
        {
            s.slots.extend(crate::arraysel::slots(values, eq.oid, target));
        }
    }
    // ts_typanalyze(): only that
    else if crate::pgtype::base_type(ty) == DataType::TsVector {
        s.slots.clear();
        s.distinct = -(1.0 - s.null_frac);
        s.slots.extend(crate::arraysel::word_slot(values, target));
    }
    Some(s)
}

#[allow(clippy::too_many_arguments)]
fn scalar<'v>(name: &str, ty: &DataType, values: impl Iterator<Item = &'v Datum> + Clone, sampled: usize, total: f64, target: usize, inherited: bool, computed: bool) -> Option<ColumnStats> {
    let base = crate::pgtype::base_type(ty);
    let row = crate::pgcat::type_row(base.oid())?;
    let varlena = row.len == -1;
    let (mut nulls, mut width, mut wide) = (0usize, 0usize, 0usize);
    let mut kept: Vec<(&Datum, usize)> = Vec::new();
    for v in values {
        if v.is_null() {
            nulls += 1;
            continue;
        }
        if varlena {
            let n = if computed { var_size(v) } else { stored_size(v, ty).0 };
            width += n;
            if n > WIDTH_THRESHOLD {
                wide += 1;
                continue;
            }
        }
        kept.push((v, kept.len()));
    }
    let present = sampled - nulls;
    if matches!(base, DataType::Range(_) | DataType::Multirange(_)) {
        return range_column(name, ty, &base, kept.into_iter().map(|k| k.0).collect(), wide, (nulls, sampled, width), target, inherited);
    }
    let mut s = ColumnStats { name: name.to_string(), typ: ty.oid(), inherited, null_frac: 1.0, width: if varlena { 0 } else { row.len as i32 }, distinct: 0.0, slots: vec![] };
    if present == 0 {
        return (nulls > 0).then_some(s);
    }
    s.null_frac = (nulls as f64 / sampled as f64) as f32;
    if varlena {
        s.width = (width as f64 / present as f64) as i32;
    }
    let op = |n: &str| crate::pgcat::parse_oper::oper(n, base.oid(), base.oid()).ok().map(|o| o.oid);
    // (an "=" of a geometric type is in no operator class)
    let Some(eq) = op("=").filter(|_| crate::analyze::has_order(&base)) else { return Some(s) };
    if kept.is_empty() {
        // all of them too wide: thought to be different
        s.distinct = -(1.0 - s.null_frac);
        return Some(s);
    }
    let less = op("<");
    // groups of equal values: where each starts, and how many they are
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut xy = 0.0;
    if less.is_some() {
        kept.sort_by(|a, b| compare_datums(a.0, b.0).then(a.1.cmp(&b.1)));
        for (i, (v, at)) in kept.iter().enumerate() {
            xy += i as f64 * *at as f64;
            match groups.last_mut() {
                Some(g) if compare_datums(kept[g.0].0, v) == Ordering::Equal => g.1 += 1,
                _ => groups.push((i, 1)),
            }
        }
    } else {
        for (i, (v, _)) in kept.iter().enumerate() {
            match groups.iter().position(|g| compare_datums(kept[g.0].0, v) == Ordering::Equal) {
                Some(g) => groups[g].1 += 1,
                None if groups.len() < 2 * target.max(5) => groups.push((i, 1)),
                None => {}
            }
        }
    }
    let distinct = groups.len();
    let mut common: Vec<(usize, usize)> = groups.iter().filter(|g| g.1 > 1).copied().collect();
    let multiple = common.len();
    // the most frequent first, and of those as frequent the first
    common.sort_by_key(|g| std::cmp::Reverse(g.1));
    common.truncate(target);
    let mut d = if multiple == 0 {
        -(1.0 - s.null_frac as f64)
    } else if wide == 0 && multiple == distinct {
        distinct as f64
    } else {
        // Haas and Stokes
        let f1 = (distinct - multiple + wide) as f64;
        let d = f1 + multiple as f64;
        let n = present as f64;
        let all = total * (1.0 - s.null_frac as f64);
        let e = if all > 0.0 { n * d / ((n - f1) + f1 * n / all) } else { 0.0 };
        (e.max(d).min(all) + 0.5).floor()
    };
    s.distinct = d as f32;
    if s.distinct as f64 > 0.1 * total {
        d = -(s.distinct as f64 / total);
        s.distinct = d as f32;
    }
    if !(common.len() == distinct && wide == 0 && s.distinct > 0.0 && common.len() <= target) {
        let counts: Vec<usize> = common.iter().map(|g| g.1).collect();
        common.truncate(worth_keeping(&counts, s.distinct as f64, s.null_frac as f64, sampled, total));
    }
    if !common.is_empty() {
        s.slots.push(Slot { kind: KIND_MCV, op: eq, numbers: common.iter().map(|g| (g.1 as f64 / sampled as f64) as f32).collect(), values: common.iter().map(|g| kept[g.0].0.clone()).collect() });
    }
    let Some(less) = less else { return Some(s) };
    let bounds = (distinct - common.len()).min(target + 1);
    if bounds >= 2 {
        let gone: std::collections::HashSet<usize> = common.iter().map(|g| g.0).collect();
        let rest: Vec<&Datum> = groups.iter().filter(|g| !gone.contains(&g.0)).flat_map(|g| &kept[g.0..g.0 + g.1]).map(|v| v.0).collect();
        let values = (0..bounds).map(|i| rest[i * (rest.len() - 1) / (bounds - 1)].clone()).collect();
        s.slots.push(Slot { kind: KIND_HISTOGRAM, op: less, numbers: vec![], values });
    }
    if kept.len() > 1 {
        let n = kept.len() as f64;
        let x = (n - 1.0) * n / 2.0;
        let x2 = (n - 1.0) * n * (2.0 * n - 1.0) / 6.0;
        let c = (n * xy - x * x) / (n * x2 - x * x);
        s.slots.push(Slot { kind: KIND_CORRELATION, op: less, numbers: vec![c as f32], values: vec![] });
    }
    Some(s)
}

/// What the values of a slot are of, for a column of this type
pub fn slot_type(kind: i16, ty: &DataType) -> DataType {
    match (kind, crate::pgtype::base_type(ty)) {
        (KIND_RANGE_LENGTHS, _) => DataType::Float8,
        (KIND_ELEMENTS, DataType::TsVector) => DataType::Text,
        (KIND_ELEMENTS, base) => base.elem_type().unwrap_or(base),
        (KIND_RANGE_BOUNDS, DataType::Multirange(o)) => DataType::Range(crate::pgcat::get_multirange_range(o)),
        _ => ty.clone(),
    }
}

/// compute_range_stats()
#[allow(clippy::too_many_arguments)]
fn range_column(name: &str, ty: &DataType, base: &DataType, values: Vec<&Datum>, wide: usize, (nulls, sampled, width): (usize, usize, usize), target: usize, inherited: bool) -> Option<ColumnStats> {
    use crate::adt::rangetypes as rt;
    let present = values.len() + wide;
    let mut s = ColumnStats { name: name.to_string(), typ: ty.oid(), inherited, null_frac: 1.0, width: 0, distinct: 0.0, slots: vec![] };
    if present == 0 {
        return (nulls > 0).then_some(s);
    }
    s.null_frac = (nulls as f64 / sampled as f64) as f32;
    s.width = (width as f64 / present as f64) as i32;
    s.distinct = -(1.0 - s.null_frac);
    let oid = if let DataType::Multirange(o) = base { crate::pgcat::get_multirange_range(*o) } else { base.oid() };
    let mut spans: Vec<(rt::Bound, rt::Bound)> = values.iter().filter_map(|v| rt::whole(v)).collect();
    let empty = values.len() - spans.len();
    let mut lengths: Vec<f64> = spans.iter().map(|s| rt::length(oid, s)).collect();
    // so many of them, evenly spread
    fn spread<T: Clone>(v: &[T], target: usize) -> Vec<T> {
        let n = if v.len() > target { target + 1 } else { v.len() };
        if n < 2 { vec![] } else { (0..n).map(|i| v[i * (v.len() - 1) / (n - 1)].clone()).collect() }
    }
    if spans.len() >= 2 {
        // the lower bounds and the upper ones, each in order
        let mut uppers: Vec<rt::Bound> = spans.iter().map(|s| s.1.clone()).collect();
        spans.sort_by(|a, b| rt::cmp_lower(&a.0, &b.0));
        uppers.sort_by(rt::cmp_upper);
        let both: Vec<_> = spans.into_iter().map(|s| s.0).zip(uppers).collect();
        let bounds = spread(&both, target).into_iter().map(|b| rt::range(oid, Some(b))).collect();
        s.slots.push(Slot { kind: KIND_RANGE_BOUNDS, op: 0, numbers: vec![], values: bounds });
    }
    lengths.sort_by(f64::total_cmp);
    let histogram = spread(&lengths, target).into_iter().map(Datum::Float8).collect();
    s.slots.push(Slot { kind: KIND_RANGE_LENGTHS, op: 672, numbers: vec![(empty as f64 / present as f64) as f32], values: histogram });
    Some(s)
}

/// analyze_mcv_list(): how many of the values are more common than those that
/// are not in the list
fn worth_keeping(counts: &[usize], distinct: f64, null_frac: f64, sampled: usize, total: f64) -> usize {
    let mut n = counts.len();
    if sampled as f64 == total || total <= 1.0 {
        return n;
    }
    let distinct = if distinct < 0.0 { -distinct * total } else { distinct };
    let size = sampled as f64;
    while n > 0 {
        let sum: usize = counts[..n - 1].iter().sum();
        let mut selec = (1.0 - sum as f64 / size - null_frac).clamp(0.0, 1.0);
        let others = distinct - (n as f64 - 1.0);
        if others > 1.0 {
            selec /= others;
        }
        let count = counts[n - 1] as f64;
        let k = total * count / size;
        let variance = size * k * (total - k) * (total - size) / (total * total * (total - 1.0));
        if count > selec * size + 2.0 * variance.sqrt() + 0.5 {
            break;
        }
        n -= 1;
    }
    n
}

/// Values as the array that pg_statistic has
pub fn array(values: &[Datum], ty: &DataType) -> Datum {
    ArrayVal::new(values.to_vec(), &crate::pgtype::base_type(ty))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(v: &[Option<i32>]) -> ColumnStats {
        let d: Vec<Datum> = v.iter().map(|x| x.map_or(Datum::Null, Datum::Int4)).collect();
        column("a", &DataType::Int4, d.iter(), d.len(), d.len() as f64, 100, false, false).unwrap()
    }

    #[test]
    fn unique_and_common_values() {
        let s = stats(&(0..1000).map(Some).collect::<Vec<_>>());
        assert_eq!((s.distinct, s.null_frac, s.width), (-1.0, 0.0, 4));
        assert_eq!(s.slot(KIND_HISTOGRAM).unwrap().values.len(), 101);
        assert_eq!(s.correlation(), Some(1.0));
        let s = stats(&[Some(1), Some(1), Some(2), Some(2), Some(2), None]);
        assert_eq!(s.distinct, -(2.0 / 6.0));
        assert_eq!(s.slot(KIND_MCV).unwrap().values, vec![Datum::Int4(2), Datum::Int4(1)]);
        let mut b = Vec::new();
        write_column(&mut b, &s);
        assert_eq!(read_column(&mut codec::Reader::new(&b)), Some(s));
    }

    #[test]
    fn sizes() {
        let n = |s: &str| var_size(&crate::types::datum_from_text(s, &DataType::Numeric(None)).unwrap());
        assert_eq!([n("0"), n("1"), n("10000"), n("12345.678"), n("0.0001")], [6, 8, 8, 12, 8]);
    }
}
