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
use pgarbor_common::{BranchId, KvRead, Oid, PgError, RelId, Result, SpaceId, SqlState, FIRST_NORMAL_OID, TxnId};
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
        let Some(entry) = self.get_entry(table) else { return };
        let mut last_idx: Option<usize> = None;
        let mut guard: Option<(&PendingEndedShard, MutexGuard<'_, Vec<(u64, u64, bool)>>)> = None;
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
        if let Some((prev_shard, prev_items)) = guard.take() {
            if !prev_items.is_empty() {
                prev_shard.has_any.store(true, Ordering::Release);
            }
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

/// Row ids and slots of new rows with tuples of `sizes` bytes, as `(row id, slot, out of place)`. The first
/// `reused.len()` rows take those freed slots; the others are placed after all slots, on pages filled with
/// `reserve` bytes left free, or, if the transaction gave the table new storage, on its pages. A row placed
/// after all others takes its slot as row id where that is still free, so that block numbers agree between
/// what reads slots and what reads row ids. Also whether the tree stores a slot counter for the table.
impl RowCounters {
    /// The page of the last slot handed out.
    fn last_page(&self) -> Option<u64> {
        (self.slot > 1).then(|| page::block_of(self.slot - 1))
    }

    /// The page space learns what the counter knows of the page at the end of the table.
    fn sync_last(&mut self) {
        if let Some(block) = self.last_page() {
            self.space.at_end(block, self.fill.free(), page::offset_of(self.slot - 1) + 1);
        }
    }

    /// `slot` was taken from the page space: the counter follows if it is on the page at the end.
    fn took(&mut self, slot: u64) {
        let block = page::block_of(slot);
        if slot >= self.slot {
            self.slot = slot + 1;
        }
        if self.last_page() == Some(block) {
            self.fill = PageFill::of(self.space.free(block));
        }
    }

    fn note(&mut self, txn: TxnId, slot: u64, size: u32) {
        let len = size.next_multiple_of(8);
        let runs = self.taken.entry(txn).or_default();
        match runs.last_mut() {
            Some((run, bytes)) if run.end == slot && page::block_of(run.start) == page::block_of(slot) => {
                run.end += 1;
                *bytes = bytes.saturating_add(len);
            }
            _ => runs.push((slot..slot.saturating_add(1), len)),
        }
    }

    /// Before VACUUM looks for empty slots: hand over the space, and tell which slots the transactions in
    /// `running` got. Both at once, so that every later version gets `next` or a later slot.
    pub(crate) fn vacuum_begins(&mut self, running: &HashSet<TxnId>) -> (PageSpace, Vec<Taken>) {
        self.taken.retain(|txn, _| running.contains(txn));
        self.failed_take = None;
        let taken = self.taken.values().flatten().cloned().collect();
        (std::mem::take(&mut self.space), taken)
    }

    /// A slot the counter has not handed out, as PG `RelationGetBufferForTuple` picks its page: the one the
    /// last row went to while it has room, then a page listed with room, then the end of the table.
    fn place(&mut self, relid: RelId, size: u32, reserve: u32) -> Result<(u64, bool)> {
        let (len, wanted) = (size.next_multiple_of(8), page::wanted(size, reserve));
        let fits_at_end = |c: &RowCounters| c.fill.free().is_none_or(|free| wanted + page::LINE_POINTER <= free);
        let slot = match self.target {
            Target::Page(block) => self.space.take_on(block, len, wanted + page::LINE_POINTER),
            _ => None,
        };
        let slot = slot.or_else(|| {
            if matches!(self.target, Target::End) && fits_at_end(self) {
                return None;
            }
            // PG `RecordAndGetPageWithFreeSpace`: the page left behind is listed with what it has.
            if let Some((last, free)) = self.last_page().zip(self.fill.free()) {
                self.space.left(last, free, page::offset_of(self.slot - 1) + 1, true);
                if self.failed_take.is_some_and(|(_, fw)| free.saturating_add(page::LINE_POINTER) >= fw) {
                    self.failed_take = None;
                }
            }
            if !self.space.lists_pages() {
                return None;
            }
            if self.failed_take.is_some_and(|(fl, fw)| len >= fl && wanted >= fw) {
                return None;
            }
            self.sync_last();
            let found = self.space.take(len, wanted);
            if found.is_none() {
                self.failed_take = Some(match self.failed_take {
                    Some((fl, fw)) => (fl.min(len), fw.min(wanted)),
                    None => (len, wanted),
                });
            }
            found
        });
        if let Some(slot) = slot {
            self.target = Target::Page(page::block_of(slot));
            self.took(slot);
            return Ok((slot, true));
        }
        self.target = Target::End;
        let (next, free, last) = (self.slot, self.fill.free(), self.last_page());
        let slot = self.fill.place(next, size, reserve);
        if let (Some(free), Some(last)) = (free, last.filter(|last| *last != page::block_of(slot))) {
            self.space.left(last, free, page::offset_of(next - 1) + 1, false);
        }
        if let Some(last) = last.filter(|last| *last != page::block_of(slot)) {
            let unused = next..page::slot_at(last + 1, 1);
            if !unused.is_empty() {
                self.gaps.push(unused);
            }
        }
        self.space.appended(page::block_of(slot), page::offset_of(slot));
        self.slot = slot.checked_add(1).ok_or_else(|| exhausted_rowids(relid))?;
        Ok((slot, false))
    }

    /// A slot on page `block` for an update of one of its rows, pruning it with `horizon` if given. Also
    /// tells whether the page is due to be pruned (PG `heap_page_prune_opt`).
    fn place_on(&mut self, block: u64, size: u32, reserve: u32, horizon: Option<u64>, freed: &mut Vec<u64>) -> (Option<u64>, bool) {
        let len = size.next_multiple_of(8);
        if self.last_page() == Some(block) {
            self.sync_last();
        }
        // PG prunes a page with less free than the fill factor keeps, or a tenth of the page.
        let due = self.space.due(block, reserve.max(8192 / 10).max(len + page::LINE_POINTER));
        if due && let Some(horizon) = horizon {
            let free_before = self.space.free(block);
            let offsets = self.space.prune(block, horizon, len);
            if !offsets.is_empty() || self.space.free(block) > free_before {
                self.failed_take = None;
            }
            freed.extend(offsets.into_iter().map(|offset| page::slot_at(block, offset)));
            if self.last_page() == Some(block) {
                self.fill = PageFill::of(self.space.free(block));
            }
        } else if due {
            return (None, true);
        }
        let slot = self.space.take_on(block, len, len);
        if let Some(slot) = slot {
            self.took(slot);
        }
        (slot, false)
    }
}

/// Row ids, slots, and whether the row id does not tell the slot, for new rows of `sizes` bytes.
pub(crate) fn place_rows(
    txn: &Txn,
    relid: RelId,
    sizes: &[u32],
    reserve: u32,
    mut storage: Option<(&mut u64, &mut PageFill)>,
) -> Result<(Vec<(u64, u64, bool)>, bool)> {
    with_counters(txn, relid, |c| {
        let mut rows = Vec::with_capacity(sizes.len());
        for size in sizes {
            let (slot, rowid, moved) = match &mut storage {
                Some((next, fill)) => {
                    let slot = fill.place(**next, *size, reserve);
                    **next = slot.checked_add(1).ok_or_else(|| exhausted_rowids(relid))?;
                    (slot, c.rowid, false)
                }
                None => {
                    let end = c.slot;
                    let (slot, listed) = c.place(relid, *size, reserve)?;
                    // A slot VACUUM freed places the row before rows with lower row ids. Every slot of a
                    // listed page is recorded: a restart learns from the records what has been filled.
                    let rowid = if slot < end { c.rowid } else { c.rowid.max(slot) };
                    c.note(txn.id, slot, *size);
                    (slot, rowid, listed || slot < end)
                }
            };
            c.rowid = rowid.checked_add(1).ok_or_else(|| exhausted_rowids(relid))?;
            rows.push((rowid, slot, moved));
        }
        Ok((rows, c.saved.is_some()))
    })
}

pub(crate) fn place_slot(txn: &Txn, relid: RelId, size: u32, reserve: u32) -> Result<u64> {
    with_counters(txn, relid, |c| {
        let slot = c.place(relid, size, reserve)?.0;
        c.note(txn.id, slot, size);
        Ok(slot)
    })
}

/// A slot on page `block` of `relid` for an update of a row there, and the slots whose line pointers pruning
/// freed. The flag asks to call again with a horizon: nothing was taken, the page is due to be pruned.
/// When `append_if_full` is true and no slot fits on `block` (and pruning is not pending), allocates a new
/// slot via `place` under the same table lock to avoid a second lock acquisition.
pub(crate) fn place_on_page(
    txn: &Txn,
    relid: RelId,
    block: u64,
    size: u32,
    reserve: u32,
    horizon: Option<u64>,
) -> Result<(Option<u64>, Vec<u64>, bool)> {
    place_on_page_inner(txn, relid, block, size, reserve, horizon, false)
}

pub(crate) fn place_on_page_or_append(
    txn: &Txn,
    relid: RelId,
    block: u64,
    size: u32,
    reserve: u32,
    horizon: Option<u64>,
) -> Result<(Option<u64>, Vec<u64>, bool)> {
    place_on_page_inner(txn, relid, block, size, reserve, horizon, true)
}

fn place_on_page_inner(
    txn: &Txn,
    relid: RelId,
    block: u64,
    size: u32,
    reserve: u32,
    horizon: Option<u64>,
    append_if_full: bool,
) -> Result<(Option<u64>, Vec<u64>, bool)> {
    let engine = txn.engine();
    let key = (txn.branch(), txn.database(), relid);
    let entry = get_or_seed_table_entry(engine, key, relid)?;
    let (taken, should_prune) = {
        let mut c = entry.lock();
        let before = c.taken.len();
        let len = size.next_multiple_of(8);
        let least = reserve.max(8192 / 10).max(len + page::LINE_POINTER);
        if c.last_page() == Some(block) {
            c.sync_last();
        }
        if c.space.free(block) < least {
            entry.drain_pending_shard(block, &mut c.space);
        }
        let mut freed = Vec::new();
        let (mut slot, due) = c.place_on(block, size, reserve, horizon, &mut freed);
        if slot.is_none() && !due && append_if_full {
            match c.place(relid, size, reserve) {
                Ok((new_slot, _)) => slot = Some(new_slot),
                Err(e) => {
                    entry.sync_from(&c);
                    return Err(e);
                }
            }
        }
        if let Some(slot) = slot {
            c.note(txn.id, slot, size);
        }
        entry.sync_from(&c);
        let prune = c.taken.len() > before && c.taken.len() >= 64 && c.taken.len().is_power_of_two();
        (Ok((slot, freed, due)), prune)
    };
    if should_prune {
        let snapshot_next = engine.peek_next_txn_id();
        let running = engine.running_transactions();
        let mut c = entry.lock();
        c.taken.retain(|txn, _| txn.0 >= snapshot_next || running.contains(txn));
    }
    taken
}

fn get_or_seed_table_entry(
    engine: &crate::engine::Engine,
    key: TableKey,
    relid: RelId,
) -> Result<Arc<TableEntry>> {
    engine.ids().get_or_seed_entry(key, || {
        let head = engine.branch_head(&key.0, key.1)?;
        let rowid = match max_rowid(&head.tree, relid)? {
            None => 1,
            Some(m) => m.checked_add(1).ok_or_else(|| exhausted_rowids(relid))?,
        };
        let saved = head.tree.get(&pgarbor_common::rowver::slot_counter_key(relid))?.map(|v| decode_slots(&v)).transpose()?;
        let free = PageSpace::load(&head.tree, relid, saved.unwrap_or(rowid))?;
        Ok(RowCounters { rowid, slot: saved.unwrap_or(rowid), saved, space: free, target: Target::default(), gaps: Vec::new(), fill: PageFill::default(), taken: HashMap::new(), failed_take: None })
    })
}

fn with_counters<T>(txn: &Txn, relid: RelId, take: impl FnOnce(&mut RowCounters) -> Result<T>) -> Result<T> {
    let engine = txn.engine();
    let key = (txn.branch(), txn.database(), relid);
    let entry = get_or_seed_table_entry(engine, key, relid)?;
    let (taken, should_prune) = {
        let mut c = entry.lock();
        let before = c.taken.len();
        let taken = take(&mut c);
        entry.sync_from(&c);
        // Tables that are not vacuumed forget ended transactions here; run session scan outside the lock.
        let prune = c.taken.len() > before && c.taken.len() >= 64 && c.taken.len().is_power_of_two();
        (taken, prune)
    };
    if should_prune {
        let snapshot_next = engine.peek_next_txn_id();
        let running = engine.running_transactions();
        let mut c = entry.lock();
        c.taken.retain(|txn, _| txn.0 >= snapshot_next || running.contains(txn));
    }
    taken
}

/// Up to `n` free slots of the table in `within`, the first ones.
fn decode_slots(value: &[u8]) -> Result<u64> {
    value.try_into().map(u64::from_be_bytes).map_err(|_| PgError::corruption("invalid slot counter of a table"))
}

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
/// Excluded(key(relid+1, 0)))` testing whether ANY key >= mid exists (monotone predicate) — at most
/// 64 probes of O(log n) pages. `relid == u32::MAX` → upper bound `Unbounded`.
pub fn max_rowid(tree: &dyn KvRead, relid: RelId) -> Result<Option<u64>> {
    let upper_key = relid.checked_add(1).map(|r| row_key(r, 0));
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
    match first_at_or_after(lo)? {
        Some(k) if k.len() >= 12 => {
            let mut b = [0u8; 8];
            b.copy_from_slice(&k[4..12]);
            Ok(Some(u64::from_be_bytes(b)))
        }
        _ => Ok(Some(lo)),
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
mod tests {
    use super::*;
    use pgarbor_common::{KvWrite, MemKv};

    fn put(kv: &mut MemKv, relid: RelId, rowid: u64) {
        kv.put(&row_key(relid, rowid), b"v").unwrap();
    }

    #[test]
    fn max_rowid_empty() {
        let kv = MemKv::default();
        assert_eq!(max_rowid(&kv, 16384).unwrap(), None);
    }

    #[test]
    fn max_rowid_neighbors_not_confused() {
        let mut kv = MemKv::default();
        for i in 1..=5 {
            put(&mut kv, 16384, i);
        }
        for i in 1..=100 {
            put(&mut kv, 16385, i);
        }
        assert_eq!(max_rowid(&kv, 16384).unwrap(), Some(5));
        assert_eq!(max_rowid(&kv, 16385).unwrap(), Some(100));
        assert_eq!(max_rowid(&kv, 16383).unwrap(), None);
        assert_eq!(max_rowid(&kv, 16386).unwrap(), None);
    }

    #[test]
    fn a_new_relation_takes_no_oid_with_data() {
        let mut kv = MemKv::default();
        kv.put(b"\0\0\0\x01cat:x", b"v").unwrap();
        assert_eq!(first_free_relid(&kv).unwrap(), FIRST_NORMAL_OID);
        put(&mut kv, 16384, 1);
        assert_eq!(first_free_relid(&kv).unwrap(), 16385);
        // An index entry, whose key would read as a huge row id.
        let mut entry = 20007u32.to_be_bytes().to_vec();
        entry.extend_from_slice(&[0xfe; 40]);
        kv.put(&entry, b"v").unwrap();
        assert_eq!(first_free_relid(&kv).unwrap(), 20008);
        put(&mut kv, u32::MAX, 1);
        assert_eq!(first_free_relid(&kv).unwrap(), u32::MAX);
    }

    #[test]
    fn max_rowid_extremes() {
        let mut kv = MemKv::default();
        put(&mut kv, u32::MAX, 0);
        assert_eq!(max_rowid(&kv, u32::MAX).unwrap(), Some(0));
        put(&mut kv, u32::MAX, u64::MAX);
        assert_eq!(max_rowid(&kv, u32::MAX).unwrap(), Some(u64::MAX));
        put(&mut kv, 20000, 1000);
        assert_eq!(max_rowid(&kv, 20000).unwrap(), Some(1000));
    }

    #[test]
    fn row_key_layout() {
        let k = row_key(0x01020304, 0x0a0b0c0d0e0f1011);
        assert_eq!(&k[..4], &[1, 2, 3, 4]);
        assert_eq!(&k[4..], &[0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11]);
    }

    #[test]
    fn forget_branch_clears_only_that_branch() {
        let a = IdAllocator::new();
        let b1 = BranchId([1; 16]);
        let b2 = BranchId([2; 16]);
        let counters = |rowid| RowCounters { rowid, slot: rowid, saved: None, space: PageSpace::default(), target: Target::default(), gaps: Vec::new(), taken: HashMap::new(), fill: PageFill::default(), failed_take: None };
        let k1 = (b1, 1, 16384);
        let k2 = (b2, 1, 16384);
        a.shard(&k1).0.write().unwrap().insert(k1, Arc::new(TableEntry::new(counters(7))));
        a.shard(&k2).0.write().unwrap().insert(k2, Arc::new(TableEntry::new(counters(9))));
        a.install_storage(&k1, 10, 7);
        assert_eq!(a.storage_of(&k1), 10);
        a.oids.lock().unwrap().insert((b1, 1), 20000);
        a.forget_branch(&b1);
        let total: usize = a.shards.iter().map(|s| s.0.read().unwrap().len()).sum();
        assert_eq!(total, 1);
        assert_eq!(a.storage_of(&k1), 0);
        assert!(!a.has_installed.load(Ordering::Acquire));
        assert!(a.oids.lock().unwrap().is_empty());
    }

    #[test]
    fn lock_free_slot_and_gap_mirrors_stay_in_sync() {
        let a = IdAllocator::new();
        let key = (BranchId([3; 16]), 5, 16384);
        assert_eq!(a.storage_of(&key), 0);
        assert_eq!(a.unsaved_slots(&key), None);
        assert!(a.take_gaps(&key).is_empty());

        let c = RowCounters {
            rowid: 5,
            slot: 10,
            saved: None,
            space: PageSpace::default(),
            target: Target::default(),
            gaps: vec![2..4],
            taken: HashMap::new(),
            fill: PageFill::default(),
            failed_take: None,
        };
        a.shard(&key).0.write().unwrap().insert(key, Arc::new(TableEntry::new(c)));
        assert_eq!(a.unsaved_slots(&key), Some(10));
        assert_eq!(a.take_gaps(&key), vec![2..4]);
        assert!(a.take_gaps(&key).is_empty());

        a.slots_saved(&key, 100);
        assert_eq!(a.unsaved_slots(&key), None);
        a.install_storage(&key, 42, 12);
        assert_eq!(a.storage_of(&key), 42);
        assert_eq!(a.unsaved_slots(&key), Some(12));
    }

    #[test]
    fn sharded_pending_ended_drains_per_block_and_on_vacuum() {
        let a = IdAllocator::new();
        let key = (BranchId([4; 16]), 5, 16384);
        let c = RowCounters {
            rowid: 5,
            slot: 10,
            saved: None,
            space: PageSpace::default(),
            target: Target::default(),
            gaps: Vec::new(),
            taken: HashMap::new(),
            fill: PageFill::default(),
            failed_take: None,
        };
        let entry = Arc::new(TableEntry::new(c));
        a.shard(&key).0.write().unwrap().insert(key, Arc::clone(&entry));

        let slot_b0 = page::slot_at(0, 1);
        let slot_b16 = page::slot_at(ENDED_SHARDS as u64, 2);
        let slot_b3 = page::slot_at(3, 1);
        a.versions_ended(&key, [(slot_b0, 10, true), (slot_b16, 11, false), (slot_b3, 12, true)].into_iter());

        {
            let mut c = entry.lock();
            entry.drain_pending_shard(0, &mut c.space);
            // Whole shard 0 drains (blocks 0 and 16); shard 3 remains queued until vacuum_begins.
            assert!(c.space.due(0, 8192));
            assert!(c.space.due(ENDED_SHARDS as u64, 8192));
            assert!(!c.space.due(3, 8192));
        }
        // vacuum_begins drains remaining shard (block 3).
        let (_, space, _) = a.vacuum_begins(&key, 10, HashSet::new);
        assert!(space.due(ENDED_SHARDS as u64, 8192));
        assert!(space.due(3, 8192));
        // install_storage clears any subsequently queued entries.
        a.versions_ended(&key, [(slot_b0, 13, true)].into_iter());
        a.install_storage(&key, 9, 1);
        let (_, space_after, _) = a.vacuum_begins(&key, 1, HashSet::new);
        assert!(!space_after.due(0, 8192));
    }
}
