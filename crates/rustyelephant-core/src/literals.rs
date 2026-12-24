//! Literals of dates, times and intervals in stored definitions.
//!
//! PostgreSQL stores an expression after its literals were read: a CHECK
//! (d > '01/02/2020') keeps the date that its author meant. Definitions are
//! stored as text here, and that text would be read again with the DateStyle,
//! TimeZone, IntervalStyle and clock of another session. So a statement that
//! defines something notes what its literals are, and the ones that another
//! session could read in another way are stored as their value in ISO form.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};

use crate::adt::datetime::{DateOrder, IntervalStyle};
use crate::datetime::{ctx, set_ctx, Ctx, Tz};
use crate::error::{code, PgError, PgResult};
use crate::types::{DataType, Datum};

#[derive(Default)]
struct Noted {
    /// a literal, how to store it, and whether DateStyle decides what it is
    dated: BTreeMap<String, (String, bool)>,
    /// those that are also read as a value of another kind
    other: BTreeSet<String>,
}

thread_local! {
    static NOTED: RefCell<Option<Noted>> = const { RefCell::new(None) };
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

/// Notes the literals of a statement until it is dropped
pub struct Noting(bool);

impl Noting {
    /// `defines`: does the statement store definitions? (One inside of
    /// another, in a function, keeps to the outer one's notes.)
    pub fn begin(defines: bool) -> Noting {
        let start = defines && NOTED.with(|n| n.borrow().is_none());
        if start {
            NOTED.with(|n| *n.borrow_mut() = Some(Noted::default()));
        }
        Noting(start)
    }
}

impl Drop for Noting {
    fn drop(&mut self) {
        if self.0 {
            NOTED.with(|n| *n.borrow_mut() = None);
        }
    }
}

/// Can a value of the type contain a date, a time or an interval?
fn has_datetime(ty: &DataType) -> bool {
    match ty {
        DataType::Array(e) => has_datetime(e),
        DataType::Domain(_) => has_datetime(&crate::pgtype::base_type(ty)),
        DataType::Composite(o) => crate::pgtype::row_desc(*o).is_some_and(|d| d.iter().any(|c| has_datetime(&c.1))),
        ty => ty.is_datetime(),
    }
}

/// An input function: `read` turns the literal into a value of the type
pub fn read(s: &str, ty: &DataType, mut read: impl FnMut() -> PgResult<Datum>) -> PgResult<Datum> {
    if INSIDE.with(|i| i.get()) || NOTED.with(|n| n.borrow().is_none()) {
        return read();
    }
    /// also after a panic
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            INSIDE.with(|i| i.set(false));
        }
    }
    INSIDE.with(|i| i.set(true));
    let _reset = Reset;
    let value = read()?;
    note(s, ty, &mut read, &value);
    Ok(value)
}

fn note(s: &str, ty: &DataType, read: &mut impl FnMut() -> PgResult<Datum>, value: &Datum) {
    if !has_datetime(ty) {
        NOTED.with(|n| n.borrow_mut().as_mut().map(|n| n.other.insert(s.to_string())));
        return;
    }
    let own = ctx();
    let others = [
        (DateOrder::Mdy, 0, IntervalStyle::Postgres, 0),
        (DateOrder::Dmy, -12 * 3600, IntervalStyle::SqlStandard, 1 << 50),
        (DateOrder::Ymd, 12 * 3600, IntervalStyle::Postgres, 1 << 51),
    ];
    let mut same = |c: Ctx| {
        set_ctx(c);
        read().is_ok_and(|v| v == *value)
    };
    let fixed = others.iter().all(|&(date_order, off, interval_style, now)| same(Ctx { tz: Tz::Fixed(off, "x".into()), txn_start: now, stmt_start: now, date_order, interval_style, ..own.clone() }));
    if !fixed {
        let by_order = !others.iter().all(|o| same(Ctx { date_order: o.0, ..own.clone() }));
        set_ctx(Ctx { date_style: Default::default(), date_order: Default::default(), interval_style: Default::default(), ..own.clone() });
        let text = value.to_text().unwrap_or_default();
        NOTED.with(|n| n.borrow_mut().as_mut().map(|n| n.dated.insert(s.to_string(), (text, by_order))));
    }
    set_ctx(own);
}

/// The text of a definition as it is to be stored
pub fn settle(definition: &str) -> PgResult<Option<String>> {
    NOTED.with(|n| {
        let n = n.borrow();
        let Some(n) = n.as_ref().filter(|n| !n.dated.is_empty()) else { return Ok(None) };
        let mut out = String::new();
        let mut from = 0;
        for t in crate::scan::tokenize(definition).toks {
            let crate::scan::Token::String(s) = &t.tok else { continue };
            let Some((iso, by_order)) = n.dated.get(s) else { continue };
            if n.other.contains(s) {
                // which of them is the date is not known here
                if !by_order {
                    continue;
                }
                return Err(PgError::new(code::FEATURE_NOT_SUPPORTED, format!("the literal \"{s}\" is used as a date or time and as another type in one definition"))
                    .with_hint(format!("Write the date or time as '{iso}'.")));
            }
            out.push_str(&definition[from..t.pos]);
            out.push_str(&crate::syscat::quote_literal(iso));
            from = t.end;
        }
        if from == 0 {
            return Ok(None);
        }
        out.push_str(&definition[from..]);
        Ok(Some(out))
    })
}
