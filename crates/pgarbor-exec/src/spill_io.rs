//! Sorted-run and HashAgg-batch writers/readers backed by [`SpillStore`].
//! Split from `spill.rs`.
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use pgarbor_common::{PgError, Result};
use pgarbor_types::{tuple, Datum};

use crate::runtime::Row;

use super::{encode_len, spool_error, SpillDiskUsage, SpillStore, IO_BUF_CAPACITY};

static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(1);

/// Writer for a single sorted run on temporary storage.
///
/// Record format:
/// - `random_access == false`: `[len: u32 LE][encoded_row]`
/// - `random_access == true`:  `[len: u32 LE][encoded_row][len: u32 LE]`
///   (trailing length enables O(1) backward reads, matching PG `logtape.c`.)
pub(crate) struct SpillRunWriter {
    writer: Option<BufWriter<SpillStore>>,
    disk: SpillDiskUsage,
    file_id: u64,
    #[cfg(test)]
    rows: u64,
    bytes: u64,
    random_access: bool,
}

impl SpillRunWriter {
    pub(crate) fn create(disk: SpillDiskUsage, random_access: bool) -> Result<Self> {
        let store = SpillStore::create(&disk)?;
        Ok(Self {
            writer: Some(BufWriter::with_capacity(IO_BUF_CAPACITY, store)),
            disk,
            file_id: NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed),
            #[cfg(test)]
            rows: 0,
            bytes: 0,
            random_access,
        })
    }

    pub(crate) fn push(&mut self, row: &[Datum]) -> Result<usize> {
        let encoded = tuple::encode_row(row)?;
        let len = encode_len(&encoded)?;
        let written = 4usize + encoded.len() + if self.random_access { 4 } else { 0 };
        self.disk.reserve(written as u64)?;
        let len_bytes = len.to_le_bytes();
        let w = self.writer.as_mut().ok_or_else(|| PgError::internal("spill run writer already finished"))?;
        w.write_all(&len_bytes).map_err(spool_error)?;
        w.write_all(&encoded).map_err(spool_error)?;
        if self.random_access {
            w.write_all(&len_bytes).map_err(spool_error)?;
        }
        #[cfg(test)]
        {
            self.rows += 1;
        }
        self.bytes += written as u64;
        self.disk.add(written as u64);
        Ok(written)
    }

    /// Flush buffered writes and return a reader positioned at the beginning of the run.
    pub(crate) fn finish(mut self) -> Result<SpillRunReader> {
        let mut w = self.writer.take().ok_or_else(|| PgError::internal("spill run writer already finished"))?;
        w.flush().map_err(spool_error)?;
        let mut store = w.into_inner().map_err(|e| spool_error(e.into_error()))?;
        store.seek(SeekFrom::Start(0)).map_err(spool_error)?;
        let bytes = self.bytes;
        let file_id = self.file_id;
        #[cfg(test)]
        let rows = self.rows;
        let random_access = self.random_access;
        let disk = self.disk.clone();
        // Transfer byte ownership to SpillRunReader so Drop does not double-subtract.
        self.bytes = 0;
        Ok(SpillRunReader {
            reader: BufReader::with_capacity(IO_BUF_CAPACITY, store),
            disk,
            file_id,
            #[cfg(test)]
            rows,
            bytes,
            pos: 0,
            random_access,
            scratch: Vec::new(),
        })
    }
}

impl Drop for SpillRunWriter {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.disk.release(self.file_id, self.bytes);
            self.bytes = 0;
        }
    }
}

/// Sequential (and optionally bidirectional) reader over a single sorted spill run.
/// Deletes its underlying temporary storage strictly on `Drop`.
pub(crate) struct SpillRunReader {
    reader: BufReader<SpillStore>,
    disk: SpillDiskUsage,
    file_id: u64,
    #[cfg(test)]
    rows: u64,
    bytes: u64,
    pos: u64,
    random_access: bool,
    scratch: Vec<u8>,
}

impl SpillRunReader {
    #[cfg(test)]
    pub(crate) fn rows(&self) -> u64 {
        self.rows
    }

    pub(crate) fn next(&mut self) -> Result<Option<Row>> {
        if self.pos >= self.bytes {
            return Ok(None);
        }
        let mut len_buf = [0u8; 4];
        self.reader.read_exact(&mut len_buf).map_err(spool_error)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        self.scratch.resize(len, 0);
        self.reader.read_exact(&mut self.scratch).map_err(spool_error)?;
        let mut step = 4u64 + len as u64;
        if self.random_access {
            let mut tail = [0u8; 4];
            self.reader.read_exact(&mut tail).map_err(spool_error)?;
            step += 4;
        }
        self.pos += step;
        Ok(Some(tuple::decode_row(&self.scratch)?))
    }

    /// Read the record immediately before the current byte offset (requires `random_access`).
    /// After reading, `pos` stands at the start of that record.
    pub(crate) fn prev(&mut self) -> Result<Option<Row>> {
        if !self.random_access {
            return Err(PgError::internal("spill run does not support backward reads"));
        }
        if self.pos == 0 {
            return Ok(None);
        }
        if self.pos < 8 {
            return Err(PgError::corruption("truncated trailing length in spill run"));
        }
        let tail_pos = self.pos - 4;
        self.reader.seek(SeekFrom::Start(tail_pos)).map_err(spool_error)?;
        let mut tail = [0u8; 4];
        self.reader.read_exact(&mut tail).map_err(spool_error)?;
        let len = u32::from_le_bytes(tail) as u64;
        let record_start = tail_pos.checked_sub(len + 4)
            .ok_or_else(|| PgError::corruption("invalid trailing length in spill run"))?;
        self.reader.seek(SeekFrom::Start(record_start + 4)).map_err(spool_error)?;
        self.scratch.resize(len as usize, 0);
        self.reader.read_exact(&mut self.scratch).map_err(spool_error)?;
        self.pos = record_start;
        Ok(Some(tuple::decode_row(&self.scratch)?))
    }

    /// Seek to the byte offset of the very last record when jumping back from EOF.
    pub(crate) fn seek_pos(&mut self, pos: u64) -> Result<()> {
        let clamped = pos.min(self.bytes);
        self.reader.seek(SeekFrom::Start(clamped)).map_err(spool_error)?;
        self.pos = clamped;
        Ok(())
    }

    pub(crate) fn pos(&self) -> u64 {
        self.pos
    }

    pub(crate) fn rewind(&mut self) -> Result<()> {
        self.seek_pos(0)
    }
}

impl Drop for SpillRunReader {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.disk.release(self.file_id, self.bytes);
            self.bytes = 0;
        }
    }
}

/// Writer for a spilled HashAgg partition batch (PG `hashagg_spill_tuple`).
///
/// Record format: `[hash: u32 LE][len: u32 LE][encoded_row]`.
pub(crate) struct SpillBatchWriter {
    writer: Option<BufWriter<SpillStore>>,
    disk: SpillDiskUsage,
    file_id: u64,
    tuples: u64,
    bytes: u64,
}

impl SpillBatchWriter {
    pub(crate) fn create(disk: SpillDiskUsage) -> Result<Self> {
        let store = SpillStore::create(&disk)?;
        Ok(Self {
            writer: Some(BufWriter::with_capacity(IO_BUF_CAPACITY, store)),
            disk,
            file_id: NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed),
            tuples: 0,
            bytes: 0,
        })
    }

    #[cfg(test)]
    pub(crate) fn tuples(&self) -> u64 {
        self.tuples
    }

    pub(crate) fn push(&mut self, hash: u32, row: &[Datum]) -> Result<usize> {
        let encoded = tuple::encode_row(row)?;
        let len = encode_len(&encoded)?;
        let written = 8usize + encoded.len();
        self.disk.reserve(written as u64)?;
        let w = self.writer.as_mut().ok_or_else(|| PgError::internal("spill batch writer already finished"))?;
        w.write_all(&hash.to_le_bytes()).map_err(spool_error)?;
        w.write_all(&len.to_le_bytes()).map_err(spool_error)?;
        w.write_all(&encoded).map_err(spool_error)?;
        self.tuples += 1;
        self.bytes += written as u64;
        self.disk.add(written as u64);
        Ok(written)
    }

    pub(crate) fn finish(mut self) -> Result<SpillBatchReader> {
        let mut w = self.writer.take().ok_or_else(|| PgError::internal("spill batch writer already finished"))?;
        w.flush().map_err(spool_error)?;
        let mut store = w.into_inner().map_err(|e| spool_error(e.into_error()))?;
        store.seek(SeekFrom::Start(0)).map_err(spool_error)?;
        let bytes = self.bytes;
        let file_id = self.file_id;
        let tuples = self.tuples;
        let disk = self.disk.clone();
        // Transfer byte ownership to SpillBatchReader so Drop does not double-subtract.
        self.bytes = 0;
        Ok(SpillBatchReader {
            reader: BufReader::with_capacity(IO_BUF_CAPACITY, store),
            disk,
            file_id,
            tuples,
            bytes,
            read: 0,
            scratch: Vec::new(),
        })
    }
}

impl Drop for SpillBatchWriter {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.disk.release(self.file_id, self.bytes);
            self.bytes = 0;
        }
    }
}

/// Sequential reader over a spilled HashAgg partition batch (PG `hashagg_batch_read`).
/// Deletes its underlying temporary storage strictly on `Drop`.
pub(crate) struct SpillBatchReader {
    reader: BufReader<SpillStore>,
    disk: SpillDiskUsage,
    file_id: u64,
    tuples: u64,
    bytes: u64,
    read: u64,
    scratch: Vec<u8>,
}

impl SpillBatchReader {
    pub(crate) fn next(&mut self) -> Result<Option<(u32, Row)>> {
        if self.read >= self.tuples {
            return Ok(None);
        }
        let mut header = [0u8; 8];
        self.reader.read_exact(&mut header).map_err(spool_error)?;
        let hash = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
        let len = u32::from_le_bytes([header[4], header[5], header[6], header[7]]) as usize;
        self.scratch.resize(len, 0);
        self.reader.read_exact(&mut self.scratch).map_err(spool_error)?;
        self.read += 1;
        Ok(Some((hash, tuple::decode_row(&self.scratch)?)))
    }
}

impl Drop for SpillBatchReader {
    fn drop(&mut self) {
        if self.bytes > 0 {
            self.disk.release(self.file_id, self.bytes);
            self.bytes = 0;
        }
    }
}
