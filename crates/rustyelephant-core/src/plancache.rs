//! The plans of prepared statements (utils/cache/plancache.c).
//!
//! The planner here does not look at the values of parameters: its plans are
//! PostgreSQL's "generic" ones, and planning again gives the same plan until
//! something changes that it does look at. So a plan stays as long as these
//! are the same: the catalog, the statistics in it, the role, the settings,
//! the types of the parameters, and roughly the sizes of the tables.
//!
//! Portions Copyright (c) 1996-2026, PostgreSQL Global Development Group
//! Portions Copyright (c) 1994, Regents of the University of California

use crate::acl::Me;
use crate::ast::Statement;
use crate::engine::TXN_SETTINGS;
use crate::error::{PgResult, code};
use crate::optimizer::Choices;
use crate::pg_err;
use crate::plan::{OutputColumn, Query};
use crate::storage::Storage;
use crate::storage::locks::LockMode;
use crate::types::DataType;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

type Settings = Arc<BTreeMap<String, String>>;
pub type Types = Vec<Option<DataType>>;
/// what Describe answers: the types of the parameters, and the columns
pub type Answer = (Vec<DataType>, Option<Vec<OutputColumn>>);

/// CachedPlanSource: a statement, and what is known about it
#[derive(Debug)]
pub struct Kept {
    pub stmt: Statement,
    /// the names and types of its columns, which the client may know
    result: OnceLock<Option<Vec<(String, DataType)>>>,
    known: Mutex<Known>,
}

#[derive(Debug, Default)]
struct Known {
    described: Option<(State, Types, Answer)>,
    ready: Option<(State, Types, Arc<Ready>)>,
}

/// What the analysis and the plan of a statement depend on
#[derive(Debug, Clone)]
pub struct State {
    /// of the catalog, which has the statistics as well
    pub version: u64,
    pub me: Me,
    pub settings: Settings,
}

impl PartialEq for State {
    fn eq(&self, o: &State) -> bool {
        // (the characteristics of a transaction do not matter)
        let same = || {
            let kept = |x: &(&String, &String)| !TXN_SETTINGS.contains(&x.0.as_str());
            self.settings.iter().filter(kept).eq(o.settings.iter().filter(kept))
        };
        self.version == o.version && self.me == o.me && (Arc::ptr_eq(&self.settings, &o.settings) || same())
    }
}

/// CachedPlan: a statement that can run
#[derive(Debug)]
pub struct Ready {
    /// with all names resolved
    pub stmt: Statement,
    /// AcquireExecutorLocks()
    pub locks: Vec<(u32, LockMode)>,
    /// of a query
    pub plan: Option<Arc<Query>>,
    /// how UPDATE and DELETE find their rows
    pub choices: Arc<Choices>,
    sizes: Mutex<(Instant, Vec<(u32, u64, usize)>)>,
}

/// How often the sizes of the tables are looked at
const PAUSE: Duration = Duration::from_millis(100);

impl Ready {
    pub fn new(storage: &Storage, stmt: Statement, locks: Vec<(u32, LockMode)>, plan: Option<Arc<Query>>) -> Ready {
        let sizes = locks.iter().map(|l| (l.0, storage.leaves(l.0))).map(|(t, (w, n))| (t, w, n)).collect();
        Ready { stmt, locks, plan, choices: Default::default(), sizes: Mutex::new((Instant::now(), sizes)) }
    }

    /// Have the tables grown or shrunk much?
    fn is_outdated(&self, storage: &Storage) -> bool {
        let mut s = self.sizes.lock().unwrap_or_else(|e| e.into_inner());
        if s.1.is_empty() || s.0.elapsed() < PAUSE {
            return false;
        }
        s.0 = Instant::now();
        s.1.iter_mut().any(|(tree, write, was)| {
            if storage.last_written(*tree) == *write {
                return false;
            }
            let (w, now) = storage.leaves(*tree);
            *write = w;
            now * 4 > *was * 5 || now * 5 < *was * 4
        })
    }
}

impl Kept {
    pub fn new(stmt: Statement) -> Arc<Kept> {
        Arc::new(Kept { stmt, result: OnceLock::new(), known: Default::default() })
    }

    /// Only statements that the planner sees: the others look at things that
    /// the state does not have
    pub fn is_planned(&self) -> bool {
        matches!(self.stmt, Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_))
    }

    fn known(&self) -> std::sync::MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn described(&self, now: &State, hints: &[Option<DataType>]) -> Option<Answer> {
        self.known().described.as_ref().filter(|(s, h, _)| s == now && h == hints).map(|d| d.2.clone())
    }

    /// Its columns must stay as they were at first (fixed_result)
    pub fn check_result(&self, a: &Answer) -> PgResult<()> {
        let now = a.1.as_ref().map(|c| c.iter().map(|c| (c.name.clone(), c.ty.clone())).collect());
        if *self.result.get_or_init(|| now.clone()) == now { Ok(()) } else { pg_err!(code::FEATURE_NOT_SUPPORTED, "cached plan must not change result type") }
    }

    pub fn describe(&self, now: State, hints: &[Option<DataType>], a: &Answer) {
        self.known().described = Some((now, hints.to_vec(), a.clone()));
    }

    /// RevalidateCachedQuery(), CheckCachedPlan()
    pub fn ready(&self, storage: &Storage, now: &State, types: &[Option<DataType>]) -> Option<Arc<Ready>> {
        let r = self.known().ready.as_ref().filter(|(s, t, _)| s == now && t == types).map(|r| r.2.clone())?;
        (!r.is_outdated(storage)).then_some(r)
    }

    pub fn keep(&self, now: State, types: &[Option<DataType>], r: Ready) {
        self.known().ready = Some((now, types.to_vec(), Arc::new(r)));
    }
}
