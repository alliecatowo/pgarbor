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
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::collections::btree_map;
use std::iter::Peekable;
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
    pub fn committed_parts(
        &self,
    ) -> (BTreeMap<Vec<u8>, Option<Vec<u8>>>, Vec<(Vec<u8>, Vec<u8>)>, Vec<SortedRun>) {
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
    pub(crate) fn take_committed_parts(
        &mut self,
    ) -> (BTreeMap<Vec<u8>, Option<Vec<u8>>>, Vec<(Vec<u8>, Vec<u8>)>, Vec<SortedRun>) {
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
                if let Some((_, prev_runs_len)) = self.run_undo.pop() {
                    if prev_runs_len < self.sorted_runs.len() {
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
    ) -> Result<Box<dyn Iterator<Item = (&'a [u8], Option<&'a [u8]>)> + 'a>> {
        let it: Box<dyn Iterator<Item = (&'a [u8], Option<&'a [u8]>)> + 'a> = match owned_bounds(lower, upper) {
            None => Box::new(std::iter::empty::<(&'a [u8], Option<&'a [u8]>)>()),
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

/// Cursor merging one or more overlapping [`SortedRun`] slices in forward or reverse order.
/// When equal keys appear in multiple runs, the run with the highest index (most recent) wins.
struct RunsCursor<'a> {
    active: Vec<(usize, &'a SortedRun, usize, usize)>,
    rev: bool,
}

impl<'a> RunsCursor<'a> {
    fn new(runs: &'a [SortedRun], lower: Bound<&[u8]>, upper: Bound<&[u8]>, rev: bool) -> Self {
        let mut active = Vec::new();
        for (idx, run) in runs.iter().enumerate() {
            let r = run.slice_bounds(lower, upper);
            if !r.is_empty() {
                active.push((idx, run, r.start, r.end));
            }
        }
        Self { active, rev }
    }

    fn peek_key(&self) -> Option<&'a [u8]> {
        let mut best: Option<&'a [u8]> = None;
        for &(_, run, pos, end) in &self.active {
            if pos >= end {
                continue;
            }
            let k = if self.rev { run.key_at(end - 1) } else { run.key_at(pos) };
            let take = match best {
                None => true,
                Some(b) if self.rev => k > b,
                Some(b) => k < b,
            };
            if take {
                best = Some(k);
            }
        }
        best
    }

    fn take_eq(&mut self, key: &[u8]) -> Option<&'a [u8]> {
        let mut winner: Option<(usize, &'a [u8])> = None;
        for &mut (idx, run, ref mut pos, ref mut end) in &mut self.active {
            if *pos >= *end {
                continue;
            }
            let cur_i = if self.rev { *end - 1 } else { *pos };
            if run.key_at(cur_i) == key {
                let v = run.val_at(cur_i);
                if winner.is_none_or(|(wi, _)| idx >= wi) {
                    winner = Some((idx, v));
                }
                if self.rev {
                    *end -= 1;
                } else {
                    *pos += 1;
                }
            }
        }
        self.active.retain(|(_, _, pos, end)| pos < end);
        winner.map(|(_, v)| v)
    }
}

struct FullMergeIter<'a> {
    base: Peekable<KvIter<'a>>,
    over: Peekable<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>,
    runs: RunsCursor<'a>,
    deletes: &'a [(Vec<u8>, Vec<u8>)],
    failed: bool,
}

impl<'a> Iterator for FullMergeIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            while let Some(Ok((bk, _))) = self.base.peek() {
                if is_in_deleted_ranges(self.deletes, bk) {
                    let _ = self.base.next();
                } else {
                    break;
                }
            }
            if matches!(self.base.peek(), Some(Err(_))) {
                self.failed = true;
                return self.base.next();
            }
            let base_key = self.base.peek().and_then(|r| r.as_ref().ok()).map(|(k, _)| k.as_slice());
            let run_key = self.runs.peek_key();
            let over_key = self.over.peek().map(|(k, _)| k.as_slice());
            let key = [base_key, run_key, over_key].into_iter().flatten().min()?.to_vec();
            let base_item = match base_key {
                Some(k) if k == key => self.base.next(),
                _ => None,
            };
            let run_val = self.runs.take_eq(&key);
            let over_item = self.over.next_if(|(k, _)| **k == key);
            if let Some((_, entry)) = over_item {
                if let Some(v) = entry {
                    return Some(Ok((key, v.clone())));
                }
                continue;
            }
            if let Some(v) = run_val {
                return Some(Ok((key, v.to_vec())));
            }
            if let Some(item) = base_item {
                return Some(item);
            }
        }
    }
}

struct FullMergeRevIter<'a> {
    base: Peekable<KvIter<'a>>,
    over: Peekable<std::iter::Rev<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>>,
    runs: RunsCursor<'a>,
    deletes: &'a [(Vec<u8>, Vec<u8>)],
    failed: bool,
}

impl<'a> Iterator for FullMergeRevIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            while let Some(Ok((bk, _))) = self.base.peek() {
                if is_in_deleted_ranges(self.deletes, bk) {
                    let _ = self.base.next();
                } else {
                    break;
                }
            }
            if matches!(self.base.peek(), Some(Err(_))) {
                self.failed = true;
                return self.base.next();
            }
            let base_key = self.base.peek().and_then(|r| r.as_ref().ok()).map(|(k, _)| k.as_slice());
            let run_key = self.runs.peek_key();
            let over_key = self.over.peek().map(|(k, _)| k.as_slice());
            let key = [base_key, run_key, over_key].into_iter().flatten().max()?.to_vec();
            let base_item = match base_key {
                Some(k) if k == key => self.base.next(),
                _ => None,
            };
            let run_val = self.runs.take_eq(&key);
            let over_item = self.over.next_if(|(k, _)| **k == key);
            if let Some((_, entry)) = over_item {
                if let Some(v) = entry {
                    return Some(Ok((key, v.clone())));
                }
                continue;
            }
            if let Some(v) = run_val {
                return Some(Ok((key, v.to_vec())));
            }
            if let Some(item) = base_item {
                return Some(item);
            }
        }
    }
}

/// Owned copy of the bounds, or `None` when the range is empty (inverted, or both ends excluded
/// at the same key). Mirrors `WriteBatch::range`, so `BTreeMap::range` is never asked to panic.
fn owned_bounds(lower: Bound<&[u8]>, upper: Bound<&[u8]>) -> Option<(Bound<Vec<u8>>, Bound<Vec<u8>>)> {
    let lower = lower.map(|b| b.to_vec());
    let upper = upper.map(|b| b.to_vec());
    if bounds_are_empty(&lower, &upper) { None } else { Some((lower, upper)) }
}

fn bounds_are_empty(lower: &Bound<Vec<u8>>, upper: &Bound<Vec<u8>>) -> bool {
    match (lower, upper) {
        (Bound::Included(a) | Bound::Excluded(a), Bound::Included(b) | Bound::Excluded(b)) => {
            a > b
                || (a == b
                    && (matches!(lower, Bound::Excluded(_)) || matches!(upper, Bound::Excluded(_))))
        }
        _ => false,
    }
}

/// Two-way ordered merge of the base scan and the overlay range (see `merge_scan`).
struct MergeIter<'a> {
    base: Peekable<KvIter<'a>>,
    over: Peekable<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>,
    failed: bool,
}

/// What the next step of the merge does, decided while the peeked heads are borrowed.
enum MergeStep {
    Done,
    BaseErr,
    Base,
    Over,
    Both,
}

impl<'a> Iterator for MergeIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let step = match (self.base.peek(), self.over.peek()) {
                (None, None) => MergeStep::Done,
                (Some(Err(_)), _) => MergeStep::BaseErr,
                (Some(Ok(_)), None) => MergeStep::Base,
                (None, Some(_)) => MergeStep::Over,
                (Some(Ok((bk, _))), Some((ok, _))) => match bk.as_slice().cmp(ok.as_slice()) {
                    Ordering::Less => MergeStep::Base,
                    Ordering::Greater => MergeStep::Over,
                    Ordering::Equal => MergeStep::Both,
                },
            };
            match step {
                MergeStep::Done => return None,
                MergeStep::BaseErr => {
                    self.failed = true;
                    return self.base.next();
                }
                MergeStep::Base => return self.base.next(),
                MergeStep::Over => {
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone with no base counterpart: nothing to emit
                }
                MergeStep::Both => {
                    // overlay wins over the base entry with the same key
                    let _ = self.base.next();
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone: the key is deleted, skip both
                }
            }
        }
    }
}

/// Two-way descending ordered merge of a reverse base scan and the reverse overlay range (see
/// `merge_scan_rev`).
struct MergeRevIter<'a> {
    base: Peekable<KvIter<'a>>,
    over: Peekable<std::iter::Rev<btree_map::Range<'a, Vec<u8>, Option<Vec<u8>>>>>,
    failed: bool,
}

impl<'a> Iterator for MergeRevIter<'a> {
    type Item = Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.failed {
            return None;
        }
        loop {
            let step = match (self.base.peek(), self.over.peek()) {
                (None, None) => MergeStep::Done,
                (Some(Err(_)), _) => MergeStep::BaseErr,
                (Some(Ok(_)), None) => MergeStep::Base,
                (None, Some(_)) => MergeStep::Over,
                (Some(Ok((bk, _))), Some((ok, _))) => match bk.as_slice().cmp(ok.as_slice()) {
                    Ordering::Greater => MergeStep::Base,
                    Ordering::Less => MergeStep::Over,
                    Ordering::Equal => MergeStep::Both,
                },
            };
            match step {
                MergeStep::Done => return None,
                MergeStep::BaseErr => {
                    self.failed = true;
                    return self.base.next();
                }
                MergeStep::Base => return self.base.next(),
                MergeStep::Over => {
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone with no base counterpart: nothing to emit
                }
                MergeStep::Both => {
                    // overlay wins over the base entry with the same key
                    let _ = self.base.next();
                    if let Some((k, Some(v))) = self.over.next() {
                        return Some(Ok((k.clone(), v.clone())));
                    }
                    // tombstone: the key is deleted, skip both
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(o: &Overlay) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
        o.as_map().iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }

    fn kv(k: &[u8], v: &[u8]) -> (Vec<u8>, Vec<u8>) {
        (k.to_vec(), v.to_vec())
    }

    fn base_of(pairs: &[(&str, &str)]) -> KvIter<'static> {
        let v: Vec<Result<(Vec<u8>, Vec<u8>)>> = pairs
            .iter()
            .map(|(k, v)| Ok((k.as_bytes().to_vec(), v.as_bytes().to_vec())))
            .collect();
        Box::new(v.into_iter())
    }

    fn collect_ok(it: KvIter<'_>) -> Vec<(String, String)> {
        it.map(|r| {
            let (k, v) = r.expect("no base error expected");
            (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap())
        })
        .collect()
    }

    fn s(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn put_delete_get() {
        let mut o = Overlay::new();
        assert_eq!(o.get(b"a"), None);
        o.put(b"a", b"1").unwrap();
        assert_eq!(o.get(b"a"), Some(Some(&b"1"[..])));
        o.delete(b"a").unwrap();
        assert_eq!(o.get(b"a"), Some(None));
        assert_eq!(o.len(), 1);
        assert_eq!(o.bytes(), 1); // tombstone counts its key only
        o.put(b"a", b"xx").unwrap();
        assert_eq!(o.bytes(), 3);
        o.put(b"b", b"zz").unwrap();
        assert_eq!(o.bytes(), 6);
        o.put(b"a", b"y").unwrap();
        assert_eq!(o.bytes(), 5);
        o.delete(b"b").unwrap();
        assert_eq!(o.bytes(), 3);
    }

    #[test]
    fn rollback_restores_absent_tombstone_and_value_across_nested_marks() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        o.put(b"a", b"1").unwrap();
        let m0 = o.mark(); // 1
        o.put(b"a", b"2").unwrap();
        o.delete(b"b").unwrap();
        let m1 = o.mark(); // 3
        o.put(b"b", b"5").unwrap();
        o.put(b"c", b"6").unwrap();
        o.delete(b"a").unwrap();
        let m2 = o.mark(); // 6
        o.put(b"a", b"9").unwrap();
        o.put(b"b", b"7").unwrap();
        assert_eq!(o.mark(), 8);

        o.rollback_to(m2).unwrap();
        assert_eq!(
            snap(&o),
            vec![
                (b"a".to_vec(), None),
                (b"b".to_vec(), Some(b"5".to_vec())),
                (b"c".to_vec(), Some(b"6".to_vec())),
            ]
        );
        assert_eq!(o.mark(), m2);

        o.rollback_to(m1).unwrap();
        assert_eq!(snap(&o), vec![(b"a".to_vec(), Some(b"2".to_vec())), (b"b".to_vec(), None)]);
        assert_eq!(o.bytes(), 2 + 1);

        o.rollback_to(m0).unwrap();
        assert_eq!(snap(&o), vec![(b"a".to_vec(), Some(b"1".to_vec()))]);
        assert_eq!(o.bytes(), 2);

        o.rollback_to(0).unwrap();
        assert!(o.is_empty());
        assert_eq!(o.bytes(), 0);
        assert!(o.is_logging());
    }

    #[test]
    fn rollback_beyond_log_is_internal_error() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        o.put(b"a", b"1").unwrap();
        let err = o.rollback_to(5).unwrap_err();
        assert_eq!(err.sqlstate.code(), "XX000");
        assert_eq!(snap(&o), vec![(b"a".to_vec(), Some(b"1".to_vec()))]);
    }

    #[test]
    fn put_unlogged_survives_rollback() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        let m = o.mark();
        o.put_unlogged(b"seq", b"7").unwrap();
        o.put(b"x", b"1").unwrap();
        assert_eq!(o.mark(), m + 1);
        o.rollback_to(m).unwrap();
        assert_eq!(snap(&o), vec![(b"seq".to_vec(), Some(b"7".to_vec()))]);
    }

    #[test]
    fn set_logging_off_clears_undo() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        o.put(b"a", b"1").unwrap();
        assert_eq!(o.mark(), 1);
        o.set_logging(false).unwrap();
        assert!(!o.is_logging());
        assert_eq!(o.mark(), 0);
        o.put(b"b", b"2").unwrap();
        assert_eq!(o.mark(), 0);
        assert_eq!(o.len(), 2);
    }

    #[test]
    fn range_bounds_and_inverted_guard() {
        let mut o = Overlay::new();
        o.put(b"a", b"1").unwrap();
        o.delete(b"b").unwrap();
        o.put(b"c", b"3").unwrap();
        o.put(b"e", b"5").unwrap();
        let got: Vec<(Vec<u8>, Option<Vec<u8>>)> = o
            .range(Bound::Included(b"b"), Bound::Excluded(b"e"))
            .unwrap()
            .map(|(k, v)| (k.to_vec(), v.map(|x| x.to_vec())))
            .collect();
        assert_eq!(got, vec![(b"b".to_vec(), None), (b"c".to_vec(), Some(b"3".to_vec()))]);
        assert_eq!(o.range(Bound::Unbounded, Bound::Unbounded).unwrap().count(), 4);
        assert_eq!(o.range(Bound::Included(b"z"), Bound::Included(b"a")).unwrap().count(), 0);
        assert_eq!(o.range(Bound::Excluded(b"c"), Bound::Excluded(b"c")).unwrap().count(), 0);
        assert_eq!(o.range(Bound::Included(b"c"), Bound::Excluded(b"c")).unwrap().count(), 0);
        assert_eq!(o.range(Bound::Included(b"c"), Bound::Included(b"c")).unwrap().count(), 1);
    }

    #[test]
    fn to_batch_copies_entries() {
        let mut o = Overlay::new();
        o.put(b"a", b"1").unwrap();
        o.delete(b"b").unwrap();
        let b = o.to_batch().unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b.get(b"a"), Some(Some(&b"1"[..])));
        assert_eq!(b.get(b"b"), Some(None));
    }

    #[test]
    fn merge_unbounded_overlay_precedence_and_tombstones() {
        let mut o = Overlay::new();
        o.put(b"bb", b"x").unwrap();
        o.delete(b"b").unwrap();
        o.put(b"d", b"4").unwrap();
        let got = collect_ok(
            merge_scan(base_of(&[("a", "1"), ("b", "2"), ("c", "3")]), &o, Bound::Unbounded, Bound::Unbounded)
                .unwrap(),
        );
        assert_eq!(got, s(&[("a", "1"), ("bb", "x"), ("c", "3"), ("d", "4")]));
    }

    #[test]
    fn merge_overlay_value_overrides_base_same_key() {
        let mut o = Overlay::new();
        o.put(b"b", b"new").unwrap();
        let got = collect_ok(
            merge_scan(base_of(&[("a", "1"), ("b", "2")]), &o, Bound::Unbounded, Bound::Unbounded).unwrap(),
        );
        assert_eq!(got, s(&[("a", "1"), ("b", "new")]));
    }

    #[test]
    fn merge_bounded_range() {
        let mut o = Overlay::new();
        o.put(b"bb", b"x").unwrap();
        o.delete(b"b").unwrap();
        o.put(b"c", b"9").unwrap();
        o.put(b"d", b"4").unwrap();
        // base was opened with the same bounds [b, c)
        let got = collect_ok(
            merge_scan(base_of(&[("b", "2")]), &o, Bound::Included(b"b"), Bound::Excluded(b"c")).unwrap(),
        );
        assert_eq!(got, s(&[("bb", "x")]));

        let mut o2 = Overlay::new();
        o2.put(b"c", b"9").unwrap();
        let got = collect_ok(
            merge_scan(base_of(&[("c", "3")]), &o2, Bound::Excluded(b"b"), Bound::Included(b"c")).unwrap(),
        );
        assert_eq!(got, s(&[("c", "9")]));
    }

    #[test]
    fn merge_inverted_range_is_empty() {
        let mut o = Overlay::new();
        o.put(b"a", b"1").unwrap();
        let got = collect_ok(merge_scan(base_of(&[]), &o, Bound::Included(b"z"), Bound::Included(b"a")).unwrap());
        assert!(got.is_empty());
        let got = collect_ok(merge_scan(base_of(&[]), &o, Bound::Excluded(b"a"), Bound::Excluded(b"a")).unwrap());
        assert!(got.is_empty());
    }

    #[test]
    fn merge_base_error_propagates_once_then_fuses() {
        let mut o = Overlay::new();
        o.put(b"b", b"x").unwrap();
        let base: KvIter<'static> = Box::new(
            vec![Ok(kv(b"a", b"1")), Err(PgError::internal("boom")), Ok(kv(b"c", b"3"))].into_iter(),
        );
        let mut it = merge_scan(base, &o, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert_eq!(it.next().unwrap().unwrap(), kv(b"a", b"1"));
        let err = it.next().unwrap().unwrap_err();
        assert_eq!(err.message, "boom");
        assert!(it.next().is_none());
        assert!(it.next().is_none());
    }

    #[test]
    fn unlogged_writes_are_visible_through_open_views() {
        let mut o = Overlay::new();
        o.put_unlogged(b"seq", b"1").unwrap();
        let view = o.open_view();
        o.put_unlogged(b"seq", b"2").unwrap();
        assert_eq!(o.view_get(&view, b"seq"), Some(Some(b"2".to_vec())));
    }

    #[test]
    fn views_know_which_keys_were_written_and_not_rolled_back() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        o.put(b"old", b"1").unwrap();
        let view = o.open_view();
        assert!(!view.written(b"old"));
        let mark = o.mark();
        o.put(b"old", b"1").unwrap();
        o.delete(b"gone").unwrap();
        assert!(view.written(b"old") && view.written(b"gone"));
        o.rollback_to(mark).unwrap();
        assert!(!view.written(b"old") && !view.written(b"gone"));
        o.put(b"old", b"2").unwrap();
        let mark = o.mark();
        o.put(b"old", b"3").unwrap();
        o.rollback_to(mark).unwrap();
        assert!(view.written(b"old"));
    }

    #[test]
    fn views_keep_their_contents_across_rollback_and_clear() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        o.put(b"kept", b"1").unwrap();
        let mark = o.mark();
        o.put(b"kept", b"2").unwrap();
        o.put(b"new", b"3").unwrap();
        let view = o.open_view();
        o.rollback_to(mark).unwrap();
        assert_eq!(o.view_get(&view, b"kept"), Some(Some(b"2".to_vec())));
        assert_eq!(o.view_get(&view, b"new"), Some(Some(b"3".to_vec())));
        o.clear();
        assert_eq!(o.view_get(&view, b"kept"), Some(Some(b"2".to_vec())));
    }

    #[test]
    fn merge_rev_matches_reversed_forward_merge_across_bounds_and_overlays() {
        let base_pairs = [("a", "1"), ("b", "2"), ("c", "3"), ("e", "5"), ("g", "7")];
        let mut o = Overlay::new();
        o.put(b"bb", b"x").unwrap();
        o.delete(b"b").unwrap();
        o.put(b"c", b"new").unwrap();
        o.delete(b"d").unwrap(); // tombstone for key absent in base
        o.put(b"g", b"latest").unwrap();
        o.put(b"h", b"8").unwrap();
        o.delete(b"a").unwrap();

        let probes: [&[u8]; 10] = [b"", b"a", b"b", b"bb", b"c", b"d", b"e", b"g", b"h", b"z"];
        let mut bounds: Vec<Bound<&[u8]>> = vec![Bound::Unbounded];
        for p in probes {
            bounds.push(Bound::Included(p));
            bounds.push(Bound::Excluded(p));
        }
        let in_bounds = |k: &[u8], lo: Bound<&[u8]>, hi: Bound<&[u8]>| {
            let ok_lo = match lo {
                Bound::Unbounded => true,
                Bound::Included(l) => k >= l,
                Bound::Excluded(l) => k > l,
            };
            let ok_hi = match hi {
                Bound::Unbounded => true,
                Bound::Included(h) => k <= h,
                Bound::Excluded(h) => k < h,
            };
            ok_lo && ok_hi
        };
        for lo in &bounds {
            for hi in &bounds {
                let fwd_base: Vec<Result<(Vec<u8>, Vec<u8>)>> = base_pairs
                    .iter()
                    .filter(|(k, _)| in_bounds(k.as_bytes(), *lo, *hi))
                    .map(|(k, v)| Ok(kv(k.as_bytes(), v.as_bytes())))
                    .collect();
                let mut rev_base = fwd_base.clone();
                rev_base.reverse();
                let mut expected = collect_ok(merge_scan(Box::new(fwd_base.into_iter()), &o, *lo, *hi).unwrap());
                expected.reverse();
                let got = collect_ok(merge_scan_rev(Box::new(rev_base.into_iter()), &o, *lo, *hi).unwrap());
                assert_eq!(got, expected, "lo={lo:?} hi={hi:?}");
            }
        }
    }

    #[test]
    fn merge_rev_base_error_propagates_once_then_fuses() {
        let mut o = Overlay::new();
        o.put(b"b", b"x").unwrap();
        let base: KvIter<'static> = Box::new(
            vec![Ok(kv(b"c", b"3")), Err(PgError::internal("boom")), Ok(kv(b"a", b"1"))].into_iter(),
        );
        let mut it = merge_scan_rev(base, &o, Bound::Unbounded, Bound::Unbounded).unwrap();
        assert_eq!(it.next().unwrap().unwrap(), kv(b"c", b"3"));
        let err = it.next().unwrap().unwrap_err();
        assert_eq!(err.message, "boom");
        assert!(it.next().is_none());
        assert!(it.next().is_none());
    }

    #[test]
    fn range_deletes_and_sorted_runs_in_get_scans_and_views() {
        let mut o = Overlay::new();
        assert!(o.is_empty());
        o.delete_range(b"b", b"e").unwrap();
        assert!(!o.is_empty());
        assert_eq!(o.get(b"a"), None);
        assert_eq!(o.get(b"b"), Some(None));
        assert_eq!(o.get(b"d"), Some(None));
        assert_eq!(o.get(b"e"), None);

        // Fresh sorted run written after range_delete overrides deleted range.
        o.put_sorted_fresh(vec![
            (b"c".to_vec(), b"run-c".to_vec()),
            (b"d".to_vec(), b"run-d".to_vec()),
        ])
        .unwrap();
        assert_eq!(o.get(b"c"), Some(Some(&b"run-c"[..])));
        assert_eq!(o.get(b"b"), Some(None));

        let view = o.open_view();
        // Post-view point override updates map, while view preserves run-c and range-delete on b.
        o.put(b"c", b"new-c").unwrap();
        o.put(b"b", b"new-b").unwrap();
        assert_eq!(o.get(b"c"), Some(Some(&b"new-c"[..])));
        assert_eq!(o.view_get(&view, b"c"), Some(Some(b"run-c".to_vec())));
        assert_eq!(o.view_get(&view, b"b"), Some(None));

        let base = [("a", "1"), ("b", "2"), ("c", "3"), ("d", "4"), ("e", "5")];
        let view_items = o.view_scan(&view, base_of(&base), Bound::Unbounded, Bound::Unbounded, 100).unwrap();
        let view_str: Vec<(String, String)> = view_items
            .into_iter()
            .map(|(k, v)| (String::from_utf8(k).unwrap(), String::from_utf8(v).unwrap()))
            .collect();
        assert_eq!(view_str, s(&[("a", "1"), ("c", "run-c"), ("d", "run-d"), ("e", "5")]));
        drop(view);

        let fwd = collect_ok(merge_scan(base_of(&base), &o, Bound::Unbounded, Bound::Unbounded).unwrap());
        assert_eq!(fwd, s(&[("a", "1"), ("b", "new-b"), ("c", "new-c"), ("d", "run-d"), ("e", "5")]));
        let mut rev = collect_ok(merge_scan_rev(base_of(&[("e", "5"), ("d", "4"), ("c", "3"), ("b", "2"), ("a", "1")]), &o, Bound::Unbounded, Bound::Unbounded).unwrap());
        rev.reverse();
        assert_eq!(rev, fwd);

        // Second range_delete clears overlapping map + sorted_runs entries.
        o.delete_range(b"b", b"d").unwrap();
        assert_eq!(o.get(b"b"), Some(None));
        assert_eq!(o.get(b"c"), Some(None));
        assert_eq!(o.get(b"d"), Some(Some(&b"run-d"[..])));

        let batch = o.to_batch().unwrap();
        assert!(!batch.is_empty());
        assert_eq!(batch.range_deletes().len(), 1);
        assert_eq!(batch.sorted_runs().len(), 1);
    }

    #[test]
    fn logged_sorted_runs_rollback_in_o1_and_preserve_views() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        o.put(b"meta", b"1").unwrap();
        let m0 = o.mark();
        o.put_sorted_fresh(vec![
            (b"r1".to_vec(), b"v1".to_vec()),
            (b"r2".to_vec(), b"v2".to_vec()),
            (b"r3".to_vec(), b"v3".to_vec()),
        ])
        .unwrap();
        assert_eq!(o.mark(), m0 + 1, "sorted run pushes one sentinel undo record");
        assert!(o.as_map().len() == 1, "sorted run must stay out of BTreeMap");
        assert_eq!(o.sorted_runs().len(), 1);
        assert_eq!(o.get(b"r2"), Some(Some(&b"v2"[..])));

        let m1 = o.mark();
        // Point override on top of a logged sorted run, then rollback to m1 restores run value.
        o.put(b"r2", b"override").unwrap();
        assert_eq!(o.get(b"r2"), Some(Some(&b"override"[..])));
        o.rollback_to(m1).unwrap();
        assert_eq!(o.get(b"r2"), Some(Some(&b"v2"[..])));
        assert_eq!(o.sorted_runs().len(), 1);

        // ReadView opened after the run still sees its rows after rollback past m0.
        let view = o.open_view();
        o.rollback_to(m0).unwrap();
        assert!(o.sorted_runs().is_empty());
        assert_eq!(o.get(b"r1"), None);
        assert_eq!(o.get(b"meta"), Some(Some(&b"1"[..])));
        assert_eq!(o.view_get(&view, b"r1"), Some(Some(b"v1".to_vec())));
        assert_eq!(o.view_get(&view, b"r3"), Some(Some(b"v3".to_vec())));
        drop(view);

        // Fixed and packed runs also undo cleanly without expanding into map.
        let m2 = o.mark();
        o.put_sorted_fixed(2, 1, b"k1ak2bk3c".to_vec()).unwrap();
        o.put_sorted_packed(vec![0, 2, 4], vec![0, 1, 2], b"x1x2".to_vec(), b"yz".to_vec()).unwrap();
        assert_eq!(o.sorted_runs().len(), 2);
        assert_eq!(o.mark(), m2 + 2);
        let bytes_before = o.bytes();
        assert!(bytes_before > 5);
        o.rollback_to(m2).unwrap();
        assert!(o.sorted_runs().is_empty());
        assert_eq!(o.bytes(), 5);
    }

    #[test]
    fn take_committed_parts_moves_and_strips_private_keys() {
        let mut o = Overlay::new();
        o.put(b"pub", b"1").unwrap();
        o.put_private(b"priv", b"secret").unwrap();
        o.put_sorted_fixed(1, 1, b"a1b2".to_vec()).unwrap();
        let (map, rd, runs) = o.take_committed_parts();
        assert_eq!(map.get(&b"pub"[..]), Some(&Some(b"1".to_vec())));
        assert!(!map.contains_key(&b"priv"[..]));
        assert!(rd.is_empty());
        assert_eq!(runs.len(), 1);
        assert!(o.is_empty());
        assert_eq!(o.bytes(), 0);
    }

    #[test]
    fn normal_put_clears_private_marker_and_clear_preserves_sorted_runs_for_views() {
        let mut o = Overlay::new();
        o.set_logging(true).unwrap();
        let m0 = o.mark();
        o.put_private(b"k", b"priv").unwrap();
        assert!(o.is_private(b"k"));
        o.rollback_to(m0).unwrap();
        o.put(b"k", b"pub").unwrap();
        assert!(!o.is_private(b"k"));
        assert_eq!(o.committed_entries().get(&b"k"[..]), Some(&Some(b"pub".to_vec())));

        let mut o2 = Overlay::new();
        o2.put_sorted_fresh(vec![(b"r1".to_vec(), b"v1".to_vec())]).unwrap();
        let v = o2.open_view();
        o2.forget_all();
        assert!(o2.sorted_runs().is_empty());
        assert_eq!(o2.view_get(&v, b"r1"), Some(Some(b"v1".to_vec())));

        let mut o3 = Overlay::new();
        o3.put_sorted_fresh(vec![(b"r2".to_vec(), b"v2".to_vec())]).unwrap();
        let v3 = o3.open_view();
        o3.clear();
        assert!(o3.sorted_runs().is_empty());
        assert_eq!(o3.view_get(&v3, b"r2"), Some(Some(b"v2".to_vec())));
    }
}
