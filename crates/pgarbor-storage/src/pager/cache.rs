//! Shared page cache (sharded CLOCK). Lease STO-03.
//!
//! Committed pages are immutable for the life of a [`crate::Pager`] (append-only format; compaction
//! creates a new Pager with a new cache), so the cache NEVER needs invalidation. It must never hold
//! a private (uncommitted) page: `WriteTxn` keeps those in its own dirty map and only inserts pages
//! after its commit is durable.
//!
//! Design (CONTRACT for behavior, internals free):
//! - `SHARDS` = 16 shards, shard = `(id.0 as usize) % SHARDS`; each shard is a
//!   `Mutex<Shard>` holding `HashMap<u64, usize /*slot*/>` + a slot ring `Vec<Slot { id, page:
//!   PageRef, referenced: bool }>` with a clock hand. Per-shard capacity =
//!   `max(1, capacity_pages.div_ceil(SHARDS))`.
//! - `get`: hit → set `referenced = true`, clone the Arc, count a hit; miss → count a miss.
//! - `insert`: if present, replace page; else if shard not full push; else run CLOCK: advance the
//!   hand, clearing `referenced` bits, evict the first slot with `referenced == false`, count an
//!   eviction. New entries start with `referenced = false`.
//! - `capacity_pages == 0` disables caching (get always misses, insert drops).
//! - Poisoned mutexes: recover the inner value (`into_inner` on PoisonError) — a cache is never
//!   a correctness boundary.
//! - Stats counters are `AtomicU64` (Relaxed).
use crate::format::page::PageRef;
use pgarbor_common::{PageId, Result};
use std::cell::RefCell;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::RwLock;

pub const SHARDS: usize = 16;

/// Small direct-mapped per-thread L1 cache for immutable committed pages, avoiding shared
/// `RwLock::read()` cache-line bouncing on hot B-tree root and internal pages across cores.
const L1_SLOTS: usize = 64;

static NEXT_CACHE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Default)]
struct L1Entry {
    cache_id: u64,
    epoch: u64,
    page_id: u64,
    page: Option<PageRef>,
}

thread_local! {
    static L1_CACHE: RefCell<Box<[L1Entry]>> =
        RefCell::new(vec![L1Entry::default(); L1_SLOTS].into_boxed_slice());
}

#[inline]
fn l1_slot(page_id: u64) -> usize {
    (page_id.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 58) as usize & (L1_SLOTS - 1)
}

/// Cacheline-padded per-thread-stripe hit/miss counters to avoid bouncing a single atomic across
/// all reader cores on every page lookup.
#[repr(align(128))]
#[derive(Debug, Default)]
pub(crate) struct StatStripe {
    hits: AtomicU64,
    misses: AtomicU64,
}

static NEXT_STRIPE: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static STRIPE_IDX: usize = NEXT_STRIPE.fetch_add(1, Ordering::Relaxed) % SHARDS;
}

#[inline]
fn current_stripe() -> usize {
    STRIPE_IDX.with(|&i| i)
}

/// Fast non-cryptographic hasher for internal `u64` page identifiers (never user input).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct U64BuildHasher;

#[derive(Debug, Default)]
pub(crate) struct U64Hasher(u64);

impl Hasher for U64Hasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        let mut x = i ^ self.0;
        x = x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x >> 32;
        self.0 = x;
    }
}

impl BuildHasher for U64BuildHasher {
    type Hasher = U64Hasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        U64Hasher::default()
    }
}

// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct CacheStats {
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub resident: u64,
    pub capacity: u64,
}

/// One cache slot (internal; worker may restructure but must keep the struct names used here).
#[derive(Debug)]
pub(crate) struct Slot {
    pub(crate) id: u64,
    pub(crate) page: PageRef,
    /// `AtomicBool` so `PageCache::get` can set `false -> true` under a shared `RwLock::read()`.
    pub(crate) referenced: AtomicBool,
}

#[derive(Debug, Default)]
pub(crate) struct Shard {
    pub(crate) index: std::collections::HashMap<u64, usize, U64BuildHasher>,
    pub(crate) slots: Vec<Slot>,
    pub(crate) hand: usize,
    pub(crate) capacity: usize,
}

impl Shard {
    /// Insert `page` under `id` into this shard, evicting by CLOCK when full.
    /// Returns `(evicted, replaced)`.
    fn insert(&mut self, id: u64, page: PageRef) -> (bool, bool) {
        if self.capacity == 0 {
            return (false, false);
        }
        if let Some(&slot_idx) = self.index.get(&id) {
            // Replace the page in place; the slot keeps its referenced bit.
            self.slots[slot_idx].page = page;
            return (false, true);
        }
        if self.slots.len() < self.capacity {
            let idx = self.slots.len();
            self.slots.push(Slot { id, page, referenced: AtomicBool::new(false) });
            self.index.insert(id, idx);
            return (false, false);
        }
        // CLOCK sweep. Every referenced slot is cleared at most once per sweep, so at most
        // `2 * capacity` steps are needed before an unreferenced victim is found.
        let len = self.slots.len();
        loop {
            let idx = self.hand;
            self.hand = if idx + 1 == len { 0 } else { idx + 1 };
            let slot = &mut self.slots[idx];
            if slot.referenced.load(Ordering::Relaxed) {
                slot.referenced.store(false, Ordering::Relaxed);
                continue;
            }
            let old_id = slot.id;
            *slot = Slot { id, page, referenced: AtomicBool::new(false) };
            self.index.remove(&old_id);
            self.index.insert(id, idx);
            return (true, false);
        }
    }
}

/// Cacheline-padded shard lock to prevent false sharing across cores on hot page lookups.
#[repr(align(128))]
#[derive(Debug, Default)]
pub(crate) struct AlignedShard(pub(crate) RwLock<Shard>);

// CONTRACT
/// Thread-safe page cache. `Send + Sync`.
#[derive(Debug)]
pub struct PageCache {
    pub(crate) cache_id: u64,
    pub(crate) epoch: AtomicU64,
    pub(crate) shards: Vec<AlignedShard>,
    pub(crate) capacity: usize,
    pub(crate) stripes: Vec<StatStripe>,
    pub(crate) inserts: AtomicU64,
    pub(crate) evictions: AtomicU64,
}

impl PageCache {
    /// Cache holding about `capacity_pages` pages in total.
    pub fn new(capacity_pages: usize) -> PageCache {
        let per = if capacity_pages == 0 { 0 } else { capacity_pages.div_ceil(SHARDS).max(1) };
        PageCache {
            cache_id: NEXT_CACHE_ID.fetch_add(1, Ordering::Relaxed),
            epoch: AtomicU64::new(0),
            shards: std::iter::repeat_with(|| AlignedShard(RwLock::new(Shard { capacity: per, ..Shard::default() })))
                .take(SHARDS)
                .collect(),
            capacity: capacity_pages,
            stripes: std::iter::repeat_with(StatStripe::default).take(SHARDS).collect(),
            inserts: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
        }
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    fn shard_for(&self, id: PageId) -> &RwLock<Shard> {
        &self.shards[(id.0 as usize) % SHARDS].0
    }

    /// Look up a page under a shared read lock (zero exclusive contention among concurrent readers).
    /// Returns `Ok(None)` on miss. `Err` never happens for valid use; it exists so the body can be
    /// leased.
    pub fn get(&self, id: PageId) -> Result<Option<PageRef>> {
        if self.capacity == 0 {
            self.stripes[current_stripe()].misses.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let epoch = self.epoch.load(Ordering::Acquire);
        let l1_hit = L1_CACHE.with(|cell| {
            let slots = cell.borrow();
            let entry = &slots[l1_slot(id.0)];
            if entry.cache_id == self.cache_id && entry.epoch == epoch && entry.page_id == id.0 {
                entry.page.clone()
            } else {
                None
            }
        });
        if let Some(page) = l1_hit {
            self.stripes[current_stripe()].hits.fetch_add(1, Ordering::Relaxed);
            pgarbor_common::iocounts::note(|c| c.hits += 1);
            return Ok(Some(page));
        }
        let shard = self.shard_for(id).read().unwrap_or_else(|e| e.into_inner());
        let found = shard.index.get(&id.0).copied();
        if let Some(slot_idx) = found {
            let slot = &shard.slots[slot_idx];
            if !slot.referenced.load(Ordering::Relaxed) {
                slot.referenced.store(true, Ordering::Relaxed);
            }
            let page = slot.page.clone();
            drop(shard);
            // Re-check epoch only after reading L2 so a concurrent replace/clear never gets masked.
            let after_epoch = self.epoch.load(Ordering::Acquire);
            if after_epoch == epoch {
                L1_CACHE.with(|cell| {
                    let mut slots = cell.borrow_mut();
                    slots[l1_slot(id.0)] = L1Entry {
                        cache_id: self.cache_id,
                        epoch,
                        page_id: id.0,
                        page: Some(page.clone()),
                    };
                });
            }
            self.stripes[current_stripe()].hits.fetch_add(1, Ordering::Relaxed);
            pgarbor_common::iocounts::note(|c| c.hits += 1);
            Ok(Some(page))
        } else {
            drop(shard);
            self.stripes[current_stripe()].misses.fetch_add(1, Ordering::Relaxed);
            Ok(None)
        }
    }

    /// Insert (or replace) a committed page, evicting by CLOCK if the shard is full.
    pub fn insert(&self, page: PageRef) -> Result<()> {
        if self.capacity == 0 {
            // Caching is disabled: drop the page without touching any counter.
            return Ok(());
        }
        let id = page.id.0;
        let evicted = {
            let mut shard = self.shard_for(page.id).write().unwrap_or_else(|e| e.into_inner());
            let (evicted, replaced) = shard.insert(id, page);
            if replaced {
                self.epoch.fetch_add(1, Ordering::Release);
            }
            evicted
        };
        self.inserts.fetch_add(1, Ordering::Relaxed);
        if evicted {
            self.evictions.fetch_add(1, Ordering::Relaxed);
            pgarbor_common::iocounts::note(|c| c.evictions += 1);
        }
        Ok(())
    }

    /// Insert (or replace) a batch of committed pages sharing `Arc` handles, updating atomic
    /// stats once per batch instead of once per page.
    pub fn insert_refs<'a>(&self, pages: impl Iterator<Item = &'a PageRef>) -> Result<()> {
        if self.capacity == 0 {
            return Ok(());
        }
        let mut inserted = 0u64;
        let mut evicted = 0u64;
        for page in pages {
            let id = page.id.0;
            let (did_evict, did_replace) = {
                let mut shard = self.shard_for(page.id).write().unwrap_or_else(|e| e.into_inner());
                let res = shard.insert(id, page.clone());
                if res.1 {
                    self.epoch.fetch_add(1, Ordering::Release);
                }
                res
            };
            inserted += 1;
            if did_evict {
                evicted += 1;
            }
            let _ = did_replace;
        }
        if inserted > 0 {
            self.inserts.fetch_add(inserted, Ordering::Relaxed);
        }
        if evicted > 0 {
            self.evictions.fetch_add(evicted, Ordering::Relaxed);
            pgarbor_common::iocounts::note(|c| c.evictions += evicted);
        }
        Ok(())
    }

    /// Drop every entry (stats kept).
    pub fn clear(&self) -> Result<()> {
        for m in &self.shards {
            let mut shard = m.0.write().unwrap_or_else(|e| e.into_inner());
            shard.index.clear();
            shard.slots.clear();
            shard.hand = 0;
        }
        self.epoch.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Snapshot of counters; `resident` = total entries over all shards.
    pub fn stats(&self) -> Result<CacheStats> {
        let mut resident: u64 = 0;
        for m in &self.shards {
            resident += m.0.read().unwrap_or_else(|e| e.into_inner()).slots.len() as u64;
        }
        let mut hits: u64 = 0;
        let mut misses: u64 = 0;
        for st in &self.stripes {
            hits += st.hits.load(Ordering::Relaxed);
            misses += st.misses.load(Ordering::Relaxed);
        }
        Ok(CacheStats {
            hits,
            misses,
            inserts: self.inserts.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            resident,
            capacity: self.capacity as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::consts::PageKind;
    use crate::format::page::Page;
    use pgarbor_common::CommitSeq;
    use std::sync::Arc;

    fn page(id: u64) -> PageRef {
        Arc::new(Page {
            id: PageId(id),
            kind: PageKind::Leaf,
            commit_seq: CommitSeq(1),
            payload: id.to_le_bytes().to_vec(),
        })
    }

    /// Ids that all land in shard 0 (id % 16 == 0), non-zero.
    fn shard0(n: u64) -> Vec<u64> {
        (1..=n).map(|i| i * SHARDS as u64).collect()
    }

    #[test]
    fn hit_and_miss_counting() {
        let c = PageCache::new(64);
        assert!(c.get(PageId(5)).unwrap().is_none());
        let p = page(5);
        c.insert(p.clone()).unwrap();
        let got = c.get(PageId(5)).unwrap().expect("hit after insert");
        assert!(Arc::ptr_eq(&got, &p));
        assert!(c.get(PageId(6)).unwrap().is_none());
        let s = c.stats().unwrap();
        assert_eq!((s.hits, s.misses, s.inserts, s.evictions), (1, 2, 1, 0));
        assert_eq!(s.resident, 1);
        assert_eq!(s.capacity, 64);
    }

    #[test]
    fn insert_replaces_existing_entry() {
        let c = PageCache::new(64);
        c.insert(page(7)).unwrap();
        let newer = page(7);
        c.insert(newer.clone()).unwrap();
        let got = c.get(PageId(7)).unwrap().unwrap();
        assert!(Arc::ptr_eq(&got, &newer));
        let s = c.stats().unwrap();
        assert_eq!(s.resident, 1);
        assert_eq!(s.inserts, 2);
        assert_eq!(s.evictions, 0);
    }

    #[test]
    fn capacity_zero_disables_caching() {
        let c = PageCache::new(0);
        c.insert(page(1)).unwrap();
        assert!(c.get(PageId(1)).unwrap().is_none());
        let s = c.stats().unwrap();
        assert_eq!(s.resident, 0);
        assert_eq!(s.inserts, 0);
        assert_eq!(s.misses, 1);
        assert_eq!(s.capacity, 0);
    }

    #[test]
    fn clear_drops_entries_and_keeps_stats() {
        let c = PageCache::new(64);
        c.insert(page(1)).unwrap();
        c.insert(page(2)).unwrap();
        assert!(c.get(PageId(1)).unwrap().is_some());
        c.clear().unwrap();
        assert!(c.get(PageId(1)).unwrap().is_none());
        let s = c.stats().unwrap();
        assert_eq!(s.resident, 0);
        assert_eq!(s.hits, 1);
        assert_eq!(s.misses, 1);
        assert_eq!(s.inserts, 2);
    }

    #[test]
    fn capacity_bound_never_exceeded() {
        // per-shard capacity = ceil(40 / 16) = 3, total bound = 48
        let c = PageCache::new(40);
        for id in 1..=1000u64 {
            c.insert(page(id)).unwrap();
            for m in &c.shards {
                assert!(m.0.read().unwrap_or_else(|e| e.into_inner()).slots.len() <= 3);
            }
        }
        let s = c.stats().unwrap();
        assert!(s.resident <= 48);
        assert_eq!(s.resident + s.evictions, s.inserts);
        assert_eq!(s.inserts, 1000);
    }

    #[test]
    fn referenced_page_survives_one_sweep_unreferenced_is_evicted() {
        // per-shard capacity = 4; all ids below map to shard 0.
        let c = PageCache::new(SHARDS * 4);
        let ids = shard0(5); // 16, 32, 48, 64, 80
        for &id in &ids[..4] {
            c.insert(page(id)).unwrap();
        }
        // Re-reference the first page only.
        assert!(c.get(PageId(ids[0])).unwrap().is_some());
        // Inserting a fifth page sweeps: slot 0 is referenced (cleared, survives),
        // slot 1 (id 32) is unreferenced and gets evicted.
        c.insert(page(ids[4])).unwrap();
        assert!(c.get(PageId(ids[0])).unwrap().is_some(), "re-referenced page must survive");
        assert!(c.get(PageId(ids[1])).unwrap().is_none(), "unreferenced page must be evicted");
        assert!(c.get(PageId(ids[2])).unwrap().is_some());
        assert!(c.get(PageId(ids[3])).unwrap().is_some());
        assert!(c.get(PageId(ids[4])).unwrap().is_some());
        let s = c.stats().unwrap();
        assert_eq!(s.evictions, 1);
        assert_eq!(s.resident, 4);
    }

    #[test]
    fn insert_refs_shares_arc_and_counts_batch_once() {
        let c = PageCache::new(64);
        let pages: Vec<PageRef> = (1..=8u64).map(page).collect();
        c.insert_refs(pages.iter()).unwrap();
        for p in &pages {
            let got = c.get(p.id).unwrap().expect("cached page");
            assert!(Arc::ptr_eq(&got, p));
        }
        let s = c.stats().unwrap();
        assert_eq!(s.inserts, 8);
        assert_eq!(s.hits, 8);
        assert_eq!(s.resident, 8);
        assert_eq!(s.evictions, 0);
    }

    #[test]
    fn l1_cache_invalidates_on_replace_and_clear() {
        let c = PageCache::new(64);
        let p1 = page(42);
        c.insert(p1.clone()).unwrap();
        // First get misses L1, hits L2, populates L1.
        assert!(Arc::ptr_eq(&c.get(PageId(42)).unwrap().unwrap(), &p1));
        // Second get hits L1 and returns the exact same Arc.
        assert!(Arc::ptr_eq(&c.get(PageId(42)).unwrap().unwrap(), &p1));
        // Replacing invalidates L1 via epoch bump.
        let p2 = page(42);
        c.insert(p2.clone()).unwrap();
        assert!(Arc::ptr_eq(&c.get(PageId(42)).unwrap().unwrap(), &p2));
        // Clearing invalidates L1 via epoch bump.
        c.clear().unwrap();
        assert!(c.get(PageId(42)).unwrap().is_none());
        let s = c.stats().unwrap();
        assert_eq!((s.hits, s.misses, s.inserts), (3, 1, 2));
    }

    #[test]
    fn concurrent_get_insert_from_8_threads() {
        let c = PageCache::new(128);
        std::thread::scope(|scope| {
            for t in 0..8u64 {
                let c = &c;
                scope.spawn(move || {
                    for i in 0..2000u64 {
                        let id = (t * 7919 + i * 31) % 512 + 1;
                        if i % 3 == 0 {
                            c.insert(page(id)).unwrap();
                        } else if let Some(p) = c.get(PageId(id)).unwrap() {
                            assert_eq!(p.id, PageId(id));
                        }
                    }
                });
            }
        });
        let s = c.stats().unwrap();
        // Replacement inserts count as inserts but add no entry, so only the bound is exact here.
        assert!(s.resident <= 128);
        assert!(s.evictions <= s.inserts);
        assert_eq!(s.inserts, 8 * 667); // i % 3 == 0 for i in 0..2000 is 667 values per thread
    }
}
