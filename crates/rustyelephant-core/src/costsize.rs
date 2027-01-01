//! What a plan costs: a port of the formulas of
//! src/backend/optimizer/path/costsize.c, of btcostestimate() and
//! genericcostestimate() (selfuncs.c), and of the sizes of hash tables that
//! nodeHash.c and nodeAgg.c choose.
//!
//! Costs are in the units of seq_page_cost. The functions take the numbers
//! that PostgreSQL's take from its paths.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::nodes::Node;
use crate::selfuncs::{array_length, children, function_cost, operator_function, strip};
pub use crate::selfuncs::clamp_row_est;

const BLCKSZ: f64 = 8192.0;

/// The settings that the formulas use
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub seq_page: f64,
    pub random_page: f64,
    pub cpu_tuple: f64,
    pub cpu_index_tuple: f64,
    pub cpu_operator: f64,
    /// min_eager_agg_group_size
    pub min_group: f64,
    /// in pages
    pub cache: f64,
    /// in bytes
    pub work_mem: f64,
    pub hash_mem: f64,
    /// parallel_setup_cost, parallel_tuple_cost
    pub parallel_setup: f64,
    pub parallel_tuple: f64,
    /// max_parallel_workers_per_gather
    pub workers: u32,
    /// min_parallel_table_scan_size, min_parallel_index_scan_size, in pages
    pub least_table: f64,
    pub least_index: f64,
    /// parallel_leader_participation
    pub leads: bool,
    /// of a node that several processes run: into how many parts its work
    /// is divided (get_parallel_divisor()); see [`Config::shared`]
    divisor: f64,
    /// Parallel Hash: the planned workers
    makers: f64,
}

/// A size setting (a number of `unit` bytes, or with a unit) in bytes
pub fn memory_setting(v: &str, unit: f64) -> Option<f64> {
    let v = v.trim();
    let at = v.find(|c: char| c.is_ascii_alphabetic()).unwrap_or(v.len());
    let n: f64 = v[..at].trim().parse().ok()?;
    Some(
        n * match v[at..].trim() {
            "" => unit,
            "B" => 1.0,
            "kB" => 1024.0,
            "MB" => 1048576.0,
            "GB" => 1073741824.0,
            "TB" => 1099511627776.0,
            _ => return None,
        },
    )
}

impl Config {
    pub fn new(setting: &dyn Fn(&str) -> Option<String>) -> Config {
        let num = |name: &str, default: f64| setting(name).and_then(|v| v.trim().parse().ok()).unwrap_or(default);
        let mem = |name: &str, unit: f64, default: f64| setting(name).and_then(|v| memory_setting(&v, unit)).unwrap_or(default);
        let work_mem = mem("work_mem", 1024.0, 4194304.0);
        Config {
            seq_page: num("seq_page_cost", 1.0),
            random_page: num("random_page_cost", 4.0),
            cpu_tuple: num("cpu_tuple_cost", 0.01),
            cpu_index_tuple: num("cpu_index_tuple_cost", 0.005),
            cpu_operator: num("cpu_operator_cost", 0.0025),
            min_group: num("min_eager_agg_group_size", 8.0),
            cache: mem("effective_cache_size", BLCKSZ, 4294967296.0) / BLCKSZ,
            work_mem,
            hash_mem: work_mem * num("hash_mem_multiplier", 2.0),
            parallel_setup: num("parallel_setup_cost", 1000.0),
            parallel_tuple: num("parallel_tuple_cost", 0.1),
            workers: num("max_parallel_workers_per_gather", 2.0) as u32,
            least_table: mem("min_parallel_table_scan_size", BLCKSZ, 8388608.0) / BLCKSZ,
            least_index: mem("min_parallel_index_scan_size", BLCKSZ, 524288.0) / BLCKSZ,
            leads: !matches!(setting("parallel_leader_participation").map(|v| v.to_lowercase()).as_deref(), Some("off" | "false" | "0" | "no")),
            divisor: 1.0,
            makers: 0.0,
        }
    }

    /// get_parallel_divisor()
    pub fn divisor(&self, workers: u32) -> f64 {
        if workers == 0 {
            return 1.0;
        }
        let n = workers as f64;
        if self.leads { n + (1.0 - 0.3 * n).max(0.0) } else { n }
    }

    /// The same for a scan that so many workers share
    pub fn shared(&self, workers: u32) -> Config {
        Config { divisor: self.divisor(workers), ..self.clone() }
    }

    /// The same for a hash join whose table so many workers make together
    pub fn hashed(&self, workers: u32) -> Config {
        Config { divisor: self.divisor(workers), makers: workers as f64, ..self.clone() }
    }

    /// The rows that each of them gets
    pub fn part(&self, rows: f64, workers: u32) -> f64 {
        if workers == 0 { rows } else { clamp_row_est(rows / self.divisor(workers)) }
    }

    /// compute_gather_rows()
    pub fn gathered(&self, rows: f64, workers: u32) -> f64 {
        clamp_row_est(rows * self.divisor(workers))
    }

    /// compute_parallel_worker(), of a table with that many pages to read, or
    /// (and) of an index. `asked`: its storage parameter; `child`: a partition
    pub fn workers_for(&self, asked: Option<u32>, child: bool, table: Option<f64>, index: Option<f64>) -> u32 {
        if let Some(n) = asked {
            return n.min(self.workers);
        }
        if !child && (table.is_some_and(|p| p < self.least_table) || index.is_some_and(|p| p < self.least_index)) {
            return 0;
        }
        let count = |pages: f64, least: f64| {
            let (mut n, mut limit) = (1, least.floor().max(1.0));
            while pages >= limit * 3.0 && limit < 715827882.0 {
                n += 1;
                limit *= 3.0;
            }
            n
        };
        let (t, i) = (table.map(|p| count(p, self.least_table)), index.map(|p| count(p, self.least_index)));
        match (t, i) {
            (Some(a), Some(b)) => a.min(b),
            (a, b) => a.or(b).unwrap_or(0),
        }
        .min(self.workers)
    }

    /// cost_gather(), cost_gather_merge(): of a plan that `workers` run
    pub fn gather(&self, input: Cost, workers: u32, merge: bool, rows: f64) -> Cost {
        if !merge {
            let startup = input.startup + self.parallel_setup;
            return Cost { startup, total: startup + input.total - input.startup + self.parallel_tuple * rows, rows, width: input.width };
        }
        let n = workers as f64 + 1.0;
        let compare = 2.0 * self.cpu_operator;
        let startup = compare * n * n.log2() + self.parallel_setup;
        let run = rows * compare * n.log2() + self.cpu_operator * rows + self.parallel_tuple * rows * 1.05;
        Cost { startup: startup + input.startup, total: startup + run + input.total, rows, width: input.width }
    }

    /// cost_append() of a Parallel Append: what its parts cost, with their
    /// workers, and the first `alone` of them are each run by one process
    pub fn parallel_append(&self, parts: &[(Cost, u32)], alone: usize, workers: u32) -> Cost {
        let d = self.divisor(workers);
        let mut c = Cost::default();
        for (i, (p, w)) in parts.iter().enumerate() {
            if i == 0 {
                c.startup = p.startup;
            } else if i < workers as usize {
                c.startup = c.startup.min(p.startup);
            }
            if i < alone {
                c.rows += p.rows / d;
            } else {
                c.rows += p.rows * (self.divisor(*w) / d);
                c.total += p.total;
            }
            c.rows = clamp_row_est(c.rows);
        }
        // append_nonpartial_cost()
        let n = alone.min(workers as usize);
        let mut all: Vec<f64> = parts[..n].iter().map(|p| p.0.total).collect();
        let mut least = n.wrapping_sub(1);
        for p in &parts[n..alone] {
            all[least] += p.0.total;
            least = (0..n).fold(0, |m, i| if all[i] < all[m] { i } else { m });
        }
        c.total += all.into_iter().fold(0.0, f64::max);
        c.total += self.cpu_tuple * 0.5 * c.rows;
        c
    }
}

/// QualCost, and that of a target list
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Qual {
    pub startup: f64,
    pub per_tuple: f64,
}

impl std::ops::Add for Qual {
    type Output = Qual;
    fn add(self, o: Qual) -> Qual {
        Qual { startup: self.startup + o.startup, per_tuple: self.per_tuple + o.per_tuple }
    }
}

impl std::iter::Sum for Qual {
    fn sum<I: Iterator<Item = Qual>>(i: I) -> Qual {
        i.fold(Qual::default(), |a, b| a + b)
    }
}

/// What a plan node is expected to do
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Cost {
    pub startup: f64,
    pub total: f64,
    pub rows: f64,
    pub width: i32,
}

/// A Memoize node
#[derive(Debug, Clone, Copy, Default)]
pub struct Memoized {
    pub cost: Cost,
    /// to read it again (startup, total)
    pub again: (f64, f64),
    pub capacity: f64,
    pub distinct: f64,
    pub hit: f64,
}

/// An index, as btcostestimate() sees it
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexSize {
    pub pages: f64,
    pub tuples: f64,
    /// levels above the leaves
    pub height: f64,
}

fn maxalign(n: f64) -> f64 {
    (n / 8.0).ceil() * 8.0
}

/// relation_byte_size()
pub fn byte_size(tuples: f64, width: i32) -> f64 {
    tuples * (maxalign(width as f64) + 24.0)
}

fn pages(tuples: f64, width: i32) -> f64 {
    (byte_size(tuples, width) / BLCKSZ).ceil()
}

impl Config {
    fn ops(&self, n: f64) -> Qual {
        Qual { startup: 0.0, per_tuple: n * self.cpu_operator }
    }

    /// cost_qual_eval_walker(). `subplan`: the cost of a subquery, by the
    /// text that names it, and what is asked of its rows (ANY, ALL)
    pub fn expr(&self, n: &Node, est: &crate::selfuncs::Estimator, subplan: &dyn Fn(&str, Option<&str>) -> Qual) -> Qual {
        let one = |n: &Node| self.expr(n, est, subplan);
        let below = |n: &Node| children(n).iter().map(one).sum::<Qual>();
        match n {
            Node::Var { .. } | Node::Const { .. } | Node::Param { .. } | Node::Below(_) | Node::Partial(..) | Node::Aggref { .. } | Node::WindowFunc { .. } | Node::Over { .. } => Qual::default(),
            Node::Raw(s, _) => subplan(s, None),
            Node::Any(kind, test) => {
                let mut text = None;
                let bare = (**test).clone().map(&mut |x| match x {
                    Node::Raw(s, ty) if s.contains("SubPlan ") => {
                        text.get_or_insert(s.clone());
                        Some(Node::Raw(String::new(), ty.clone()))
                    }
                    _ => None,
                });
                one(&bare) + text.map_or(Qual::default(), |t| subplan(&t, Some(kind)))
            }
            Node::FuncExpr { funcid, .. } => below(n) + self.ops(function_cost(*funcid)),
            Node::Call { name, .. } => below(n) + self.ops(crate::pgcat::procs_called(name).first().map_or(1.0, |p| function_cost(p.oid))),
            Node::OpExpr { opno, .. } | Node::DistinctExpr { opno, .. } | Node::NullIfExpr { opno, .. } => below(n) + self.ops(function_cost(operator_function(*opno))),
            Node::ScalarArrayOpExpr { opno, args, .. } => {
                let each = function_cost(operator_function(*opno));
                let len = args.get(1).map_or(10.0, |a| array_length(a, Some(est)));
                let constant = match args.get(1).map(strip) {
                    Some(Node::Const { .. }) => true,
                    Some(Node::ArrayExpr { elements, .. }) => elements.iter().all(|e| matches!(e, Node::Const { .. })),
                    _ => false,
                };
                // convert_saop_to_hashed_saop(): a long list of constants
                if len >= 9.0 && constant {
                    return below(n) + self.ops(2.0 * each) + Qual { startup: len * self.cpu_operator, per_tuple: 0.0 };
                }
                below(n) + self.ops(each * len * 0.5)
            }
            Node::GroupingFunc { .. } => self.ops(1.0),
            Node::CoerceViaIO { .. } => below(n) + self.ops(2.0),
            Node::ArrayCoerceExpr { arg, elem, .. } => {
                let e = one(elem);
                one(arg) + Qual { startup: e.startup, per_tuple: e.per_tuple * array_length(arg, Some(est)) }
            }
            Node::RowCompare { ops, .. } => {
                let sides = |n: &Node| children(n).iter().map(one).sum::<Qual>();
                ops.iter().map(sides).sum::<Qual>() + self.ops(ops.len() as f64)
            }
            Node::MinMaxExpr { .. } | Node::SqlValueFunction { .. } | Node::CoerceToDomain { .. } => below(n) + self.ops(1.0),
            n => below(n),
        }
    }

    /// The merge join of two inputs in order (with the costs of sorting, if
    /// they are). `range`: which shares of the rows of each side are read
    /// before the first match and until the last; `once`: the inner side is
    /// never read again; `marks`: it can be, without being kept. Returns
    /// also whether it is kept; `keep`: whether that is settled already
    #[allow(clippy::too_many_arguments)]
    pub fn merge_join(&self, outer: Cost, inner: Cost, range: [f64; 4], merge: Qual, rest: Qual, pairs: f64, once: bool, marks: bool, sorted: bool, material: bool, keep: Option<bool>, rows: f64) -> (Cost, bool) {
        let (n, m) = (outer.rows.max(1.0), inner.rows.max(1.0));
        let (oskip, iskip) = ((n * range[0]).round_ties_even(), (m * range[2]).round_ties_even());
        let (orows, irows) = (clamp_row_est(n * range[1]), clamp_row_est(m * range[3]));
        let (os, oe, is, ie) = (oskip / n, orows / n, iskip / m, irows / m);
        let (orun, irun) = (outer.total - outer.startup, inner.total - inner.startup);
        let mut startup = outer.startup + orun * os;
        startup += inner.startup + irun * is;
        let mut run = orun * (oe - os);
        let inner_run = irun * (ie - is);
        let again = if once { 0.0 } else { (pairs - m).max(0.0) };
        let ratio = 1.0 + again / irows;
        let (bare, mat) = (inner_run * ratio, inner_run + self.cpu_operator * irows * ratio);
        let keep = keep.unwrap_or(!once && ((material && mat < bare) || (!sorted && !marks) || (material && sorted && byte_size(m, inner.width) > self.work_mem)));
        run += if keep { mat } else { bare };
        startup += merge.startup;
        startup += merge.per_tuple * (oskip + iskip * ratio);
        run += merge.per_tuple * ((orows - oskip) + (irows - iskip) * ratio);
        startup += rest.startup;
        run += (self.cpu_tuple + rest.per_tuple) * pairs;
        (Cost { startup, total: startup + run, rows, width: 0 }, keep)
    }

    /// cost_seqscan(), and with no pages the scans of what is in memory
    pub fn seq_scan(&self, table: (f64, f64), per_row: f64, qual: Qual, rows: f64) -> Cost {
        let (tuples, pages) = table;
        Cost { startup: qual.startup, total: qual.startup + (per_row + qual.per_tuple) * tuples / self.divisor + self.seq_page * pages, rows, width: 0 }
    }

    /// index_pages_fetched(): Mackert and Lohman's formula
    pub fn pages_fetched(&self, tuples: f64, pages: f64, index_pages: f64) -> f64 {
        let t = pages.max(1.0);
        let total = (t + index_pages).max(1.0);
        let b = (self.cache * t / total).ceil().max(1.0);
        if t <= b {
            let p = 2.0 * t * tuples / (2.0 * t + tuples);
            return if p >= t { t } else { p.ceil() };
        }
        let limit = 2.0 * t * b / (2.0 * t - b);
        if tuples <= limit { 2.0 * t * tuples / (2.0 * t + tuples) } else { b + (tuples - limit) * (t - b) / t }.ceil()
    }

    /// btcostestimate(): (startup, total) of finding `found` entries (in
    /// each of `scans` searches), repeated `loops` times, and the pages read
    #[allow(clippy::too_many_arguments)]
    pub fn btree(&self, ix: IndexSize, found: f64, scans: f64, quals: usize, args: Qual, loops: f64) -> (f64, f64, f64) {
        let found = found.min(ix.tuples).max(1.0);
        let leaves = if ix.pages > 1.0 && ix.tuples > 1.0 { (found * (ix.pages - 1.0) / ix.tuples).ceil() } else { 1.0 };
        let mut total = if scans * loops > 1.0 {
            self.pages_fetched(leaves * scans * loops, ix.pages, ix.pages) * self.random_page / loops
        } else {
            leaves * self.random_page
        };
        let args = args.startup + args.per_tuple;
        let mut startup = args;
        total += args;
        total += found * scans * (self.cpu_index_tuple + self.cpu_operator * quals as f64);
        if ix.tuples > 1.0 {
            let descent = (ix.tuples.ln() / 2f64.ln()).ceil() * self.cpu_operator;
            startup += descent;
            total += scans * descent;
        }
        let descent = (ix.height + 1.0) * 50.0 * self.cpu_operator;
        startup += descent;
        total += scans * descent;
        (startup, total, leaves)
    }

    /// gincostestimate(): of an index with so many keys for a row. `search`:
    /// how many keys are looked for (None: all), and how many of them are found
    /// by their beginning. The pages and entries of
    /// PostgreSQL's index are guessed: one key in four is new
    pub fn gin(&self, tuples: f64, per_row: f64, search: Option<(f64, f64)>, quals: usize, share: f64, loops: f64) -> (f64, f64) {
        let keys = tuples * per_row;
        let entries = (keys / 4.0).ceil().max(1.0);
        let entry_pages = (entries * 24.0 / 8192.0).ceil().max(1.0);
        let data_pages = (keys * 3.0 / 8192.0).ceil();
        let (search, partial) = search.unwrap_or((entries, 0.0));
        // (a key and its beginning count once each)
        let exact = search - (partial / 100.0);
        let partial = (partial / entries).min(1.0);
        let page_cpu = 50.0 * self.cpu_operator;
        let mut fetched = (search * entry_pages.powf(0.15).round_ties_even()).ceil() + (entry_pages * partial).ceil();
        let posting = (data_pages * partial).ceil();
        let mut startup = 0.0;
        if entries > 1.0 {
            startup += (entries.ln() / 2f64.ln()).ceil() * self.cpu_operator * search;
        }
        let mut total = startup;
        startup += (fetched + posting) * page_cpu;
        total += fetched * page_cpu;
        let again = |n: f64, pages: f64| if loops > 1.0 { self.pages_fetched(n * loops, pages, pages) / loops } else { n };
        fetched = again(fetched, entry_pages);
        startup += (fetched + again(posting, data_pages)) * self.random_page;
        let mut data = (data_pages * exact / entries).ceil().max((share * tuples / (8192.0 / 3.0)).ceil());
        startup += page_cpu * search;
        total += data * page_cpu;
        data = again(data, data_pages);
        total += startup + data * self.random_page;
        total += search * self.cpu_operator * quals as f64;
        total += tuples * share * self.cpu_index_tuple;
        (startup, total)
    }

    /// brincostestimate(): the cost, and the share of the table in the ranges
    /// that have to be read. `share`: of the rows that match
    pub fn brin(&self, table_pages: f64, per_range: f64, width: f64, share: f64, correlation: f64, args: Qual, loops: f64) -> ((f64, f64), f64) {
        let ranges = (table_pages / per_range).ceil().max(1.0);
        let map = (ranges / 1360.0).floor() + 1.0;
        let pages = 1.0 + map + (ranges * width / 8192.0).ceil();
        let least = (ranges * share).ceil();
        let found = if correlation.abs() < 1e-10 { ranges } else { (least / correlation.abs()).min(ranges) };
        // (brinGetStats() leaves out one page of the map)
        let map = map - 1.0;
        let startup = self.seq_page * map * loops + args.startup + args.per_tuple;
        let total = startup + self.random_page * (pages - map) * loops + 0.1 * self.cpu_operator * found * per_range;
        ((startup, total), (found / ranges).clamp(0.0, 1.0))
    }

    /// gistcostestimate(), spgcostestimate() and hashcostestimate()
    pub fn other_index(&self, method: u32, ix: IndexSize, found: f64, quals: usize, args: Qual, loops: f64) -> (f64, f64) {
        let hash = method == crate::opclasscmds::HASH;
        // (no page above the others, or the one of a hash index)
        let pages = if hash { ix.pages } else { (ix.pages - 1.0).max(1.0) };
        let upper = if hash { 1.0 } else { 0.0 };
        let found = found.min(ix.tuples).max(1.0);
        let read = if pages > upper && ix.tuples > 1.0 { (found * (pages - upper) / ix.tuples).ceil() } else { 1.0 };
        let read = if loops > 1.0 { self.pages_fetched(read * loops, ix.pages, ix.pages) / loops } else { read };
        let mut startup = args.startup + args.per_tuple;
        let mut total = startup + read * self.random_page + found * (self.cpu_index_tuple + self.cpu_operator * quals as f64);
        if !hash {
            let height = if pages > 1.0 { (pages.ln() / 100f64.ln()).trunc() } else { 0.0 };
            let mut descent = (height + 1.0) * 50.0 * self.cpu_operator;
            if ix.tuples > 1.0 {
                descent += ix.tuples.ln().ceil() * self.cpu_operator;
            }
            startup += descent;
            total += descent;
        }
        (startup, total)
    }

    /// cost_index(): the rows of a table that `index` finds
    #[allow(clippy::too_many_arguments)]
    pub fn index_scan(&self, table: (f64, f64), index: (f64, f64), ix: IndexSize, share: f64, correlation: f64, qual: Qual, loops: f64, rows: f64, unseen: f64) -> Cost {
        let (tuples, pages) = table;
        let fetched = clamp_row_est(share * tuples);
        // (an index-only scan looks at the pages that are not all-visible)
        let read = |p: f64| if unseen < 1.0 { (p * unseen).ceil() } else { p };
        let (most, least);
        if loops > 1.0 {
            most = read(self.pages_fetched(fetched * loops, pages, ix.pages)) * self.random_page / loops;
            least = read(self.pages_fetched((share * pages).ceil() * loops, pages, ix.pages)) * self.random_page / loops;
        } else {
            most = read(self.pages_fetched(fetched, pages, ix.pages)) * self.random_page;
            let p = read((share * pages).ceil());
            least = if p > 0.0 { self.random_page + (p - 1.0) * self.seq_page } else { 0.0 };
        }
        let startup = index.0 + qual.startup;
        let mut run = index.1 - index.0;
        run += most + correlation * correlation * (least - most);
        run += (self.cpu_tuple + qual.per_tuple) * fetched / self.divisor;
        Cost { startup, total: startup + run, rows, width: 0 }
    }

    /// cost_bitmap_heap_scan(), over a scan of one index that costs `index`
    pub fn bitmap_scan(&self, table: (f64, f64), index: f64, index_pages: f64, share: f64, qual: Qual, loops: f64, rows: f64) -> Cost {
        let (tuples, pages) = table;
        let mut fetched = clamp_row_est(share * tuples);
        let t = pages.max(1.0);
        let mut read = 2.0 * t * fetched / (2.0 * t + fetched);
        let heap = read.min(pages);
        if loops > 1.0 {
            read = self.pages_fetched(fetched * loops, pages, index_pages) / loops;
        }
        read = if read >= t { t } else { read.ceil() };
        // tbm_calculate_entries(): pages that the bitmap has every row of
        let entries = (self.work_mem / 64.0).floor().max(16.0);
        if entries < heap {
            let lossy = (heap - entries / 2.0).max(0.0);
            fetched = clamp_row_est(share * ((heap - lossy) / heap) * tuples + lossy / heap * tuples);
        }
        let per_page = if read >= 2.0 { self.random_page - (self.random_page - self.seq_page) * (read / t).sqrt() } else { self.random_page };
        let startup = index + qual.startup;
        Cost { startup, total: startup + read * per_page + (self.cpu_tuple + qual.per_tuple) * fetched / self.divisor, rows, width: 0 }
    }

    /// cost_sort(); `limit`: only so many rows are wanted (0: all)
    pub fn sort(&self, input: Cost, limit: f64) -> Cost {
        let (startup, run) = self.tuplesort(input.rows, input.width, limit);
        let startup = startup + input.total;
        Cost { startup, total: startup + run, ..input }
    }

    /// cost_incremental_sort(): of an input that comes in `groups` groups,
    /// each to be sorted on its own
    pub fn incremental_sort(&self, input: Cost, groups: f64, limit: f64) -> Cost {
        let rows = input.rows.max(2.0);
        let read = (input.total - input.startup) / groups;
        let (start, run) = self.tuplesort(rows / groups, input.width, limit);
        let startup = start + input.startup + read;
        let mut total = run + (run + start) * (groups - 1.0) + read * (groups - 1.0);
        total += self.cpu_tuple * rows;
        total += 2.0 * self.cpu_tuple * groups;
        Cost { startup, total: startup + total, rows, ..input }
    }

    /// cost_merge_append(), of `n` inputs whose costs together are `input`
    pub fn merge_append(&self, input: Cost, n: usize) -> Cost {
        let n = (n as f64).max(2.0);
        let compare = 2.0 * self.cpu_operator * n.log2();
        let startup = compare * n;
        let run = input.rows * compare + self.cpu_tuple * 0.5 * input.rows;
        Cost { startup: input.startup + startup, total: input.total + startup + run, ..input }
    }

    /// cost_memoize_rescan(), for a scan that costs `input` each time and is
    /// asked `calls` times for `distinct` different values (None: that is
    /// not known), which are `width` bytes wide
    pub fn memoize(&self, input: Cost, calls: f64, distinct: Option<f64>, width: i32) -> Memoized {
        let entry = byte_size(input.rows, input.width) + 48.0 + 16.0 * input.rows + width as f64;
        let entries = (self.hash_mem / entry).floor();
        let distinct = distinct.unwrap_or(calls);
        let evict = 1.0 - entries.min(distinct) / distinct;
        let hit = ((calls - distinct) / calls) * (entries / distinct.max(entries));
        let total = input.total * (1.0 - hit) + self.cpu_operator + self.cpu_tuple * evict + self.cpu_operator / 10.0 * evict * input.rows + self.cpu_tuple + self.cpu_operator * input.rows;
        let startup = input.startup * (1.0 - hit) + self.cpu_tuple;
        Memoized {
            cost: Cost { startup: input.startup + self.cpu_tuple, total: input.total + self.cpu_tuple, ..input },
            again: (startup, total),
            capacity: distinct.min(entries).min(u32::MAX as f64),
            distinct,
            hit,
        }
    }

    /// cost_tuplesort(): (startup, run)
    fn tuplesort(&self, rows: f64, width: i32, limit: f64) -> (f64, f64) {
        let n = rows.max(2.0);
        let compare = 2.0 * self.cpu_operator;
        let bytes = byte_size(rows, width);
        let kept = if limit > 0.0 && limit < n { limit } else { n };
        let kept_bytes = if limit > 0.0 && limit < n { byte_size(limit, width) } else { bytes };
        let mut startup;
        if kept_bytes > self.work_mem {
            let pages = (bytes / BLCKSZ).ceil();
            let runs = bytes / self.work_mem;
            // tuplesort_merge_order()
            let order = (self.work_mem / (2.0 * BLCKSZ + 32.0 * BLCKSZ)).floor().clamp(6.0, 500.0);
            startup = compare * n * n.log2();
            let passes = if runs > order { (runs.ln() / order.ln()).ceil() } else { 1.0 };
            startup += 2.0 * pages * passes * (self.seq_page * 0.75 + self.random_page * 0.25);
        } else if n > 2.0 * kept || bytes > self.work_mem {
            startup = compare * n * (2.0 * kept).log2();
        } else {
            startup = compare * n * n.log2();
        }
        (startup, self.cpu_operator * n)
    }

    /// cost_material()
    pub fn material(&self, input: Cost) -> Cost {
        let mut run = input.total - input.startup + 2.0 * self.cpu_operator * input.rows;
        let bytes = byte_size(input.rows, input.width);
        if bytes > self.work_mem {
            run += self.seq_page * (bytes / BLCKSZ).ceil();
        }
        Cost { total: input.startup + run, ..input }
    }

    /// Reading again the rows that a node keeps (cost_rescan())
    pub fn reread(&self, c: Cost, per_row: f64) -> (f64, f64) {
        let mut run = per_row * c.rows;
        let bytes = byte_size(c.rows, c.width);
        if bytes > self.work_mem {
            run += self.seq_page * (bytes / BLCKSZ).ceil();
        }
        (0.0, run)
    }

    /// get_agg_clause_costs() of one aggregate, without its arguments: what
    /// its transition (or combine) function costs, what makes its result,
    /// and the memory of its state
    pub fn agg_state(&self, oid: u32, split: crate::plan::Split) -> (Qual, Qual, f64) {
        use crate::plan::Split;
        let (Some(row), Some(p)) = (crate::pgcat::aggregate(oid), crate::pgcat::partial_aggregate(oid)) else { return Default::default() };
        let cost = |f: u32| if f == 0 { Qual::default() } else { self.ops(crate::selfuncs::function_cost(f)) };
        let (trans, fin) = match split {
            Split::Partial => (cost(row.transfn), cost(p.serialfn)),
            Split::Final => (cost(p.combinefn) + cost(p.deserialfn), cost(row.finalfn)),
            _ => (cost(row.transfn), cost(row.finalfn)),
        };
        let known = p.transspace as f64;
        let space = if row.transtype == crate::pgcat::INTERNALOID {
            if known > 0.0 { known } else { 8192.0 }
        } else if crate::pgcat::type_row(row.transtype).is_some_and(|t| !t.byval) {
            maxalign(if known > 0.0 { known } else { crate::selfuncs::type_width(row.transtype, -1) as f64 }) + 16.0
        } else {
            0.0
        };
        (trans, fin, space)
    }

    /// cost_agg(): `strategy` 'p' plain, 's' sorted, 'h' hashed, 'm' mixed
    #[allow(clippy::too_many_arguments)]
    pub fn agg(&self, strategy: char, input: Cost, keys: usize, groups: f64, trans: Qual, fin: Qual, aggs: usize, space: f64) -> Cost {
        let (mut startup, mut total): (f64, f64);
        if strategy == 'p' {
            startup = input.total + trans.startup + trans.per_tuple * input.rows + fin.startup + fin.per_tuple;
            return Cost { startup, total: startup + self.cpu_tuple, rows: 1.0, width: 0 };
        }
        // (added up in PostgreSQL's order: rounding shows)
        total = input.total;
        for c in [trans.startup, trans.per_tuple * input.rows, self.cpu_operator * keys as f64 * input.rows, fin.startup] {
            total += c;
        }
        startup = if strategy == 'h' { total } else { input.startup };
        total += fin.per_tuple * groups;
        total += self.cpu_tuple * groups;
        if strategy != 's' {
            let (batches, partitions) = self.hash_agg_batches(groups, aggs, input.width, space);
            let depth = (batches.ln() / partitions.ln()).ceil();
            let spilled = byte_size(input.rows, input.width) / BLCKSZ * depth * 2.0;
            startup += spilled * self.random_page;
            total += spilled * self.random_page + spilled * self.seq_page;
            let cpu = depth * input.rows * 2.0 * self.cpu_tuple;
            startup += cpu;
            total += cpu;
        }
        Cost { startup, total, rows: groups, width: 0 }
    }

    /// AggState.hash_planned_partitions
    pub fn agg_partitions(&self, groups: f64, aggs: usize, width: i32, space: f64) -> u32 {
        let n = self.hash_agg_batches(groups, aggs, width, space).1;
        if n >= 4.0 { n as u32 } else { 0 }
    }

    /// hash_agg_entry_size(), hash_agg_set_limits(): (batches, partitions)
    fn hash_agg_batches(&self, groups: f64, aggs: usize, width: i32, space: f64) -> (f64, f64) {
        let entry = 16.0 + maxalign(16.0 + width as f64) + 16.0 * aggs as f64 + if space > 0.0 { 16.0 + (space as u64).next_power_of_two() as f64 } else { 0.0 };
        let (mut limit, mut partitions) = (self.hash_mem, 0.0);
        if groups * entry > self.hash_mem {
            // hash_choose_num_partitions()
            let most = (self.hash_mem * 0.25 - BLCKSZ) / BLCKSZ;
            let n = (1.0 + 1.5 * groups * entry / self.hash_mem).min(most).clamp(4.0, 1024.0) as u32;
            partitions = n.next_power_of_two() as f64;
            let memory = BLCKSZ + BLCKSZ * partitions;
            limit = if self.hash_mem > 4.0 * memory { self.hash_mem - memory } else { self.hash_mem * 0.75 };
        }
        let most = if limit > entry { (limit / entry).floor() } else { 1.0 };
        ((groups * entry / limit).max(groups / most).ceil().max(1.0), partitions.max(2.0))
    }

    /// ExecChooseHashTableSize(): (buckets, batches)
    pub fn hash_table(&self, rows: f64, width: i32) -> (f64, f64) {
        // (try_combined_hash_mem: one table in the memory of all of them)
        if self.makers > 0.0 {
            let rows = rows * self.divisor;
            let all = Config { hash_mem: self.hash_mem * (self.makers + 1.0), makers: 0.0, ..self.clone() }.hash_table(rows, width);
            return if all.1 > 1.0 { Config { makers: 0.0, ..self.clone() }.hash_table(rows, width) } else { all };
        }
        let rows = if rows <= 0.0 { 1000.0 } else { rows };
        let tuple = 16.0 + 16.0 + maxalign(width as f64);
        let bytes = rows * tuple;
        let mut space = self.hash_mem.floor();
        let mut table = space;
        let mcv = tuple + 8.0 * 8.0 + 4.0 + 16.0;
        let skew = ((table / mcv).floor() * 2.0 / 100.0).floor();
        table -= skew * mcv;
        let below = |n: f64| 2f64.powf(n.log2().floor());
        let above = |n: f64| 2f64.powf(n.log2().ceil());
        let most = below((table / 8.0).floor().min(1073741823.0 / 8.0).floor()).min(1073741824.0);
        let mut buckets = above(rows.ceil().min(most).max(1024.0));
        let mut batches = 1.0;
        if bytes + 8.0 * buckets > table {
            let one = tuple + 8.0;
            buckets = if table <= one { 1.0 } else { above((table / one).floor()) }.min(most);
            batches = above((bytes / (table - buckets * 8.0)).ceil().min(most).max(2.0));
        }
        while batches > 1.0 {
            if buckets > 1073741823.0 / 8.0 / 2.0 || batches < space / BLCKSZ {
                break;
            }
            buckets *= 2.0;
            space *= 2.0;
            batches /= 2.0;
        }
        (buckets, batches)
    }

    /// The nested loop over `outer` that reads `inner` each time, after the
    /// first at the cost of `again`. `matched`: the inner side has at most
    /// one match; the share of outer rows that find one, and how many do
    pub fn nest_loop(&self, outer: Cost, inner: Cost, again: (f64, f64), qual: Qual, matched: Option<(f64, f64)>, indexed: bool, rows: f64) -> Cost {
        let mut startup = outer.startup + inner.startup;
        let mut run = outer.total - outer.startup;
        let n = outer.rows.max(1.0);
        let m = inner.rows.max(1.0);
        if outer.rows > 1.0 {
            run += (outer.rows - 1.0) * again.0;
        }
        let first = inner.total - inner.startup;
        let next = again.1 - again.0;
        let tuples;
        if let Some((frac, count)) = matched {
            let mut hit = (n * frac).round_ties_even();
            let mut missed = n - hit;
            let scanned = 2.0 / (count + 1.0);
            if indexed {
                tuples = hit * m * scanned;
                run += first * scanned;
                if hit > 1.0 {
                    run += (hit - 1.0) * next * scanned;
                }
                run += missed * next / m;
            } else {
                tuples = hit * m * scanned + missed * m;
                run += first;
                if missed >= 1.0 { missed -= 1.0 } else { hit -= 1.0 }
                if hit > 0.0 {
                    run += hit * next * scanned;
                }
                if missed > 0.0 {
                    run += missed * next;
                }
            }
        } else {
            run += first;
            if outer.rows > 1.0 {
                run += (outer.rows - 1.0) * next;
            }
            tuples = n * m;
        }
        startup += qual.startup;
        run += (self.cpu_tuple + qual.per_tuple) * tuples;
        Cost { startup, total: startup + run, rows, width: 0 }
    }

    /// The hash join of `inner` in a table. `bucket`: the share of its rows
    /// in a bucket; `common`: of its most common value; `pairs`: rows that
    /// pass the hashed conditions; `matched` as in nest_loop()
    #[allow(clippy::too_many_arguments)]
    pub fn hash_join(&self, outer: Cost, inner: Cost, keys: usize, hash: Qual, rest: Qual, bucket: f64, common: f64, pairs: f64, matched: Option<(f64, f64)>, anti: bool, rows: f64) -> (Cost, f64) {
        let mut startup = outer.startup + inner.total + (self.cpu_operator * keys as f64 + self.cpu_tuple) * inner.rows;
        let mut run = outer.total - outer.startup + self.cpu_operator * keys as f64 * outer.rows;
        let (buckets, batches) = self.hash_table(inner.rows, inner.width);
        if batches > 1.0 {
            let (o, i) = (pages(outer.rows, outer.width), pages(inner.rows, inner.width));
            startup += self.seq_page * i;
            run += self.seq_page * (i + 2.0 * o);
        }
        if byte_size(clamp_row_est(inner.rows * common), inner.width) > self.hash_mem {
            startup += 1.0e10;
        }
        startup += hash.startup;
        let tuples = if let Some((frac, count)) = matched {
            let hit = (outer.rows * frac).round_ties_even();
            let scanned = 2.0 / (count + 1.0);
            run += hash.per_tuple * hit * clamp_row_est(inner.rows * bucket * scanned) * 0.5;
            run += hash.per_tuple * (outer.rows - hit) * clamp_row_est(inner.rows / (buckets * batches)) * 0.05;
            if anti { outer.rows - hit } else { hit }
        } else {
            run += hash.per_tuple * outer.rows * clamp_row_est(inner.rows * bucket) * 0.5;
            pairs
        };
        startup += rest.startup;
        run += (self.cpu_tuple + rest.per_tuple) * tuples;
        (Cost { startup, total: startup + run, rows, width: 0 }, batches)
    }

    /// adjust_limit_rows_costs(): 0 none, negative not known
    pub fn limit(&self, c: Cost, offset: f64, count: f64) -> Cost {
        let mut out = c;
        let share = |n: f64, rows: f64| if n > 0.0 { n } else { clamp_row_est(c.rows * 0.10) }.min(rows);
        if offset != 0.0 {
            let n = share(offset, out.rows);
            if c.rows > 0.0 {
                out.startup += (c.total - c.startup) * n / c.rows;
            }
            out.rows = (out.rows - n).max(1.0);
        }
        if count != 0.0 {
            let n = share(count, out.rows);
            if c.rows > 0.0 {
                out.total = out.startup + (c.total - c.startup) * n / c.rows;
            }
            out.rows = n.max(1.0);
        }
        out
    }
}

/// How large a B-tree of PostgreSQL would be: `tuples` entries, of keys
/// `key` bytes wide; `distinct`: how many different ones, if equal ones
/// share an entry (nbtdedup.c)
pub fn btree_size(tuples: f64, key: f64, distinct: Option<f64>) -> IndexSize {
    if tuples <= 0.0 {
        return IndexSize { pages: 1.0, tuples: 0.0, height: 0.0 };
    }
    let item = maxalign(8.0 + key);
    // the entries of one value: lists of row addresses, each at most 812
    // bytes
    let bytes = match distinct {
        Some(d) if d > 0.0 && tuples / d > 1.0 => {
            let each = tuples / d;
            let full = ((808.0 - item) / 6.0).floor().max(1.0);
            let list = |n: f64| if n < 1.5 { item + 4.0 } else { maxalign(item + 6.0 * n) + 4.0 };
            // (some values have one more than others)
            let rest = each % full;
            let (low, more) = (rest.floor(), rest.fract());
            let part = |n: f64| if n > 0.0 { list(n) } else { 0.0 };
            d * ((each / full).floor() * list(full) + (1.0 - more) * part(low) + more * part(low + 1.0))
        }
        _ => tuples * (item + 4.0),
    };
    let average = bytes / tuples;
    let all = 8192.0 - 24.0 - 16.0;
    let mut level = if bytes <= all { 1.0 } else { (tuples / (7325.0 / average).floor().max(1.0)).ceil() };
    let (mut pages, mut height) = (1.0 + level, 0.0);
    // the levels above are filled to 70%
    let fanout = ((8148.0 - 4.0 - 2457.0) / (item + 4.0)).floor().max(2.0);
    while level > 1.0 {
        level = if level * (item + 4.0) <= all { 1.0 } else { (level / fanout).ceil() };
        pages += level;
        height += 1.0;
    }
    IndexSize { pages, tuples, height }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_sizes() {
        // CREATE INDEX on 10000 integers makes 30 pages
        let s = btree_size(10000.0, 4.0, None);
        assert_eq!((s.pages, s.height), (30.0, 1.0));
        assert_eq!(btree_size(10.0, 4.0, None).pages, 2.0);
    }

    #[test]
    fn hash_tables() {
        let c = Config::new(&|_| None);
        assert_eq!(c.hash_table(100.0, 4), (1024.0, 1.0));
        assert_eq!(c.hash_table(1000.0, 8).1, 1.0);
        assert!(c.hash_table(1_000_000.0, 100).1 > 1.0);
    }
}

/// btcostestimate(): how many entries each search of a btree index reads,
/// and how many searches there are. `conds`: the conditions, in the order of
/// the columns they are on; `distinct`: how many values a column has, if
/// that is known; `share`: the selectivity of some of the conditions
pub(crate) fn btree_bounds(conds: &[(usize, crate::optimizer::Found)], keys: usize, unique: bool, pages: f64, tuples: f64, distinct: &dyn Fn(usize) -> Option<f64>, share: &dyn Fn(&[usize]) -> f64) -> (f64, f64) {
    use crate::optimizer::Found;
    // only equalities, and what is known of the next column, say where to
    // start and to stop; without a condition on a column each of its values
    // is looked up (a skip scan)
    let (mut bound, mut skip): (Vec<usize>, Vec<usize>) = (vec![], vec![]);
    let (mut column, mut equal, mut row, mut array, mut null, mut scans) = (0, false, false, false, false, 1.0f64);
    'all: for (i, &(at, found)) in conds.iter().enumerate() {
        if column < at {
            let before = scans;
            if row {
                break;
            }
            if equal {
                column += 1;
                skip.clear();
            }
            equal = false;
            while column < at {
                array = true;
                let Some(mut values) = distinct(column) else {
                    scans = before;
                    break 'all;
                };
                if skip.is_empty() {
                    values += 1.0;
                } else {
                    let part = share(&skip);
                    if part < 0.3333333333333333 {
                        scans = before;
                        break 'all;
                    }
                    values = (values * part).round_ties_even().max(1.0);
                }
                scans *= values;
                if pages < scans {
                    scans = before;
                    break 'all;
                }
                column += 1;
                skip.clear();
            }
        }
        match found {
            Found::Equal => equal = true,
            Found::Bound | Found::NotNull => {}
            Found::Row => row = true,
            Found::Null => (equal, null) = (true, true),
            Found::Array { len, equal: e } => {
                array = true;
                scans *= (len.unwrap_or(10) as f64).max(1.0);
                equal |= e;
            }
        }
        bound.push(i);
        if !equal && !row && column + 1 < keys {
            skip.push(i);
        }
    }
    if unique && column + 1 == keys && equal && !array && !null {
        return (1.0, 1.0);
    }
    let scans = scans.min((pages * 0.3333333).ceil()).max(1.0);
    ((share(&bound) * tuples / scans).round_ties_even(), scans)
}
