//! Transaction-private write overlay with an undo log for savepoints (TXN-03, TXN-06).
//! Lease CORE-03. Accessors are implemented.
//!
//! The overlay is the transaction's write set: `BTreeMap<key, Option<value>>` (None = tombstone),
//! exactly ARCHITECTURE §7's shape, applied to the branch head at commit via
//! `WriteBatch::from_map`. Reads see overlay-over-snapshot (`merge_scan`).
//!
//! Savepoints: while `logging` is on (the transaction has at least one savepoint), every
//! `put`/`delete` first appends an `UndoRecord` with the key's PREVIOUS overlay entry
//! (`None` = key was absent from the overlay). `mark()` = current undo length;
//! `rollback_to(mark)` pops records back to `mark`, restoring each previous entry, so the overlay
//! is exactly as it was at `mark()`. Cost: O(writes since the savepoint), never O(overlay size).
//! When the last savepoint is released/rolled back past, the transaction calls
//! `set_logging(false)` which also clears the undo log.
//!
//! `put_unlogged` writes WITHOUT an undo record: used for non-transactional state that happens to
//! live in the overlay (state of a sequence created in this same transaction: `nextval` must not
//! be undone by ROLLBACK TO SAVEPOINT, as in PostgreSQL).

use crate::txn::TxnSnapshot;
use pgarbor_common::{KvIter, PgError, Result};
use pgarbor_storage::batch::SortedRun;
use pgarbor_storage::WriteBatch;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

// CONTRACT
/// Position in the undo log.
pub type OverlayMark = usize;

// CONTRACT
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UndoRecord {
    pub key: Vec<u8>,
    /// Previous overlay entry: `None` = absent; `Some(None)` = tombstone; `Some(Some(v))` = value.
    pub prev: Option<Option<Vec<u8>>>,
}

/// What a [`ReadView`] remembers about one key written since it was opened.
#[derive(Clone, Debug, Default)]
struct Before {
    /// Previous overlay entry (same encoding as [`UndoRecord::prev`]).
    entry: Option<Option<Vec<u8>>>,
    /// Writes since the view was opened that have not been rolled back.
    writes: u64,
}

type BeforeImages = BTreeMap<Vec<u8>, Before>;

/// The overlay as it was when the view was opened: a statement's snapshot of its own transaction's
/// writes (PostgreSQL's command id). The overlay holds views weakly, so dropping the last clone
/// ends the view.
#[derive(Clone, Debug, Default)]
pub struct ReadView {
    images: Arc<Mutex<BeforeImages>>,
    /// The committed tree the view reads; `None` = the transaction's current snapshot.
    pub(crate) base: Option<Arc<TxnSnapshot>>,
    /// Tells other sessions that the snapshot is still in use.
    pub(crate) mark: Option<Arc<crate::session::CursorMark>>,
}

impl ReadView {
    fn before(&self) -> MutexGuard<'_, BeforeImages> {
        // A panic while the lock is held cannot leave the map half updated.
        self.images.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The view keeps the snapshot it was opened under: that of an earlier statement, perhaps.
    pub fn is_pinned(&self) -> bool {
        self.base.is_some()
    }

    /// Whether the transaction wrote `key` after this view was opened, rolled-back writes aside. A
    /// write counts even when it stored the value the key already had.
    pub fn written(&self, key: &[u8]) -> bool {
        self.before().get(key).is_some_and(|b| b.writes > 0)
    }
}

// CONTRACT
#[derive(Clone, Debug, Default)]
pub struct Overlay {
    pub(crate) map: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    /// Half-open `[start, end)` range deletions applied before `sorted_runs` and `map`.
    pub(crate) range_deletes: Vec<(Vec<u8>, Vec<u8>)>,
    /// Pre-validated strictly ascending runs of fresh puts, applied after `range_deletes` and
    /// overridden by any entry for the same key in `map` (later runs override earlier runs).
    pub(crate) sorted_runs: Vec<SortedRun>,
    pub(crate) undo: Vec<UndoRecord>,
    /// Undo entries for appended `sorted_runs`: `(undo_index, prev_sorted_runs_len)`.
    /// Allows bulk runs to be rolled back in O(1) without expanding rows into `map` + `undo`.
    run_undo: Vec<(OverlayMark, usize)>,
    pub(crate) logging: bool,
    /// Keys of `map` that only this transaction reads: a commit leaves them out ([`Overlay::put_private`]).
    private: BTreeSet<Vec<u8>>,
    /// Open statement read views.
    views: Vec<Weak<Mutex<BeforeImages>>>,
    /// Sum of key + value lengths currently in `map` and `sorted_runs` (diagnostics / memory limits).
    pub(crate) bytes: usize,
    /// Writes ever made, rolled-back ones too.
    pub(crate) writes: u64,
}

fn is_in_deleted_ranges(ranges: &[(Vec<u8>, Vec<u8>)], key: &[u8]) -> bool {
    ranges.iter().any(|(s, e)| key >= s.as_slice() && key < e.as_slice())
}

fn coalesce_ranges(ranges: &mut Vec<(Vec<u8>, Vec<u8>)>) {
    if ranges.len() < 2 {
        return;
    }
    ranges.sort_unstable();
    let mut write = 0usize;
    for i in 1..ranges.len() {
        if ranges[i].0 <= ranges[write].1 {
            if ranges[i].1 > ranges[write].1 {
                let end = ranges[i].1.clone();
                ranges[write].1 = end;
            }
        } else {
            write += 1;
            if write != i {
                ranges.swap(write, i);
            }
        }
    }
    ranges.truncate(write + 1);
}

fn get_from<'a>(
    map: &'a BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    sorted_runs: &'a [SortedRun],
    range_deletes: &[(Vec<u8>, Vec<u8>)],
    key: &[u8],
) -> Option<Option<&'a [u8]>> {
    if let Some(v) = map.get(key) {
        return Some(v.as_deref());
    }
    for run in sorted_runs.iter().rev() {
        if run.first_key().is_some_and(|f| key >= f)
            && run.last_key().is_some_and(|l| key <= l)
            && let Ok(i) = run.binary_search_key(key)
        {
            return Some(Some(run.val_at(i)));
        }
    }
    if is_in_deleted_ranges(range_deletes, key) {
        return Some(None);
    }
    None
}

impl Overlay {
    pub fn new() -> Overlay {
        Overlay::default()
    }
    pub fn len(&self) -> usize {
        self.map.len() + self.sorted_runs.iter().map(SortedRun::len).sum::<usize>()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty() && self.range_deletes.is_empty() && self.sorted_runs.is_empty()
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn is_logging(&self) -> bool {
        self.logging
    }
    pub fn has_open_views(&mut self) -> bool {
        self.views.retain(|v| v.strong_count() > 0);
        !self.views.is_empty()
    }
    pub fn range_deletes(&self) -> &[(Vec<u8>, Vec<u8>)] {
        &self.range_deletes
    }
    pub fn sorted_runs(&self) -> &[SortedRun] {
        &self.sorted_runs
    }
    pub fn is_range_deleted(&self, key: &[u8]) -> bool {
        is_in_deleted_ranges(&self.range_deletes, key)
    }
    pub fn overlaps_range(&self, start: &[u8], end: &[u8]) -> bool {
        if start >= end {
            return false;
        }
        if self.range_deletes.iter().any(|(s, e)| s.as_slice() < end && e.as_slice() > start) {
            return true;
        }
        if self.sorted_runs.iter().any(|r| {
            r.first_key().is_some_and(|f| f < end) && r.last_key().is_some_and(|l| l >= start)
        }) {
            return true;
        }
        self.map
            .range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)))
            .next()
            .is_some()
    }
    /// `None` = not in overlay; `Some(None)` = deleted in overlay; `Some(Some(v))` = written.
    pub fn get(&self, key: &[u8]) -> Option<Option<&[u8]>> {
        get_from(&self.map, &self.sorted_runs, &self.range_deletes, key)
    }
    pub fn as_map(&self) -> &BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        &self.map
    }
    /// Current undo position.
    pub fn mark(&self) -> OverlayMark {
        self.undo.len()
    }

    /// Open a view of the overlay as it is now.
    pub fn open_view(&mut self) -> ReadView {
        self.views.retain(|v| v.strong_count() > 0);
        let view = ReadView::default();
        self.views.push(Arc::downgrade(&view.images));
        view
    }

    /// Remember the current entry of `key` in every open view, before it is overwritten by a new
    /// write or, for `undo`, by the rollback of its last one.
    fn preserve(&mut self, key: &[u8], undo: bool) {
        let map = &self.map;
        let runs = &self.sorted_runs;
        let deletes = &self.range_deletes;
        self.views.retain(|weak| {
            let Some(view) = weak.upgrade().map(|images| ReadView { images, base: None, mark: None }) else { return false };
            let mut images = view.before();
            let before = images
                .entry(key.to_vec())
                .or_insert_with(|| Before {
                    entry: get_from(map, runs, deletes, key).map(|o| o.map(<[u8]>::to_vec)),
                    writes: 0,
                });
            // Undoing a write older than the view leaves nothing to take back.
            before.writes = if undo { before.writes.saturating_sub(1) } else { before.writes + 1 };
            true
        });
    }

    /// Up to `limit` pairs of `base` merged with the overlay as `view` saw it, ascending. `base`
    /// is the snapshot scan over the same bounds.
    pub fn view_scan(
        &self,
        view: &ReadView,
        base: KvIter<'_>,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut out = Vec::new();
        let Some(bounds) = owned_bounds(lower, upper) else { return Ok(out) };
        let before = view.before();
        let mut old = before.range::<Vec<u8>, _>(bounds.clone()).peekable();
        let mut over = self.map.range::<Vec<u8>, _>(bounds).peekable();
        let mut base = base.peekable();
        let has_extra = !self.sorted_runs.is_empty() || !self.range_deletes.is_empty();
        if !has_extra {
            while out.len() < limit {
                if matches!(base.peek(), Some(Err(_)))
                    && let Some(Err(e)) = base.next() {
                        return Err(e);
                    }
                let base_key = base.peek().and_then(|r| r.as_ref().ok()).map(|(k, _)| k.as_slice());
                let keys = [base_key, over.peek().map(|(k, _)| k.as_slice()), old.peek().map(|(k, _)| k.as_slice())];
                let Some(key) = keys.into_iter().flatten().min().map(<[u8]>::to_vec) else { break };
                let stored = match base_key {
                    Some(k) if k == key => base.next().transpose()?.map(|(_, v)| v),
                    _ => None,
                };
                let current = over.next_if(|(k, _)| **k == key).map(|(_, v)| v);
                let previous = old.next_if(|(k, _)| **k == key).map(|(_, v)| &v.entry);
                let value = match (previous, current) {
                    (Some(Some(entry)), _) => entry.clone(),
                    (Some(None), _) | (None, None) => stored,
                    (None, Some(entry)) => entry.clone(),
                };
                if let Some(v) = value {
                    out.push((key, v));
                }
            }
            return Ok(out);
        }
        let mut runs = RunsCursor::new(&self.sorted_runs, lower, upper, false);
        while out.len() < limit {
            while let Some(Ok((bk, _))) = base.peek() {
                if self.is_range_deleted(bk) {
                    let _ = base.next();
                } else {
                    break;
                }
            }
            if matches!(base.peek(), Some(Err(_)))
                && let Some(Err(e)) = base.next()
            {
                return Err(e);
            }
            let base_key = base.peek().and_then(|r| r.as_ref().ok()).map(|(k, _)| k.as_slice());
            let run_key = runs.peek_key();
            let keys = [
                base_key,
                run_key,
                over.peek().map(|(k, _)| k.as_slice()),
                old.peek().map(|(k, _)| k.as_slice()),
            ];
            let Some(key) = keys.into_iter().flatten().min().map(<[u8]>::to_vec) else { break };
            let stored = match base_key {
                Some(k) if k == key => base.next().transpose()?.map(|(_, v)| v),
                _ => None,
            };
            let run_val = runs.take_eq(&key);
            let current = over.next_if(|(k, _)| **k == key).map(|(_, v)| v);
            let previous = old.next_if(|(k, _)| **k == key).map(|(_, v)| &v.entry);
            let value = match (previous, current, run_val) {
                (Some(Some(entry)), _, _) => entry.clone(),
                (Some(None), _, _) | (None, None, None) => stored,
                (None, Some(entry), _) => entry.clone(),
                (None, None, Some(v)) => Some(v.to_vec()),
            };
            if let Some(v) = value {
                out.push((key, v));
            }
        }
        Ok(out)
    }

    /// The entry of `key` as `view` saw it; same encoding as [`Overlay::get`].
    pub fn view_get(&self, view: &ReadView, key: &[u8]) -> Option<Option<Vec<u8>>> {
        match view.before().get(key) {
            Some(before) => before.entry.clone(),
            None => self.get(key).map(|o| o.map(<[u8]>::to_vec)),
        }
    }

    /// Replace the entry for `key` (`None` = tombstone) and keep `bytes` consistent.
    /// Returns the previous entry in `UndoRecord::prev` form.
    fn write_entry(&mut self, key: &[u8], value: Option<Vec<u8>>) -> Option<Option<Vec<u8>>> {
        self.writes += 1;
        let new_size = key.len() + value.as_ref().map_or(0, |v| v.len());
        if let Some(slot) = self.map.get_mut(key) {
            let old_size = key.len() + slot.as_ref().map_or(0, |v| v.len());
            self.bytes = (self.bytes - old_size) + new_size;
            return Some(std::mem::replace(slot, value));
        }
        self.bytes += new_size;
        self.map.insert(key.to_vec(), value);
        None
    }

    /// Remove the entry for `key` entirely (restoring "absent"), keeping `bytes` consistent.
    fn remove_entry(&mut self, key: &[u8]) {
        if let Some(old) = self.map.remove(key) {
            self.bytes -= key.len() + old.as_ref().map_or(0, |v| v.len());
        }
    }

    /// Insert/replace (`Some(value)` entry), logging the previous entry when `logging`; keep `bytes`.
    /// Clears any prior `put_private` marker so a normal write to the same key is committed.
    pub fn put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.private.remove(key);
        self.preserve(key, false);
        let prev = self.write_entry(key, Some(value.to_vec()));
        if self.logging {
            self.undo.push(UndoRecord { key: key.to_vec(), prev });
        }
        Ok(())
    }

    /// `put` for a key no transaction ever commits: what this transaction still has to find although the
    /// committed data has moved on.
    pub fn put_private(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.put(key, value)?;
        self.private.insert(key.to_vec());
        Ok(())
    }

    /// Whether a commit leaves `key` out ([`Overlay::put_private`]).
    pub(crate) fn is_private(&self, key: &[u8]) -> bool {
        self.private.contains(key)
    }

    /// The entries a commit applies as a flat map (includes `sorted_runs` so callers that only
    /// serialize a map never drop bulk inserts).
    pub fn committed_entries(&self) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
        let mut map = BTreeMap::new();
        for run in &self.sorted_runs {
            for i in 0..run.len() {
                let (k, v) = run.entry_at(i);
                map.insert(k.to_vec(), Some(v.to_vec()));
            }
        }
        for (k, v) in &self.map {
            if !self.private.contains(k) {
                map.insert(k.clone(), v.clone());
            }
        }
        map
    }

    /// Split committed state into point map entries, half-open `range_deletes`, and `sorted_runs`
    /// so commit passes bulk structures straight to `WriteTxn::apply` without `BTreeMap` cloning.
    pub fn committed_parts(&self) -> CommittedParts {
        let mut map = self.map.clone();
        if !self.private.is_empty() {
            for key in &self.private {
                map.remove(key);
            }
        }
        (map, self.range_deletes.clone(), self.sorted_runs.clone())
    }

    /// Move committed state out of this overlay without cloning `map`, `range_deletes`, or
    /// `sorted_runs`. Caller must not read this overlay afterwards.
    pub(crate) fn take_committed_parts(&mut self) -> CommittedParts {
        let mut map = std::mem::take(&mut self.map);
        if !self.private.is_empty() {
            for key in std::mem::take(&mut self.private) {
                map.remove(&key);
            }
        }
        let range_deletes = std::mem::take(&mut self.range_deletes);
        let sorted_runs = std::mem::take(&mut self.sorted_runs);
        self.undo.clear();
        self.run_undo.clear();
        self.bytes = 0;
        (map, range_deletes, sorted_runs)
    }

    /// Record a half-open `[start, end)` range deletion. Clears overlapping keys already staged in
    /// `map` and `sorted_runs`. Requires no active undo logging (savepoints) and no open views.
    pub fn delete_range(&mut self, start: &[u8], end: &[u8]) -> Result<()> {
        if start >= end {
            return Ok(());
        }
        if self.logging || self.has_open_views() {
            return Err(PgError::internal(
                "overlay delete_range requires no savepoints or open read views",
            ));
        }
        let stale: Vec<Vec<u8>> = self
            .map
            .range::<[u8], _>((Bound::Included(start), Bound::Excluded(end)))
            .map(|(k, _)| k.clone())
            .collect();
        for key in stale {
            self.remove_entry(&key);
            self.private.remove(&key);
        }
        for run in &mut self.sorted_runs {
            let removed = run.retain_outside(start, end);
            self.bytes = self.bytes.saturating_sub(removed);
        }
        self.sorted_runs.retain(|r| !r.is_empty());
        self.range_deletes.push((start.to_vec(), end.to_vec()));
        coalesce_ranges(&mut self.range_deletes);
        self.writes += 1;
        Ok(())
    }

    /// Append a strictly ascending run of fresh `(key, value)` pairs without inserting each key
    /// into `self.map`. Falls back to point `put` when undo logging is active, a `ReadView` is
    /// open, or `self.map` already holds any key in `[first, last]`.
    pub fn put_sorted_fresh(&mut self, entries: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        self.put_sorted_run(SortedRun::Pairs(entries))
    }

    /// Append a packed fixed-width strictly ascending run of fresh entries without per-entry
    /// allocations. Same fallback rules as [`Overlay::put_sorted_fresh`].
    pub fn put_sorted_fixed(&mut self, key_len: usize, val_len: usize, bytes: Vec<u8>) -> Result<()> {
        self.put_sorted_run(SortedRun::Fixed { key_len, val_len, bytes })
    }

    /// Append a packed variable-width strictly ascending run of fresh entries without per-entry
    /// allocations. Same fallback rules as [`Overlay::put_sorted_fresh`].
    pub fn put_sorted_packed(
        &mut self,
        key_offsets: Vec<u32>,
        val_offsets: Vec<u32>,
        keys: Vec<u8>,
        vals: Vec<u8>,
    ) -> Result<()> {
        self.put_sorted_run(SortedRun::Packed { key_offsets, val_offsets, keys, vals })
    }

    fn put_sorted_run(&mut self, run: SortedRun) -> Result<()> {
        if run.is_empty() {
            return Ok(());
        }
        if !run.validate_strictly_ascending() {
            return Err(PgError::internal("sorted run keys are not strictly ascending"));
        }
        let (Some(first), Some(last)) = (run.first_key(), run.last_key()) else {
            return Ok(());
        };
        let map_overlap = self
            .map
            .range::<[u8], _>((Bound::Included(first), Bound::Included(last)))
            .next()
            .is_some();
        if self.has_open_views() || map_overlap {
            for i in 0..run.len() {
                let (k, v) = run.entry_at(i);
                self.put(k, v)?;
            }
            return Ok(());
        }
        if self.logging {
            // Record one O(1) sentinel undo entry so `mark()` advances strictly past this run
            // without allocating per-row `BTreeMap` nodes or `UndoRecord`s.
            self.run_undo.push((self.undo.len(), self.sorted_runs.len()));
            self.undo.push(UndoRecord { key: Vec::new(), prev: None });
        }
        self.bytes += run.bytes_len();
        self.writes += run.len() as u64;
        self.sorted_runs.push(run);
        Ok(())
    }

    /// Record a tombstone (`None` entry), logging as `put`. Always records the tombstone, even if
    /// the key is not in the snapshot (applying a delete of an absent key is harmless).
    pub fn delete(&mut self, key: &[u8]) -> Result<()> {
        self.preserve(key, false);
        let prev = self.write_entry(key, None);
        if self.logging {
            self.undo.push(UndoRecord { key: key.to_vec(), prev });
        }
        Ok(())
    }

    /// Like `put` but never logged (see module docs). Deliberately does NOT record a before-image:
    /// this is sequence state, which PostgreSQL updates in place, so a statement that advances a
    /// sequence and then reads it sees the new value whatever its snapshot is.
    pub fn put_unlogged(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.write_entry(key, Some(value.to_vec()));
        Ok(())
    }

    /// Forget every write. Open read views keep what they saw.
    pub(crate) fn forget_all(&mut self) {
        if !self.views.is_empty() && !self.sorted_runs.is_empty() {
            let run_keys: Vec<Vec<u8>> = self
                .sorted_runs
                .iter()
                .flat_map(|run| (0..run.len()).map(|i| run.key_at(i).to_vec()))
                .collect();
            for key in run_keys {
                self.preserve(&key, true);
            }
        }
        let keys: Vec<Vec<u8>> = self.map.keys().cloned().collect();
        for key in keys {
            self.preserve(&key, true);
            self.remove_entry(&key);
        }
        self.range_deletes.clear();
        self.sorted_runs.clear();
        self.private.clear();
        self.undo.clear();
        self.run_undo.clear();
        self.bytes = 0;
    }

    /// Undo back to `mark` (see module docs). `mark > self.mark()` → XX000 internal error.
    pub fn rollback_to(&mut self, mark: OverlayMark) -> Result<()> {
        if mark > self.undo.len() {
            return Err(PgError::internal(format!(
                "overlay rollback mark {} is beyond the undo log length {}",
                mark,
                self.undo.len()
            )));
        }
        while self.undo.len() > mark {
            let undo_idx = self.undo.len() - 1;
            let Some(rec) = self.undo.pop() else { break };
            if self.run_undo.last().is_some_and(|&(u_idx, _)| u_idx == undo_idx) {
                if let Some((_, prev_runs_len)) = self.run_undo.pop()
                    && prev_runs_len < self.sorted_runs.len()
                {
                    if !self.views.is_empty() {
                        let keys: Vec<Vec<u8>> = self.sorted_runs[prev_runs_len..]
                            .iter()
                            .flat_map(|run| (0..run.len()).map(|i| run.key_at(i).to_vec()))
                            .collect();
                        for key in keys {
                            self.preserve(&key, true);
                        }
                    }
                    let removed_bytes: usize =
                        self.sorted_runs[prev_runs_len..].iter().map(SortedRun::bytes_len).sum();
                    self.sorted_runs.truncate(prev_runs_len);
                    self.bytes = self.bytes.saturating_sub(removed_bytes);
                }
                continue;
            }
            self.preserve(&rec.key, true);
            match rec.prev {
                None => self.remove_entry(&rec.key),
                Some(prev) => {
                    self.write_entry(&rec.key, prev);
                }
            }
        }
        Ok(())
    }

    /// Turn undo logging on/off; turning it off clears the undo log.
    pub fn set_logging(&mut self, on: bool) -> Result<()> {
        self.logging = on;
        if !on {
            self.undo.clear();
            self.run_undo.clear();
        }
        Ok(())
    }

    /// Entries within bounds, ascending (empty for an inverted range — never panic, unlike
    /// `BTreeMap::range`; reuse the guard logic of `WriteBatch::range`).
    pub fn range<'a>(
        &'a self,
        lower: Bound<&[u8]>,
        upper: Bound<&[u8]>,
    ) -> Result<OverlayRangeIter<'a>> {
        let it: OverlayRangeIter<'a> = match owned_bounds(lower, upper) {
            None => Box::new(std::iter::empty::<OverlayRangeItem<'a>>()),
            Some((lo, hi)) => Box::new(
                self.map
                    .range::<Vec<u8>, _>((lo, hi))
                    .map(|(k, v)| (k.as_slice(), v.as_deref())),
            ),
        };
        Ok(it)
    }

    /// Copy into a storage batch for commit (keys/values cloned; tombstones become deletes).
    pub fn to_batch(&self) -> Result<WriteBatch> {
        let (map, range_deletes, sorted_runs) = self.committed_parts();
        Ok(WriteBatch::from_parts(map, range_deletes, sorted_runs))
    }

    /// Drop everything (rollback).
    pub fn clear(&mut self) {
        if !self.views.is_empty() {
            if !self.sorted_runs.is_empty() {
                let run_keys: Vec<Vec<u8>> = self
                    .sorted_runs
                    .iter()
                    .flat_map(|run| (0..run.len()).map(|i| run.key_at(i).to_vec()))
                    .collect();
                for key in run_keys {
                    self.preserve(&key, true);
                }
            }
            let keys: Vec<Vec<u8>> = self.map.keys().cloned().collect();
            for key in keys {
                self.preserve(&key, true);
            }
        }
        self.map.clear();
        self.range_deletes.clear();
        self.sorted_runs.clear();
        self.private.clear();
        self.undo.clear();
        self.run_undo.clear();
        self.bytes = 0;
    }
}

/// Merge an ascending snapshot iterator with the overlay entries in the same bounds:
/// - key only in base → yield base pair;
/// - key in overlay with `Some(v)` → yield `(key, v)` (overrides base);
/// - key in overlay with `None` → skip (deleted), whether or not base has it;
/// - output strictly ascending, no duplicates; the first base `Err` is yielded and then the
///   iterator is fused.
///   `lower`/`upper` are the SAME bounds the base iterator was opened with (copied into owned
///   `Bound<Vec<u8>>` before returning — implementations must not borrow the caller's bounds, see
///   `KvRead::scan_prefix`).
pub fn merge_scan<'a>(
    base: KvIter<'a>,
    overlay: &'a Overlay,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<KvIter<'a>> {
    // An inverted/empty range has no keys; the base scan over the same bounds yields nothing too.
    let it: KvIter<'a> = match owned_bounds(lower, upper) {
        None => Box::new(std::iter::empty::<Result<(Vec<u8>, Vec<u8>)>>()),
        Some((lo, hi)) if overlay.range_deletes.is_empty() && overlay.sorted_runs.is_empty() => {
            Box::new(MergeIter {
                base: base.peekable(),
                over: overlay.map.range::<Vec<u8>, _>((lo, hi)).peekable(),
                failed: false,
            })
        }
        Some((lo, hi)) => Box::new(FullMergeIter {
            base: base.peekable(),
            over: overlay.map.range::<Vec<u8>, _>((lo, hi)).peekable(),
            runs: RunsCursor::new(&overlay.sorted_runs, lower, upper, false),
            deletes: &overlay.range_deletes,
            failed: false,
        }),
    };
    Ok(it)
}

pub fn merge_scan_rev<'a>(
    base: KvIter<'a>,
    overlay: &'a Overlay,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
) -> Result<KvIter<'a>> {
    let it: KvIter<'a> = match owned_bounds(lower, upper) {
        None => Box::new(std::iter::empty::<Result<(Vec<u8>, Vec<u8>)>>()),
        Some((lo, hi)) if overlay.range_deletes.is_empty() && overlay.sorted_runs.is_empty() => {
            Box::new(MergeRevIter {
                base: base.peekable(),
                over: overlay.map.range::<Vec<u8>, _>((lo, hi)).rev().peekable(),
                failed: false,
            })
        }
        Some((lo, hi)) => Box::new(FullMergeRevIter {
            base: base.peekable(),
            over: overlay.map.range::<Vec<u8>, _>((lo, hi)).rev().peekable(),
            runs: RunsCursor::new(&overlay.sorted_runs, lower, upper, true),
            deletes: &overlay.range_deletes,
            failed: false,
        }),
    };
    Ok(it)
}

type OverlayRangeItem<'a> = (&'a [u8], Option<&'a [u8]>);
type OverlayRangeIter<'a> = Box<dyn Iterator<Item = OverlayRangeItem<'a>> + 'a>;
pub type CommittedParts = (BTreeMap<Vec<u8>, Option<Vec<u8>>>, Vec<(Vec<u8>, Vec<u8>)>, Vec<SortedRun>);

#[path = "overlay_merge.rs"]
mod overlay_merge;
use overlay_merge::{owned_bounds, FullMergeIter, FullMergeRevIter, MergeIter, MergeRevIter, RunsCursor};

#[cfg(test)]
#[path = "overlay_tests.rs"]
mod tests;
