//! Limits on what one query may use, so that a single query cannot take a
//! whole server down.
//!
//! - The time is checked every [`WORK_PER_CHECK`] pieces of work (a candidate
//!   node, a relationship, a row), because reading the clock costs more than
//!   most of them. Each thread of a query has its own [`Meter`].
//! - The rows are those one clause keeps: rows found or unwound, groups, and
//!   the values of `collect()` and of `DISTINCT` aggregates. A limit gives the
//!   same outcome whether or not the query was split between threads.

use std::cell::Cell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mygraph_core::{MyGraphError, Result};

/// The limits of every query of an instance. By default there are none.
#[derive(Debug, Clone, Default)]
pub struct Limits {
    /// How long a statement may run, not counting the wait for other statements.
    pub timeout: Option<Duration>,
    /// How many rows one clause may keep.
    pub max_rows: Option<usize>,
    exclusive: Option<Exclusive>,
}

/// The limits of a write that makes the reads wait, see [`Limits::exclusive`].
#[derive(Debug, Clone)]
struct Exclusive {
    waiting: Arc<AtomicUsize>,
    patience: Duration,
}

/// How long a write may make others wait.
const BRIEF: Duration = Duration::from_micros(250);

impl Limits {
    pub fn new(timeout: Option<Duration>, max_rows: Option<usize>) -> Self {
        Limits { timeout, max_rows, exclusive: None }
    }

    /// For a write that makes the reads wait. It fails with `LimitExceeded`,
    /// to be run again in another way, once it has run for a moment and
    /// `waiting` is not zero, or in any case once it has run for `patience`.
    pub fn exclusive(&self, waiting: &Arc<AtomicUsize>, patience: Duration) -> Self {
        Limits { exclusive: Some(Exclusive { waiting: Arc::clone(waiting), patience }), ..self.clone() }
    }
}

/// The least that a change takes, to know which writes have no time to end.
const CHANGE: Duration = Duration::from_micros(1);

const WORK_PER_CHECK: usize = 1024;
/// With [`Limits::exclusive`], where each piece of work can be a change.
const WORK_PER_CHECK_EXCLUSIVE: usize = 32;

/// What is left of the limits of one running query, shared by its threads.
pub(crate) struct Budget {
    limits: Limits,
    /// `None` without a timeout, or with one too far away to represent.
    deadline: Option<Instant>,
    /// From when an exclusive write gives way to those that wait.
    yield_at: Option<Instant>,
    /// Rows found by the current clause.
    rows: AtomicUsize,
}

impl Budget {
    pub fn new(limits: &Limits) -> Self {
        let after = |t: Option<Duration>| t.and_then(|t| Instant::now().checked_add(t));
        let patience = limits.exclusive.as_ref().map(|e| e.patience);
        let deadline = after(limits.timeout.into_iter().chain(patience).min());
        let yield_at = after(patience.map(|p| p.min(BRIEF)));
        Budget { limits: limits.clone(), deadline, yield_at, rows: AtomicUsize::new(0) }
    }

    fn work_per_check(&self) -> usize {
        if self.limits.exclusive.is_some() {
            WORK_PER_CHECK_EXCLUSIVE
        } else {
            WORK_PER_CHECK
        }
    }
}

/// Counts the work of one thread against the budget of its query.
pub(crate) struct Meter<'b> {
    pub budget: &'b Budget,
    until_check: Cell<usize>,
}

impl<'b> Meter<'b> {
    pub fn new(budget: &'b Budget) -> Self {
        Meter { budget, until_check: Cell::new(budget.work_per_check()) }
    }

    /// Counts `n` pieces of work, and fails if the time is up.
    #[inline]
    pub fn work(&self, n: usize) -> Result<()> {
        if self.budget.deadline.is_none() {
            return Ok(());
        }
        self.spend(n);
        if self.until_check.get() > 0 {
            return Ok(());
        }
        self.check_time()
    }

    /// Counts work where failing is not possible: the next [`Meter::work`] does.
    #[inline]
    pub fn spend(&self, n: usize) {
        self.until_check.set(self.until_check.get().saturating_sub(n));
    }

    /// Before making `changes`: with [`Limits::exclusive`], fails if there is no
    /// time for them. Finding out halfway would mean undoing the first ones.
    pub fn expect(&self, changes: usize) -> Result<()> {
        let Budget { limits: Limits { exclusive: Some(_), .. }, deadline: Some(deadline), .. } = self.budget else {
            return Ok(());
        };
        let needed = CHANGE.saturating_mul(u32::try_from(changes).unwrap_or(u32::MAX));
        if deadline.saturating_duration_since(Instant::now()) < needed {
            return Err(MyGraphError::LimitExceeded(format!("no time for {changes} changes")));
        }
        Ok(())
    }

    #[cold]
    fn check_time(&self) -> Result<()> {
        self.until_check.set(self.budget.work_per_check());
        let Budget { limits, deadline, yield_at, .. } = self.budget;
        let now = Instant::now();
        let give_way = |e: &Exclusive| e.waiting.load(Ordering::Relaxed) > 0 && yield_at.is_some_and(|t| now >= t);
        if deadline.is_some_and(|d| now >= d) || limits.exclusive.as_ref().is_some_and(give_way) {
            let limit = limits.timeout.unwrap_or_default();
            return Err(MyGraphError::LimitExceeded(format!(
                "the query ran for longer than {limit:?} (query timeout)"
            )));
        }
        Ok(())
    }

    /// Starts counting the rows of another clause.
    pub fn next_clause(&self) {
        self.budget.rows.store(0, Ordering::Relaxed);
    }

    /// Counts a row that the current clause keeps, in any thread.
    #[inline]
    pub fn keep_row(&self) -> Result<()> {
        if self.budget.limits.max_rows.is_none() {
            return Ok(());
        }
        self.check_rows(self.budget.rows.fetch_add(1, Ordering::Relaxed) + 1)
    }

    pub fn limits_rows(&self) -> bool {
        self.budget.limits.max_rows.is_some()
    }

    /// Fails if `kept` rows are more than a clause may keep.
    #[inline]
    pub fn check_rows(&self, kept: usize) -> Result<()> {
        match self.budget.limits.max_rows {
            Some(max) if kept > max => Err(MyGraphError::LimitExceeded(format!(
                "a clause of the query needs more than {max} rows (query row limit)"
            ))),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_exclusive_write_gives_way() {
        let waiting = Arc::new(AtomicUsize::new(0));
        let limits = Limits::default().exclusive(&waiting, Duration::from_secs(3_600));
        let budget = Budget::new(&limits);
        let m = Meter::new(&budget);
        std::thread::sleep(BRIEF);
        assert!(m.work(1_000).is_ok(), "nobody waits");
        waiting.store(1, Ordering::Relaxed);
        assert!(m.work(1).is_ok(), "not checked every time");
        assert!(matches!(m.work(1_000), Err(MyGraphError::LimitExceeded(_))));
        let budget = Budget::new(&limits.exclusive(&Arc::default(), Duration::ZERO));
        assert!(Meter::new(&budget).work(1_000).is_err(), "out of patience");
    }

    #[test]
    fn an_exclusive_write_knows_when_it_has_no_time() {
        let exclusive = |limits: Limits| Budget::new(&limits.exclusive(&Arc::default(), Duration::from_secs(60)));
        let budget = exclusive(Limits::default());
        assert!(Meter::new(&budget).expect(1_000_000).is_ok());
        assert!(matches!(Meter::new(&budget).expect(60_000_001), Err(MyGraphError::LimitExceeded(_))));
        assert!(Meter::new(&budget).expect(usize::MAX).is_err());
        // the others are only stopped by the time they really take
        let budget = Budget::new(&Limits::new(Some(Duration::from_secs(60)), None));
        assert!(Meter::new(&budget).expect(usize::MAX).is_ok());
        let budget = Budget::new(&Limits::default());
        assert!(Meter::new(&budget).expect(usize::MAX).is_ok());
    }

    #[test]
    fn without_limits_nothing_fails() {
        let budget = Budget::new(&Limits::default());
        let m = Meter::new(&budget);
        assert!(m.work(usize::MAX).is_ok() && m.keep_row().is_ok() && m.check_rows(usize::MAX).is_ok());
        // too long to represent: the same as no timeout
        let budget = Budget::new(&Limits::new(Some(Duration::MAX), None));
        assert!(Meter::new(&budget).work(usize::MAX).is_ok());
    }

    #[test]
    fn the_time_is_checked_after_enough_work() {
        let budget = Budget::new(&Limits::new(Some(Duration::ZERO), None));
        let m = Meter::new(&budget);
        assert!(m.work(WORK_PER_CHECK - 1).is_ok());
        assert!(matches!(m.work(1), Err(MyGraphError::LimitExceeded(_))));
        m.spend(WORK_PER_CHECK);
        assert!(m.work(0).is_err());
    }

    #[test]
    fn rows_are_counted_per_clause_across_threads() {
        let budget = Budget::new(&Limits::new(None, Some(2)));
        let (a, b) = (Meter::new(&budget), Meter::new(&budget));
        assert!(a.keep_row().is_ok() && b.keep_row().is_ok());
        assert!(a.keep_row().is_err());
        a.next_clause();
        assert!(b.keep_row().is_ok());
    }
}
