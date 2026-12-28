//! Write-ahead log.
//!
//! File layout: `MAGIC (8) | format version u16`, then records:
//! `payload length u32 | crc32(payload) u32 | payload`, where
//! `payload = lsn u64 | op count u32 | ops...`.
//!
//! One record is one committed transaction. A torn tail (crash during append)
//! is detected by length/CRC checks and truncated on open. Damage that is not
//! at the tail would take later committed transactions with it, so it is
//! reported as corruption and the file is left as it is.

use std::fs::{File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use mygraph_core::{MyGraphError, Op, Result};

use crate::codec::{Decoder, Encoder};

const MAGIC: &[u8; 8] = b"MYGRWAL\0";
pub const FORMAT_VERSION: u16 = 1;
const HEADER_LEN: u64 = 10;
const RECORD_HEADER_LEN: usize = 8;
/// The LSN and the operation count: no payload is shorter.
const MIN_PAYLOAD_LEN: usize = 12;

#[derive(Debug, Clone, PartialEq)]
pub struct WalRecord {
    pub lsn: u64,
    pub ops: Vec<Op>,
}

pub struct Wal {
    file: Arc<File>,
    size: u64,
    truncated_bytes: u64,
}

fn header() -> Vec<u8> {
    let mut h = MAGIC.to_vec();
    h.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    h
}

impl Wal {
    /// Opens (or creates) the WAL and gives `replay` the valid records it
    /// contains, one at a time: a WAL can be larger than the memory left.
    /// `snapshot_lsn` is the last LSN the snapshot already includes.
    ///
    /// With `sync`, every record was on disk before the next one was written,
    /// so an invalid record followed by a valid one is corruption. Without it
    /// the system may write a later record first, so a crash can leave the
    /// same picture: everything from the first invalid record is dropped.
    pub fn open(
        path: &Path,
        sync: bool,
        snapshot_lsn: u64,
        replay: &mut dyn FnMut(WalRecord) -> Result<()>,
    ) -> Result<Wal> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
        let file_len = file.metadata()?.len();
        let mut start = Vec::new();
        (&mut file).take(HEADER_LEN).read_to_end(&mut start)?;

        // Empty, or a crash while the header was being written: no record yet.
        if start.len() < HEADER_LEN as usize && header().starts_with(&start) {
            file.seek(SeekFrom::Start(0))?;
            file.write_all(&header())?;
            file.sync_all()?;
            return Ok(Wal { file: Arc::new(file), size: HEADER_LEN, truncated_bytes: 0 });
        }
        if start.len() < HEADER_LEN as usize || &start[..8] != MAGIC {
            return Err(MyGraphError::Corruption("WAL: bad header".into()));
        }
        let version = u16::from_le_bytes([start[8], start[9]]);
        if version != FORMAT_VERSION {
            return Err(MyGraphError::Storage(format!(
                "WAL format version {version} is not supported (expected {FORMAT_VERSION})"
            )));
        }

        let mut pos = HEADER_LEN;
        let mut last_lsn = snapshot_lsn;
        let mut reader = BufReader::with_capacity(1 << 20, &mut file);
        while let Some(payload) = read_payload(&mut reader, file_len - pos)? {
            let rec = decode_record(&payload, pos)?;
            last_lsn = last_lsn.max(rec.lsn);
            replay(rec)?;
            pos += (RECORD_HEADER_LEN + payload.len()) as u64;
        }
        drop(reader);
        let truncated_bytes = file_len - pos;
        if truncated_bytes > 0 {
            if sync {
                let mut tail = Vec::new();
                file.seek(SeekFrom::Start(pos))?;
                file.read_to_end(&mut tail)?;
                if let Some(lsn) = find_later_record(&tail, last_lsn) {
                    return Err(MyGraphError::Corruption(format!(
                        "WAL: damaged record at byte {pos}, before committed record {lsn}; the file was not changed"
                    )));
                }
            }
            file.set_len(pos)?;
            file.sync_all()?;
        }
        Ok(Wal { file: Arc::new(file), size: pos, truncated_bytes })
    }

    /// Gives `replay` every record of a WAL that is no longer written to. All
    /// of it was synced, so anything invalid is corruption.
    pub fn read(path: &Path, replay: &mut dyn FnMut(WalRecord) -> Result<()>) -> Result<()> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut start = Vec::new();
        (&mut file).take(HEADER_LEN).read_to_end(&mut start)?;
        if start != header() {
            return Err(MyGraphError::Corruption("WAL: bad header".into()));
        }
        let mut pos = HEADER_LEN;
        let mut reader = BufReader::with_capacity(1 << 20, file);
        while let Some(payload) = read_payload(&mut reader, file_len - pos)? {
            replay(decode_record(&payload, pos)?)?;
            pos += (RECORD_HEADER_LEN + payload.len()) as u64;
        }
        if pos < file_len {
            return Err(MyGraphError::Corruption(format!(
                "WAL: damaged record at byte {pos} of {}; the file was not changed",
                path.display()
            )));
        }
        Ok(())
    }

    /// Appends a record. It is durable once [`Wal::file`] is synced.
    pub fn append(&mut self, rec: &WalRecord) -> Result<()> {
        let mut payload = Encoder::default();
        payload.u64(rec.lsn);
        payload.u32(rec.ops.len() as u32);
        for op in &rec.ops {
            payload.op(op)?;
        }
        let len = u32::try_from(payload.buf.len())
            .map_err(|_| MyGraphError::Storage("transaction too large for a WAL record".into()))?;
        let mut frame = Vec::with_capacity(RECORD_HEADER_LEN + payload.buf.len());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&crc32fast::hash(&payload.buf).to_le_bytes());
        frame.extend_from_slice(&payload.buf);

        let result = (|| -> Result<()> {
            (&*self.file).seek(SeekFrom::Start(self.size))?;
            (&*self.file).write_all(&frame)?;
            Ok(())
        })();
        match result {
            Ok(()) => {
                self.size += frame.len() as u64;
                Ok(())
            }
            Err(e) => {
                // Drop any partial write so the next append starts clean.
                let _ = self.file.set_len(self.size);
                Err(e)
            }
        }
    }

    /// Discards the records from byte `size` on.
    pub fn truncate(&mut self, size: u64) -> Result<()> {
        self.file.set_len(size)?;
        self.file.sync_all()?;
        self.size = size;
        Ok(())
    }

    /// The file, to sync it while more records are written.
    pub fn file(&self) -> &Arc<File> {
        &self.file
    }

    /// Whether there is no record.
    pub fn is_empty(&self) -> bool {
        self.size == HEADER_LEN
    }

    /// Creates an empty WAL at `path`, already durable.
    pub fn create(path: &Path) -> Result<Wal> {
        let mut file = OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path)?;
        file.write_all(&header())?;
        file.sync_all()?;
        Ok(Wal { file: Arc::new(file), size: HEADER_LEN, truncated_bytes: 0 })
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Bytes of torn/corrupted tail discarded when the WAL was opened.
    pub fn truncated_bytes(&self) -> u64 {
        self.truncated_bytes
    }
}

/// The length and CRC of a record.
fn record_header(header: [u8; RECORD_HEADER_LEN]) -> (usize, u32) {
    let [a, b, c, d, e, f, g, h] = header;
    (u32::from_le_bytes([a, b, c, d]) as usize, u32::from_le_bytes([e, f, g, h]))
}

/// The payload of the next record, or `None` when it is torn or damaged.
/// `left` is how many bytes the file still has.
fn read_payload(reader: &mut impl Read, left: u64) -> Result<Option<Vec<u8>>> {
    let Some(left) = left.checked_sub(RECORD_HEADER_LEN as u64) else { return Ok(None) };
    let mut header = [0; RECORD_HEADER_LEN];
    reader.read_exact(&mut header)?;
    let (len, crc) = record_header(header);
    // A tail of zeros reads as an empty payload with a matching CRC.
    if len < MIN_PAYLOAD_LEN || len as u64 > left {
        return Ok(None);
    }
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok((crc32fast::hash(&payload) == crc).then_some(payload))
}

/// The record in `payload`, which starts at byte `pos` of the file. With a
/// valid CRC it was written whole, so failing to decode it is an error, not a
/// torn write.
fn decode_record(payload: &[u8], pos: u64) -> Result<WalRecord> {
    let unreadable = |e: &str| MyGraphError::Corruption(format!("WAL: record at byte {pos} cannot be read: {e}"));
    let mut d = Decoder::new(payload);
    let mut decode = || -> Result<WalRecord> {
        let lsn = d.u64()?;
        let n = d.u32()?;
        let ops = (0..n).map(|_| d.op()).collect::<Result<Vec<_>>>()?;
        Ok(WalRecord { lsn, ops })
    };
    let rec = decode().map_err(|e| unreadable(&e.to_string()))?;
    if !d.is_empty() {
        return Err(unreadable("trailing data"));
    }
    Ok(rec)
}

/// Whether there is a whole record at `pos` of `data`.
fn is_record(data: &[u8], pos: usize) -> bool {
    let header = data.get(pos..pos + RECORD_HEADER_LEN).and_then(|h| h.try_into().ok());
    let Some((len, crc)) = header.map(record_header) else { return false };
    let start = pos + RECORD_HEADER_LEN;
    let payload = start.checked_add(len).and_then(|end| data.get(start..end));
    len >= MIN_PAYLOAD_LEN && payload.is_some_and(|p| crc32fast::hash(p) == crc)
}

/// The LSN of a valid record after the invalid one that `data` starts with,
/// newer than `last_lsn`. The length of the invalid record cannot be trusted,
/// so every position is tried; checking the LSN first avoids hashing at most.
fn find_later_record(data: &[u8], last_lsn: u64) -> Option<u64> {
    let max_records = data.len() / (RECORD_HEADER_LEN + MIN_PAYLOAD_LEN);
    let newest = last_lsn.saturating_add(max_records as u64);
    (1..data.len()).find_map(|p| {
        let start = p + RECORD_HEADER_LEN;
        let lsn = u64::from_le_bytes(data.get(start..start + 8)?.try_into().ok()?);
        (lsn > last_lsn && lsn <= newest && is_record(data, p)).then_some(lsn)
    })
}
