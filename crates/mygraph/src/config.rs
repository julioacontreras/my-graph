use std::path::{Path, PathBuf};

use mygraph_core::Tuning;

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
    pub(crate) checkpoint_wal_bytes: u64,
    pub(crate) path_cache_entries: usize,
    pub(crate) tuning: Tuning,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            storage_path: None,
            cache_size_mb: 1024,
            sync_on_commit: true,
            checkpoint_wal_bytes: 64 * 1024 * 1024,
            path_cache_entries: mygraph_core::DEFAULT_PATH_CACHE_ENTRIES,
            tuning: Tuning::default(),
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

    /// WAL size that triggers an automatic checkpoint (default 64 MiB).
    pub fn checkpoint_wal_bytes(mut self, bytes: u64) -> Self {
        self.checkpoint_wal_bytes = bytes;
        self
    }

    /// Shortest-path searches remembered per schema (default 10,000; 0
    /// disables the cache). Cached answers are dropped as soon as a change
    /// could affect them, so results never differ from an uncached search.
    pub fn path_cache_entries(mut self, entries: usize) -> Self {
        self.path_cache_entries = entries;
        self
    }

    /// Whether larger graphs use strategies that do not pay off on small ones,
    /// such as splitting long reads between threads (default `true`). Results
    /// are the same either way. `CALL db.strategy()` shows what is in use.
    pub fn adaptive(mut self, adaptive: bool) -> Self {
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
