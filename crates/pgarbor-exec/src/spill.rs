//! Temporary-file run and batch storage for external merge sorts and spilled hash aggregations.
//!
//! PG references: `src/backend/utils/sort/tuplesort.c`, `src/backend/utils/sort/logtape.c`,
//! `src/backend/executor/nodeAgg.c`.
//!
//! On non-wasm32 targets each run or batch uses an unnamed OS temporary file via
//! `tempfile::tempfile()`, which is unlinked on creation (Unix) or delete-on-close (Windows),
//! guaranteeing strict cleanup when dropped — including on errors or early returns.
//! On `wasm32`, storage falls back cleanly to an in-memory `Cursor<Vec<u8>>`.
use std::cell::Cell;
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::rc::Rc;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::physical::PAGE_SIZE;
use pgarbor_types::{tuple, Datum};

use crate::runtime::Row;

/// Minimum and maximum merge fan-in (PG `tuplesort.c`: `MINORDER`, `MAXORDER`).
pub(crate) const MIN_MERGE_ORDER: usize = 6;
pub(crate) const MAX_MERGE_ORDER: usize = 500;
/// `TAPE_BUFFER_OVERHEAD` in PG `tuplesort.c`.
pub(crate) const TAPE_BUFFER_OVERHEAD: usize = PAGE_SIZE;
/// `MERGE_BUFFER_SIZE` in PG `tuplesort.c`.
pub(crate) const MERGE_BUFFER_SIZE: usize = 32 * PAGE_SIZE;

/// HashAgg spill constants (PG `nodeAgg.c`).
pub(crate) const HASHAGG_PARTITION_FACTOR: f64 = 1.50;
pub(crate) const HASHAGG_MIN_PARTITIONS: usize = 4;
pub(crate) const HASHAGG_MAX_PARTITIONS: usize = 1024;
pub(crate) const HASHAGG_READ_BUFFER_SIZE: usize = PAGE_SIZE;
pub(crate) const HASHAGG_WRITE_BUFFER_SIZE: usize = PAGE_SIZE;

/// Buffer capacity for sequential reads and writes on spill files.
const IO_BUF_CAPACITY: usize = PAGE_SIZE;

/// Summary of spilled hash aggregation work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct HashSpillStats {
    /// Total batches executed (1 when no spill occurred).
    pub(crate) batches: u64,
    /// Peak temporary disk space used, in KiB (8 KiB block-aligned like PG `LogicalTapeSetBlocks`).
    pub(crate) disk_kilobytes: u64,
    /// Peak estimated memory used across batches, in bytes.
    pub(crate) peak_memory_bytes: usize,
    /// Whether any tuple was spilled to temporary storage.
    pub(crate) spilled: bool,
}

/// Shared disk-usage counter for all temporary runs/batches belonging to one operator
/// (models PG `LogicalTapeSetBlocks`).
#[derive(Clone, Debug, Default)]
pub(crate) struct SpillDiskUsage {
    inner: Rc<Cell<DiskCounters>>,
}

#[derive(Clone, Copy, Debug, Default)]
struct DiskCounters {
    current_bytes: u64,
    peak_bytes: u64,
    /// True if at least one spill file backed by OS temp storage was created.
    used_disk: bool,
}

impl SpillDiskUsage {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn add(&self, bytes: u64) {
        let mut c = self.inner.get();
        c.current_bytes = c.current_bytes.saturating_add(bytes);
        if c.current_bytes > c.peak_bytes {
            c.peak_bytes = c.current_bytes;
        }
        if SpillStore::is_disk() && bytes > 0 {
            c.used_disk = true;
        }
        self.inner.set(c);
    }

    pub(crate) fn sub(&self, bytes: u64) {
        let mut c = self.inner.get();
        c.current_bytes = c.current_bytes.saturating_sub(bytes);
        self.inner.set(c);
    }

    #[cfg(test)]
    pub(crate) fn current_bytes(&self) -> u64 {
        self.inner.get().current_bytes
    }

    #[cfg(test)]
    pub(crate) fn peak_bytes(&self) -> u64 {
        self.inner.get().peak_bytes
    }

    pub(crate) fn used_disk(&self) -> bool {
        self.inner.get().used_disk
    }

    /// Peak disk usage rounded up to `PAGE_SIZE` (8 KiB) blocks, matching PG
    /// `LogicalTapeSetBlocks(tapeset) * (BLCKSZ / 1024)`.
    pub(crate) fn peak_block_kilobytes(&self) -> u64 {
        let peak = self.inner.get().peak_bytes;
        if peak == 0 {
            0
        } else {
            let block = PAGE_SIZE as u64;
            peak.div_ceil(block) * (block / 1024)
        }
    }
}

/// Platform-gated backing store: unnamed OS temp file on native targets, in-memory cursor on wasm32.
struct SpillStore {
    #[cfg(not(target_arch = "wasm32"))]
    inner: std::fs::File,
    #[cfg(target_arch = "wasm32")]
    inner: std::io::Cursor<Vec<u8>>,
}

impl SpillStore {
    fn create() -> Result<Self> {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let file = tempfile::tempfile().map_err(spool_error)?;
            Ok(Self { inner: file })
        }
        #[cfg(target_arch = "wasm32")]
        {
            Ok(Self { inner: std::io::Cursor::new(Vec::new()) })
        }
    }

    const fn is_disk() -> bool {
        cfg!(not(target_arch = "wasm32"))
    }
}

impl Read for SpillStore {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf)
    }
}

impl Write for SpillStore {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl Seek for SpillStore {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.inner.seek(pos)
    }
}

fn spool_error(e: std::io::Error) -> PgError {
    PgError::io("could not use temporary file", &e)
}

fn encode_len(bytes: &[u8]) -> Result<u32> {
    u32::try_from(bytes.len()).map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "row is too big"))
}

/// PG `tuplesort_merge_order`: choose merge fan-in from `allowed_mem`.
pub(crate) fn tuplesort_merge_order(allowed_mem: usize) -> usize {
    let denom = 2 * TAPE_BUFFER_OVERHEAD + MERGE_BUFFER_SIZE;
    (allowed_mem / denom).clamp(MIN_MERGE_ORDER, MAX_MERGE_ORDER)
}

/// PG `hash_choose_num_partitions`: choose power-of-two partition count and log2 bits.
pub(crate) fn hash_choose_num_partitions(
    input_groups: f64,
    hash_entry_size: f64,
    used_bits: u32,
    hash_mem_limit: usize,
) -> (usize, u32) {
    let partition_limit = ((hash_mem_limit as f64 * 0.25) - HASHAGG_READ_BUFFER_SIZE as f64)
        / HASHAGG_WRITE_BUFFER_SIZE as f64;
    let mem_wanted = HASHAGG_PARTITION_FACTOR * input_groups.max(1.0) * hash_entry_size.max(1.0);
    let mut dpartitions = 1.0 + (mem_wanted / hash_mem_limit.max(1) as f64);
    if dpartitions > partition_limit {
        dpartitions = partition_limit;
    }
    if dpartitions < HASHAGG_MIN_PARTITIONS as f64 {
        dpartitions = HASHAGG_MIN_PARTITIONS as f64;
    }
    if dpartitions > HASHAGG_MAX_PARTITIONS as f64 {
        dpartitions = HASHAGG_MAX_PARTITIONS as f64;
    }
    let npartitions = dpartitions as usize;
    let mut partition_bits = ceil_log2(npartitions);
    if partition_bits + used_bits >= 32 {
        partition_bits = 32u32.saturating_sub(used_bits);
    }
    let npartitions = 1usize.checked_shl(partition_bits).unwrap_or(1);
    (npartitions, partition_bits)
}

/// PG `hash_agg_set_limits`: effective in-memory limit after accounting for partition buffers.
pub(crate) fn hash_agg_mem_limit(hash_mem_limit: usize, npartitions: usize) -> usize {
    let partition_mem = HASHAGG_READ_BUFFER_SIZE + HASHAGG_WRITE_BUFFER_SIZE * npartitions;
    if hash_mem_limit > 4 * partition_mem {
        hash_mem_limit - partition_mem
    } else {
        ((hash_mem_limit as f64) * 0.75) as usize
    }
}

fn ceil_log2(n: usize) -> u32 {
    if n <= 1 {
        0
    } else {
        usize::BITS - (n - 1).leading_zeros()
    }
}

/// Deterministic 32-bit hash for HashAgg partitioning (FNV-1a + Murmur3 finalizer for avalanche).
pub(crate) fn hash_bytes_u32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    // Murmur3 fmix32 finalizer so upper bits (used by PG hash_choose_num_partitions) are well mixed.
    h ^= h >> 16;
    h = h.wrapping_mul(0x85eb_ca6b);
    h ^= h >> 13;
    h = h.wrapping_mul(0xc2b2_ae35);
    h ^= h >> 16;
    h
}

/// Fast conservative runtime memory estimate for one `Row` (used to decide when to spill).
/// Includes tuple/slot overhead matching PostgreSQL's `SortTuple` + `MinimalTuple` accounting.
pub(crate) fn estimate_row_bytes(row: &[Datum]) -> usize {
    // 24 bytes for SortTuple slot + 16 bytes for MinimalTuple header/alignment.
    let mut bytes: usize = 40;
    for d in row {
        bytes = bytes.saturating_add(estimate_datum_bytes(d));
    }
    bytes
}

/// Fast conservative runtime memory estimate for one hash-agg group entry and its keys.
pub(crate) fn estimate_group_bytes(keys: &[Datum], num_aggs: usize) -> usize {
    // Bucket/entry overhead + per-aggregate state struct overhead.
    let mut bytes: usize = 48 + num_aggs.saturating_mul(64);
    for d in keys {
        bytes = bytes.saturating_add(estimate_datum_bytes(d));
    }
    bytes
}

fn estimate_datum_bytes(d: &Datum) -> usize {
    match d {
        Datum::Null => 0,
        Datum::Bool(_) | Datum::Char(_) => 1,
        Datum::Int2(_) => 2,
        Datum::Int4(_) | Datum::Float4(_) | Datum::Date(_) | Datum::Oid(_) => 4,
        Datum::Int8(_) | Datum::Float8(_) | Datum::Time(_) | Datum::Timestamp(_) | Datum::TimestampTz(_) => 8,
        Datum::TimeTz(..) | Datum::Interval(_) | Datum::Uuid(_) | Datum::MacAddr(_) | Datum::MacAddr8(_) => 16,
        Datum::Text(s) | Datum::Json(s) => s.len().saturating_add(8),
        Datum::Bytea(b) => b.len().saturating_add(8),
        Datum::Numeric(_) => 32,
        Datum::Jsonb(_) => 64,
        Datum::Array(a) => {
            let mut total = 32usize;
            for item in &a.items {
                total = total.saturating_add(estimate_datum_bytes(item));
            }
            total
        }
        Datum::Record(r) => {
            let mut total = 24usize;
            for field in r.iter() {
                total = total.saturating_add(estimate_datum_bytes(field));
            }
            total
        }
        _ => 32,
    }
}

/// Writer for a single sorted run on temporary storage.
///
/// Record format:
/// - `random_access == false`: `[len: u32 LE][encoded_row]`
/// - `random_access == true`:  `[len: u32 LE][encoded_row][len: u32 LE]`
///   (trailing length enables O(1) backward reads, matching PG `logtape.c`.)
pub(crate) struct SpillRunWriter {
    writer: Option<BufWriter<SpillStore>>,
    disk: SpillDiskUsage,
    #[cfg(test)]
    rows: u64,
    bytes: u64,
    random_access: bool,
}

impl SpillRunWriter {
    pub(crate) fn create(disk: SpillDiskUsage, random_access: bool) -> Result<Self> {
        let store = SpillStore::create()?;
        Ok(Self {
            writer: Some(BufWriter::with_capacity(IO_BUF_CAPACITY, store)),
            disk,
            #[cfg(test)]
            rows: 0,
            bytes: 0,
            random_access,
        })
    }

    pub(crate) fn push(&mut self, row: &[Datum]) -> Result<usize> {
        let encoded = tuple::encode_row(row)?;
        let len = encode_len(&encoded)?;
        let len_bytes = len.to_le_bytes();
        let w = self.writer.as_mut().ok_or_else(|| PgError::internal("spill run writer already finished"))?;
        w.write_all(&len_bytes).map_err(spool_error)?;
        w.write_all(&encoded).map_err(spool_error)?;
        let mut written = 4usize + encoded.len();
        if self.random_access {
            w.write_all(&len_bytes).map_err(spool_error)?;
            written += 4;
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
        #[cfg(test)]
        let rows = self.rows;
        let random_access = self.random_access;
        let disk = self.disk.clone();
        // Transfer byte ownership to SpillRunReader so Drop does not double-subtract.
        self.bytes = 0;
        Ok(SpillRunReader {
            reader: BufReader::with_capacity(IO_BUF_CAPACITY, store),
            disk,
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
            self.disk.sub(self.bytes);
            self.bytes = 0;
        }
    }
}

/// Sequential (and optionally bidirectional) reader over a single sorted spill run.
/// Deletes its underlying temporary file strictly on `Drop`.
pub(crate) struct SpillRunReader {
    reader: BufReader<SpillStore>,
    disk: SpillDiskUsage,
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
            self.disk.sub(self.bytes);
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
    tuples: u64,
    bytes: u64,
}

impl SpillBatchWriter {
    pub(crate) fn create(disk: SpillDiskUsage) -> Result<Self> {
        let store = SpillStore::create()?;
        Ok(Self {
            writer: Some(BufWriter::with_capacity(IO_BUF_CAPACITY, store)),
            disk,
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
        let w = self.writer.as_mut().ok_or_else(|| PgError::internal("spill batch writer already finished"))?;
        w.write_all(&hash.to_le_bytes()).map_err(spool_error)?;
        w.write_all(&len.to_le_bytes()).map_err(spool_error)?;
        w.write_all(&encoded).map_err(spool_error)?;
        let written = 8usize + encoded.len();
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
        let tuples = self.tuples;
        let disk = self.disk.clone();
        // Transfer byte ownership to SpillBatchReader so Drop does not double-subtract.
        self.bytes = 0;
        Ok(SpillBatchReader {
            reader: BufReader::with_capacity(IO_BUF_CAPACITY, store),
            disk,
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
            self.disk.sub(self.bytes);
            self.bytes = 0;
        }
    }
}

/// Sequential reader over a spilled HashAgg partition batch (PG `hashagg_batch_read`).
/// Deletes its underlying temporary file strictly on `Drop`.
pub(crate) struct SpillBatchReader {
    reader: BufReader<SpillStore>,
    disk: SpillDiskUsage,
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
            self.disk.sub(self.bytes);
            self.bytes = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_writer_reader_roundtrip_and_drop_cleanup() {
        let disk = SpillDiskUsage::new();
        let mut w = SpillRunWriter::create(disk.clone(), false).expect("create run");
        let rows = vec![
            vec![Datum::Int4(1), Datum::Text("alpha".to_string())],
            vec![Datum::Null, Datum::Int8(42)],
            vec![Datum::Int4(3), Datum::Text("gamma".to_string())],
        ];
        for r in &rows {
            w.push(r).expect("push");
        }
        assert!(disk.current_bytes() > 0);
        let peak = disk.peak_bytes();
        assert_eq!(peak, disk.current_bytes());

        let mut reader = w.finish().expect("finish");
        assert_eq!(reader.rows(), 3);
        let mut out = Vec::new();
        while let Some(r) = reader.next().expect("next") {
            out.push(r);
        }
        assert_eq!(out, rows);
        reader.rewind().expect("rewind");
        assert_eq!(reader.next().expect("first after rewind"), Some(rows[0].clone()));

        drop(reader);
        assert_eq!(disk.current_bytes(), 0);
        assert_eq!(disk.peak_bytes(), peak);
    }

    #[test]
    fn run_random_access_backward_roundtrip() {
        let disk = SpillDiskUsage::new();
        let mut w = SpillRunWriter::create(disk.clone(), true).expect("create random run");
        let rows = vec![
            vec![Datum::Int4(10)],
            vec![Datum::Int4(20), Datum::Text("middle".to_string())],
            vec![Datum::Int4(30)],
        ];
        for r in &rows {
            w.push(r).expect("push");
        }
        let mut reader = w.finish().expect("finish");
        assert_eq!(reader.next().expect("0"), Some(rows[0].clone()));
        assert_eq!(reader.next().expect("1"), Some(rows[1].clone()));
        assert_eq!(reader.next().expect("2"), Some(rows[2].clone()));
        assert_eq!(reader.next().expect("eof"), None);
        assert_eq!(reader.prev().expect("p2"), Some(rows[2].clone()));
        assert_eq!(reader.prev().expect("p1"), Some(rows[1].clone()));
        assert_eq!(reader.prev().expect("p0"), Some(rows[0].clone()));
        assert_eq!(reader.prev().expect("bof"), None);
        drop(reader);
        assert_eq!(disk.current_bytes(), 0);
    }

    #[test]
    fn batch_writer_reader_roundtrip_and_drop_cleanup() {
        let disk = SpillDiskUsage::new();
        let mut w = SpillBatchWriter::create(disk.clone()).expect("create batch");
        w.push(0x1234_5678, &[Datum::Int4(1), Datum::Text("a".to_string())]).expect("p1");
        w.push(0xdead_beef, &[Datum::Int4(2), Datum::Null]).expect("p2");
        assert_eq!(w.tuples(), 2);
        let peak = disk.peak_bytes();
        assert!(peak > 0);
        let mut r = w.finish().expect("finish");
        assert_eq!(
            r.next().expect("n1"),
            Some((0x1234_5678, vec![Datum::Int4(1), Datum::Text("a".to_string())]))
        );
        assert_eq!(r.next().expect("n2"), Some((0xdead_beef, vec![Datum::Int4(2), Datum::Null])));
        assert_eq!(r.next().expect("eof"), None);
        drop(r);
        assert_eq!(disk.current_bytes(), 0);
        assert_eq!(disk.peak_bytes(), peak);
    }

    #[test]
    fn merge_order_and_hash_partitions_match_pg_bounds() {
        assert_eq!(tuplesort_merge_order(64 << 10), MIN_MERGE_ORDER);
        assert_eq!(tuplesort_merge_order(4 << 20), 15);
        assert_eq!(tuplesort_merge_order(1 << 30), MAX_MERGE_ORDER);

        let (parts, bits) = hash_choose_num_partitions(25000.0, 48.0, 0, 128 << 10);
        assert_eq!(parts, 4);
        assert_eq!(bits, 2);
        assert_eq!(hash_agg_mem_limit(128 << 10, 4), (128 << 10) * 3 / 4);
    }
}
