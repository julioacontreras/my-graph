//! MyGraph persistence.
//!
//! v0.1 storage model: the whole catalog lives in memory; durability comes
//! from a write-ahead log plus periodic full snapshots (checkpoints).
//!
//! ```text
//! <data dir>/
//! ├── LOCK           exclusive lock held while the instance is open
//! ├── snapshot.dat   last checkpoint (versioned, CRC32-protected)
//! ├── wal.prev.log   only while a checkpoint is being written: the
//! │                  transactions it will include
//! └── wal.log        committed transactions since that checkpoint
//! ```
//!
//! A checkpoint moves the WAL aside and starts another, so transactions go on
//! while the snapshot is written; then it deletes the old one.
//!
//! Recovery = load snapshot, then replay the records of both with LSN >
//! snapshot LSN.
//! The page-based store with buffer pool (spec §6) replaces this in Phase 3;
//! the `Store` API is meant to survive that change.

mod codec;
pub mod snapshot;
pub mod wal;

use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mygraph_core::{Catalog, MyGraphError, Op, Result};

use wal::Wal;
pub use wal::WalRecord;

#[derive(Debug, Clone)]
pub struct StoreConfig {
    /// fsync the WAL on every commit.
    pub sync_on_commit: bool,
}

impl Default for StoreConfig {
    fn default() -> Self {
        StoreConfig { sync_on_commit: true }
    }
}

/// Information gathered while opening a store.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecoveryInfo {
    pub snapshot_lsn: u64,
    pub replayed_records: usize,
    pub truncated_wal_bytes: u64,
}

/// How far the WAL goes: its last record and its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    pub lsn: u64,
    size: u64,
}

/// A checkpoint in progress, see [`Store::begin_checkpoint`].
#[must_use]
pub struct Checkpoint {
    root: PathBuf,
    lsn: u64,
}

impl Checkpoint {
    /// Writes the snapshot of `catalog`, which must be as it was when the
    /// checkpoint began, and deletes the records it includes. Needs no access
    /// to the store. After an error everything is still on disk, and the next
    /// checkpoint includes it. Returns the bytes of the snapshot.
    pub fn write(self, catalog: &Catalog) -> Result<u64> {
        snapshot::write(&self.root.join(SNAPSHOT), catalog, self.lsn)?;
        remove_if_there(&self.root.join(PREVIOUS_WAL))?;
        snapshot::sync_dir(&self.root)?;
        Ok(snapshot_size(&self.root))
    }
}

const SNAPSHOT: &str = "snapshot.dat";
const WAL: &str = "wal.log";
const PREVIOUS_WAL: &str = "wal.prev.log";
/// The next WAL, before it takes its name.
const NEW_WAL: &str = "wal.new.log";

fn remove_if_there(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

pub struct Store {
    root: PathBuf,
    wal: Wal,
    sync_on_commit: bool,
    /// The WAL could not be given its name back: nothing more can be recorded.
    lost: bool,
    last_lsn: u64,
    snapshot_size: u64,
    recovery: RecoveryInfo,
    _lock: File,
}

/// Only used to decide when to write the next one, so an error is no problem.
fn snapshot_size(root: &Path) -> u64 {
    fs::metadata(root.join(SNAPSHOT)).map_or(0, |m| m.len())
}

impl Store {
    /// Opens (creating if needed) a data directory and recovers its catalog.
    pub fn open(root: &Path, config: &StoreConfig) -> Result<(Store, Catalog)> {
        fs::create_dir_all(root)?;
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(root.join("LOCK"))?;
        lock.try_lock().map_err(|_| {
            MyGraphError::Storage(format!("data directory {} is in use by another MyGraph instance", root.display()))
        })?;

        let (mut catalog, snapshot_lsn) = snapshot::read(&root.join(SNAPSHOT))?.unwrap_or_else(|| (Catalog::new(), 0));
        let mut last_lsn = snapshot_lsn;
        let mut replayed = 0;
        let mut replay = |rec: WalRecord| {
            if rec.lsn <= snapshot_lsn {
                return Ok(());
            }
            if rec.lsn != last_lsn + 1 {
                return Err(MyGraphError::Corruption(format!(
                    "WAL sequence gap: expected LSN {}, found {}",
                    last_lsn + 1,
                    rec.lsn
                )));
            }
            for op in &rec.ops {
                catalog
                    .apply(op)
                    .map_err(|e| MyGraphError::Corruption(format!("WAL record {} cannot be replayed: {e}", rec.lsn)))?;
            }
            last_lsn = rec.lsn;
            replayed += 1;
            Ok(())
        };
        // A crash during a checkpoint leaves two. The first was synced before
        // the second had any record, so damage in it is never a torn write.
        let previous = root.join(PREVIOUS_WAL);
        if previous.exists() {
            Wal::read(&previous, &mut replay)?;
        }
        remove_if_there(&root.join(NEW_WAL))?;
        let wal = Wal::open(&root.join(WAL), config.sync_on_commit, snapshot_lsn, &mut replay)?;
        // A new WAL survives a power loss only once its directory entry does.
        snapshot::sync_dir(root)?;
        let recovery =
            RecoveryInfo { snapshot_lsn, replayed_records: replayed, truncated_wal_bytes: wal.truncated_bytes() };
        let snapshot_size = snapshot_size(root);
        let sync_on_commit = config.sync_on_commit;
        let root = root.to_path_buf();
        Ok((Store { root, wal, sync_on_commit, lost: false, last_lsn, snapshot_size, recovery, _lock: lock }, catalog))
    }

    /// Records one committed transaction, durably if so configured.
    pub fn commit(&mut self, ops: Vec<Op>) -> Result<()> {
        let before = self.position();
        self.append(ops)?;
        if self.sync_on_commit && self.position() != before {
            if let Err(e) = self.wal.file().sync_data() {
                self.truncate_to(before)?;
                return Err(e.into());
            }
        }
        Ok(())
    }

    /// Records one transaction, which is durable once [`Store::wal_file`] is
    /// synced. Several can share one sync.
    pub fn append(&mut self, ops: Vec<Op>) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        if self.lost {
            return Err(MyGraphError::Storage(
                "the WAL was lost after a failed checkpoint; open the data again".into(),
            ));
        }
        let lsn = self.last_lsn + 1;
        self.wal.append(&WalRecord { lsn, ops })?;
        self.last_lsn = lsn;
        Ok(())
    }

    pub fn sync_on_commit(&self) -> bool {
        self.sync_on_commit
    }

    pub fn wal_file(&self) -> &Arc<File> {
        self.wal.file()
    }

    pub fn position(&self) -> Position {
        Position { lsn: self.last_lsn, size: self.wal.size() }
    }

    /// Discards the transactions recorded after `position`, which must be in
    /// the current WAL.
    pub fn truncate_to(&mut self, position: Position) -> Result<()> {
        self.wal.truncate(position.size)?;
        self.last_lsn = position.lsn;
        Ok(())
    }

    /// Starts a checkpoint of what is recorded so far: syncs the WAL, moves it
    /// aside and starts another. Transactions can be recorded at once, while
    /// [`Checkpoint::write`] does the long part. Only one can run at a time.
    pub fn begin_checkpoint(&mut self) -> Result<Checkpoint> {
        let (wal, previous, new) = (self.root.join(WAL), self.root.join(PREVIOUS_WAL), self.root.join(NEW_WAL));
        self.wal.file().sync_data()?;
        // the last checkpoint failed if there is one: this will include both
        if !self.wal.is_empty() && !previous.exists() {
            let next = Wal::create(&new)?;
            fs::rename(&wal, &previous)?;
            if let Err(e) = fs::rename(&new, &wal).map_err(Into::into).and_then(|()| snapshot::sync_dir(&self.root)) {
                // take the old one back, whatever has its name now
                self.lost = fs::rename(&previous, &wal).is_err();
                return Err(e);
            }
            self.wal = next;
        }
        Ok(Checkpoint { root: self.root.clone(), lsn: self.last_lsn })
    }

    /// Writes a snapshot of `catalog` (which must reflect every committed
    /// record) and empties the WAL.
    pub fn checkpoint(&mut self, catalog: &Catalog) -> Result<()> {
        self.snapshot_size = self.begin_checkpoint()?.write(catalog)?;
        Ok(())
    }

    pub fn wal_size(&self) -> u64 {
        self.wal.size()
    }

    /// Bytes of the snapshot when the store was opened or [`Store::checkpoint`]
    /// wrote it; 0 if there is none.
    pub fn snapshot_size(&self) -> u64 {
        self.snapshot_size
    }

    pub fn last_lsn(&self) -> u64 {
        self.last_lsn
    }

    pub fn recovery_info(&self) -> &RecoveryInfo {
        &self.recovery
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mygraph_core::{Change, PropertyMap, Value, DEFAULT_DATABASE, DEFAULT_SCHEMA};

    fn node_op(id: u64) -> Op {
        Op::Graph {
            database: DEFAULT_DATABASE.into(),
            schema: DEFAULT_SCHEMA.into(),
            change: Change::CreateNode {
                id,
                labels: vec!["User".into()],
                properties: PropertyMap::from([("n".into(), Value::from(id as i64))]),
                created_at: 0,
                updated_at: 0,
            },
        }
    }

    fn node_count(c: &Catalog) -> usize {
        c.database(DEFAULT_DATABASE).unwrap().schema(DEFAULT_SCHEMA).unwrap().graph.node_count()
    }

    #[test]
    fn wal_replay_and_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = StoreConfig::default();
        {
            let (mut store, mut cat) = Store::open(dir.path(), &cfg).unwrap();
            for id in 0..3 {
                let op = node_op(id);
                cat.apply(&op).unwrap();
                store.commit(vec![op]).unwrap();
            }
        }
        {
            let (mut store, mut cat) = Store::open(dir.path(), &cfg).unwrap();
            assert_eq!(store.recovery_info().replayed_records, 3);
            assert_eq!(node_count(&cat), 3);
            store.checkpoint(&cat).unwrap();
            let op = node_op(3);
            cat.apply(&op).unwrap();
            store.commit(vec![op]).unwrap();
        }
        let (store, cat) = Store::open(dir.path(), &cfg).unwrap();
        assert_eq!(store.recovery_info().snapshot_lsn, 3);
        assert_eq!(store.recovery_info().replayed_records, 1);
        assert_eq!(node_count(&cat), 4);
        assert_eq!(cat.database(DEFAULT_DATABASE).unwrap().ids.next_node_id, 4);
    }

    #[test]
    fn torn_wal_tail_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = StoreConfig::default();
        {
            let (mut store, _) = Store::open(dir.path(), &cfg).unwrap();
            store.commit(vec![node_op(0)]).unwrap();
            store.commit(vec![node_op(1)]).unwrap();
        }
        let wal_path = dir.path().join("wal.log");
        let len = fs::metadata(&wal_path).unwrap().len();
        OpenOptions::new().write(true).open(&wal_path).unwrap().set_len(len - 3).unwrap();

        let (store, cat) = Store::open(dir.path(), &cfg).unwrap();
        assert_eq!(node_count(&cat), 1);
        assert!(store.recovery_info().truncated_wal_bytes > 0);
    }

    /// A closed store with nodes 0..3 in its WAL, and the position of each record.
    fn three_records() -> (tempfile::TempDir, PathBuf, Vec<usize>) {
        let dir = tempfile::tempdir().unwrap();
        let mut starts = Vec::new();
        {
            let (mut store, _) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
            for id in 0..3 {
                starts.push(store.wal_size() as usize);
                store.commit(vec![node_op(id)]).unwrap();
            }
        }
        let wal = dir.path().join("wal.log");
        (dir, wal, starts)
    }

    fn flip(path: &Path, at: usize) -> Vec<u8> {
        let mut bytes = fs::read(path).unwrap();
        bytes[at] ^= 0xff;
        fs::write(path, &bytes).unwrap();
        bytes
    }

    #[test]
    fn damage_before_a_committed_record_is_corruption() {
        // in the first and the middle record: the length, the CRC, the payload
        for (record, offset) in [(0, 0), (0, 12), (1, 0), (1, 3), (1, 4), (1, 12), (1, 25)] {
            let (dir, wal, starts) = three_records();
            let damaged = flip(&wal, starts[record] + offset);
            let r = Store::open(dir.path(), &StoreConfig::default());
            assert!(matches!(r, Err(MyGraphError::Corruption(_))), "record {record}, byte {offset}");
            assert_eq!(fs::read(&wal).unwrap(), damaged, "the file must be left as it is");
        }
    }

    #[test]
    fn damaged_last_record_is_truncated() {
        for offset in [0, 4, 12] {
            let (dir, wal, starts) = three_records();
            flip(&wal, starts[2] + offset);
            let (store, cat) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
            assert_eq!(node_count(&cat), 2);
            assert!(store.recovery_info().truncated_wal_bytes > 0);
        }
    }

    #[test]
    fn zero_filled_tail_is_truncated() {
        let (dir, wal, _) = three_records();
        let mut bytes = fs::read(&wal).unwrap();
        bytes.extend([0; 4096]);
        fs::write(&wal, bytes).unwrap();
        let (store, cat) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
        assert_eq!(node_count(&cat), 3);
        assert_eq!(store.recovery_info().truncated_wal_bytes, 4096);
    }

    #[test]
    fn without_sync_everything_after_the_damage_is_dropped() {
        let (dir, wal, starts) = three_records();
        flip(&wal, starts[1] + 12);
        let (store, cat) = Store::open(dir.path(), &StoreConfig { sync_on_commit: false }).unwrap();
        assert_eq!(node_count(&cat), 1);
        assert!(store.recovery_info().truncated_wal_bytes > 0);
    }

    #[test]
    fn damage_in_records_the_snapshot_includes_loses_nothing() {
        let (dir, wal, starts) = three_records();
        let old_wal = fs::read(&wal).unwrap();
        {
            let (mut store, cat) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
            store.checkpoint(&cat).unwrap();
        }
        // a crash after writing the snapshot and before emptying the WAL
        fs::write(&wal, old_wal).unwrap();
        flip(&wal, starts[1] + 12);
        let (_, cat) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
        assert_eq!(node_count(&cat), 3);
    }

    #[test]
    fn whole_record_that_cannot_be_decoded_is_not_dropped() {
        let (dir, wal, _) = three_records();
        let mut payload = 4u64.to_le_bytes().to_vec();
        payload.extend(1u32.to_le_bytes());
        payload.push(0xee); // an operation this version does not know
        let mut bytes = fs::read(&wal).unwrap();
        bytes.extend((payload.len() as u32).to_le_bytes());
        bytes.extend(crc32fast::hash(&payload).to_le_bytes());
        bytes.extend(payload);
        fs::write(&wal, &bytes).unwrap();
        assert!(matches!(Store::open(dir.path(), &StoreConfig::default()), Err(MyGraphError::Corruption(_))));
        assert_eq!(fs::read(&wal).unwrap(), bytes);
    }

    /// A crash at any point of a checkpoint loses nothing.
    #[test]
    fn interrupted_checkpoints_lose_nothing() {
        let copy = |from: &Path| {
            let to = tempfile::tempdir().unwrap();
            for entry in fs::read_dir(from).unwrap().map(|e| e.unwrap()).filter(|e| e.file_name() != "LOCK") {
                fs::copy(entry.path(), to.path().join(entry.file_name())).unwrap();
            }
            to
        };
        for sync_on_commit in [true, false] {
            let cfg = StoreConfig { sync_on_commit };
            let check = |dir: &Path, nodes: usize, step: &str| {
                for _ in 0..2 {
                    let (mut store, cat) = Store::open(dir, &cfg).unwrap();
                    assert_eq!(node_count(&cat), nodes, "{step}");
                    // and it goes on from there
                    store.commit(vec![node_op(nodes as u64)]).unwrap();
                    drop(store);
                    let (mut store, cat) = Store::open(dir, &cfg).unwrap();
                    assert_eq!(node_count(&cat), nodes + 1, "{step}");
                    let op = Op::Graph {
                        database: DEFAULT_DATABASE.into(),
                        schema: DEFAULT_SCHEMA.into(),
                        change: Change::DeleteNode { id: nodes as u64 },
                    };
                    let mut after = cat.clone();
                    after.apply(&op).unwrap();
                    store.commit(vec![op]).unwrap();
                    store.checkpoint(&after).unwrap();
                    assert!(!dir.join(PREVIOUS_WAL).exists(), "{step}");
                }
            };
            let dir = tempfile::tempdir().unwrap();
            let (mut store, mut cat) = Store::open(dir.path(), &cfg).unwrap();
            let mut add = |store: &mut Store, id| {
                cat.apply(&node_op(id)).unwrap();
                store.commit(vec![node_op(id)]).unwrap();
                cat.clone()
            };
            add(&mut store, 0);
            let two = add(&mut store, 1);

            // the WAL moved aside, before the new one takes its name
            let moved = copy(dir.path());
            fs::rename(moved.path().join(WAL), moved.path().join(PREVIOUS_WAL)).unwrap();
            fs::write(moved.path().join(NEW_WAL), b"MYG").unwrap();
            check(moved.path(), 2, "moved aside");

            // both in place, no snapshot yet
            let checkpoint = store.begin_checkpoint().unwrap();
            check(copy(dir.path()).path(), 2, "just begun");
            let three = add(&mut store, 2);
            let old_wal = fs::read(dir.path().join(PREVIOUS_WAL)).unwrap();
            check(copy(dir.path()).path(), 3, "begun, with a later record");
            fs::write(dir.path().join("snapshot.tmp"), b"half").unwrap();
            check(copy(dir.path()).path(), 3, "half a snapshot");

            // damage in the first is not a torn write
            let damaged = copy(dir.path());
            flip(&damaged.path().join(PREVIOUS_WAL), old_wal.len() - 1);
            assert!(matches!(Store::open(damaged.path(), &cfg), Err(MyGraphError::Corruption(_))));

            // the snapshot written, the old WAL not deleted yet
            checkpoint.write(&two).unwrap();
            let kept = copy(dir.path());
            fs::write(kept.path().join(PREVIOUS_WAL), &old_wal).unwrap();
            check(kept.path(), 3, "not deleted yet");
            check(copy(dir.path()).path(), 3, "finished");

            // one that fails is included in the next
            drop(store.begin_checkpoint().unwrap());
            add(&mut store, 3);
            let again = store.begin_checkpoint().unwrap();
            let four = add(&mut store, 4);
            let mut at_begin = three.clone();
            at_begin.apply(&node_op(3)).unwrap();
            again.write(&at_begin).unwrap();
            check(copy(dir.path()).path(), 5, "after one that failed");
            store.checkpoint(&four).unwrap();
            assert!(store.wal.is_empty() && !dir.path().join(PREVIOUS_WAL).exists());
        }
    }

    #[test]
    fn half_written_wal_header_is_completed() {
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("wal.log");
        fs::write(&wal, b"MYGRW").unwrap();
        {
            let (mut store, _) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
            store.commit(vec![node_op(0)]).unwrap();
        }
        assert_eq!(node_count(&Store::open(dir.path(), &StoreConfig::default()).unwrap().1), 1);

        fs::write(&wal, b"other").unwrap();
        assert!(matches!(Store::open(dir.path(), &StoreConfig::default()), Err(MyGraphError::Corruption(_))));
    }

    #[test]
    fn corrupted_snapshot_is_detected() {
        let dir = tempfile::tempdir().unwrap();
        {
            let (mut store, cat) = Store::open(dir.path(), &StoreConfig::default()).unwrap();
            store.checkpoint(&cat).unwrap();
        }
        let path = dir.path().join("snapshot.dat");
        let mut bytes = fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xff;
        fs::write(&path, bytes).unwrap();
        assert!(matches!(Store::open(dir.path(), &StoreConfig::default()), Err(MyGraphError::Corruption(_))));
    }

    #[test]
    fn directory_is_locked_while_open() {
        let dir = tempfile::tempdir().unwrap();
        let _first = Store::open(dir.path(), &StoreConfig::default()).unwrap();
        assert!(Store::open(dir.path(), &StoreConfig::default()).is_err());
    }
}
