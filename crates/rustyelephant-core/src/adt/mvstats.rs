//! Port of src/backend/utils/adt/pg_ndistinct.c and pg_dependencies.c
//! (PostgreSQL 19.0): the text of these two types, as JSON.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California
//!
//! Values are kept as the text that the output functions write.

use crate::adt::json::Event;
use crate::error::{PgError, PgResult, code};

/// STATS_MAX_DIMENSIONS
const MAX_DIMENSIONS: usize = 8;

/// Attribute numbers, of dependencies with the dependent one at the end, and
/// the number of distinct values or the degree
pub type Item = (Vec<i16>, f64);

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Start,
    Item,
    Key,
    AttnumList,
    Attnum,
    Dependency,
    /// of "degree" or "ndistinct"
    Number,
    Complete,
}

struct Parse<'a> {
    str: &'a str,
    /// pg_dependencies, not pg_ndistinct
    deps: bool,
    state: State,
    items: Vec<Item>,
    /// the keys that the item has
    attributes: bool,
    dependency: Option<i16>,
    number: Option<f64>,
    attnums: Vec<i16>,
}

fn list(l: &[i16]) -> String {
    l.iter().map(i16::to_string).collect::<Vec<_>>().join(", ")
}

impl Parse<'_> {
    fn bad<T>(&self, detail: impl Into<String>) -> PgResult<T> {
        let ty = if self.deps { "pg_dependencies" } else { "pg_ndistinct" };
        Err(PgError::new(code::INVALID_TEXT_REPRESENTATION, format!("malformed {ty}: \"{}\"", self.str)).with_detail(detail))
    }

    fn number_key(&self) -> &'static str {
        if self.deps { "degree" } else { "ndistinct" }
    }

    fn event(&mut self, e: Event) -> PgResult<()> {
        match e {
            Event::ObjectStart => self.object_start(),
            Event::ObjectEnd => self.object_end(),
            Event::ArrayStart => match self.state {
                State::AttnumList => {
                    self.state = State::Attnum;
                    Ok(())
                }
                State::Start => {
                    self.state = State::Item;
                    Ok(())
                }
                _ => self.bad("Array has been found at an unexpected location."),
            },
            Event::ArrayEnd => match self.state {
                State::Attnum if !self.attnums.is_empty() => {
                    self.state = State::Key;
                    Ok(())
                }
                State::Attnum => self.bad("The \"attributes\" key must be a non-empty array."),
                _ if !self.items.is_empty() => {
                    self.state = State::Complete;
                    Ok(())
                }
                _ => self.bad("Item array cannot be empty."),
            },
            Event::Element { null: true } => self.bad(if self.state == State::Attnum { "Attribute number array cannot be null." } else { "Item list elements cannot be null." }),
            Event::Element { .. } => Ok(()),
            Event::Field(name) => self.field(name),
            Event::Scalar(token) => self.scalar(token),
        }
    }

    fn object_start(&mut self) -> PgResult<()> {
        match self.state {
            State::Start => self.bad("Initial element must be an array."),
            State::AttnumList => self.bad("Value of \"attributes\" must be an array of attribute numbers."),
            State::Attnum => self.bad("Attribute lists can only contain attribute numbers."),
            State::Dependency => self.bad("Value of \"dependency\" must be an integer."),
            State::Number => self.bad(format!("Value of \"{}\" must be an integer.", self.number_key())),
            State::Key => self.bad("A key was expected."),
            _ => {
                self.state = State::Key;
                Ok(())
            }
        }
    }

    fn object_end(&mut self) -> PgResult<()> {
        let missing = |key: &str| format!("Item must contain \"{key}\" key.");
        if !self.attributes {
            return self.bad(missing("attributes"));
        }
        if self.deps && self.dependency.is_none() {
            return self.bad(missing("dependency"));
        }
        let Some(number) = self.number else { return self.bad(missing(self.number_key())) };
        let n = self.attnums.len();
        if self.deps && !(1..MAX_DIMENSIONS).contains(&n) {
            return self.bad(format!("The \"attributes\" key must contain an array of at least 1 and no more than {} elements.", MAX_DIMENSIONS - 1));
        }
        if !self.deps && !(2..=MAX_DIMENSIONS).contains(&n) {
            return self.bad(format!("The \"attributes\" key must contain an array of at least 2 and no more than {MAX_DIMENSIONS} attributes."));
        }
        let mut at = std::mem::take(&mut self.attnums);
        if let Some(d) = self.dependency {
            if at.contains(&d) {
                return self.bad(format!("Item \"dependency\" with value {d} has been found in the \"attributes\" list."));
            }
            at.push(d);
        }
        self.items.push((at, number));
        (self.attributes, self.dependency, self.number, self.state) = (false, None, None, State::Item);
        Ok(())
    }

    fn field(&mut self, name: &str) -> PgResult<()> {
        let (there, state) = match name {
            "attributes" => (std::mem::replace(&mut self.attributes, true), State::AttnumList),
            "dependency" if self.deps => (self.dependency.is_some(), State::Dependency),
            n if n == self.number_key() => (self.number.is_some(), State::Number),
            _ if self.deps => return self.bad("Only allowed keys are \"attributes\", \"dependency\", and \"degree\"."),
            _ => return self.bad("Only allowed keys are \"attributes\" and \"ndistinct\"."),
        };
        if there {
            return self.bad(format!("Multiple \"{name}\" keys are not allowed."));
        }
        self.state = state;
        Ok(())
    }

    fn scalar(&mut self, token: &str) -> PgResult<()> {
        use crate::adt::numutils::{pg_strtoint16, pg_strtoint32};
        let wrong = |key: &str| format!("Key \"{key}\" has an incorrect value.");
        let possible = |n: i16| n != 0 && n >= -(MAX_DIMENSIONS as i16);
        match self.state {
            State::Attnum => {
                let Ok(n) = pg_strtoint16(token) else { return self.bad(wrong("attributes")) };
                if !possible(n) {
                    return self.bad(format!("Invalid \"attributes\" element has been found: {n}."));
                }
                // valid_subsequent_attnum()
                if let Some(&prev) = self.attnums.last()
                    && !(n < prev && (prev < 0 || n < 0) || prev > 0 && n > prev)
                {
                    return self.bad(format!("Invalid \"attributes\" element has been found: {n} cannot follow {prev}."));
                }
                self.attnums.push(n);
                return Ok(());
            }
            State::Dependency => {
                let Ok(n) = pg_strtoint16(token) else { return self.bad(wrong("dependency")) };
                if !possible(n) {
                    return self.bad(format!("Key \"dependency\" has an incorrect value: {n}."));
                }
                self.dependency = Some(n);
            }
            State::Number => {
                let n = if self.deps { crate::types::datum_from_text(token, &crate::types::DataType::Float8).ok().and_then(|d| d.as_f64()) } else { pg_strtoint32(token).ok().map(f64::from) };
                let Some(n) = n else { return self.bad(wrong(self.number_key())) };
                self.number = Some(n);
            }
            _ => return self.bad("Unexpected scalar has been found."),
        }
        self.state = State::Key;
        Ok(())
    }
}

/// The items of a value
pub fn items(s: &str, deps: bool) -> PgResult<Vec<Item>> {
    let mut p = Parse { str: s, deps, state: State::Start, items: vec![], attributes: false, dependency: None, number: None, attnums: vec![] };
    let mut failed = None;
    let read = crate::adt::json::events(s, &mut |e| {
        p.event(e).inspect_err(|e| failed = Some(e.clone()))
    });
    if let Some(e) = failed {
        return Err(e);
    }
    if read.is_err() {
        return p.bad("Input data must be valid JSON.");
    }
    // build_mvndistinct(), build_mvdependencies()
    for (i, (at, _)) in p.items.iter().enumerate() {
        if p.items[..i].iter().any(|o| o.0 == *at) {
            return match at.split_last() {
                Some((d, at)) if deps => p.bad(format!("Duplicated \"attributes\" array has been found: [{}] for key \"dependency\" and value {d}.", list(at))),
                _ => p.bad(format!("Duplicated \"attributes\" array has been found: [{}].", list(at))),
            };
        }
    }
    if !deps {
        let most = p.items.iter().map(|i| i.0.len()).max().unwrap_or(0);
        let whole = p.items.iter().find(|i| i.0.len() == most).map_or(&[][..], |i| &i.0);
        if let Some(i) = p.items.iter().find(|i| !i.0.iter().all(|a| whole.contains(a))) {
            return p.bad(format!("\"attributes\" array [{}] must be a subset of array [{}].", list(&i.0), list(whole)));
        }
    }
    Ok(p.items)
}

/// pg_ndistinct_out() and pg_dependencies_out()
pub fn text(items: &[Item], deps: bool) -> String {
    // %f
    let degree = |n: f64| match n {
        _ if n.is_nan() => "NaN".to_string(),
        _ if n.is_infinite() => format!("{}Infinity", if n < 0.0 { "-" } else { "" }),
        _ => format!("{n:.6}"),
    };
    let one = |(at, n): &Item| match at.split_last() {
        Some((d, at)) if deps => format!("{{\"attributes\": [{}], \"dependency\": {d}, \"degree\": {}}}", list(at), degree(*n)),
        _ => format!("{{\"attributes\": [{}], \"ndistinct\": {}}}", list(at), *n as i32),
    };
    format!("[{}]", items.iter().map(one).collect::<Vec<_>>().join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn to_and_fro() {
        let s = "[{\"attributes\": [1, 3, -1], \"ndistinct\": 11}, {\"attributes\": [3, -1], \"ndistinct\": -1}]";
        assert_eq!(text(&items(s, false).unwrap(), false), s);
        let s = "[{\"attributes\": [2], \"dependency\": -1, \"degree\": 0.500000}]";
        assert_eq!(items(s, true).unwrap(), [(vec![2, -1], 0.5)]);
        assert_eq!(text(&items(s, true).unwrap(), true), s);
        let detail = |s: &str| items(s, true).unwrap_err().detail.unwrap();
        assert_eq!(detail("[{\"attributes\": [2, 1]"), "Invalid \"attributes\" element has been found: 1 cannot follow 2.");
        assert_eq!(detail("[{\"attributes\": [-2, 1]"), "Invalid \"attributes\" element has been found: 1 cannot follow -2.");
        assert_eq!(detail("[1]x"), "Unexpected scalar has been found.");
        assert_eq!(detail("[1 x"), "Input data must be valid JSON.");
    }
}
