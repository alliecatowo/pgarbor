//! Row/slot placement helpers and `RowCounters` methods extracted from `alloc.rs`.
use super::{exhausted_rowids, max_rowid, RowCounters, TableEntry, TableKey, Taken, Target};
use crate::page_space::PageSpace;
use crate::txn::Txn;
use pgarbor_common::page;
use pgarbor_common::page::PageFill;
use pgarbor_common::{KvRead, PgError, RelId, Result, TxnId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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

type PlacedRows = (Vec<(u64, u64, bool)>, bool);

/// Row ids, slots, and whether the row id does not tell the slot, for new rows of `sizes` bytes.
pub(crate) fn place_rows(
    txn: &Txn,
    relid: RelId,
    sizes: &[u32],
    reserve: u32,
    mut storage: Option<(&mut u64, &mut PageFill)>,
) -> Result<PlacedRows> {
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
/// If no slot fits on `block` (and pruning is not pending), allocates a new slot via `place` under the same
/// table lock to avoid a second lock acquisition.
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

pub(super) fn with_counters<T>(txn: &Txn, relid: RelId, take: impl FnOnce(&mut RowCounters) -> Result<T>) -> Result<T> {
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
pub(super) fn decode_slots(value: &[u8]) -> Result<u64> {
    value.try_into().map(u64::from_be_bytes).map_err(|_| PgError::corruption("invalid slot counter of a table"))
}
