use std::path::{Path, PathBuf};
use std::time::Duration;

use mygraph_core::Tuning;
use mygraph_cypher::Limits;

/// Instance configuration.
///
/// ```
/// use mygraph::Config;
/// let config = Config::default().storage_path("./mygraph_data").sync_on_commit(true);
/// ```
#[derive(Debug, Clone)]
pub struct Config {
    pub(crate) storage_path: Option<PathBuf>,
    pub(crate) cache_size_mb: usize,
    pub(crate) sync_on_commit: bool,
    /// `None`: chosen by [`Config::checkpoint_at`].
    checkpoint_wal_bytes: Option<u64>,
    adaptive: bool,
    pub(crate) path_cache_entries: usize,
    pub(crate) tuning: Tuning,
    pub(crate) limits: Limits,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            storage_path: None,
            cache_size_mb: 1024,
            sync_on_commit: true,
            checkpoint_wal_bytes: None,
            adaptive: true,
            path_cache_entries: mygraph_core::DEFAULT_PATH_CACHE_ENTRIES,
            tuning: Tuning::default(),
            limits: Limits::default(),
        }
    }
}

impl Config {
    /// Data directory. Without one, the instance is in-memory only.
    pub fn storage_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.storage_path = Some(path.into());
        self
    }

    /// Page cache size. Reserved for the page-based store (Phase 3); v0.1
    /// keeps the whole graph in memory and ignores this value.
    pub fn cache_size_mb(mut self, mb: usize) -> Self {
        self.cache_size_mb = mb;
        self
    }

    /// fsync the WAL on every commit (default `true`). With `false`, a crash
    /// may lose the most recent commits but never corrupts the database.
    pub fn sync_on_commit(mut self, sync: bool) -> Self {
        self.sync_on_commit = sync;
        self
    }

    /// WAL size that triggers an automatic checkpoint. By default, the size of
    /// the last snapshot, but at least 64 MiB and at most 1 GiB: a checkpoint
    /// writes the whole database, so a large one waits for more changes. A
    /// larger WAL takes longer to recover after a crash.
    pub fn checkpoint_wal_bytes(mut self, bytes: u64) -> Self {
        self.checkpoint_wal_bytes = Some(bytes);
        self
    }

    /// WAL size that triggers a checkpoint after a snapshot of `snapshot` bytes.
    pub(crate) fn checkpoint_at(&self, snapshot: u64) -> u64 {
        const MIB: u64 = 1024 * 1024;
        let most = if self.adaptive { 1024 * MIB } else { 64 * MIB };
        self.checkpoint_wal_bytes.unwrap_or(snapshot.clamp(64 * MIB, most))
    }

    /// Shortest-path searches remembered per schema (default 10,000; 0
    /// disables the cache). Cached answers are dropped as soon as a change
    /// could affect them, so results never differ from an uncached search.
    pub fn path_cache_entries(mut self, entries: usize) -> Self {
        self.path_cache_entries = entries;
        self
    }

    /// Whether larger graphs use strategies that do not pay off on small ones
    /// (default `true`): long reads are split between threads, and checkpoints
    /// are spaced by the size of the snapshot. Results are the same either way.
    /// `CALL db.strategy()` shows what is in use.
    pub fn adaptive(mut self, adaptive: bool) -> Self {
        self.adaptive = adaptive;
        let threads = self.tuning.threads;
        self.tuning = Tuning { threads, ..if adaptive { Tuning::default() } else { Tuning::off() } };
        self
    }

    /// Most threads used to run queries, counting the callers' own (default:
    /// the processors available). With 1, each query uses one thread.
    pub fn threads(mut self, threads: usize) -> Self {
        self.tuning.threads = threads.max(1);
        self
    }

    /// Longest a statement may run (default: no limit). A longer one fails with
    /// [`MyGraphError::LimitExceeded`] and changes nothing; in an explicit
    /// transaction the earlier statements are kept. The wait for other
    /// statements does not count, and neither do administrative statements.
    /// The time is checked regularly but not constantly: sorting a long result
    /// is not interrupted.
    ///
    /// [`MyGraphError::LimitExceeded`]: crate::MyGraphError::LimitExceeded
    pub fn query_timeout(mut self, timeout: Duration) -> Self {
        self.limits.timeout = Some(timeout);
        self
    }

    /// Most rows each clause of a query may keep in memory (default: no
    /// limit): rows found or unwound, groups, and the values of `collect()` and
    /// `DISTINCT` aggregates. A query that needs more fails like one beyond
    /// [`Config::query_timeout`]. Rows are counted, not bytes.
    pub fn query_max_rows(mut self, rows: usize) -> Self {
        self.limits.max_rows = Some(rows);
        self
    }

    /// Replaces every threshold, for benchmarks and tests.
    #[doc(hidden)]
    pub fn tuning(mut self, tuning: Tuning) -> Self {
        self.tuning = tuning;
        self
    }

    pub fn get_path_cache_entries(&self) -> usize {
        self.path_cache_entries
    }

    pub fn get_storage_path(&self) -> Option<&Path> {
        self.storage_path.as_deref()
    }

    pub fn get_cache_size_mb(&self) -> usize {
        self.cache_size_mb
    }
}

impl From<&str> for Config {
    fn from(p: &str) -> Self {
        Config::default().storage_path(p)
    }
}

impl From<String> for Config {
    fn from(p: String) -> Self {
        Config::default().storage_path(p)
    }
}

impl From<&Path> for Config {
    fn from(p: &Path) -> Self {
        Config::default().storage_path(p)
    }
}

impl From<PathBuf> for Config {
    fn from(p: PathBuf) -> Self {
        Config::default().storage_path(p)
    }
}

impl From<&PathBuf> for Config {
    fn from(p: &PathBuf) -> Self {
        Config::default().storage_path(p.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkpoints_are_spaced_by_the_snapshot() {
        const MIB: u64 = 1024 * 1024;
        let auto = Config::default();
        assert_eq!([0, 200 * MIB, 5000 * MIB].map(|s| auto.checkpoint_at(s)), [64 * MIB, 200 * MIB, 1024 * MIB]);
        assert_eq!(Config::default().adaptive(false).checkpoint_at(200 * MIB), 64 * MIB);
        assert_eq!(Config::default().checkpoint_wal_bytes(7).checkpoint_at(200 * MIB), 7);
    }

    #[test]
    fn threads_and_adaptive_combine_in_any_order() {
        let (a, b) = (Config::default().threads(3).adaptive(false), Config::default().adaptive(false).threads(3));
        assert_eq!(a.tuning, b.tuning);
        assert_eq!(Config::default().threads(0).tuning.threads, 1);
    }
}
