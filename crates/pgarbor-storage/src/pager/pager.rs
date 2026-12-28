//! File-backed pager: verified page reads through the cache, coalesced page writes, superblock
//! slot I/O, sync. Lease STO-04 (STORE-03 extent writes with bounds checks).
//!
//! The Pager does NOT know which pages are committed; bound checks against `page_count` and
//! commit_seq checks are done by its callers (`Snapshot`, `WriteTxn`) via the `PageSource` impls.
//! It is `Send + Sync`; all methods take `&self`.
#[allow(unused_imports)]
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
            deferred: (0..DEFERRED_SHARDS).map(|_| RwLock::new(DeferredShardMap::default())).collect(),
            in_flight: (0..DEFERRED_SHARDS).map(|_| RwLock::new(DeferredShardMap::default())).collect(),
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
        if let Some(hit) = self
            .deferred_shard(id)
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id.0)
            .cloned()
        {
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
    /// Total encoded bytes currently buffered in `deferred` (excluding already in-flight pages).
    pub fn deferred_bytes(&self) -> u64 {
        self.deferred_bytes.load(Ordering::Acquire)
    }
    /// Number of pages currently pinned in memory awaiting disk writeback (`deferred + in_flight`).
    pub fn deferred_page_count(&self) -> usize {
        self.deferred_count.load(Ordering::Acquire) + self.in_flight_count.load(Ordering::Acquire)
    }
    /// Number of pages currently in the `in_flight` writeback map.
    pub fn in_flight_page_count(&self) -> usize {
        self.in_flight_count.load(Ordering::Acquire)
    }
    /// Pin committed deferred pages in memory without encoding or issuing `pwrite`.
    /// Callers must finish staging before publishing the superblock that references these pages.
    pub fn stage_deferred<S: std::hash::BuildHasher>(&self, pages: HashMap<u64, PageRef, S>) -> u64 {
        if pages.is_empty() {
            return self.deferred_bytes();
        }
        let ps = u64::from(self.page_size);
        let len = pages.len();
        if len <= 2 {
            for (id, page) in pages {
                let mut shard = self
                    .deferred_shard(PageId(id))
                    .write()
                    .unwrap_or_else(|e| e.into_inner());
                if shard.insert(id, page).is_none() {
                    // Update counters inside the shard write lock so `take_deferred_to_in_flight`
                    // can never observe an entry before its count/byte accounting is added.
                    self.deferred_count.fetch_add(1, Ordering::Release);
                    self.deferred_bytes.fetch_add(ps, Ordering::Release);
                }
            }
            return self.deferred_bytes();
        }
        let mut grouped: Vec<(u64, PageRef)> = pages.into_iter().collect();
        grouped.sort_unstable_by_key(|(id, _)| (*id as usize) % DEFERRED_SHARDS);
        let mut iter = grouped.into_iter().peekable();
        while let Some((first_id, first_page)) = iter.next() {
            let s = (first_id as usize) % DEFERRED_SHARDS;
            let mut shard = self.deferred[s].write().unwrap_or_else(|e| e.into_inner());
            let mut added = usize::from(shard.insert(first_id, first_page).is_none());
            while let Some((id, _)) = iter.peek() {
                if (*id as usize) % DEFERRED_SHARDS != s {
                    break;
                }
                if let Some((id, page)) = iter.next()
                    && shard.insert(id, page).is_none()
                {
                    added += 1;
                }
            }
            if added > 0 {
                // Update counters inside the shard write lock so `take_deferred_to_in_flight`
                // can never observe an entry before its count/byte accounting is added.
                self.deferred_count.fetch_add(added, Ordering::Release);
                self.deferred_bytes
                    .fetch_add((added as u64).saturating_mul(ps), Ordering::Release);
            }
        }
        self.deferred_bytes()
    }
    /// Drain all currently buffered `deferred` pages into `in_flight` with zero cloning
    /// (swapping empty shards in O(1)) while keeping every page readable in memory.
    fn take_deferred_to_in_flight(&self) -> usize {
        if self.deferred_count.load(Ordering::Acquire) == 0 {
            return 0;
        }
        let ps = u64::from(self.page_size);
        let mut total_moved = 0usize;
        for s in 0..DEFERRED_SHARDS {
            // Lock `in_flight[s]` before `deferred[s]` so a reader checking `deferred -> in_flight`
            // can never miss a page during the handoff.
            let mut inf = self.in_flight[s].write().unwrap_or_else(|e| e.into_inner());
            let mut def = self.deferred[s].write().unwrap_or_else(|e| e.into_inner());
            if def.is_empty() {
                continue;
            }
            let moved = def.len();
            let added = if inf.is_empty() {
                std::mem::swap(&mut *inf, &mut *def);
                moved
            } else {
                let mut n = 0usize;
                for (id, page) in def.drain() {
                    if inf.insert(id, page).is_none() {
                        n += 1;
                    }
                }
                n
            };
            // Increment `in_flight_count` BEFORE releasing `deferred` or decrementing `deferred_count`.
            if added > 0 {
                self.in_flight_count.fetch_add(added, Ordering::Release);
            }
            self.deferred_count.fetch_sub(moved, Ordering::Release);
            self.deferred_bytes
                .fetch_sub((moved as u64).saturating_mul(ps), Ordering::Release);
            total_moved += moved;
        }
        total_moved
    }
    /// Encode and write all pages currently in `in_flight` to disk (caller holds `write_mu`),
    /// removing them only after `write_all_at` succeeds for the whole batch.
    fn write_in_flight_locked(&self) -> Result<usize> {
        if self.in_flight_count.load(Ordering::Acquire) == 0 {
            return Ok(0);
        }
        let mut snapshot: Vec<(u64, PageRef)> = Vec::new();
        let mut touched = [false; DEFERRED_SHARDS];
        for (s, shard) in self.in_flight.iter().enumerate() {
            let guard = shard.read().unwrap_or_else(|e| e.into_inner());
            if guard.is_empty() {
                continue;
            }
            touched[s] = true;
            snapshot.reserve(guard.len());
            for (&id, page) in guard.iter() {
                snapshot.push((id, page.clone()));
            }
        }
        if snapshot.is_empty() {
            return Ok(0);
        }
        snapshot.sort_unstable_by_key(|(id, _)| *id);

        let ps_u32 = self.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let max_run_pages = (MAX_WRITE_RUN_BYTES / ps).max(1);
        let mut run_buf: Vec<u8> = Vec::with_capacity(snapshot.len().min(max_run_pages) * ps);
        let mut start = 0usize;
        while start < snapshot.len() {
            let mut end = start + 1;
            while end < snapshot.len()
                && end - start < max_run_pages
                && snapshot[end].0 == snapshot[end - 1].0 + 1
            {
                end += 1;
            }
            let count = end - start;
            let total_bytes = count * ps;
            run_buf.clear();
            run_buf.resize(total_bytes, 0);
            for (slot, (id, page)) in snapshot[start..end].iter().enumerate() {
                let base = slot * ps;
                encode_page_into_slot(&mut run_buf[base..base + ps], *id, page, cap)?;
            }
            let offset = page_offset(ps_u32, PageId(snapshot[start].0));
            let started = pgarbor_common::time::Instant::now();
            self.file
                .write_all_at(offset, &run_buf)
                .map_err(|e| error::write_failed(&self.path, &e))?;
            pgarbor_common::iocounts::note(|c| {
                (c.writes, c.write_bytes) =
                    (c.writes + count as u64, c.write_bytes + total_bytes as u64);
                c.write_ns += started.elapsed().as_nanos() as u64;
            });
            self.page_writes.fetch_add(count as u64, Ordering::Relaxed);
            self.bytes_written
                .fetch_add(total_bytes as u64, Ordering::Relaxed);
            start = end;
        }
        // Only remove after all in-flight pages are written, grouping removals per shard
        // (at most `DEFERRED_SHARDS` write locks instead of one per page).
        let mut total_removed = 0usize;
        for (s, was_touched) in touched.into_iter().enumerate() {
            if !was_touched {
                continue;
            }
            let mut guard = self.in_flight[s].write().unwrap_or_else(|e| e.into_inner());
            let mut removed = 0usize;
            for (id, page) in &snapshot {
                if (*id as usize) % DEFERRED_SHARDS == s
                    && guard.get(id).is_some_and(|cur| Arc::ptr_eq(cur, page))
                {
                    guard.remove(id);
                    removed += 1;
                }
            }
            if removed > 0 {
                self.in_flight_count.fetch_sub(removed, Ordering::Release);
                total_removed += removed;
            }
        }
        Ok(total_removed)
    }
    /// Drain currently deferred pages into `in_flight`, encode, and write them outside the
    /// container's writer mutex. Does not call `sync_data()`.
    pub(crate) fn flush_deferred_detached(&self) -> Result<usize> {
        let _w = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.take_deferred_to_in_flight();
        self.write_in_flight_locked()
    }
    /// Encode and write all pinned deferred pages to disk, clearing them only after `write_pages`
    /// succeeds. Does not call `sync_data()`. Safe to call when empty or under writer lock.
    pub fn flush_deferred(&self) -> Result<usize> {
        self.flush_deferred_detached()
    }
    /// Encode and write `dirty` pages directly into coalesced run buffers (no per-page `Vec<u8>`
    /// allocation or intermediate copy). Validates every page before issuing any write.
    pub(crate) fn write_dirty_pages(&self, dirty: &HashMap<u64, PageRef, U64BuildHasher>) -> Result<()> {
        if dirty.is_empty() {
            return Ok(());
        }
        let ps_u32 = self.page_size;
        let ps = ps_u32 as usize;
        let cap = payload_capacity(ps_u32);
        let mut sorted: Vec<(u64, &Page)> = Vec::with_capacity(dirty.len());
        for (&id, page) in dirty {
            if id == 0 || page.id.is_none() || page.id.0 != id {
                return Err(PgError::internal(format!(
                    "cannot write page with invalid or mismatched id (key {id}, header {})",
                    page.id.0
                )));
            }
            if page.payload.len() > cap {
                return Err(PgError::internal(format!(
                    "payload length {} exceeds page capacity {cap}",
                    page.payload.len()
                )));
            }
            sorted.push((id, page.as_ref()));
        }
        if sorted.len() > 1 {
            sorted.sort_unstable_by_key(|(id, _)| *id);
        }
        let max_run_pages = (MAX_WRITE_RUN_BYTES / ps).max(1);
        let mut run_buf: Vec<u8> = Vec::with_capacity(sorted.len().min(max_run_pages) * ps);
        let mut start = 0usize;
        while start < sorted.len() {
            let mut end = start + 1;
            while end < sorted.len()
                && end - start < max_run_pages
                && sorted[end].0 == sorted[end - 1].0 + 1
            {
                end += 1;
            }
            let count = end - start;
            let total_bytes = count * ps;
            run_buf.clear();
            run_buf.resize(total_bytes, 0);
            for (slot, (id, page)) in sorted[start..end].iter().enumerate() {
                let base = slot * ps;
                encode_page_into_slot(&mut run_buf[base..base + ps], *id, page, cap)?;
            }
            let offset = page_offset(ps_u32, PageId(sorted[start].0));
            let started = pgarbor_common::time::Instant::now();
            self.file
                .write_all_at(offset, &run_buf)
                .map_err(|e| error::write_failed(&self.path, &e))?;
            pgarbor_common::iocounts::note(|c| {
                (c.writes, c.write_bytes) =
                    (c.writes + count as u64, c.write_bytes + total_bytes as u64);
                c.write_ns += started.elapsed().as_nanos() as u64;
            });
            self.page_writes.fetch_add(count as u64, Ordering::Relaxed);
            self.bytes_written
                .fetch_add(total_bytes as u64, Ordering::Relaxed);
            start = end;
        }
        Ok(())
    }
    /// Encode and write all pinned deferred/in-flight pages together with `dirty` pages using
    /// single-buffer coalesced encoding.
    pub(crate) fn flush_deferred_with_dirty(&self, dirty: &HashMap<u64, PageRef, U64BuildHasher>) -> Result<usize> {
        let _w = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.take_deferred_to_in_flight();
        let removed = self.write_in_flight_locked()?;
        if !dirty.is_empty() {
            self.write_dirty_pages(dirty)?;
        }
        Ok(removed)
    }
    /// Encode and write all pinned deferred/in-flight pages together with caller-provided `images`.
    /// On write failure, unwritten pages stay in `in_flight` so already-published in-memory
    /// commits remain readable and a subsequent flush retries them.
    pub fn flush_deferred_with(&self, images: &mut Vec<(PageId, Vec<u8>)>) -> Result<usize> {
        let _w = self.write_mu.lock().unwrap_or_else(|e| e.into_inner());
        self.take_deferred_to_in_flight();
        let removed = self.write_in_flight_locked()?;
        // Caller-provided dirty pages are strictly past deferred page ids (no overlap).
        if !images.is_empty() {
            self.write_pages(images)?;
        }
        Ok(removed)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::consts::PageKind;
    use crate::format::page::encode_page;
    use crate::io::{LockMode, MemFile};
    use pgarbor_common::{CommitSeq, SqlState};
    use std::sync::atomic::AtomicUsize;

    /// `MemFile` wrapper that counts `write_at` calls (shared counter) and can fail every write
    /// with ENOSPC.
    #[derive(Debug)]
    struct TestIo {
        inner: MemFile,
        writes: Arc<AtomicUsize>,
        fail_writes: bool,
    }

    impl FileIo for TestIo {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<usize> {
            self.inner.read_at(offset, buf)
        }
        fn write_at(&self, offset: u64, buf: &[u8]) -> std::io::Result<usize> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            if self.fail_writes {
                return Err(std::io::Error::from_raw_os_error(28));
            }
            self.inner.write_at(offset, buf)
        }
        fn sync_data(&self) -> std::io::Result<()> {
            self.inner.sync_data()
        }
        fn sync_all(&self) -> std::io::Result<()> {
            self.inner.sync_all()
        }
        fn len(&self) -> std::io::Result<u64> {
            self.inner.len()
        }
        fn set_len(&self, len: u64) -> std::io::Result<()> {
            self.inner.set_len(len)
        }
        fn try_lock(&self, mode: LockMode) -> std::io::Result<()> {
            self.inner.try_lock(mode)
        }
        fn unlock(&self) -> std::io::Result<()> {
            self.inner.unlock()
        }
    }

    const PS: u32 = 4096;

    fn new_pager(writes: Arc<AtomicUsize>, fail: bool, cache_pages: usize) -> Pager {
        let io = TestIo { inner: MemFile::new(), writes, fail_writes: fail };
        Pager::new(Box::new(io), PathBuf::from("test.pga"), PS, cache_pages)
    }

    fn sample_page(id: u64, fill: u8) -> Page {
        Page { id: PageId(id), kind: PageKind::Leaf, commit_seq: CommitSeq(1), payload: vec![fill; 100] }
    }

    fn encoded(id: u64, fill: u8) -> (PageId, Vec<u8>) {
        (PageId(id), encode_page(PS, &sample_page(id, fill)).expect("encode"))
    }

    #[test]
    fn pages_written_out_of_order_read_back_identically() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 8);
        let mut batch = vec![encoded(3, 0x33), encoded(1, 0x11), encoded(2, 0x22)];
        pager.write_pages(&mut batch).expect("write");
        for (id, fill) in [(1u64, 0x11u8), (2, 0x22), (3, 0x33)] {
            let got = pager.read_page(PageId(id)).expect("read");
            assert_eq!(*got, sample_page(id, fill));
        }
        let uncached = pager.read_page_uncached(PageId(2)).expect("uncached read");
        assert_eq!(uncached, sample_page(2, 0x22));
        let stats = pager.stats().expect("stats");
        assert_eq!(stats.page_writes, 3);
        assert_eq!(stats.bytes_written, 3 * PS as u64);
        assert_eq!(stats.page_reads, 4);
        assert_eq!(stats.cache.resident, 3);
    }

    #[test]
    fn consecutive_pages_use_one_write_call() {
        let writes = Arc::new(AtomicUsize::new(0));
        let pager = new_pager(writes.clone(), false, 0);
        let mut batch = vec![encoded(1, 1), encoded(2, 2), encoded(3, 3)];
        pager.write_pages(&mut batch).expect("write");
        assert_eq!(writes.load(Ordering::Relaxed), 1);
        // A gap starts a second run.
        let mut gapped = vec![encoded(10, 4), encoded(11, 5), encoded(20, 6)];
        pager.write_pages(&mut gapped).expect("write gapped");
        assert_eq!(writes.load(Ordering::Relaxed), 3);
        assert_eq!(*pager.read_page(PageId(20)).expect("read"), sample_page(20, 6));
    }

    #[test]
    fn write_batch_respects_one_mib_run_limit() {
        let writes = Arc::new(AtomicUsize::new(0));
        let pager = new_pager(writes.clone(), false, 0);
        // 300 consecutive 4 KiB pages; a run holds at most 256 pages (1 MiB), so two writes.
        let mut batch: Vec<(PageId, Vec<u8>)> = (1..=300u64).map(|i| encoded(i, (i % 200) as u8)).collect();
        pager.write_pages(&mut batch).expect("write");
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        assert_eq!(*pager.read_page(PageId(300)).expect("read"), sample_page(300, (300 % 200) as u8));
    }

    #[test]
    fn enospc_on_write_is_disk_full_with_hint() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), true, 0);
        let mut batch = vec![encoded(1, 1)];
        let err = pager.write_pages(&mut batch).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::DISK_FULL);
        assert_eq!(err.sqlstate.code(), "53100");
        assert_eq!(err.hint.as_deref(), Some("Check free disk space."));
    }

    #[test]
    fn wrong_length_buffer_is_internal_and_writes_nothing() {
        let writes = Arc::new(AtomicUsize::new(0));
        let pager = new_pager(writes.clone(), false, 0);
        let mut batch = vec![encoded(1, 1), (PageId(2), vec![0u8; 10])];
        let err = pager.write_pages(&mut batch).expect_err("must fail");
        assert_eq!(err.sqlstate, SqlState::INTERNAL_ERROR);
        assert_eq!(writes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn corrupt_byte_is_detected_as_xx001() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
        let mut batch = vec![encoded(1, 0x11), encoded(2, 0x22), encoded(3, 0x33)];
        pager.write_pages(&mut batch).expect("write");
        // Overwrite payload byte 8 of page 2 (the payload starts at offset 32 within the page).
        let off = page_offset(PS, PageId(2)) + 40;
        pager.file().write_at(off, &[0xAB]).expect("corrupt");
        let err = pager.read_page(PageId(2)).expect_err("corrupt page must fail");
        assert_eq!(err.sqlstate.code(), "XX001");
        // Neighbouring pages are unaffected.
        assert_eq!(*pager.read_page(PageId(1)).expect("page 1"), sample_page(1, 0x11));
    }

    #[test]
    fn read_beyond_eof_is_invalid_page() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 4);
        let mut batch = vec![encoded(1, 1), encoded(2, 2), encoded(3, 3)];
        pager.write_pages(&mut batch).expect("write");
        let err = pager.read_page(PageId(4)).expect_err("beyond EOF");
        assert_eq!(err.sqlstate.code(), "XX001");
        assert_eq!(err.detail.as_deref(), Some("page lies beyond end of file"));
        let none = pager.read_page(PageId::NONE).expect_err("null id");
        assert_eq!(none.detail.as_deref(), Some("null page reference"));
    }

    #[test]
    fn read_slot_on_empty_file_is_zeros() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
        let s0 = pager.read_slot(0).expect("slot 0");
        assert_eq!(s0.len(), SUPERBLOCK_SLOT_SIZE);
        assert!(s0.iter().all(|&b| b == 0));
        let s1 = pager.read_slot(1).expect("slot 1");
        assert!(s1.iter().all(|&b| b == 0));
        assert!(pager.read_slot(2).is_err());
    }

    #[test]
    fn slot_roundtrip_and_length_checks() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
        let mut image = vec![0u8; SUPERBLOCK_SLOT_SIZE];
        image[0] = 0x5A;
        image[SUPERBLOCK_SLOT_SIZE - 1] = 0xA5;
        pager.write_slot(1, &image).expect("write slot");
        assert_eq!(pager.read_slot(1).expect("read slot"), image);
        assert_eq!(pager.read_slot(0).expect("slot 0"), vec![0u8; SUPERBLOCK_SLOT_SIZE]);
        let short = pager.write_slot(0, &image[..10]).expect_err("short image");
        assert_eq!(short.sqlstate, SqlState::INTERNAL_ERROR);
    }

    #[test]
    fn read_raw_zero_fills_past_eof() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
        let mut batch = vec![encoded(1, 0x77)];
        pager.write_pages(&mut batch).expect("write");
        let raw = pager.read_raw(PageId(2)).expect("raw read past EOF");
        assert_eq!(raw.len(), PS as usize);
        assert!(raw.iter().all(|&b| b == 0));
        let raw1 = pager.read_raw(PageId(1)).expect("raw page 1");
        assert_eq!(raw1, batch[0].1);
    }

    #[test]
    fn file_len_set_len_and_sync_counts() {
        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
        pager.set_len(file_len_for(PS, 2)).expect("set_len");
        assert_eq!(pager.file_len().expect("len"), file_len_for(PS, 2));
        pager.sync_data().expect("sync_data");
        pager.sync_all().expect("sync_all");
        assert_eq!(pager.stats().expect("stats").syncs, 2);
    }

    #[test]
    fn deferred_thresholds_and_in_flight_handoff() {
        assert_eq!(DEFERRED_FLUSH_BYTES, 64 * 1024 * 1024);
        assert_eq!(DEFERRED_WAKE_BYTES, 32 * 1024 * 1024);

        let pager = new_pager(Arc::new(AtomicUsize::new(0)), false, 0);
        let mut pages = DeferredShardMap::default();
        pages.insert(1, Arc::new(sample_page(1, 0xA1)));
        pages.insert(2, Arc::new(sample_page(2, 0xB2)));
        assert_eq!(pager.stage_deferred(pages), 2 * PS as u64);
        assert_eq!(pager.deferred_page_count(), 2);
        assert_eq!(pager.in_flight_page_count(), 0);

        // Move into in_flight: buffered bytes drop to 0 while pages stay readable with cache disabled.
        assert_eq!(pager.take_deferred_to_in_flight(), 2);
        assert_eq!(pager.deferred_bytes(), 0);
        assert_eq!(pager.in_flight_page_count(), 2);
        assert_eq!(pager.deferred_page_count(), 2);
        assert_eq!(*pager.read_page(PageId(1)).unwrap(), sample_page(1, 0xA1));
        assert_eq!(pager.read_page_uncached(PageId(2)).unwrap(), sample_page(2, 0xB2));

        // Flush writes in_flight pages to disk and clears both maps.
        assert_eq!(pager.flush_deferred_detached().unwrap(), 2);
        assert_eq!(pager.deferred_page_count(), 0);
        assert_eq!(pager.in_flight_page_count(), 0);
        assert_eq!(*pager.read_page(PageId(1)).unwrap(), sample_page(1, 0xA1));
    }

    #[test]
    fn write_dirty_pages_coalesces_runs_and_validates_before_writing() {
        let writes = Arc::new(AtomicUsize::new(0));
        let pager = new_pager(writes.clone(), false, 0);
        let mut bad = DeferredShardMap::default();
        bad.insert(1, Arc::new(sample_page(1, 0x11)));
        bad.insert(2, Arc::new(sample_page(9, 0x22)));
        assert!(pager.write_dirty_pages(&bad).is_err());
        assert_eq!(writes.load(Ordering::Relaxed), 0);

        let mut dirty = DeferredShardMap::default();
        dirty.insert(1, Arc::new(sample_page(1, 0x11)));
        dirty.insert(2, Arc::new(sample_page(2, 0x22)));
        dirty.insert(3, Arc::new(sample_page(3, 0x33)));
        dirty.insert(7, Arc::new(sample_page(7, 0x77)));
        pager.write_dirty_pages(&dirty).unwrap();
        assert_eq!(writes.load(Ordering::Relaxed), 2);
        for (id, fill) in [(1u64, 0x11u8), (2, 0x22), (3, 0x33), (7, 0x77)] {
            assert_eq!(*pager.read_page(PageId(id)).unwrap(), sample_page(id, fill));
        }
    }
}
