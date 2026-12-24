//! Diamond-hardened joins: Lookup & Expand (Birler, Kemper, Neumann: "Robust
//! Join Processing with Diamond Hardened Joins", PVLDB 17(11), 2024). Written
//! from the paper; no code of Umbra's or of its artifact is used.
//!
//! A binary hash join does two things at once: it finds out whether a row has
//! a match (Lookup, which can only drop rows) and it produces a row for each
//! match (Expand, which can multiply them). A tree of such joins expands
//! early and drops late, so its intermediate results can be far larger than
//! its inputs and its result. Here all inputs of a join are joined at once:
//!
//! * the rows of a relation are only kept if every relation below it in the
//!   join tree has a match for them (Lookup, while the tables are built and
//!   then for each row of the driver);
//! * the matches are enumerated after that (Expand). If the join is acyclic,
//!   each step of this leads to a row of the result: the work is linear in
//!   the input and the output;
//! * if it has a cycle, an Expand that closes one intersects the matches of
//!   both sides (Expand3), starting from the shorter list.
//!
//! This module knows nothing about rows, types or plans. A join column is a
//! column of dense ids: equal values have equal ids in all the relations. A
//! relation's rows are numbers. So the same code can run over rows, Arrow
//! batches or dictionary-encoded columns.

use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::ops::Range;

/// A join value: equal values of one class have the same id
pub type Id = u32;

/// Which relations share which classes (attributes that must be equal), as
/// a tree over the relations with the driver, the first one of `order`, as
/// its root
#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    /// the classes of each relation
    pub classes: Vec<Vec<usize>>,
    pub parent: Vec<Option<usize>>,
    /// the relations in the order they are bound: parents first
    pub order: Vec<usize>,
    /// for each relation, the classes it shares with its parent
    pub up: Vec<Vec<usize>>,
    /// and those it shares only with other relations bound before it: it
    /// closes a cycle
    pub closing: Vec<Vec<usize>>,
    /// Is the join alpha-acyclic? Then no closing classes are left.
    pub acyclic: bool,
    nclasses: usize,
}

impl Shape {
    /// None if the relations are not connected (a cross product)
    pub fn new(classes: Vec<Vec<usize>>) -> Option<Shape> {
        Shape::rooted(classes, 0)
    }

    /// With relation `root` as the driver
    pub fn rooted(classes: Vec<Vec<usize>>, root: usize) -> Option<Shape> {
        let n = classes.len();
        let nclasses = classes.iter().flatten().max().map_or(0, |m| m + 1);
        let shared = |a: usize, b: usize| classes[a].iter().filter(|c| classes[b].contains(c)).count();
        // Prim's algorithm: a spanning tree with the most shared classes. It
        // is a join tree if the join has one (Bernstein and Goodman; Maier)
        let mut parent = vec![None; n];
        let mut tree = vec![root];
        let mut weight = 0;
        while tree.len() < n {
            let mut best: Option<(usize, usize, usize)> = None;
            for t in (0..n).filter(|t| !tree.contains(t)) {
                for &p in &tree {
                    let w = shared(p, t);
                    if w > best.map_or(0, |b| b.0) {
                        best = Some((w, t, p));
                    }
                }
            }
            let (w, t, p) = best?;
            parent[t] = Some(p);
            weight += w;
            tree.push(t);
        }
        // in a join tree the relations of each class are connected
        let mut uses = vec![0usize; nclasses];
        classes.iter().flatten().for_each(|&c| uses[c] += 1);
        let acyclic = weight == uses.iter().map(|u| u.saturating_sub(1)).sum::<usize>();

        let up: Vec<Vec<usize>> = (0..n)
            .map(|t| parent[t].map_or(vec![], |p: usize| classes[t].iter().copied().filter(|c| classes[p].contains(c)).collect()))
            .collect();
        let mut closing = vec![vec![]; n];
        let mut order = vec![root];
        let mut bound = vec![false; nclasses];
        classes[root].iter().for_each(|&c| bound[c] = true);
        while order.len() < n {
            // one that closes a cycle filters, so it comes first; else the
            // relations stay in the order they were given
            let ready = (0..n).filter(|t| !order.contains(t) && parent[*t].is_some_and(|p| order.contains(&p)));
            let closes = |t: usize| -> Vec<usize> { classes[t].iter().copied().filter(|c| bound[*c] && !up[t].contains(c)).collect() };
            let t = ready.min_by_key(|&t| (closes(t).is_empty(), t))?;
            closing[t] = closes(t);
            classes[t].iter().for_each(|&c| bound[c] = true);
            order.push(t);
        }
        Some(Shape { classes, parent, order, up, closing, acyclic, nclasses })
    }

    pub fn root(&self) -> usize {
        self.order[0]
    }

    pub fn children(&self, r: usize) -> impl Iterator<Item = usize> + '_ {
        (0..self.parent.len()).filter(move |&t| self.parent[t] == Some(r))
    }

    /// Must the id be known already when a row of `r` is added? (A relation
    /// below it has the class: without a match there the row is dropped.)
    pub fn known_below(&self, r: usize, class: usize) -> bool {
        self.children(r).any(|c| self.up[c].contains(&class))
    }
}

/// Integers as hash keys: a multiplication, folded. The seed is random, as
/// the values can come from users.
#[derive(Clone)]
pub struct Mix(u64);

impl Default for Mix {
    fn default() -> Self {
        Mix(std::collections::hash_map::RandomState::new().hash_one(0u8))
    }
}

pub struct MixHasher(u64);

impl BuildHasher for Mix {
    type Hasher = MixHasher;
    fn build_hasher(&self) -> MixHasher {
        MixHasher(self.0)
    }
}

impl Hasher for MixHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes.chunks(8) {
            let mut w = [0; 8];
            w[..b.len()].copy_from_slice(b);
            self.write_u64(u64::from_le_bytes(w));
        }
    }
    fn write_u64(&mut self, v: u64) {
        let m = u128::from(self.0 ^ v) * 0x9E37_79B9_7F4A_7C15_u128;
        self.0 = (m as u64) ^ (m >> 64) as u64;
    }
    fn write_i64(&mut self, v: i64) {
        self.write_u64(v as u64);
    }
}

/// The rows of a relation grouped by some of its classes, in one array: the
/// matches of a key are next to each other, in the relation's order
#[derive(Default)]
struct Index {
    /// more than one class: pairs of codes to codes, class by class
    codes: Vec<HashMap<u64, Id, Mix>>,
    /// group `g` is `rows[starts[g]..starts[g + 1]]`
    starts: Vec<u32>,
    rows: Vec<u32>,
    /// the results each group stands for (for `count`)
    weights: Vec<Option<u64>>,
}

fn pair(a: Id, b: Id) -> u64 {
    u64::from(a) << 32 | u64::from(b)
}

impl Index {
    fn build(cols: &[&[Id]], nrows: usize) -> Index {
        let mut codes = Vec::new();
        let mut group: Vec<Id> = cols[0].to_vec();
        for col in &cols[1..] {
            let mut map: HashMap<u64, Id, Mix> = HashMap::default();
            for (g, &c) in group.iter_mut().zip(*col) {
                let next = map.len() as Id;
                *g = *map.entry(pair(*g, c)).or_insert(next);
            }
            codes.push(map);
        }
        // a counting sort
        let groups = group.iter().max().map_or(0, |&m| m as usize + 1);
        let mut starts = vec![0u32; groups + 1];
        group.iter().for_each(|&g| starts[g as usize + 1] += 1);
        for g in 0..groups {
            starts[g + 1] += starts[g];
        }
        let mut at = starts.clone();
        let mut rows = vec![0u32; nrows];
        for (r, &g) in group.iter().enumerate() {
            rows[at[g as usize] as usize] = r as u32;
            at[g as usize] += 1;
        }
        Index { codes, starts, rows, weights: vec![] }
    }

    fn group(&self, classes: &[usize], cur: &[Id]) -> Option<usize> {
        let mut g = cur[classes[0]];
        for (map, &c) in self.codes.iter().zip(&classes[1..]) {
            g = *map.get(&pair(g, cur[c]))?;
        }
        (g as usize + 1 < self.starts.len()).then_some(g as usize)
    }

    /// Lookup: where the matches are in `rows`
    fn lookup(&self, classes: &[usize], cur: &[Id]) -> Range<usize> {
        match self.group(classes, cur) {
            Some(g) => self.starts[g] as usize..self.starts[g + 1] as usize,
            None => 0..0,
        }
    }
}

struct Relation {
    /// a column of ids for each of its classes
    cols: Vec<Vec<Id>>,
    rows: usize,
}

/// An index that is made when it is first used
struct Slot {
    rel: usize,
    classes: Vec<usize>,
    index: Option<Index>,
}

#[derive(Clone, Copy)]
enum Step {
    /// all the matches of a relation
    Expand { rel: usize, slot: usize },
    /// Expand3: two relations that have a common class besides those they
    /// share with relations bound before
    Expand3 { s: usize, t: usize, s_list: usize, t_list: usize, s_probe: usize, t_probe: usize },
}

/// What is done with the rows
pub trait Consumer {
    type Error;
    /// row `row` of relation `rel` is part of the row being made
    fn bind(&mut self, rel: usize, row: usize);
    /// `rel` and those before it in the shape's order are bound: go on?
    fn check(&mut self, rel: usize) -> Result<bool, Self::Error>;
    /// a row of the result; are more wanted?
    fn emit(&mut self) -> Result<bool, Self::Error>;
}

pub struct Joiner<'s> {
    shape: &'s Shape,
    rels: Vec<Relation>,
    slots: Vec<Slot>,
    /// for each relation, the slot of its index on `up`
    up_slot: Vec<usize>,
    steps: Vec<Step>,
    /// the id of each class in the row being made
    cur: Vec<Id>,
}

impl<'s> Joiner<'s> {
    pub fn new(shape: &'s Shape) -> Self {
        let mut slots: Vec<Slot> = Vec::new();
        let mut slot = |rel: usize, mut classes: Vec<usize>| {
            classes.sort_unstable();
            slots.iter().position(|s| s.rel == rel && s.classes == classes).unwrap_or_else(|| {
                slots.push(Slot { rel, classes, index: None });
                slots.len() - 1
            })
        };
        let n = shape.classes.len();
        let up_slot = (0..n).map(|r| if r == shape.root() { usize::MAX } else { slot(r, shape.up[r].clone()) }).collect();
        let full = |r: usize| -> Vec<usize> { shape.up[r].iter().chain(&shape.closing[r]).copied().collect() };
        let mut steps = Vec::new();
        let mut i = 1;
        while i < n {
            let s = shape.order[i];
            let sf = full(s);
            if let Some(&t) = shape.order.get(i + 1)
                && shape.parent[t] != Some(s)
            {
                // the classes of t that only s binds
                let (common, before): (Vec<usize>, Vec<usize>) = full(t).into_iter().partition(|c| shape.classes[s].contains(c) && !sf.contains(c));
                if !common.is_empty() {
                    let both = sf.iter().chain(&common).copied().collect();
                    steps.push(Step::Expand3 { s, t, s_list: slot(s, sf), t_list: slot(t, before), s_probe: slot(s, both), t_probe: slot(t, full(t)) });
                    i += 2;
                    continue;
                }
            }
            steps.push(Step::Expand { rel: s, slot: slot(s, sf) });
            i += 1;
        }
        let rels = shape.classes.iter().map(|c| Relation { cols: vec![vec![]; c.len()], rows: 0 }).collect();
        Joiner { shape, rels, slots, up_slot, steps, cur: vec![0; shape.nclasses] }
    }

    fn ready(&mut self, slot: usize) {
        let Slot { rel, classes, index } = &mut self.slots[slot];
        if index.is_none() {
            let (r, own) = (&self.rels[*rel], &self.shape.classes[*rel]);
            let cols: Vec<&[Id]> = classes.iter().map(|c| r.cols[own.iter().position(|o| o == c).expect("a class of the relation")].as_slice()).collect();
            *index = Some(Index::build(&cols, r.rows));
        }
    }

    fn find(&mut self, slot: usize) -> Range<usize> {
        self.ready(slot);
        let s = &self.slots[slot];
        s.index.as_ref().expect("just made").lookup(&s.classes, &self.cur)
    }

    fn row(&self, slot: usize, at: usize) -> usize {
        self.slots[slot].index.as_ref().expect("looked up").rows[at] as usize
    }

    /// Lookup in all the relations below `rel`: has a row with these ids
    /// (one for each of its classes) a match in each? They must be complete.
    pub fn survives(&mut self, rel: usize, ids: &[Id]) -> bool {
        let shape = self.shape;
        for (&c, &id) in shape.classes[rel].iter().zip(ids) {
            self.cur[c] = id;
        }
        shape.children(rel).all(|c| !self.find(self.up_slot[c]).is_empty())
    }

    /// Add a row that survives. Relations are filled in the reverse of the
    /// shape's order. False: there are too many.
    #[must_use]
    pub fn push(&mut self, rel: usize, ids: &[Id]) -> bool {
        let r = &mut self.rels[rel];
        if r.rows >= u32::MAX as usize {
            return false;
        }
        r.cols.iter_mut().zip(ids).for_each(|(c, &id)| c.push(id));
        r.rows += 1;
        true
    }

    pub fn is_empty(&self, rel: usize) -> bool {
        self.rels[rel].rows == 0
    }

    /// `survives` for many rows, given as columns of ids: those of `rows`
    /// that do not are taken out
    pub fn survivors(&mut self, rel: usize, cols: &[Vec<Id>], rows: &mut Vec<u32>) {
        let shape = self.shape;
        let own = &shape.classes[rel];
        for c in shape.children(rel) {
            let slot = self.up_slot[c];
            self.ready(slot);
            let Slot { classes, index, .. } = &self.slots[slot];
            let index = index.as_ref().expect("just made");
            if let [class] = classes.as_slice() {
                let ids = &cols[own.iter().position(|o| o == class).expect("a class of both")];
                rows.retain(|&r| index.starts.get(ids[r as usize] as usize..ids[r as usize] as usize + 2).is_some_and(|s| s[0] < s[1]));
            } else {
                let cur = &mut self.cur;
                rows.retain(|&r| {
                    own.iter().zip(cols).for_each(|(&c, ids)| cur[c] = ids[r as usize]);
                    !index.lookup(classes, cur).is_empty()
                });
            }
        }
    }

    /// Lookup in one relation only: `ids` has a column for each class that it
    /// shares with its parent, in the order of the shape's `up`
    pub fn matching(&mut self, child: usize, ids: &[Vec<Id>], rows: &mut Vec<u32>) {
        let slot = self.up_slot[child];
        self.ready(slot);
        let up = &self.shape.up[child];
        let Slot { classes, index, .. } = &self.slots[slot];
        let (index, cur) = (index.as_ref().expect("just made"), &mut self.cur);
        rows.retain(|&r| {
            up.iter().zip(ids).for_each(|(&c, ids)| cur[c] = ids[r as usize]);
            !index.lookup(classes, cur).is_empty()
        });
    }

    /// Add rows that survive
    #[must_use]
    pub fn push_rows(&mut self, rel: usize, cols: &[Vec<Id>], rows: &[u32]) -> bool {
        let r = &mut self.rels[rel];
        if r.rows + rows.len() > u32::MAX as usize {
            return false;
        }
        r.cols.iter_mut().zip(cols).for_each(|(c, ids)| c.extend(rows.iter().map(|&r| ids[r as usize])));
        r.rows += rows.len();
        true
    }

    /// Take the ids of a row of the driver, for `expand` and `count`
    pub fn start(&mut self, cols: &[Vec<Id>], row: u32) {
        for (&c, ids) in self.shape.classes[self.shape.root()].iter().zip(cols) {
            self.cur[c] = ids[row as usize];
        }
    }

    /// Has each row at most one match in each relation? (Joins with the keys
    /// of other tables.) Then `gather` finds them.
    pub fn is_unique(&mut self) -> bool {
        let shape = self.shape;
        shape.acyclic
            && shape.order[1..].iter().all(|&r| {
                let slot = self.up_slot[r];
                self.ready(slot);
                self.slots[slot].index.as_ref().expect("just made").starts.windows(2).all(|w| w[1] - w[0] <= 1)
            })
    }

    /// The matches of rows of the driver that survive, by relation; if
    /// `is_unique`
    pub fn gather(&mut self, cols: &[Vec<Id>], rows: &[u32]) -> Vec<Vec<u32>> {
        let shape = self.shape;
        let mut found: Vec<Vec<u32>> = vec![vec![]; shape.classes.len()];
        found[shape.root()] = rows.to_vec();
        for &r in &shape.order[1..] {
            let p = shape.parent[r].expect("not the root");
            let Slot { classes, index, .. } = &self.slots[self.up_slot[r]];
            let index = index.as_ref().expect("is_unique made it");
            let from = if p == shape.root() { cols } else { &self.rels[p].cols };
            let at = |class: &usize| &from[shape.classes[p].iter().position(|o| o == class).expect("a class of both")];
            let ids: Vec<&Vec<Id>> = classes.iter().map(at).collect();
            found[r] = found[p]
                .iter()
                .map(|&row| {
                    let mut g = ids[0][row as usize];
                    for (map, ids) in index.codes.iter().zip(&ids[1..]) {
                        g = map[&pair(g, ids[row as usize])];
                    }
                    index.rows[index.starts[g as usize] as usize]
                })
                .collect();
        }
        found
    }

    /// The rows of the result for a row of the driver that `survives` has
    /// just been true for. False: no more are wanted.
    pub fn expand<C: Consumer>(&mut self, c: &mut C) -> Result<bool, C::Error> {
        self.step(0, c)
    }

    fn bind<C: Consumer>(&mut self, rel: usize, row: usize, c: &mut C) {
        for (&class, col) in self.shape.classes[rel].iter().zip(&self.rels[rel].cols) {
            self.cur[class] = col[row];
        }
        c.bind(rel, row);
    }

    fn step<C: Consumer>(&mut self, i: usize, c: &mut C) -> Result<bool, C::Error> {
        let Some(&step) = self.steps.get(i) else { return c.emit() };
        match step {
            Step::Expand { rel, slot } => {
                for at in self.find(slot) {
                    let row = self.row(slot, at);
                    self.bind(rel, row, c);
                    if c.check(rel)? && !self.step(i + 1, c)? {
                        return Ok(false);
                    }
                }
            }
            Step::Expand3 { s, t, s_list, t_list, s_probe, t_probe } => {
                let (sl, tl) = (self.find(s_list), self.find(t_list));
                if tl.is_empty() {
                    return Ok(true);
                }
                if sl.len() <= tl.len() {
                    for at in sl {
                        let row = self.row(s_list, at);
                        self.bind(s, row, c);
                        let found = self.find(t_probe);
                        if found.is_empty() || !c.check(s)? {
                            continue;
                        }
                        for at in found {
                            let row = self.row(t_probe, at);
                            self.bind(t, row, c);
                            if c.check(t)? && !self.step(i + 1, c)? {
                                return Ok(false);
                            }
                        }
                    }
                } else {
                    for at in tl {
                        let row = self.row(t_list, at);
                        self.bind(t, row, c);
                        for at in self.find(s_probe) {
                            let row = self.row(s_probe, at);
                            self.bind(s, row, c);
                            if c.check(s)? && c.check(t)? && !self.step(i + 1, c)? {
                                return Ok(false);
                            }
                        }
                    }
                }
            }
        }
        Ok(true)
    }

    /// How many rows `expand` would give, without making them: each group of
    /// matches stands for a number of results, which is computed once.
    /// Only for an acyclic join without other conditions. None: too many.
    pub fn count(&mut self) -> Option<u64> {
        debug_assert!(self.shape.acyclic);
        self.product(self.shape.root())
    }

    /// The product of the weights of the groups below a row of `rel`, whose
    /// ids are in `cur`
    fn product(&mut self, rel: usize) -> Option<u64> {
        let shape = self.shape;
        let mut n = 1u64;
        for c in shape.children(rel) {
            let slot = self.up_slot[c];
            self.weigh(c);
            let s = &self.slots[slot];
            let index = s.index.as_ref().expect("weighed");
            n = n.checked_mul(index.weights[index.group(&s.classes, &self.cur)?]?)?;
        }
        Some(n)
    }

    /// Compute the weights of the groups of `rel` by its parent's classes
    fn weigh(&mut self, rel: usize) {
        let slot = self.up_slot[rel];
        self.ready(slot);
        let index = self.slots[slot].index.as_ref().expect("just made");
        let groups = index.starts.len() - 1;
        if index.weights.len() == groups {
            return;
        }
        // (this runs with the ids of a row above it in `cur`)
        let saved = self.cur.clone();
        let mut weights = Vec::with_capacity(groups);
        for g in 0..groups {
            let index = self.slots[slot].index.as_ref().expect("just made");
            let range = index.starts[g] as usize..index.starts[g + 1] as usize;
            let mut sum = Some(0u64);
            if self.shape.children(rel).next().is_none() {
                sum = Some(range.len() as u64);
            } else {
                for at in range {
                    let row = self.row(slot, at);
                    for (&class, col) in self.shape.classes[rel].iter().zip(&self.rels[rel].cols) {
                        self.cur[class] = col[row];
                    }
                    let n = self.product(rel);
                    sum = sum.zip(n).and_then(|(a, b)| a.checked_add(b));
                }
            }
            weights.push(sum);
        }
        self.cur = saved;
        self.slots[slot].index.as_mut().expect("just made").weights = weights;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as usize % n
        }
    }

    #[derive(Default)]
    struct Collect {
        at: Vec<usize>,
        out: Vec<Vec<usize>>,
        /// rows bound, and the relation that ends a row
        bound: usize,
    }
    impl Consumer for Collect {
        type Error = ();
        fn bind(&mut self, rel: usize, row: usize) {
            self.at[rel] = row;
            self.bound += 1;
        }
        fn check(&mut self, _: usize) -> Result<bool, ()> {
            Ok(true)
        }
        fn emit(&mut self) -> Result<bool, ()> {
            self.out.push(self.at.clone());
            Ok(true)
        }
    }

    type Data = Vec<Vec<Vec<Id>>>;

    /// (rows of the result, their count if acyclic, rows bound)
    fn join(shape: &Shape, data: &Data) -> (Vec<Vec<usize>>, Option<u64>, usize) {
        let mut j = Joiner::new(shape);
        // rows are dropped as the tables are built: their numbers here
        let mut kept = vec![vec![]; data.len()];
        let columns = |r: usize| -> Vec<Vec<Id>> { (0..shape.classes[r].len()).map(|c| data[r].iter().map(|ids| ids[c]).collect()).collect() };
        for &r in shape.order[1..].iter().rev() {
            let mut some: Vec<u32> = (0..data[r].len() as u32).collect();
            j.survivors(r, &columns(r), &mut some);
            for (n, ids) in data[r].iter().enumerate() {
                assert_eq!(j.survives(r, ids), some.contains(&(n as u32)));
                if some.contains(&(n as u32)) {
                    kept[r].push(n);
                }
            }
            assert!(j.push_rows(r, &columns(r), &some));
        }
        let root = shape.root();
        let unique = j.is_unique();
        let mut all: Vec<u32> = (0..data[root].len() as u32).collect();
        j.survivors(root, &columns(root), &mut all);
        let gathered = unique.then(|| j.gather(&columns(root), &all));
        let mut c = Collect { at: vec![0; data.len()], ..Default::default() };
        let mut count = 0;
        for (n, ids) in data[root].iter().enumerate() {
            if j.survives(root, ids) {
                c.at[root] = n;
                assert_eq!(j.expand(&mut c), Ok(true));
                if shape.acyclic {
                    assert!(j.survives(root, ids));
                    count += j.count().unwrap();
                }
            }
        }
        if let Some(g) = gathered {
            let rows: Vec<Vec<usize>> = (0..all.len()).map(|i| g.iter().map(|r| r[i] as usize).collect()).collect();
            assert_eq!(rows, c.out);
        }
        let rows = c.out.iter().map(|r| r.iter().enumerate().map(|(rel, &n)| if rel == root { n } else { kept[rel][n] }).collect()).collect();
        (rows, shape.acyclic.then_some(count), c.bound)
    }

    fn brute(classes: &[Vec<usize>], data: &Data) -> Vec<Vec<usize>> {
        let mut rows: Vec<(Vec<usize>, HashMap<usize, Id>)> = vec![(vec![], HashMap::new())];
        for (own, rel) in classes.iter().zip(data) {
            rows = rows
                .iter()
                .flat_map(|(at, vals)| {
                    rel.iter().enumerate().filter_map(move |(n, ids)| {
                        let mut vals = vals.clone();
                        if own.iter().zip(ids).any(|(&c, &id)| *vals.entry(c).or_insert(id) != id) {
                            return None;
                        }
                        Some(([at.as_slice(), &[n]].concat(), vals))
                    })
                })
                .collect();
        }
        rows.into_iter().map(|r| r.0).collect()
    }

    #[test]
    fn same_as_brute_force() {
        let mut rng = Rng(7);
        let (mut acyclic, mut cyclic, mut found) = (0, 0, 0);
        for _ in 0..20_000 {
            let n = 2 + rng.below(4);
            let nc = 1 + rng.below(5);
            let classes: Vec<Vec<usize>> = (0..n)
                .map(|_| {
                    let k = 1 + rng.below(3);
                    let mut c: Vec<usize> = (0..k).map(|_| rng.below(nc)).collect();
                    c.sort();
                    c.dedup();
                    c
                })
                .collect();
            let Some(shape) = Shape::rooted(classes.clone(), rng.below(n)) else { continue };
            *if shape.acyclic { &mut acyclic } else { &mut cyclic } += 1;
            let dom = 1 + rng.below(5);
            let data: Data = classes.iter().map(|c| (0..rng.below(9)).map(|_| c.iter().map(|_| rng.below(dom) as Id).collect()).collect()).collect();
            let (mut got, count, _) = join(&shape, &data);
            let mut want = brute(&classes, &data);
            if let Some(c) = count {
                assert_eq!(c, want.len() as u64);
            }
            got.sort();
            want.sort();
            found += want.len();
            assert_eq!(got, want, "{shape:?}");
        }
        assert!(acyclic > 500 && cyclic > 500 && found > 10_000, "{acyclic} {cyclic} {found}");
    }

    #[test]
    fn shapes() {
        // a chain, a star, a triangle, a cycle of four
        let s = |c: &[&[usize]]| Shape::new(c.iter().map(|c| c.to_vec()).collect());
        assert!(s(&[&[0], &[0, 1], &[1]]).unwrap().acyclic);
        assert!(s(&[&[0, 1, 2], &[0], &[1], &[2]]).unwrap().acyclic);
        assert!(!s(&[&[0, 1], &[1, 2], &[2, 0]]).unwrap().acyclic);
        assert!(!s(&[&[0, 1], &[1, 2], &[2, 3], &[3, 0]]).unwrap().acyclic);
        // a triangle with a relation that covers it
        assert!(s(&[&[0, 1], &[1, 2], &[2, 0], &[0, 1, 2]]).unwrap().acyclic);
        assert_eq!(s(&[&[0], &[1]]), None);
    }

    /// The diamond: R and S have N matches for each other, T none for most.
    /// Every row bound must end up in the result.
    #[test]
    fn no_dangling_rows() {
        let shape = Shape::new(vec![vec![0], vec![0, 1], vec![1]]).unwrap();
        let n = 1000;
        let data = vec![vec![vec![0]; n], (0..n as Id).map(|i| vec![0, i]).collect(), vec![vec![5]]];
        let (rows, _, bound) = join(&shape, &data);
        assert_eq!((rows.len(), bound), (n, 2 * n));
    }

    /// A hub: each edge list of the triangle has a value with N matches.
    /// Pairwise joins make N * N rows; Expand3 goes by the shorter list.
    #[test]
    fn triangle_of_hubs() {
        let shape = Shape::new(vec![vec![0, 1], vec![1, 2], vec![2, 0]]).unwrap();
        let n = 2000 as Id;
        let star: Vec<Vec<Id>> = (1..=n).flat_map(|i| [vec![0, i], vec![i, 0]]).chain([vec![0, 0]]).collect();
        let (rows, _, bound) = join(&shape, &vec![star.clone(), star.clone(), star]);
        assert_eq!(rows.len(), 3 * n as usize + 1);
        assert!(bound < 40 * n as usize, "{bound}");
    }
}
