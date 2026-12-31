//! Read-only [`Vfs`] and [`FileIo`] backed by a generic byte-range reader ([`RangeReader`]).
//!
//! Designed so a `.pga` container hosted behind HTTP `Range` requests (S3, R2, GCS, CDN) or a
//! static archive can be opened and queried read-only with zero database compute and zero HTTP
//! crate dependencies. Plug any [`RangeReader`] implementation into [`RangeVfs`]; page-aligned
//! blocks are cached in a bounded LRU cache and adjacent missing blocks are coalesced into a
//! single `read_range` fetch.
use super::file_io::{FileIo, LockMode};
use super::vfs::{OpenMode, Vfs};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Synthetic device id returned by [`RangeReader::resource_id`]'s default implementation.
const RANGE_VFS_DEVICE_ID: u64 = 0x5241_4E47_4556_4653; // "RANGEVFS"

/// Default block size in bytes (matches PGArbor's default page size and spans both 4 KiB
/// superblock slots in a single initial fetch).
pub const DEFAULT_RANGE_BLOCK_SIZE: usize = 8192;

/// Default maximum number of cached blocks per open file handle (8 MiB at 8 KiB blocks).
pub const DEFAULT_RANGE_MAX_CACHED_BLOCKS: usize = 1024;

/// Hard upper bound on a single coalesced `RangeFile::fetch_run` allocation (16 MiB).
pub const MAX_RANGE_FETCH_BYTES: usize = 16 * 1024 * 1024;

/// Backend trait supplying random-access byte ranges for immutable or read-only resources.
///
/// Implementations may wrap HTTP `Range` clients, S3/R2 SDKs, mmap/archive readers, or in-memory
/// test doubles. All methods take `&self` and must be safe to call concurrently from readers.
pub trait RangeReader: Send + Sync + fmt::Debug {
    /// Total byte length of the resource identified by `path`.
    /// Return `ErrorKind::NotFound` if the resource does not exist.
    fn content_length(&self, path: &Path) -> io::Result<u64>;

    /// Fetch up to `len` bytes starting at byte `offset` (inclusive).
    ///
    /// Implementations may return fewer than `len` bytes only when reaching EOF or capping a
    /// single response chunk; returning an empty `Vec` before the caller reaches `content_length`
    /// is treated as `ErrorKind::UnexpectedEof`.
    fn read_range(&self, path: &Path, offset: u64, len: usize) -> io::Result<Vec<u8>>;

    /// Whether `path` exists. Defaults to probing [`RangeReader::content_length`].
    fn exists(&self, path: &Path) -> io::Result<bool> {
        match self.content_length(path) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Stable `(device, object)` identity for the resource version (for example, derived from an
    /// ETag or generation number). Defaults to a deterministic hash of `path`.
    fn resource_id(&self, path: &Path) -> io::Result<(u64, u64)> {
        Ok((RANGE_VFS_DEVICE_ID, fnv1a64(path.to_string_lossy().as_bytes())))
    }
}

/// Configuration for [`RangeVfs`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeVfsConfig {
    /// Fetch alignment and cache block size in bytes (must be a non-zero power of two).
    pub block_size: usize,
    /// Maximum number of blocks retained in each handle's LRU cache (`0` disables caching).
    pub max_cached_blocks: usize,
}

impl Default for RangeVfsConfig {
    fn default() -> Self {
        Self {
            block_size: DEFAULT_RANGE_BLOCK_SIZE,
            max_cached_blocks: DEFAULT_RANGE_MAX_CACHED_BLOCKS,
        }
    }
}

/// Snapshot of cache and remote range-fetch counters accumulated across a [`RangeVfs`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RangeCacheStats {
    /// Number of aligned block lookups satisfied from the LRU cache.
    pub cache_hits: u64,
    /// Number of aligned block lookups that missed the cache and triggered a fetch.
    pub cache_misses: u64,
    /// Number of `RangeReader::read_range` calls issued.
    pub range_requests: u64,
    /// Total bytes returned by `RangeReader::read_range`.
    pub bytes_fetched: u64,
    /// Total bytes served to callers via `FileIo::read_at`.
    pub bytes_served: u64,
    /// Number of blocks evicted from the LRU cache due to `max_cached_blocks`.
    pub evictions: u64,
}

#[derive(Debug, Default)]
struct RangeStatsInner {
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    range_requests: AtomicU64,
    bytes_fetched: AtomicU64,
    bytes_served: AtomicU64,
    evictions: AtomicU64,
}

impl RangeStatsInner {
    fn snapshot(&self) -> RangeCacheStats {
        RangeCacheStats {
            cache_hits: self.cache_hits.load(Ordering::Relaxed),
            cache_misses: self.cache_misses.load(Ordering::Relaxed),
            range_requests: self.range_requests.load(Ordering::Relaxed),
            bytes_fetched: self.bytes_fetched.load(Ordering::Relaxed),
            bytes_served: self.bytes_served.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
        }
    }
}

#[derive(Debug)]
struct CacheEntry {
    bytes: Arc<[u8]>,
    tick: u64,
}

#[derive(Debug)]
struct LruBlockCache {
    capacity: usize,
    tick: u64,
    entries: HashMap<u64, CacheEntry>,
    order: BTreeMap<u64, u64>,
}

impl LruBlockCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            entries: HashMap::new(),
            order: BTreeMap::new(),
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn get(&mut self, block_idx: u64) -> Option<Arc<[u8]>> {
        if self.capacity == 0 {
            return None;
        }
        let old_tick = self.entries.get(&block_idx)?.tick;
        let new_tick = self.next_tick();
        self.order.remove(&old_tick);
        self.order.insert(new_tick, block_idx);
        let entry = self.entries.get_mut(&block_idx)?;
        entry.tick = new_tick;
        Some(entry.bytes.clone())
    }

    fn insert(&mut self, block_idx: u64, bytes: Arc<[u8]>) -> u64 {
        if self.capacity == 0 {
            return 0;
        }
        if let Some(old_tick) = self.entries.get(&block_idx).map(|e| e.tick) {
            let new_tick = self.next_tick();
            self.order.remove(&old_tick);
            self.order.insert(new_tick, block_idx);
            if let Some(existing) = self.entries.get_mut(&block_idx) {
                existing.bytes = bytes;
                existing.tick = new_tick;
            }
            return 0;
        }
        let mut evicted = 0u64;
        while self.entries.len() >= self.capacity {
            let Some((_, oldest_block)) = self.order.pop_first() else {
                break;
            };
            if self.entries.remove(&oldest_block).is_some() {
                evicted += 1;
            }
        }
        let tick = self.next_tick();
        self.order.insert(tick, block_idx);
        self.entries.insert(block_idx, CacheEntry { bytes, tick });
        evicted
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// Read-only [`Vfs`] backed by a [`RangeReader`] with aligned bounded LRU caching.
#[derive(Debug)]
pub struct RangeVfs<R: RangeReader> {
    reader: Arc<R>,
    cfg: RangeVfsConfig,
    stats: Arc<RangeStatsInner>,
}

impl<R: RangeReader> Clone for RangeVfs<R> {
    fn clone(&self) -> Self {
        Self {
            reader: self.reader.clone(),
            cfg: self.cfg,
            stats: self.stats.clone(),
        }
    }
}

impl<R: RangeReader> RangeVfs<R> {
    /// Create a [`RangeVfs`] with [`RangeVfsConfig::default`].
    pub fn new(reader: Arc<R>) -> Self {
        Self {
            reader,
            cfg: RangeVfsConfig::default(),
            stats: Arc::new(RangeStatsInner::default()),
        }
    }

    /// Create a [`RangeVfs`] with explicit block size and cache capacity.
    pub fn with_config(reader: Arc<R>, cfg: RangeVfsConfig) -> io::Result<Self> {
        if cfg.block_size == 0 || !cfg.block_size.is_power_of_two() || cfg.block_size > MAX_RANGE_FETCH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("RangeVfs block_size ({}) must be a non-zero power of two <= {MAX_RANGE_FETCH_BYTES}", cfg.block_size),
            ));
        }
        Ok(Self {
            reader,
            cfg,
            stats: Arc::new(RangeStatsInner::default()),
        })
    }

    /// Return the active configuration.
    pub fn config(&self) -> RangeVfsConfig {
        self.cfg
    }

    /// Return a snapshot of accumulated cache and range-request counters.
    pub fn stats(&self) -> RangeCacheStats {
        self.stats.snapshot()
    }

    /// Return a handle to the underlying [`RangeReader`].
    pub fn reader(&self) -> &Arc<R> {
        &self.reader
    }

    /// Open a typed [`RangeFile`] handle directly (useful for inspecting per-handle cache state).
    pub fn open_range_file(&self, path: &Path) -> io::Result<RangeFile<R>> {
        let total_len = self.reader.content_length(path)?;
        let identity = self.reader.resource_id(path)?;
        Ok(RangeFile {
            reader: self.reader.clone(),
            path: path.to_path_buf(),
            total_len,
            identity,
            block_size: self.cfg.block_size,
            cache: Mutex::new(LruBlockCache::new(self.cfg.max_cached_blocks)),
            stats: self.stats.clone(),
        })
    }
}

/// Read-only [`FileIo`] handle over a remote resource accessed through [`RangeReader`].
#[derive(Debug)]
pub struct RangeFile<R: RangeReader> {
    reader: Arc<R>,
    path: PathBuf,
    total_len: u64,
    identity: (u64, u64),
    block_size: usize,
    cache: Mutex<LruBlockCache>,
    stats: Arc<RangeStatsInner>,
}

impl<R: RangeReader> RangeFile<R> {
    /// Return a snapshot of accumulated cache and range-request counters.
    pub fn stats(&self) -> RangeCacheStats {
        self.stats.snapshot()
    }

    /// Return the number of blocks currently resident in this handle's cache.
    pub fn cached_blocks(&self) -> io::Result<usize> {
        Ok(self.cache.lock().map_err(|_| poisoned())?.len())
    }

    fn fetch_run(&self, start_block: u64, block_count: u64) -> io::Result<Vec<u8>> {
        let bs = self.block_size as u64;
        let start_off = start_block
            .checked_mul(bs)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range offset overflow"))?;
        let raw_end = start_block
            .checked_add(block_count)
            .and_then(|b| b.checked_mul(bs))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "range end overflow"))?;
        let end_off = raw_end.min(self.total_len);
        let expected = usize::try_from(end_off.saturating_sub(start_off))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "range length overflow"))?;
        if expected > MAX_RANGE_FETCH_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("range fetch ({expected} bytes) exceeds cap ({MAX_RANGE_FETCH_BYTES} bytes)"),
            ));
        }
        let mut collected = Vec::with_capacity(expected);
        while collected.len() < expected {
            let cur_off = start_off + collected.len() as u64;
            let remaining = expected - collected.len();
            self.stats.range_requests.fetch_add(1, Ordering::Relaxed);
            let chunk = self.reader.read_range(&self.path, cur_off, remaining)?;
            if chunk.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!(
                        "range reader returned EOF at offset {} (expected {} bytes from \"{}\")",
                        cur_off,
                        expected,
                        self.path.display()
                    ),
                ));
            }
            let take = chunk.len().min(remaining);
            collected.extend_from_slice(&chunk[..take]);
            self.stats.bytes_fetched.fetch_add(take as u64, Ordering::Relaxed);
        }
        Ok(collected)
    }

    fn copy_block_slice(
        &self,
        block_idx: u64,
        block_bytes: &[u8],
        req_start: u64,
        req_end: u64,
        out: &mut [u8],
    ) {
        let bs = self.block_size as u64;
        let blk_start = block_idx * bs;
        let blk_end = blk_start + block_bytes.len() as u64;
        let copy_start = req_start.max(blk_start);
        let copy_end = req_end.min(blk_end);
        if copy_end <= copy_start {
            return;
        }
        let src_off = (copy_start - blk_start) as usize;
        let dst_off = (copy_start - req_start) as usize;
        let n = (copy_end - copy_start) as usize;
        out[dst_off..dst_off + n].copy_from_slice(&block_bytes[src_off..src_off + n]);
    }
}

impl<R: RangeReader> FileIo for RangeFile<R> {
    fn identity(&self) -> io::Result<(u64, u64)> {
        Ok(self.identity)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || offset >= self.total_len {
            return Ok(0);
        }
        let req_end = offset.saturating_add(buf.len() as u64).min(self.total_len);
        let total_to_read = (req_end - offset) as usize;
        let bs = self.block_size as u64;
        let first_block = offset / bs;
        let last_block = (req_end - 1) / bs;
        let num_blocks = usize::try_from(last_block - first_block + 1)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "read spans too many blocks"))?;

        // Phase 1: consult the LRU cache under lock and collect contiguous miss runs.
        let mut misses: Vec<(u64, u64)> = Vec::new();
        let mut hits = 0u64;
        let mut miss_count = 0u64;
        {
            let mut cache = self.cache.lock().map_err(|_| poisoned())?;
            let mut run_start: Option<u64> = None;
            for i in 0..num_blocks {
                let blk = first_block + i as u64;
                if let Some(cached) = cache.get(blk) {
                    hits += 1;
                    self.copy_block_slice(blk, &cached, offset, req_end, &mut buf[..total_to_read]);
                    if let Some(start) = run_start.take() {
                        misses.push((start, blk - start));
                    }
                } else {
                    miss_count += 1;
                    if run_start.is_none() {
                        run_start = Some(blk);
                    }
                }
            }
            if let Some(start) = run_start.take() {
                misses.push((start, last_block + 1 - start));
            }
        }
        if hits > 0 {
            self.stats.cache_hits.fetch_add(hits, Ordering::Relaxed);
        }
        if miss_count > 0 {
            self.stats.cache_misses.fetch_add(miss_count, Ordering::Relaxed);
        }

        // Phase 2: fetch each contiguous missing run in bounded chunks WITHOUT holding the cache lock.
        let max_run_blocks = (MAX_RANGE_FETCH_BYTES / self.block_size).max(1) as u64;
        let mut chunks: Vec<(u64, u64)> = Vec::new();
        for (start_blk, count) in misses {
            let mut rem = count;
            let mut cur = start_blk;
            while rem > 0 {
                let take = rem.min(max_run_blocks);
                chunks.push((cur, take));
                cur += take;
                rem -= take;
            }
        }
        for (start_blk, count) in chunks {
            let data = self.fetch_run(start_blk, count)?;
            let mut evicted = 0u64;
            let mut cache = self.cache.lock().map_err(|_| poisoned())?;
            for j in 0..count {
                let blk = start_blk + j;
                let off_in_run = (j as usize) * self.block_size;
                let end_in_run = (off_in_run + self.block_size).min(data.len());
                if off_in_run >= end_in_run {
                    break;
                }
                let slice = &data[off_in_run..end_in_run];
                self.copy_block_slice(blk, slice, offset, req_end, &mut buf[..total_to_read]);
                if cache.capacity > 0 {
                    evicted += cache.insert(blk, Arc::from(slice));
                }
            }
            if evicted > 0 {
                self.stats.evictions.fetch_add(evicted, Ordering::Relaxed);
            }
        }

        self.stats.bytes_served.fetch_add(total_to_read as u64, Ordering::Relaxed);
        Ok(total_to_read)
    }

    fn write_at(&self, _offset: u64, _buf: &[u8]) -> io::Result<usize> {
        Err(read_only_err("write"))
    }

    fn sync_data(&self) -> io::Result<()> {
        Ok(())
    }

    fn sync_all(&self) -> io::Result<()> {
        Ok(())
    }

    fn len(&self) -> io::Result<u64> {
        Ok(self.total_len)
    }

    fn set_len(&self, _len: u64) -> io::Result<()> {
        Err(read_only_err("set_len"))
    }

    fn punch_hole(&self, _offset: u64, _len: u64) -> io::Result<()> {
        Err(read_only_err("punch_hole"))
    }

    fn try_lock(&self, mode: LockMode) -> io::Result<()> {
        match mode {
            LockMode::Shared => Ok(()),
            LockMode::Exclusive => Err(read_only_err("exclusive lock")),
        }
    }

    fn unlock(&self) -> io::Result<()> {
        Ok(())
    }
}

impl<R: RangeReader + 'static> Vfs for RangeVfs<R> {
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Box<dyn FileIo>> {
        if mode != OpenMode::ReadOnly {
            return Err(read_only_err("open for writing"));
        }
        Ok(Box::new(self.open_range_file(path)?))
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        self.reader.exists(path)
    }

    fn rename(&self, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(read_only_err("rename"))
    }

    fn rename_noreplace(&self, _from: &Path, _to: &Path) -> io::Result<()> {
        Err(read_only_err("rename_noreplace"))
    }

    fn is_current_file(&self, path: &Path, file: &dyn FileIo) -> io::Result<bool> {
        match self.reader.resource_id(path) {
            Ok(id) => Ok(id == file.identity()?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn remove_file(&self, _path: &Path) -> io::Result<()> {
        Err(read_only_err("remove_file"))
    }

    fn sync_dir(&self, _dir: &Path) -> io::Result<()> {
        Ok(())
    }

    fn supports_wal_sidecar(&self) -> bool {
        false
    }
}

fn read_only_err(op: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("RangeVfs is read-only ({op} rejected)"))
}

fn poisoned() -> io::Error {
    io::Error::other("RangeVfs cache lock poisoned")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
#[path = "range_vfs_tests.rs"]
mod tests;
