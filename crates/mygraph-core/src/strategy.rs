//! Which execution strategies a graph may use, by its size.
//!
//! The size only decides what is *allowed*: on a small graph every strategy
//! beyond the direct one costs more than it saves. Whether an allowed strategy
//! is *used* depends on work already measured: a query is split between
//! threads once it has run for a while. Nothing is estimated, so a hub or a
//! skewed graph cannot mislead the choice.

use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

/// Size class of a graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Direct strategies only.
    Small,
    /// Parallel reads are allowed.
    Medium,
    /// As `Medium`; reported apart because checkpoints weigh the most here.
    Large,
}

impl Tier {
    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Small => "small",
            Tier::Medium => "medium",
            Tier::Large => "large",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Thresholds of the adaptive strategies.
#[derive(Debug, Clone, PartialEq)]
pub struct Tuning {
    /// Nodes plus relationships from which a graph is `Medium`.
    pub medium: usize,
    /// Nodes plus relationships from which a graph is `Large`.
    pub large: usize,
    /// Most threads one instance uses for its queries, counting the callers'.
    pub threads: usize,
    /// How long a query runs before it is split between threads.
    pub parallel_after: Duration,
}

impl Default for Tuning {
    fn default() -> Self {
        Tuning {
            medium: 100_000,
            large: 5_000_000,
            threads: std::thread::available_parallelism().map_or(1, usize::from),
            parallel_after: Duration::from_micros(500),
        }
    }
}

impl Tuning {
    /// Every graph is `Small`: only the direct strategies run.
    pub fn off() -> Self {
        Tuning { medium: usize::MAX, large: usize::MAX, ..Tuning::default() }
    }

    /// Every strategy runs whenever it can, whatever the size. For tests.
    pub fn forced() -> Self {
        Tuning { medium: 0, large: usize::MAX, threads: 4, parallel_after: Duration::ZERO }
    }

    /// The class of a graph with `size` nodes plus relationships that was in
    /// `current`. A graph only goes down a class once it is 30% below the
    /// threshold, so one that hovers around it does not keep changing.
    pub fn tier(&self, current: Tier, size: usize) -> Tier {
        let reaches = |tier: Tier, threshold: usize| {
            let threshold = if current >= tier { threshold - threshold / 10 * 3 } else { threshold };
            size >= threshold
        };
        if reaches(Tier::Large, self.large) {
            Tier::Large
        } else if reaches(Tier::Medium, self.medium) {
            Tier::Medium
        } else {
            Tier::Small
        }
    }
}

/// The class of one graph and what its queries have used, for `db.strategy()`.
#[derive(Debug, Default)]
pub struct StrategyState {
    tier: AtomicU8,
    parallel_queries: AtomicU64,
}

impl Clone for StrategyState {
    /// A clone starts over, like the caches of a cloned graph.
    fn clone(&self) -> Self {
        StrategyState::default()
    }
}

impl StrategyState {
    /// Updates and returns the class. The graph cannot change meanwhile, so
    /// concurrent readers agree.
    pub(crate) fn tier(&self, tuning: &Tuning, size: usize) -> Tier {
        let current = match self.tier.load(Ordering::Relaxed) {
            0 => Tier::Small,
            1 => Tier::Medium,
            _ => Tier::Large,
        };
        let tier = tuning.tier(current, size);
        if tier != current {
            self.tier.store(tier as u8, Ordering::Relaxed);
        }
        tier
    }

    pub fn count_parallel_query(&self) {
        self.parallel_queries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn parallel_queries(&self) -> u64 {
        self.parallel_queries.load(Ordering::Relaxed)
    }
}

/// Helper threads running now, in the whole process: concurrent queries share
/// the machine instead of each taking all of it.
static HELPERS: AtomicUsize = AtomicUsize::new(0);

/// Helper threads reserved for one query, given back when dropped.
pub struct Helpers(usize);

impl Helpers {
    /// Reserves up to `wanted` helpers while at most `limit` run in total.
    pub fn reserve(wanted: usize, limit: usize) -> Helpers {
        let mut running = HELPERS.load(Ordering::Acquire);
        loop {
            let got = wanted.min(limit.saturating_sub(running));
            match HELPERS.compare_exchange_weak(running, running + got, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Helpers(got),
                Err(now) => running = now,
            }
        }
    }

    pub fn count(&self) -> usize {
        self.0
    }
}

impl Drop for Helpers {
    fn drop(&mut self) {
        HELPERS.fetch_sub(self.0, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers_change_at_their_thresholds() {
        let t = Tuning { medium: 100, large: 1_000, ..Tuning::default() };
        for (size, tier) in [(0, Tier::Small), (99, Tier::Small), (100, Tier::Medium), (1_000, Tier::Large)] {
            assert_eq!(t.tier(Tier::Small, size), tier, "{size}");
        }
        // going down takes 30% less
        assert_eq!(t.tier(Tier::Medium, 70), Tier::Medium);
        assert_eq!(t.tier(Tier::Medium, 69), Tier::Small);
        assert_eq!(t.tier(Tier::Large, 700), Tier::Large);
        assert_eq!(t.tier(Tier::Large, 699), Tier::Medium);
        assert_eq!(t.tier(Tier::Large, 10), Tier::Small);
    }

    #[test]
    fn off_and_forced_ignore_the_size() {
        assert_eq!(Tuning::off().tier(Tier::Small, 1 << 40), Tier::Small);
        assert_eq!(Tuning::forced().tier(Tier::Small, 0), Tier::Medium);
    }

    #[test]
    fn helpers_are_limited_and_given_back() {
        // other tests of this crate reserve none
        let a = Helpers::reserve(3, 4);
        let b = Helpers::reserve(3, 4);
        assert_eq!((a.count(), b.count()), (3, 1));
        assert_eq!(Helpers::reserve(1, 4).count(), 0);
        drop(a);
        assert_eq!(Helpers::reserve(9, 4).count(), 3);
    }
}
