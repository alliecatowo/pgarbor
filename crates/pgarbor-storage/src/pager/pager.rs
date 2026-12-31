//! File-backed pager: verified page reads through the cache, coalesced page writes, superblock
//! slot I/O, sync. Lease STO-04 (STORE-03 extent writes with bounds checks).
//!
//! The Pager does NOT know which pages are committed; bound checks against `page_count` and
//! commit_seq checks are done by its callers (`Snapshot`, `WriteTxn`) via the `PageSource` impls.
//! It is `Send + Sync`; all methods take `&self`.
use crate::error;
use crate::format::consts::*;
use crate::format::page::{decode_page, Page, PageRef};
use crate::io::FileIo;
use crate::pager::cache::{CacheStats, PageCache, U64BuildHasher};
use pgarbor_common::{PageId, PgError, Result};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

/// Upper bound on one coalesced write (bytes). Runs of consecutive pages are split at this size.
const MAX_WRITE_RUN_BYTES: usize = 1024 * 1024;

/// Number of shards for the in-memory deferred and in-flight page maps (`synchronous_commit = off`).
const DEFERRED_SHARDS: usize = 16;

/// Upper bound on bytes pinned in the deferred dirty-page writeback buffer before writers flush.
pub const DEFERRED_FLUSH_BYTES: usize = 64 * 1024 * 1024;

/// High-water threshold at which writers non-blockingly wake the background checkpointer.
pub const DEFERRED_WAKE_BYTES: usize = DEFERRED_FLUSH_BYTES / 2;

type DeferredShardMap = HashMap<u64, PageRef, U64BuildHasher>;

// CONTRACT
/// I/O counters (Relaxed atomics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct PagerStats {
    pub page_reads: u64,
    pub page_writes: u64,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub syncs: u64,
    pub cache: CacheStats,
}

// CONTRACT
#[derive(Debug)]
pub struct Pager {
    file: Box<dyn FileIo>,
    path: PathBuf,
    page_size: u32,
    cache: PageCache,
    /// Pinned in-memory pages written by `WriteTxn::commit_deferred` and not yet drained for I/O.
    /// Checked on cache miss in `read_page` and before disk in `read_page_uncached`, so readers
    /// never read an un-flushed page from disk even under cache eviction.
    deferred: Vec<RwLock<DeferredShardMap>>,
    /// Pages drained out of `deferred` that are currently being CRC32C-encoded and `pwrite`n (or
    /// waiting for retry after a non-poisoning write error). Always checked after `deferred` and
    /// moved under nested `in_flight[s] -> deferred[s]` write locks so readers never miss a page.
    in_flight: Vec<RwLock<DeferredShardMap>>,
    /// Serializes `take_deferred_to_in_flight` + `write_in_flight_locked` so concurrent overflow
    /// flushes from `commit_deferred` and durability barriers never race.
    write_mu: Mutex<()>,
    deferred_count: AtomicUsize,
    deferred_bytes: AtomicU64,
    in_flight_count: AtomicUsize,
    page_reads: AtomicU64,
    page_writes: AtomicU64,
    bytes_read: AtomicU64,
    bytes_written: AtomicU64,
    syncs: AtomicU64,
}

/// Encode `page` directly into a zeroed `page_size`-byte slice inside a coalesced write buffer.
fn encode_page_into_slot(dst: &mut [u8], expected_id: u64, page: &Page, cap: usize) -> Result<()> {
    if expected_id == 0 || page.id.is_none() || page.id.0 != expected_id {
        return Err(PgError::internal(format!(
            "cannot encode page with mismatched id (key {expected_id}, header {})",
            page.id.0
        )));
    }
    if page.payload.len() > cap {
        return Err(PgError::internal(format!(
            "payload length {} exceeds page capacity {cap}",
            page.payload.len()
        )));
    }
    let mut hdr = [0u8; PAGE_HEADER_LEN];
    hdr[0..4].copy_from_slice(&PAGE_MAGIC.to_le_bytes());
    hdr[4] = page.kind.as_u8();
    hdr[8..16].copy_from_slice(&page.id.0.to_le_bytes());
    hdr[16..24].copy_from_slice(&page.commit_seq.0.to_le_bytes());
    hdr[28..32].copy_from_slice(&(page.payload.len() as u32).to_le_bytes());
    let crc = crate::format::page::page_checksum(&hdr, &page.payload);
    hdr[24..28].copy_from_slice(&crc.to_le_bytes());
    dst[..PAGE_HEADER_LEN].copy_from_slice(&hdr);
    dst[PAGE_HEADER_LEN..PAGE_HEADER_LEN + page.payload.len()].copy_from_slice(&page.payload);
    Ok(())
}

/// Fill `buf` from `offset` until it is full or EOF is reached. Returns the number of bytes
/// actually read; the caller is responsible for the zero tail (buffers are pre-zeroed).
fn read_fill_at(file: &dyn FileIo, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(offset + done as u64, &mut buf[done..]) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

impl Pager {
    /// Wrap an open file. `path` is used only in error messages. `page_size` must already be
    /// validated (`is_valid_page_size`).
    pub fn new(file: Box<dyn FileIo>, path: PathBuf, page_size: u32, cache_pages: usize) -> Pager {
        Pager {
            file,
            path,
            page_size,
            cache: PageCache::new(cache_pages),
            deferred: std::iter::repeat_with(|| RwLock::new(DeferredShardMap::default())).take(DEFERRED_SHARDS).collect(),
            in_flight: std::iter::repeat_with(|| RwLock::new(DeferredShardMap::default())).take(DEFERRED_SHARDS).collect(),
            write_mu: Mutex::new(()),
            deferred_count: AtomicUsize::new(0),
            deferred_bytes: AtomicU64::new(0),
            in_flight_count: AtomicUsize::new(0),
            page_reads: AtomicU64::new(0),
            page_writes: AtomicU64::new(0),
            bytes_read: AtomicU64::new(0),
            bytes_written: AtomicU64::new(0),
            syncs: AtomicU64::new(0),
        }
    }
    #[inline]
    fn deferred_shard(&self, id: PageId) -> &RwLock<DeferredShardMap> {
        &self.deferred[(id.0 as usize) % DEFERRED_SHARDS]
    }
    #[inline]
    fn in_flight_shard(&self, id: PageId) -> &RwLock<DeferredShardMap> {
        &self.in_flight[(id.0 as usize) % DEFERRED_SHARDS]
    }
    #[inline]
    fn get_deferred(&self, id: PageId) -> Option<PageRef> {
        // Fast path: check atomics when neither deferred nor in-flight holds pages.
        let has_deferred = self.deferred_count.load(Ordering::Acquire) != 0;
        let has_in_flight = self.in_flight_count.load(Ordering::Acquire) != 0;
        if !has_deferred && !has_in_flight {
            return None;
        }
        // Check `deferred` BEFORE `in_flight` to pair with the writer moving pages under
        // `in_flight[s].write() -> deferred[s].write()`.
        let hit = self
            .deferred_shard(id)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id.0)
            .cloned();
        if let Some(hit) = hit {
            return Some(hit);
        }
        if self.in_flight_count.load(Ordering::Acquire) != 0 {
            return self
                .in_flight_shard(id)
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .get(&id.0)
                .cloned();
        }
        None
    }
    pub fn page_size(&self) -> u32 {
        self.page_size
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn file(&self) -> &dyn FileIo {
        self.file.as_ref()
    }
    pub fn cache(&self) -> &PageCache {
        &self.cache
    }
    /// Give back the file handle (used by compaction when swapping files).
    pub fn into_file(self) -> Box<dyn FileIo> {
        self.file
    }
    pub(crate) fn count_sync(&self) {
        self.syncs.fetch_add(1, Ordering::Relaxed);
        pgarbor_common::iocounts::note(|c| c.syncs += 1);
    }

    /// Disk read + verify of one page, bypassing the cache. Counts the read on success.
    fn read_verified(&self, id: PageId) -> Result<Page> {
        let ps = self.page_size as usize;
        let mut buf = vec![0u8; ps];
        let started = pgarbor_common::time::Instant::now();
        if let Err(e) = self.file.read_exact_at(page_offset(self.page_size, id), &mut buf) {
            return Err(if e.kind() == std::io::ErrorKind::UnexpectedEof {
                error::invalid_page(id, "page lies beyond end of file")
            } else {
                error::read_failed(&self.path, &e)
            });
        }
        let page = decode_page(self.page_size, id, &buf)?;
        let ns = started.elapsed().as_nanos() as u64;
        pgarbor_common::iocounts::note(|c| {
            (c.reads, c.read_bytes) = (c.reads + 1, c.read_bytes + ps as u64);
            c.read_ns += ns;
        });
        self.page_reads.fetch_add(1, Ordering::Relaxed);
        self.bytes_read.fetch_add(ps as u64, Ordering::Relaxed);
        Ok(page)
    }

    /// Read + verify page `id`, via the cache. Steps: `id` NONE → `error::invalid_page(id,
    /// "null page reference")`; cache hit → return; else read exactly `page_size` bytes at
    /// `page_offset(page_size, id)` (`read_exact_at`; UnexpectedEof → `error::invalid_page(id,
    /// "page lies beyond end of file")`, other io errors → `error::read_failed(path, e)`), decode
    /// with `format::page::decode_page(page_size, id, &buf)`, insert `Arc` into cache, bump
    /// counters, return.
    pub fn read_page(&self, id: PageId) -> Result<PageRef> {
        if id.is_none() {
            return Err(error::invalid_page(id, "null page reference"));
        }
        if let Some(hit) = self.cache.get(id)? {
            return Ok(hit);
        }
        if let Some(hit) = self.get_deferred(id) {
            let _ = self.cache.insert(hit.clone());
            return Ok(hit);
        }
        let page: PageRef = Arc::new(self.read_verified(id)?);
        self.cache.insert(page.clone())?;
        Ok(page)
    }

    /// Same as `read_page` but bypasses (neither reads nor fills) the cache. Used by doctor
    /// full scans and by compaction reading pages once. Pinned deferred pages are still returned
    /// from memory because they have not been written to disk yet.
    pub fn read_page_uncached(&self, id: PageId) -> Result<Page> {
        if id.is_none() {
            return Err(error::invalid_page(id, "null page reference"));
        }
        if let Some(hit) = self.get_deferred(id) {
            return Ok(hit.as_ref().clone());
        }
        self.read_verified(id)
    }

    /// Raw `page_size` bytes of page `id`, no verification (doctor/inspect). Short file → the
    /// missing tail is zero-filled (not an error).
    pub fn read_raw(&self, id: PageId) -> Result<Vec<u8>> {
        if id.is_none() {
            return Err(error::invalid_page(id, "null page reference"));
        }
        let mut buf = vec![0u8; self.page_size as usize];
        let n = read_fill_at(self.file(), page_offset(self.page_size, id), &mut buf)
            .map_err(|e| error::read_failed(&self.path, &e))?;
        pgarbor_common::iocounts::note(|c| (c.reads, c.read_bytes) = (c.reads + 1, c.read_bytes + n as u64));
        self.page_reads.fetch_add(1, Ordering::Relaxed);
        self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(buf)
    }

    /// Write fully-encoded pages (`(id, bytes)` with `bytes.len() == page_size`, produced by
    /// `encode_page`). Sort by id and coalesce runs of consecutive ids into one `write_all_at`
    /// of up to 1 MiB each. Does NOT sync and does NOT touch the cache. Errors:
    /// `error::write_failed(path, e)` (ENOSPC → 53100). A wrong-length buffer → `PgError::internal`.
    ///
    /// Validation happens before any byte is written, so a rejected batch leaves the file
    /// untouched. Counters: `page_writes` counts pages, `bytes_written` counts bytes.
    pub fn write_pages(&self, pages: &mut [(PageId, Vec<u8>)]) -> Result<()> {
        let ps = self.page_size as usize;
        for (id, bytes) in pages.iter() {
            if id.is_none() {
                return Err(PgError::internal("cannot write page with null page id"));
            }
            if bytes.len() != ps {
                return Err(PgError::internal(format!(
                    "page {} buffer is {} bytes, expected page size {}",
                    id.0,
                    bytes.len(),
                    ps
                )));
            }
        }
        pages.sort_by_key(|(id, _)| *id);
        for w in pages.windows(2) {
            if w[0].0 == w[1].0 {
                return Err(PgError::internal(format!(
                    "page {} appears twice in one write batch",
                    w[0].0 .0
                )));
            }
        }

        let max_run_pages = (MAX_WRITE_RUN_BYTES / ps).max(1);
        let mut run_buf: Vec<u8> = Vec::new();
        let mut start = 0usize;
        while start < pages.len() {
            let mut end = start + 1;
            while end < pages.len() && end - start < max_run_pages && pages[end].0 .0 == pages[end - 1].0 .0 + 1
            {
                end += 1;
            }
            let count = end - start;
            let offset = page_offset(self.page_size, pages[start].0);
            let started = pgarbor_common::time::Instant::now();
            let result = if count == 1 {
                self.file.write_all_at(offset, &pages[start].1)
            } else {
                run_buf.clear();
                run_buf.reserve(count * ps);
                for (_, bytes) in &pages[start..end] {
                    run_buf.extend_from_slice(bytes);
                }
                self.file.write_all_at(offset, &run_buf)
            };
            result.map_err(|e| error::write_failed(&self.path, &e))?;
            pgarbor_common::iocounts::note(|c| {
                (c.writes, c.write_bytes) = (c.writes + count as u64, c.write_bytes + (count * ps) as u64);
                c.write_ns += started.elapsed().as_nanos() as u64;
            });
            self.page_writes.fetch_add(count as u64, Ordering::Relaxed);
            self.bytes_written.fetch_add((count * ps) as u64, Ordering::Relaxed);
            start = end;
        }
        Ok(())
    }

    /// Read superblock slot `slot` (0/1): exactly `SUPERBLOCK_SLOT_SIZE` bytes from
    /// `slot_offset(slot)`; bytes beyond EOF are returned as zeros (so a short/new file decodes as
    /// `SlotStatus::Empty`). io errors → `error::read_failed`.
    pub fn read_slot(&self, slot: usize) -> Result<Vec<u8>> {
        if slot >= SUPERBLOCK_SLOTS {
            return Err(PgError::internal(format!("superblock slot {slot} out of range")));
        }
        let mut buf = vec![0u8; SUPERBLOCK_SLOT_SIZE];
        let n = read_fill_at(self.file(), slot_offset(slot), &mut buf)
            .map_err(|e| error::read_failed(&self.path, &e))?;
        self.bytes_read.fetch_add(n as u64, Ordering::Relaxed);
        Ok(buf)
    }

    /// Write a full 4096-byte slot image at `slot_offset(slot)` with one `write_all_at`.
    /// Wrong length → `PgError::internal`. io errors → `error::write_failed`. Does not sync.
    pub fn write_slot(&self, slot: usize, image: &[u8]) -> Result<()> {
        if slot >= SUPERBLOCK_SLOTS {
            return Err(PgError::internal(format!("superblock slot {slot} out of range")));
        }
        if image.len() != SUPERBLOCK_SLOT_SIZE {
            return Err(PgError::internal(format!(
                "superblock slot image is {} bytes, expected {}",
                image.len(),
                SUPERBLOCK_SLOT_SIZE
            )));
        }
        self.file
            .write_all_at(slot_offset(slot), image)
            .map_err(|e| error::write_failed(&self.path, &e))?;
        self.bytes_written.fetch_add(image.len() as u64, Ordering::Relaxed);
        Ok(())
    }

    /// `file.sync_data()`; error → `error::fsync_failed(path, e)`. Counts a sync.
    pub fn sync_data(&self) -> Result<()> {
        self.file.sync_data().map_err(|e| error::fsync_failed(&self.path, &e))?;
        self.count_sync();
        Ok(())
    }

    /// `file.sync_barrier()`; error → `error::fsync_failed(path, e)`. Counts a sync.
    /// Used as the strict ordering barrier between data page writes and the subsequent superblock
    /// slot write; callers MUST still call [`Pager::sync_data`] after writing the superblock slot.
    pub fn sync_barrier(&self) -> Result<()> {
        self.file.sync_barrier().map_err(|e| error::fsync_failed(&self.path, &e))?;
        self.count_sync();
        Ok(())
    }

    /// `file.sync_all()`; error → `error::fsync_failed(path, e)`. Counts a sync.
    pub fn sync_all(&self) -> Result<()> {
        self.file.sync_all().map_err(|e| error::fsync_failed(&self.path, &e))?;
        self.count_sync();
        Ok(())
    }

    /// Current file length; error → `error::read_failed`.
    pub fn file_len(&self) -> Result<u64> {
        self.file.len().map_err(|e| error::read_failed(&self.path, &e))
    }

    /// `file.set_len(len)`; error → `error::truncate_failed(path, len, e)`. Does not sync.
    pub fn set_len(&self, len: u64) -> Result<()> {
        self.file.set_len(len).map_err(|e| error::truncate_failed(&self.path, len, &e))
    }

    /// Counter snapshot including cache stats.
    pub fn stats(&self) -> Result<PagerStats> {
        Ok(PagerStats {
            page_reads: self.page_reads.load(Ordering::Relaxed),
            page_writes: self.page_writes.load(Ordering::Relaxed),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            syncs: self.syncs.load(Ordering::Relaxed),
            cache: self.cache.stats()?,
        })
    }
}

#[path = "pager_deferred.rs"]
mod pager_deferred;

#[cfg(test)]
#[path = "pager_tests.rs"]
mod tests;
