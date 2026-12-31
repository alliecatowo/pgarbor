//! Non-transactional id allocation: row ids per table and OIDs per branch (TXN-01 support; see
//! amendment `pgarbor-core-01-id-allocation`). Lease CORE-14 (sonnet).
//!
//! Why not a counter row in the transaction overlay: every writer would key-lock the same counter
//! and two concurrent INSERTs (or CREATE TABLEs) would serialize until commit, where PostgreSQL
//! proceeds concurrently. PG's OID counter and heap TIDs are likewise non-transactional.
//!
//! Design: in-memory monotonic counters, seeded lazily from the LATEST committed head, never
//! persisted (except the slot counter of tables with updated rows, `slot_key`). Safe because (a) every id handed out in this process comes from the counter, so no
//! in-flight overlay holds an id above it; (b) after a restart, ids of uncommitted work are gone, so
//! "max committed + 1" never collides; (c) gaps are allowed (as in PG). Counters are per
//! (branch, database[, relid]); different branches have independent keyspaces.
//! Branch reset can install a head with LARGER ids (reset to another branch), so
//! `Engine::reset_branch` calls `forget_branch` and counters re-seed.
//!
//! - Row ids: table row keys are `[relid u32 BE][rowid u64 BE]` (ARCHITECTURE §4). Seed =
//!   `max_rowid(head tree, relid).map_or(1, |m| m + 1)`. Row ids start at 1; u64 exhaustion →
//!   54000 `row id space of relation <oid> is exhausted`.
//! - OIDs: seed supplied by the caller (`seed(&dyn KvRead) -> Result<Oid>` — pgarbor-catalog knows
//!   its key layout; core does not), clamped to >= `FIRST_NORMAL_OID`. Exhaustion (u32::MAX) →
//!   54000 `OID counter exhausted in branch "<name>"` (PG wraps around and probes for unused OIDs;
//!   documented gap).
use crate::page_space::PageSpace;
use crate::shared_keys::SHARED_DATABASE_OID;
use crate::txn::Txn;
use pgarbor_common::page;
use pgarbor_common::page::PageFill;
use pgarbor_common::{BranchId, KvRead, Oid, PgError, RelId, Result, SqlState, FIRST_NORMAL_OID, TxnId};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::{Bound, Range};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

const ROW_SHARDS: usize = 32;
const ENDED_SHARDS: usize = 16;

#[repr(align(64))]
#[derive(Debug, Default)]
struct PendingEndedShard {
    has_any: AtomicBool,
    items: Mutex<Vec<(u64, u64, bool)>>,
}

#[repr(align(64))]
#[derive(Debug, Default)]
struct RowShard(RwLock<HashMap<TableKey, Arc<TableEntry>>>);

/// Per-table row counter state with lock-free mirrors for commit-time slot-counter checks
/// and sharded deferred ended-version queues so commit-time `versions_ended` never contends
/// with `place_on_page` on the main `counters` mutex.
#[derive(Debug)]
struct TableEntry {
    /// Mirrors `RowCounters::saved` (`0` = `None`).
    saved_slot: AtomicU64,
    /// Mirrors `RowCounters::slot`.
    current_slot: AtomicU64,
    /// Mirrors `!RowCounters::gaps.is_empty()`.
    has_gaps: AtomicBool,
    /// Commit-time ended versions `(slot, xid, heap_only)` sharded by `block_of(slot) & (ENDED_SHARDS - 1)`.
    /// Lock order: `counters` -> `pending_ended[s]`.
    pending_ended: Box<[PendingEndedShard; ENDED_SHARDS]>,
    counters: Mutex<RowCounters>,
}

impl TableEntry {
    fn new(counters: RowCounters) -> TableEntry {
        let saved = counters.saved.unwrap_or(0);
        let slot = counters.slot;
        let has_gaps = !counters.gaps.is_empty();
        TableEntry {
            saved_slot: AtomicU64::new(saved),
            current_slot: AtomicU64::new(slot),
            has_gaps: AtomicBool::new(has_gaps),
            pending_ended: Box::new(std::array::from_fn(|_| PendingEndedShard::default())),
            counters: Mutex::new(counters),
        }
    }

    fn drain_pending_shard(&self, block: u64, space: &mut PageSpace) {
        let shard = &self.pending_ended[(block as usize) & (ENDED_SHARDS - 1)];
        if !shard.has_any.load(Ordering::Acquire) {
            return;
        }
        let mut items = shard.items.lock().unwrap_or_else(|e| e.into_inner());
        for (slot, xid, heap_only) in items.drain(..) {
            space.ended(slot, xid, heap_only);
        }
        shard.has_any.store(false, Ordering::Release);
    }

    fn drain_all_pending(&self, space: &mut PageSpace) {
        for shard in self.pending_ended.iter() {
            if !shard.has_any.load(Ordering::Acquire) {
                continue;
            }
            let mut items = shard.items.lock().unwrap_or_else(|e| e.into_inner());
            for (slot, xid, heap_only) in items.drain(..) {
                space.ended(slot, xid, heap_only);
            }
            shard.has_any.store(false, Ordering::Release);
        }
    }

    fn clear_all_pending(&self) {
        for shard in self.pending_ended.iter() {
            if !shard.has_any.load(Ordering::Acquire) {
                continue;
            }
            let mut items = shard.items.lock().unwrap_or_else(|e| e.into_inner());
            items.clear();
            shard.has_any.store(false, Ordering::Release);
        }
    }

    fn sync_from(&self, c: &RowCounters) {
        let saved = c.saved.unwrap_or(0);
        if self.saved_slot.load(Ordering::Relaxed) != saved {
            self.saved_slot.store(saved, Ordering::Release);
        }
        if self.current_slot.load(Ordering::Relaxed) != c.slot {
            self.current_slot.store(c.slot, Ordering::Release);
        }
        let has_gaps = !c.gaps.is_empty();
        if self.has_gaps.load(Ordering::Relaxed) != has_gaps {
            self.has_gaps.store(has_gaps, Ordering::Release);
        }
    }

    fn lock(&self) -> MutexGuard<'_, RowCounters> {
        self.counters.lock().unwrap_or_else(|e| e.into_inner())
    }
}

fn row_shard_index(table: &TableKey) -> usize {
    let mut b = [0u8; 8];
    b.copy_from_slice(&table.0.0[..8]);
    let h = u64::from_le_bytes(b)
        ^ ((u64::from(table.1)) << 32)
        ^ u64::from(table.2);
    let mixed = h.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    ((mixed >> 59) as usize) & (ROW_SHARDS - 1)
}

// CONTRACT
#[derive(Debug)]
pub struct IdAllocator {
    /// (branch, database, relid) → next row id and slot to hand out, sharded per table key.
    shards: Box<[RowShard; ROW_SHARDS]>,
    /// (branch, database) → next OID to hand out.
    pub(crate) oids: Mutex<HashMap<(BranchId, Oid), Oid>>,
    /// Last storage id handed out ([`crate::rowmarks::StorageKey`]).
    storages: AtomicU64,
    /// Fast-path guard so `storage_of` skips `installed` mutex when no table has been rewritten.
    has_installed: AtomicBool,
    /// (branch, database, relid) → storage that holds the table's rows, if not the first. Apart from
    /// `rows`: a table gets new storage whether or not its counters were read from the tree.
    installed: Mutex<HashMap<TableKey, u64>>,
}

impl Default for IdAllocator {
    fn default() -> IdAllocator {
        IdAllocator {
            shards: Box::new(std::array::from_fn(|_| RowShard::default())),
            oids: Mutex::default(),
            storages: AtomicU64::new(0),
            has_installed: AtomicBool::new(false),
            installed: Mutex::default(),
        }
    }
}

pub(crate) type TableKey = (BranchId, Oid, RelId);

/// Counters of one table. The slot is the position of a row version (`ctid`); it runs ahead of the row
/// ids once rows are updated, because the new version of a row keeps the row id.
#[derive(Clone, Debug)]
pub(crate) struct RowCounters {
    rowid: u64,
    slot: u64,
    /// Counter stored in the branch's tree ([`slot_key`]): every slot below it may be taken. Without
    /// one, no row has a slot above the largest row id.
    saved: Option<u64>,
    /// Slots below `slot` that versions fill first.
    space: PageSpace,
    target: Target,
    /// Ends of pages the table has grown past that no version ever had, not yet saved.
    gaps: Vec<Range<u64>>,
    /// Fill of the page of the last slot.
    fill: PageFill,
    /// The slots versions of running transactions got, and their bytes: nobody else reads these versions, so
    /// VACUUM learns from here that the slots are taken. Those of ended transactions go now and then.
    taken: HashMap<TxnId, Vec<Taken>>,
    /// Smallest `(len, wanted)` for which `PageSpace::take` recently returned `None`, invalidated
    /// whenever pruning frees slots, a page with room is listed, or VACUUM replaces `space`.
    failed_take: Option<(u32, u32)>,
}

/// Neighbouring slots on one page, and the bytes of the versions in them.
pub(crate) type Taken = (Range<u64>, u32);

/// Where the next insert looks first (PostgreSQL's `rd_targblock`).
#[derive(Clone, Copy, Debug, Default)]
enum Target {
    /// Nothing is cached: ask the free space map.
    #[default]
    Unknown,
    End,
    Page(u64),
}

impl IdAllocator {
    pub fn new() -> IdAllocator {
        IdAllocator::default()
    }

    /// Forget every counter of `branch` (after reset/delete/restore).
    pub fn forget_branch(&self, branch: &BranchId) {
        for shard in self.shards.iter() {
            shard.0.write().unwrap_or_else(|e| e.into_inner()).retain(|k, _| k.0 != *branch);
        }
        {
            let mut installed = self.installed();
            installed.retain(|k, _| k.0 != *branch);
            self.has_installed.store(!installed.is_empty(), Ordering::Release);
        }
        self.oids.lock().unwrap_or_else(|e| e.into_inner()).retain(|k, _| k.0 != *branch);
    }

    fn shard(&self, table: &TableKey) -> &RowShard {
        &self.shards[row_shard_index(table)]
    }

    fn get_entry(&self, table: &TableKey) -> Option<Arc<TableEntry>> {
        self.shard(table).0.read().unwrap_or_else(|e| e.into_inner()).get(table).cloned()
    }

    fn installed(&self) -> MutexGuard<'_, HashMap<TableKey, u64>> {
        self.installed.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn storage_of(&self, table: &TableKey) -> u64 {
        if !self.has_installed.load(Ordering::Acquire) {
            return 0;
        }
        self.installed().get(table).copied().unwrap_or(0)
    }

    pub(crate) fn new_storage_id(&self) -> u64 {
        self.storages.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The table's next slot, unless the stored counter covers it.
    pub(crate) fn unsaved_slots(&self, table: &TableKey) -> Option<u64> {
        let map = self.shard(table).0.read().unwrap_or_else(|e| e.into_inner());
        let entry = map.get(table)?;
        let saved = entry.saved_slot.load(Ordering::Acquire);
        let slot = entry.current_slot.load(Ordering::Acquire);
        (saved == 0 || saved < slot).then_some(slot)
    }

    /// [`RowCounters::vacuum_begins`] and the slot the next version gets, at least `next`.
    pub(crate) fn vacuum_begins(
        &self,
        table: &TableKey,
        next: u64,
        running: impl FnOnce() -> HashSet<TxnId>,
    ) -> (u64, PageSpace, Vec<Taken>) {
        match self.get_entry(table) {
            Some(entry) => {
                let mut c = entry.lock();
                entry.drain_all_pending(&mut c.space);
                let (space, taken) = c.vacuum_begins(&running());
                (next.max(c.slot), space, taken)
            }
            None => (next, PageSpace::default(), Vec::new()),
        }
    }

    /// Replace the table's free slots with those VACUUM found below slot `end`, if its counters are in use.
    pub(crate) fn set_page_space(&self, table: &TableKey, mut space: PageSpace, end: u64) {
        if let Some(entry) = self.get_entry(table) {
            let mut c = entry.lock();
            // Versions written since VACUUM looked have slots from `end` on.
            space.appended_since(end, c.slot);
            // The page at the end is filled by the counter, which takes over what VACUUM found there.
            c.fill = PageFill::default();
            c.target = Target::default();
            c.space = space;
            c.failed_take = None;
        }
    }

    /// Versions ended by a committed transaction: `(slot, transaction, heap-only)`.
    /// Appended to block-sharded queues so commits never contend on `TableEntry::counters`.
    pub(crate) fn versions_ended(&self, table: &TableKey, ended: impl Iterator<Item = (u64, u64, bool)>) {
        type EndedItemsGuard<'a> = (&'a PendingEndedShard, MutexGuard<'a, Vec<(u64, u64, bool)>>);
        let Some(entry) = self.get_entry(table) else { return };
        let mut last_idx: Option<usize> = None;
        let mut guard: Option<EndedItemsGuard<'_>> = None;
        for (slot, xid, heap_only) in ended {
            let idx = (page::block_of(slot) as usize) & (ENDED_SHARDS - 1);
            if last_idx != Some(idx) {
                if let Some((prev_shard, prev_items)) = guard.take() {
                    if !prev_items.is_empty() {
                        prev_shard.has_any.store(true, Ordering::Release);
                    }
                    drop(prev_items);
                }
                let shard = &entry.pending_ended[idx];
                guard = Some((shard, shard.items.lock().unwrap_or_else(|e| e.into_inner())));
                last_idx = Some(idx);
            }
            if let Some((_, items)) = guard.as_mut() {
                items.push((slot, xid, heap_only));
            }
        }
        if let Some((prev_shard, prev_items)) = guard.take()
            && !prev_items.is_empty()
        {
            prev_shard.has_any.store(true, Ordering::Release);
        }
    }

    pub(crate) fn take_gaps(&self, table: &TableKey) -> Vec<Range<u64>> {
        let Some(entry) = self.get_entry(table) else { return Vec::new() };
        if !entry.has_gaps.load(Ordering::Acquire) {
            return Vec::new();
        }
        let mut c = entry.lock();
        let gaps = std::mem::take(&mut c.gaps);
        entry.has_gaps.store(false, Ordering::Release);
        gaps
    }

    pub(crate) fn slots_saved(&self, table: &TableKey, next: u64) {
        if let Some(entry) = self.get_entry(table) {
            let mut c = entry.lock();
            c.saved = Some(next);
            entry.sync_from(&c);
        }
    }

    /// The table's rows are in storage `id` now, with `slot` the next one free. Returns the id of the
    /// storage it replaces.
    pub(crate) fn install_storage(&self, table: &TableKey, id: u64, slot: u64) -> u64 {
        // Counters not read yet are read from the tree on first use.
        if let Some(entry) = self.get_entry(table) {
            let mut c = entry.lock();
            entry.clear_all_pending();
            c.slot = slot;
            c.saved = None;
            c.fill = PageFill::default();
            c.space = PageSpace::default();
            c.target = Target::default();
            c.failed_take = None;
            entry.sync_from(&c);
        }
        let mut installed = self.installed();
        let old = installed.insert(*table, id).unwrap_or(0);
        self.has_installed.store(true, Ordering::Release);
        old
    }
}

/// Next row id for `relid` in the txn's branch/database (seeding as in the module docs, using
/// `txn.engine().branch_head(..)` — the latest head, not the txn snapshot).
impl IdAllocator {
    /// `(table, next row id, next slot)` of the tables of one database whose counters are loaded.
    pub(crate) fn counters(&self, branch: BranchId, database: Oid) -> Vec<(RelId, u64, u64)> {
        let mut out = Vec::new();
        for shard in self.shards.iter() {
            let map = shard.0.read().unwrap_or_else(|e| e.into_inner());
            for (k, entry) in map.iter().filter(|(k, _)| k.0 == branch && k.1 == database) {
                let c = entry.lock();
                out.push((k.2, c.rowid, c.slot));
            }
        }
        out
    }

    pub(crate) fn next_oid_of(&self, branch: BranchId, database: Oid) -> Option<Oid> {
        self.oids.lock().unwrap_or_else(|e| e.into_inner()).get(&(branch, database)).copied()
    }

    /// Never hand out again what a prepared transaction of an earlier run may have used: its rows are not
    /// in the tree the counters are otherwise read from.
    pub(crate) fn reserve_counters(&self, head: &dyn KvRead, table: TableKey, rowid: u64, slot: u64) -> Result<()> {
        let entry = self.get_or_seed_entry(table, || {
            let relid = table.2;
            let stored = match max_rowid(head, relid)? {
                None => 1,
                Some(m) => m.checked_add(1).ok_or_else(|| exhausted_rowids(relid))?,
            };
            let saved = head.get(&pgarbor_common::rowver::slot_counter_key(relid))?.map(|v| decode_slots(&v)).transpose()?;
            Ok(RowCounters { rowid: stored, slot: saved.unwrap_or(stored), saved, space: PageSpace::default(), target: Target::default(), gaps: Vec::new(), fill: PageFill::default(), taken: HashMap::new(), failed_take: None })
        })?;
        let mut c = entry.lock();
        c.rowid = c.rowid.max(rowid);
        c.slot = c.slot.max(slot);
        c.fill = PageFill::default();
        // Freed slots may be among those it took; they are found again by the next VACUUM.
        c.space = PageSpace::default();
        c.failed_take = None;
        entry.sync_from(&c);
        Ok(())
    }

    fn get_or_seed_entry(
        &self,
        table: TableKey,
        seed: impl FnOnce() -> Result<RowCounters>,
    ) -> Result<Arc<TableEntry>> {
        if let Some(entry) = self.get_entry(&table) {
            return Ok(entry);
        }
        // Hold the shard write lock while seeding so two sessions never seed the same counter twice.
        let mut map = self.shard(&table).0.write().unwrap_or_else(|e| e.into_inner());
        match map.entry(table) {
            Entry::Occupied(e) => Ok(Arc::clone(e.get())),
            Entry::Vacant(e) => {
                let entry = Arc::new(TableEntry::new(seed()?));
                e.insert(Arc::clone(&entry));
                Ok(entry)
            }
        }
    }

    pub(crate) fn reserve_oid(&self, branch: BranchId, database: Oid, next: Oid) {
        let mut oids = self.oids.lock().unwrap_or_else(|e| e.into_inner());
        let known = oids.entry((branch, database)).or_insert(next);
        *known = next.max(*known);
    }

    pub(crate) fn reserve_storage_id(&self, id: u64) {
        self.storages.fetch_max(id, Ordering::Relaxed);
    }
}

pub fn next_rowid(txn: &Txn, relid: RelId) -> Result<u64> {
    Ok(next_rowids(txn, relid, 1)?.start)
}

/// `n` consecutive row ids (bulk INSERT / COPY); `n == 0` → empty range.
pub fn next_rowids(txn: &Txn, relid: RelId, n: u64) -> Result<Range<u64>> {
    if n == 0 {
        return Ok(0..0);
    }
    Ok(next_rows(txn, relid, n, n)?.0)
}

/// `rowids` row ids and `slots` slots, both consecutive, and whether the tree stores a slot counter
/// for the table.
pub(crate) fn next_rows(txn: &Txn, relid: RelId, rowids: u64, slots: u64) -> Result<(Range<u64>, Range<u64>, bool)> {
    with_counters(txn, relid, |c| {
        let taken = |start: u64, n: u64| start.checked_add(n).map(|end| start..end).ok_or_else(|| exhausted_rowids(relid));
        let (rowids, slots) = (taken(c.rowid, rowids)?, taken(c.slot, slots)?);
        (c.rowid, c.slot) = (rowids.end, slots.end);
        if !slots.is_empty() {
            c.fill = PageFill::default();
        }
        Ok((rowids, slots, c.saved.is_some()))
    })
}

#[path = "alloc_place.rs"]
mod place;

use place::{decode_slots, with_counters};
pub(crate) use place::{place_on_page_or_append, place_rows, place_slot};

pub(crate) fn exhausted_rowids(relid: RelId) -> PgError {
    PgError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("row id space of relation {relid} is exhausted"),
    )
}

/// Where the OID counter of a branch starts: above everything its databases hold.
fn first_oid(engine: &crate::engine::Engine, branch: BranchId, database: Oid, seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
            let head = engine.branch_head(&branch, database)?;
            let mut next = seed(&head.tree)?.max(FIRST_NORMAL_OID).max(first_free_relid(&head.tree)?);
            for database in &head.record.extra_databases {
                let tree = head.snapshot.tree(database.root)?;
                next = next.max(seed(&tree)?).max(first_free_relid(&tree)?);
            }
            Ok(next)
}

/// The OID [`next_oid`] would hand out next; nothing is allocated.
pub fn peek_next_oid(txn: &Txn, seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
    let engine = txn.engine();
    match engine.ids().next_oid_of(txn.branch(), SHARED_DATABASE_OID) {
        Some(next) => Ok(next),
        None => first_oid(engine, txn.branch(), SHARED_DATABASE_OID, seed),
    }
}

/// Next OID for the txn's branch. As in PostgreSQL there is one counter for all databases, so a
/// shared object never takes the OID of a local one. `seed` is called once per branch per process,
/// on the latest head tree of every database, and must return the smallest OID not used by any
/// catalog row of that tree.
pub fn next_oid(txn: &Txn, seed: &dyn Fn(&dyn KvRead) -> Result<Oid>) -> Result<Oid> {
    let engine = txn.engine();
    let ids = engine.ids();
    let key = (txn.branch(), SHARED_DATABASE_OID);
    let mut map = ids.oids.lock().unwrap_or_else(|e| e.into_inner());
    let cur = match map.get(&key) {
        Some(v) => *v,
        None => first_oid(engine, key.0, key.1, seed)?,
    };
    if cur == Oid::MAX {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("OID counter exhausted in branch \"{}\"", txn.branch_name()),
        ));
    }
    map.insert(key, cur + 1);
    Ok(cur)
}

/// The first OID above every relation that has data in `tree`. A new relation must not take over rows or
/// index entries that a dropped one left behind.
fn first_free_relid(tree: &dyn KvRead) -> Result<Oid> {
    let any_from = |relid: Oid| -> Result<bool> {
        Ok(tree.scan(Bound::Included(&relid.to_be_bytes()[..]), Bound::Unbounded)?.next().transpose()?.is_some())
    };
    // `low` has data at or above it, unless it is still the start.
    let (mut low, mut high) = (FIRST_NORMAL_OID, Oid::MAX);
    if !any_from(low)? {
        return Ok(low);
    }
    while low < high {
        let mid = low + (high - low) / 2 + 1;
        if any_from(mid)? { low = mid } else { high = mid - 1 }
    }
    Ok(low.saturating_add(1))
}

/// Largest row id stored under table `relid` in `tree`, or None. Without reverse iteration: binary
/// search over the 64-bit row id space with probes `tree.scan(Included(key(relid, mid)),
/// Excluded((relid+1).to_be_bytes()))` testing whether ANY key >= mid exists (monotone predicate) —
/// at most 64 probes of O(log n) pages. `relid == u32::MAX` → upper bound `Unbounded`.
pub fn max_rowid(tree: &dyn KvRead, relid: RelId) -> Result<Option<u64>> {
    let upper_key = relid.checked_add(1).map(RelId::to_be_bytes);
    // First key >= row_key(relid, x) within this relation, if any.
    let first_at_or_after = |x: u64| -> Result<Option<Vec<u8>>> {
        let lo = row_key(relid, x);
        let upper = match &upper_key {
            Some(k) => Bound::Excluded(&k[..]),
            None => Bound::Unbounded,
        };
        let mut it = tree.scan(Bound::Included(&lo[..]), upper)?;
        match it.next() {
            Some(r) => Ok(Some(r?.0)),
            None => Ok(None),
        }
    };
    if first_at_or_after(0)?.is_none() {
        return Ok(None);
    }
    // exists(x) is true iff x <= max; find the largest such x.
    let (mut lo, mut hi) = (0u64, u64::MAX);
    while lo < hi {
        let mid = lo + (hi - lo) / 2 + 1;
        if first_at_or_after(mid)?.is_some() {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let prefix = relid.to_be_bytes();
    match first_at_or_after(lo)? {
        Some(k) if k.len() >= 12 && k[..4] == prefix => {
            let mut b = [0u8; 8];
            b.copy_from_slice(&k[4..12]);
            Ok(Some(u64::from_be_bytes(b)))
        }
        _ => Ok(None),
    }
}

/// Row key `[relid BE][rowid BE]`.
pub fn row_key(relid: RelId, rowid: u64) -> [u8; 12] {
    let mut k = [0u8; 12];
    k[0..4].copy_from_slice(&relid.to_be_bytes());
    k[4..12].copy_from_slice(&rowid.to_be_bytes());
    k
}

#[cfg(test)]
#[path = "alloc_tests.rs"]
mod tests;
