//! How reads and writes share a database.
//!
//! Reads take the published [`Catalog`] and need nothing else: it never
//! changes while someone has it. Writes run one at a time, holding `writer`.
//!
//! - If nobody is reading, a write changes the published catalog in place, as
//!   if it were the only user. A read that arrives waits for it, so after a
//!   moment it is undone and starts again in the other way. It waits a little
//!   for the reads that are running, which usually take a few microseconds.
//! - Any other write changes a copy, which shares with the published catalog
//!   everything it does not touch, and publishes it at the end.
//!
//! Copies cost more the more blocks a write touches, and slow down the reads
//! that use the same ones; in place there is no cost, but someone may wait.
//!
//! With an fsync per commit nothing may be seen before it is on disk, so
//! writes only happen in place if nobody has read or written for a while.
//! Otherwise the copy is left in `log` and the next write starts from it; the
//! thread that syncs publishes the last one, so the commits that arrive during
//! an fsync share the next.
//!
//! Locks are taken in this order: `checkpointing`, `writer`, `log`,
//! `published`.

use std::fs::File;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use mygraph_core::{Catalog, MyGraphError, Result};
use mygraph_cypher::Limits;
use mygraph_storage::{Position, RecoveryInfo, Store};

use crate::Config;

pub(crate) struct Shared {
    pub config: Config,
    pub recovery: Option<RecoveryInfo>,
    published: RwLock<Arc<Catalog>>,
    writer: Mutex<Option<Store>>,
    /// Reads that wait for a write to end.
    waiting: Arc<AtomicUsize>,
    /// Writes that do.
    writers_waiting: AtomicUsize,
    /// Someone has read since the last write.
    read: AtomicBool,
    /// How many writes to go before trying again to wait for the reads.
    skip: AtomicU32,
    /// `skip` after the next failure: long reads are running.
    next_skip: AtomicU32,
    /// Only used with an fsync per commit.
    log: Mutex<Log>,
    /// A sync ended.
    synced: Condvar,
    checkpointing: Mutex<()>,
    background: Mutex<Background>,
    /// Bytes of the last snapshot.
    snapshot_size: AtomicU64,
    /// Makes the next syncs of commits fail.
    #[cfg(test)]
    pub fail_syncs: std::sync::atomic::AtomicUsize,
    /// How many syncs commits have needed.
    #[cfg(test)]
    pub syncs: std::sync::atomic::AtomicUsize,
}

/// The access that a write needs, held until it ends.
pub(crate) type Writer<'a> = MutexGuard<'a, Option<Store>>;

#[derive(Default)]
struct Log {
    /// Every commit up to here is on disk, and published.
    durable: Option<Position>,
    /// The last commit, while it is not.
    pending: Option<Pending>,
    /// A thread is syncing.
    syncing: bool,
    /// For each sync that failed, the last LSN on disk and the error. The
    /// commits after it were lost, and their LSNs are used again.
    failures: Vec<(u64, String)>,
    /// The WAL still has the lost commits.
    truncate: bool,
}

#[derive(Clone)]
struct Pending {
    position: Position,
    catalog: Arc<Catalog>,
    file: Arc<File>,
}

impl Log {
    fn fail(&mut self, error: &MyGraphError) {
        self.failures.push((self.durable.map_or(0, |p| p.lsn), error.to_string()));
        self.pending = None;
        self.truncate = true;
    }
}

/// What a write starts from.
pub(crate) struct Base {
    pub catalog: Catalog,
    before: Option<Position>,
    /// How many syncs had failed: with one more, the base may be lost.
    failures: usize,
}

/// A commit to wait for, see [`Shared::wait`].
#[derive(Clone, Copy, Default)]
pub(crate) struct Commit {
    /// Its LSN, and the number of failed syncs before it.
    lsn: Option<(u64, usize)>,
    checkpoint: bool,
}

#[derive(Default)]
struct Background {
    checkpoint: Option<JoinHandle<bool>>,
    /// After one fails, the next waits for a while.
    not_before: Option<Instant>,
}

/// How long a read waits for a write without going to sleep.
const SPIN: Duration = Duration::from_micros(20);
/// How long a write waits for the reads that are running, with new ones
/// waiting for it.
const WAIT_FOR_READS: Duration = Duration::from_micros(50);
const MAX_SKIP: u32 = 1_024;
/// How long a write may go on in place while nobody waits. Whoever arrives may
/// then have to wait until it is undone, which takes about as long.
const PATIENCE: Duration = Duration::from_millis(50);
/// The same while others are reading or writing.
const PATIENCE_IN_COMPANY: Duration = Duration::from_micros(250);

const RETRY_CHECKPOINT: Duration = Duration::from_secs(30);

/// A panic with a lock held cannot leave a half-applied statement committed:
/// changes are recorded once the statement succeeds.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    pub fn new(catalog: Catalog, store: Option<Store>, config: Config) -> Self {
        let log = Log { durable: store.as_ref().map(Store::position), ..Log::default() };
        Shared {
            config,
            recovery: store.as_ref().map(|s| s.recovery_info().clone()),
            snapshot_size: AtomicU64::new(store.as_ref().map_or(0, Store::snapshot_size)),
            published: RwLock::new(Arc::new(catalog)),
            writer: Mutex::new(store),
            waiting: Arc::default(),
            writers_waiting: AtomicUsize::new(0),
            read: AtomicBool::new(false),
            skip: AtomicU32::new(0),
            next_skip: AtomicU32::new(1),
            log: Mutex::new(log),
            synced: Condvar::new(),
            checkpointing: Mutex::default(),
            background: Mutex::default(),
            #[cfg(test)]
            fail_syncs: Default::default(),
            #[cfg(test)]
            syncs: Default::default(),
        }
    }

    /// The database as it is now, for as long as the caller wants it.
    pub fn snapshot(&self) -> Arc<Catalog> {
        if !self.read.load(Ordering::Relaxed) {
            self.read.store(true, Ordering::Relaxed);
        }
        if let Ok(published) = self.published.try_read() {
            return Arc::clone(&published);
        }
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let catalog = self.wait_for_snapshot();
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        catalog
    }

    /// Most writes end sooner than a thread takes to go to sleep and wake up.
    fn wait_for_snapshot(&self) -> Arc<Catalog> {
        let started = Instant::now();
        while started.elapsed() < SPIN {
            for _ in 0..32 {
                std::hint::spin_loop();
            }
            if let Ok(published) = self.published.try_read() {
                return Arc::clone(&published);
            }
        }
        self.current()
    }

    /// The same for a write, which does not count as someone reading.
    fn current(&self) -> Arc<Catalog> {
        Arc::clone(&self.published.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn publish(&self, catalog: Arc<Catalog>) {
        catalog.publish();
        let mut published = self.published.write().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(&mut *published, catalog);
        drop(published);
        drop(old); // it can take a while: not with the lock
    }

    /// Waits for the other writes.
    pub fn writer(&self) -> Writer<'_> {
        if let Ok(writer) = self.writer.try_lock() {
            return writer;
        }
        self.writers_waiting.fetch_add(1, Ordering::Relaxed);
        let writer = lock(&self.writer);
        self.writers_waiting.fetch_sub(1, Ordering::Relaxed);
        writer
    }

    /// Runs a write on the published catalog, with these limits. `None` if it
    /// has to use a copy: someone is reading, or `write` returned `None`
    /// having undone everything.
    pub fn in_place<T>(
        &self,
        writer: &mut Writer<'_>,
        write: impl FnOnce(&mut Catalog, Option<&mut Store>, Limits) -> Option<T>,
    ) -> Option<T> {
        let sync = writer.as_ref().is_some_and(Store::sync_on_commit);
        let alone = !self.read.swap(false, Ordering::Relaxed) && self.waiting.load(Ordering::Relaxed) == 0;
        if sync {
            let mut log = lock(&self.log);
            let others = self.writers_waiting.load(Ordering::Relaxed);
            if !alone || others > 0 || log.pending.is_some() || log.syncing || log.truncate {
                return None;
            }
            // nobody else can use the log without the writer
            let result = self.with_published(|catalog| write(catalog, writer.as_mut(), self.limits(PATIENCE)))?;
            log.durable = writer.as_ref().map(Store::position);
            return result;
        }
        let patience = if alone { PATIENCE } else { PATIENCE_IN_COMPANY };
        self.with_published(|catalog| write(catalog, writer.as_mut(), self.limits(patience)))?
    }

    fn limits(&self, patience: Duration) -> Limits {
        self.config.limits.exclusive(&self.waiting, patience)
    }

    /// Gives `change` the published catalog once nobody is reading it. `None`
    /// if that takes too long.
    fn with_published<T>(&self, change: impl FnOnce(&mut Catalog) -> T) -> Option<T> {
        let readers = |published: &Arc<Catalog>| Arc::strong_count(published) - 1;
        let skip = self.skip.load(Ordering::Relaxed);
        if skip > 0 && readers(&self.published.read().unwrap_or_else(|e| e.into_inner())) > 0 {
            self.skip.store(skip - 1, Ordering::Relaxed);
            return None;
        }
        let mut published = self.published.write().unwrap_or_else(|e| e.into_inner());
        let mut started = None;
        while readers(&published) > 0 {
            if started.get_or_insert_with(Instant::now).elapsed() > WAIT_FOR_READS {
                let next = self.next_skip.load(Ordering::Relaxed);
                self.skip.store(next, Ordering::Relaxed);
                self.next_skip.store((next * 2).min(MAX_SKIP), Ordering::Relaxed);
                return None;
            }
            std::hint::spin_loop();
        }
        self.skip.store(0, Ordering::Relaxed);
        self.next_skip.store(1, Ordering::Relaxed);
        let catalog = Arc::get_mut(&mut published)?;
        let result = change(catalog);
        catalog.publish();
        Some(result)
    }

    /// A copy to change.
    pub fn begin(&self, writer: &mut Writer<'_>) -> Result<Base> {
        let Some(store) = writer.as_mut() else {
            return Ok(Base { catalog: Catalog::clone(&self.current()), before: None, failures: 0 });
        };
        let log = self.usable_log(store, lock(&self.log))?;
        let catalog = match &log.pending {
            Some(pending) => Catalog::clone(&pending.catalog),
            None => Catalog::clone(&self.current()),
        };
        Ok(Base { catalog, before: Some(store.position()), failures: log.failures.len() })
    }

    /// Removes from the WAL the commits that a failed sync lost.
    fn usable_log<'a>(&self, store: &mut Store, mut log: MutexGuard<'a, Log>) -> Result<MutexGuard<'a, Log>> {
        if log.truncate {
            if let Some(durable) = log.durable {
                store.truncate_to(durable)?;
            }
            log.truncate = false;
        }
        Ok(log)
    }

    /// Ends a write that began with `base` and recorded its changes in the
    /// store. The caller must release the writer and then [`Shared::wait`].
    pub fn end(&self, writer: &Writer<'_>, base: Base) -> Result<Commit> {
        let Base { catalog, before, failures } = base;
        let Some(store) = writer.as_ref() else {
            self.publish(Arc::new(catalog));
            return Ok(Commit::default());
        };
        let position = store.position();
        let checkpoint = self.checkpoint_due(store);
        if !store.sync_on_commit() {
            self.publish(Arc::new(catalog));
            return Ok(Commit { lsn: None, checkpoint });
        }
        let mut log = lock(&self.log);
        if let Some((_, error)) = log.failures.get(failures) {
            // what this write was based on is lost
            return Err(MyGraphError::Storage(format!("an earlier commit could not be written to disk: {error}")));
        }
        if before != Some(position) {
            log.pending = Some(Pending { position, catalog: Arc::new(catalog), file: Arc::clone(store.wal_file()) });
        }
        // without changes, what it read may still not be on disk
        Ok(Commit { lsn: Some((position.lsn, failures)), checkpoint })
    }

    fn checkpoint_due(&self, store: &Store) -> bool {
        store.wal_size() >= self.config.checkpoint_at(self.snapshot_size.load(Ordering::Relaxed))
    }

    /// The same for a write that ran in place.
    pub fn ended_in_place(&self, writer: &Writer<'_>) -> Commit {
        Commit { lsn: None, checkpoint: writer.as_ref().is_some_and(|store| self.checkpoint_due(store)) }
    }

    /// Returns once `commit` is on disk and published. One of the threads that
    /// wait syncs for all of them.
    pub fn wait(self: &Arc<Self>, commit: Commit) -> Result<()> {
        if let Some((lsn, failures)) = commit.lsn {
            self.wait_for(lsn, failures)?;
        }
        if commit.checkpoint {
            self.checkpoint_in_background();
        }
        Ok(())
    }

    fn wait_for(&self, lsn: u64, failures: usize) -> Result<()> {
        let mut log = lock(&self.log);
        loop {
            if let Some((durable, error)) = log.failures.get(failures) {
                if lsn <= *durable {
                    return Ok(());
                }
                return Err(MyGraphError::Storage(format!("the commit could not be written to disk: {error}")));
            }
            if log.durable.is_some_and(|p| p.lsn >= lsn) {
                return Ok(());
            }
            let pending = match &log.pending {
                Some(pending) if !log.syncing => pending.clone(),
                _ => {
                    log = self.synced.wait(log).unwrap_or_else(|e| e.into_inner());
                    continue;
                }
            };
            log.syncing = true;
            drop(log);
            let result = self.sync(&pending.file);
            log = lock(&self.log);
            log.syncing = false;
            match result {
                Ok(()) => {
                    self.publish(pending.catalog);
                    log.durable = Some(pending.position);
                    if log.pending.as_ref().is_some_and(|p| p.position == pending.position) {
                        log.pending = None;
                    }
                }
                Err(e) => log.fail(&e),
            }
            self.synced.notify_all();
        }
    }

    fn sync(&self, file: &File) -> Result<()> {
        #[cfg(test)]
        {
            self.syncs.fetch_add(1, Ordering::SeqCst);
            // only one thread syncs at a time
            if self.fail_syncs.load(Ordering::SeqCst) > 0 {
                self.fail_syncs.fetch_sub(1, Ordering::SeqCst);
                return Err(MyGraphError::Storage("no space left (test)".into()));
            }
        }
        Ok(file.sync_data()?)
    }

    /// Writes a snapshot and empties the WAL. Other threads read and write
    /// meanwhile, except for a moment at the start.
    pub fn checkpoint(&self) -> Result<()> {
        let _one_at_a_time = lock(&self.checkpointing);
        let (checkpoint, catalog) = {
            let mut writer = self.writer();
            let Some(store) = writer.as_mut() else { return Ok(()) };
            let mut log = lock(&self.log);
            while log.syncing {
                log = self.synced.wait(log).unwrap_or_else(|e| e.into_inner());
            }
            log = self.usable_log(store, log)?;
            // this syncs the WAL, so it stands for the sync of the commits
            // that wait for one
            let checkpoint = match store.begin_checkpoint() {
                Ok(checkpoint) => checkpoint,
                Err(e) => {
                    if log.pending.is_some() {
                        log.fail(&e);
                        self.synced.notify_all();
                    }
                    return Err(e);
                }
            };
            log.durable = Some(store.position());
            if let Some(pending) = log.pending.take() {
                self.publish(pending.catalog);
                self.synced.notify_all();
            }
            (checkpoint, self.current())
        };
        let size = checkpoint.write(&catalog)?;
        self.snapshot_size.store(size, Ordering::Relaxed);
        Ok(())
    }

    /// Starts a checkpoint in another thread, unless there is one already.
    fn checkpoint_in_background(self: &Arc<Self>) {
        let mut background = lock(&self.background);
        if background.checkpoint.as_ref().is_some_and(|c| !c.is_finished()) {
            return;
        }
        if let Some(last) = background.checkpoint.take() {
            // the WAL still has everything: it only grows until one works
            let failed = !last.join().unwrap_or(false);
            background.not_before = failed.then(|| Instant::now() + RETRY_CHECKPOINT);
        }
        if background.not_before.is_some_and(|t| Instant::now() < t) {
            return;
        }
        let shared = Arc::clone(self);
        let run = move || shared.checkpoint().is_ok();
        background.checkpoint = std::thread::Builder::new().name("mygraph-checkpoint".into()).spawn(run).ok();
    }

    /// Waits for the checkpoint in the background, if there is one.
    pub fn finish_background(&self) {
        let running = lock(&self.background).checkpoint.take();
        if let Some(checkpoint) = running {
            let _ = checkpoint.join();
        }
    }
}
