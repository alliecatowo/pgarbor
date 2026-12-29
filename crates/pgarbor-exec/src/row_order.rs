//! The physical order of a table's rows (amendment `exec-row-order`).
//!
//! PostgreSQL returns the rows of a sequential scan by position: an UPDATE writes the new version after the
//! others, or into space VACUUM freed, and that is where the next scan finds it. PGArbor's tree is ordered by
//! row id, which an UPDATE keeps. Most rows are in place all the same: INSERT hands out row ids and slots
//! together, so both grow alike. The others are marked in their header ([`RowHeader::moved`]) and have a record
//! `slot -> row id` in key space 3 (`pgarbor_common::rowver::position_key`), written and removed in the
//! transaction that writes and ends the version. A scan in physical order then merges two streams, both in
//! slot order: the rows of the tree that are in place, and [`MovedRows`].
//!
//! A scan must not read ahead to the next row in place to learn that the next moved row comes first: after
//! an UPDATE of every row there is none, and finding that out reads the whole table. So a version that is
//! deleted or replaced leaves a record of its slot (`rowver::vacated_key`). Where every slot before a moved
//! row is that of a moved row, was left, or is free, no row in place can come first. VACUUM turns the
//! records into its list of free slots. A slot that none of these cover (a rolled back insert, a file of
//! an older PGArbor) only makes the scan read on to the next row in place.
//!
//! Rows an older PGArbor updated have a slot but no mark. They stay where their row id is until they are
//! written again.
use std::collections::{BTreeMap, VecDeque};
use std::ops::{Bound, Range};

use pgarbor_common::page::{block_of, offset_of, slot_at, CAPACITY, LINE_POINTER, ROWS_PER_BLOCK};
use pgarbor_common::rowver::{encode_page_room, page_room_key, PageRoom};
use pgarbor_common::rowver::{
    decode_free_slots, encode_free_slots, position_key, position_value, positions_key, split_position, split_vacated, vacated_by, vacated_end,
    vacated_key, vacated_value,
};
use pgarbor_common::{Oid, Result, RowHeader};
use pgarbor_core::locks::LockMode;
use pgarbor_core::txn::TxnSnapshot;
use pgarbor_core::WaitPolicy;

use crate::context::ExecContext;
use crate::rowstore::{row_key, SCAN_BATCH};
use crate::runtime::Executor;
use crate::txn::kv_scan_vec;

/// Most records of left slots read at once.
const VACATED_BATCH: usize = 16 * SCAN_BATCH;

/// Row ids this close to each other are read with one range scan.
const NEAR: u64 = 4;

/// A stored row as read from the tree.
#[derive(Debug)]
pub(crate) struct StoredRow {
    pub rowid: u64,
    pub version: RowHeader,
    value: Vec<u8>,
    /// Where the tuple starts in `value`.
    tuple: usize,
}

impl StoredRow {
    pub(crate) fn new(rowid: u64, value: Vec<u8>) -> Result<StoredRow> {
        let (version, tuple) = RowHeader::split(rowid, &value)?;
        let tuple = value.len() - tuple.len();
        Ok(StoredRow { rowid, version, value, tuple })
    }

    /// What the row remembers of its long values.
    pub(crate) fn long_values(&self) -> Result<Vec<pgarbor_common::rowver::LongValue>> {
        RowHeader::long_values(&self.value)
    }

    pub(crate) fn tuple(&self) -> &[u8] {
        self.value.get(self.tuple..).unwrap_or_default()
    }
}

/// Read a key range as a query's scan does (`query`: through the statement's read view), or with the
/// latest writes.
pub(crate) fn read_range(
    ex: &Executor,
    query: bool,
    lower: Bound<&[u8]>,
    upper: Bound<&[u8]>,
    limit: usize,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    match ex.cx.stmt.view.as_ref().filter(|_| query) {
        Some(view) => ex.cx.txn.view_scan_vec(view, lower, upper, limit),
        None => kv_scan_vec(&*ex.cx.txn, lower, upper, limit),
    }
}

/// The rows of one table that are out of place, by slot.
#[derive(Debug, Default)]
pub(crate) struct MovedRows {
    /// No row in place that the scan has yet to return has a slot below this.
    below: u64,
    /// The list of free slots, once read.
    free: Option<Vec<Range<u64>>>,
    /// Slots that were left, from `below` on.
    vacated: VecDeque<Range<u64>>,
    /// How many of them to read next: more while they follow one another, so that a long run takes few reads.
    reach: usize,
    /// Key of the last record read.
    last: Option<Vec<u8>>,
    buf: VecDeque<StoredRow>,
    exhausted: bool,
}

impl MovedRows {
    pub(crate) fn peek(&mut self, ex: &Executor, relid: Oid, query: bool) -> Result<Option<&StoredRow>> {
        while self.buf.is_empty() && !self.exhausted {
            self.refill(ex, relid, query)?;
        }
        Ok(self.buf.front())
    }

    pub(crate) fn pop(&mut self) -> Option<StoredRow> {
        let row = self.buf.pop_front()?;
        self.passed(row.version.slot);
        Some(row)
    }

    /// The scan has returned the row at `slot`.
    pub(crate) fn passed(&mut self, slot: u64) {
        self.below = self.below.max(slot.saturating_add(1));
    }

    /// Whether the records alone tell that no row in place has a slot below `to`.
    pub(crate) fn none_in_place_below(&mut self, ex: &Executor, relid: Oid, query: bool, to: u64) -> Result<bool> {
        if self.free.is_none() {
            let key = positions_key(relid);
            let stored = read_range(ex, query, Bound::Included(&key), Bound::Included(&key), 1)?;
            self.free = Some(stored.first().map_or(Ok(Vec::new()), |(_, runs)| decode_free_slots(runs))?);
        }
        // Slots are numbered from 1.
        self.below = self.below.max(1);
        while self.below < to {
            let free = self.free.as_deref().unwrap_or_default();
            if let Some(run) = free.get(free.partition_point(|run| run.end <= self.below)).filter(|run| run.start <= self.below) {
                self.below = run.end;
                continue;
            }
            while self.vacated.front().is_some_and(|run| run.end <= self.below) {
                self.vacated.pop_front();
            }
            if self.vacated.is_empty() {
                ex.check_interrupts()?;
                let (from, end) = (vacated_key(relid, self.below), vacated_key(relid, u64::MAX));
                self.reach = (self.reach * 4).clamp(16, VACATED_BATCH);
                for (key, value) in read_range(ex, query, Bound::Included(&from), Bound::Included(&end), self.reach)? {
                    let slot = split_vacated(&key)?;
                    self.vacated.push_back(slot..vacated_end(slot, &value));
                }
            }
            match self.vacated.front().filter(|run| run.contains(&self.below)) {
                Some(run) => self.below = run.end,
                None => {
                    self.reach = 0;
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn refill(&mut self, ex: &Executor, relid: Oid, query: bool) -> Result<()> {
        ex.check_interrupts()?;
        let (start, end) = (position_key(relid, 0), position_key(relid, u64::MAX));
        // The key of the table alone holds its free slots.
        let lower = Bound::Excluded(self.last.as_deref().unwrap_or(&start));
        let batch = read_range(ex, query, lower, Bound::Included(&end), SCAN_BATCH)?;
        self.exhausted = batch.len() < SCAN_BATCH;
        let places = batch.iter().map(|(k, v)| split_position(k, v)).collect::<Result<Vec<_>>>()?;
        if let Some((key, _)) = batch.into_iter().last() {
            self.last = Some(key);
        }
        let mut rest = places.as_slice();
        while !rest.is_empty() {
            let (run, after) = rest.split_at(run_length(rest));
            rest = after;
            self.read_run(ex, relid, query, run)?;
        }
        Ok(())
    }

    /// Read the rows of `run`, whose row ids ascend in small steps: an UPDATE of many rows writes them in
    /// the order it read them.
    fn read_run(&mut self, ex: &Executor, relid: Oid, query: bool, run: &[(u64, u64)]) -> Result<()> {
        let (Some(&(_, first)), Some(&(_, last))) = (run.first(), run.last()) else { return Ok(()) };
        let (from, to) = (row_key(relid, first), row_key(relid, last));
        let limit = usize::try_from(last - first).unwrap_or(usize::MAX).saturating_add(1);
        let mut rows = read_range(ex, query, Bound::Included(&from), Bound::Included(&to), limit)?.into_iter().peekable();
        for &(slot, rowid) in run {
            let key = row_key(relid, rowid);
            while rows.next_if(|(k, _)| k[..] < key[..]).is_some() {}
            let Some((_, value)) = rows.next_if(|(k, _)| k[..] == key[..]) else { continue };
            let row = StoredRow::new(rowid, value)?;
            // A record the row has left behind places nothing.
            if row.version.moved && row.version.slot == slot {
                self.buf.push_back(row);
            }
        }
        Ok(())
    }
}

/// How many of the first `(slot, row id)` pairs one range scan reads.
fn run_length(places: &[(u64, u64)]) -> usize {
    let near = |pair: &[(u64, u64)]| matches!(pair, [(_, a), (_, b)] if ids_near(*a, *b));
    1 + places.windows(2).take_while(|pair| near(pair)).count()
}

/// Whether few rows lie between row ids `a` and `b`, which ascend. Row ids number heap pages of
/// [`ROWS_PER_BLOCK`] each, of which a page fills only the first ones: the step to the start of the next page
/// is long in numbers, and at most the rest of one page lies in it.
fn ids_near(a: u64, b: u64) -> bool {
    a < b && (b - a <= NEAR || (a > 0 && block_of(b) == block_of(a) + 1 && u64::from(offset_of(b)) <= NEAR))
}

/// Whether a row of the table is out of place for the running query.
pub(crate) fn has_moved_rows(ex: &Executor, relid: Oid) -> Result<bool> {
    let (start, end) = (position_key(relid, 0), position_key(relid, u64::MAX));
    Ok(!read_range(ex, true, Bound::Excluded(&start), Bound::Included(&end), 1)?.is_empty())
}

/// Record the place of a version just stored. The caller holds the row, and nobody else has its slot.
pub(crate) fn place(cx: &mut ExecContext, relid: Oid, rowid: u64, version: &RowHeader) -> Result<()> {
    if !version.moved {
        return Ok(());
    }
    cx.txn.put_fresh(&position_key(relid, version.slot), &position_value(rowid))
}

/// The version was deleted or replaced: its place is empty.
pub(crate) fn leave(cx: &mut ExecContext, relid: Oid, version: &RowHeader) -> Result<()> {
    if version.moved {
        cx.txn.delete_fresh(&position_key(relid, version.slot))?;
    }
    // The id of the whole transaction, as in the record of the row (`heap_space`): VACUUM keeps the place of
    // the version while some snapshot does not see that transaction. A heap-only update also needs its root
    // line pointer kept until every snapshot that can still see this version has ended.
    let xid = cx.txn.request_xid();
    let value = vacated_value(xid);
    cx.txn.put_fresh(&vacated_key(relid, version.slot), &value)?;
    if version.root != version.slot {
        cx.txn.put_fresh(&vacated_key(relid, version.root), &value)?;
    }
    Ok(())
}

/// Forget the places of all rows of `relid`, whose storage is replaced.
pub(crate) fn forget(cx: &mut ExecContext, relid: Oid, latest: bool) -> Result<()> {
    let pos_end = relid
        .checked_add(1)
        .map_or_else(|| Bound::Excluded(b"\0\0\0\x03pos;".to_vec()), |r| Bound::Excluded(positions_key(r)));
    let gap_end = relid
        .checked_add(1)
        .map_or_else(|| Bound::Excluded(b"\0\0\0\x03gap;".to_vec()), |r| Bound::Excluded(vacated_key(r, 0)));
    delete_range(cx, Bound::Included(positions_key(relid)), pos_end, latest)?;
    delete_range(cx, Bound::Included(vacated_key(relid, 0)), gap_end, latest)
}

/// Delete the keys of a range in O(log N) via `RangeDelete` when safe, else in batches.
pub(crate) fn delete_range(cx: &mut ExecContext, mut lower: Bound<Vec<u8>>, upper: Bound<Vec<u8>>, latest: bool) -> Result<()> {
    if latest && cx.txn.can_bulk_write() {
        if let (Bound::Included(start), Bound::Excluded(end)) = (&lower, &upper) {
            return cx.txn.delete_range(start, end);
        }
    }
    loop {
        cx.txn.check_interrupts()?;
        let (from, to) = (lower.as_ref().map(Vec::as_slice), upper.as_ref().map(Vec::as_slice));
        let batch = kv_scan_vec(&*cx.txn, from, to, SCAN_BATCH)?;
        for (key, _) in &batch {
            // As of the latest commit means that nobody else can write to the relation.
            if latest { cx.txn.delete_fresh(key)? } else { cx.txn.delete(key).map(|_| ())? }
        }
        match batch.into_iter().last() {
            Some((key, _)) => lower = Bound::Excluded(key),
            None => return Ok(()),
        }
    }
}

/// Finds the slots of a table that no row uses, for VACUUM: give it every row.
#[derive(Debug)]
pub(crate) struct UsedSlots {
    /// Tuple bytes of the versions on each page.
    bytes: BTreeMap<u64, u32>,
    /// The slots from here on are of versions written since VACUUM started.
    end: u64,
    runs: Vec<Range<u64>>,
    /// The slots that were free before.
    free: Vec<Range<u64>>,
    /// The slots whose version was deleted or replaced and was not removed yet, with the transaction that
    /// did it.
    vacated: Vec<(u64, u64)>,
    /// Versions given to [`UsedSlots::add`], and their bytes.
    seen: (u64, u64),
}

impl UsedSlots {
    /// Start looking: until the returned snapshot is given back (`end_latest_read`), reads see every row
    /// that has a slot below the end and whose transaction has committed. The slots of running transactions
    /// count as used, so nobody is in the way (PG VACUUM records the room of every page whoever else is
    /// active).
    pub(crate) fn begin(cx: &mut ExecContext, relid: Oid) -> Result<Option<(UsedSlots, Option<TxnSnapshot>)>> {
        // Unless the slots of a transaction are not known: then it must not be writing here.
        if cx.txn.has_restored_prepared() {
            if !cx.txn.lock_relation(relid, LockMode::Share, WaitPolicy::SkipLocked)? {
                return Ok(None);
            }
            cx.txn.unlock_relation(relid, LockMode::Share)?;
        }
        let Some((end, free, taken)) = cx.txn.begin_free_slots(relid)? else { return Ok(None) };
        let mut used = UsedSlots { bytes: BTreeMap::new(), end, runs: Vec::new(), free, vacated: Vec::new(), seen: (0, 0) };
        for (run, size) in taken {
            let bytes = used.bytes.entry(block_of(run.start)).or_default();
            *bytes = bytes.saturating_add(size);
            used.runs.push(run);
        }
        let prior = cx.txn.begin_latest_read()?;
        match vacated_slots(cx, relid, end) {
            Ok(vacated) => used.vacated = vacated,
            Err(error) => {
                if let Some(prior) = prior {
                    cx.txn.end_latest_read(prior);
                }
                return Err(error);
            }
        }
        Ok(Some((used, prior)))
    }

    /// A version occupies its own slot and, as the start of a chain of heap-only updates, that of its root
    /// (PG keeps a redirecting line pointer there).
    pub(crate) fn add(&mut self, version: &RowHeader, size: usize) {
        let bytes = self.bytes.entry(block_of(version.slot)).or_default();
        let len = u32::try_from(size.next_multiple_of(8)).unwrap_or(CAPACITY);
        *bytes = bytes.saturating_add(len);
        self.seen = (self.seen.0 + 1, self.seen.1 + u64::from(len));
        for slot in [version.root, version.slot] {
            match self.runs.last_mut() {
                Some(run) if run.end == slot => run.end += 1,
                Some(run) if run.contains(&slot) => {}
                _ => self.runs.push(slot..slot.saturating_add(1)),
            }
        }
    }

    /// The other slots, ascending. `keep_dead`: VACUUM left the line pointers of dead rows because indexes
    /// still refer to them, so only slots that were free before are. A version that a transaction from
    /// `recent_from` on ended may still be seen: its slot stays taken, with the bytes of an average row
    /// (PG `HeapTupleSatisfiesVacuumHorizon` decides row by row).
    pub(crate) fn free(mut self, keep_dead: bool, recent_from: u64) -> Room {
        let unused = gaps(self.runs.clone(), self.end);
        let len = u32::try_from(self.seen.1.checked_div(self.seen.0).unwrap_or(32)).unwrap_or(CAPACITY);
        for &(slot, xid) in &self.vacated {
            let at = unused.partition_point(|run| run.end <= slot);
            if xid >= recent_from && unused.get(at).is_some_and(|run| run.contains(&slot)) {
                let bytes = self.bytes.entry(block_of(slot)).or_default();
                *bytes = bytes.saturating_add(len);
                self.runs.push(slot..slot + 1);
            }
        }
        if keep_dead {
            self.runs.extend(gaps(self.free, self.end));
        }
        let runs = gaps(self.runs, self.end);
        let pages = page_room(&runs, self.end, &self.bytes);
        Room { end: self.end, runs, pages }
    }
}

/// The slots below `end` with a record that a transaction ended their version, and the transaction. Records
/// that name none are of older builds, whose transactions ended before the file was opened.
fn vacated_slots(cx: &ExecContext, relid: Oid, end: u64) -> Result<Vec<(u64, u64)>> {
    let (mut lower, upper) = (Bound::Included(vacated_key(relid, 0)), vacated_key(relid, end));
    let mut slots = Vec::new();
    loop {
        cx.txn.check_interrupts()?;
        let batch = kv_scan_vec(&*cx.txn, lower.as_ref().map(Vec::as_slice), Bound::Excluded(&upper), SCAN_BATCH)?;
        for (key, value) in &batch {
            if let Some(xid) = vacated_by(value) {
                slots.push((split_vacated(key)?, xid));
            }
        }
        match batch.into_iter().last() {
            Some((key, _)) => lower = Bound::Excluded(key),
            None => return Ok(slots),
        }
    }
}

/// What VACUUM found: the empty slots, and the pages with room.
pub(crate) struct Room {
    /// The first slot no version had when VACUUM looked.
    pub(crate) end: u64,
    pub(crate) runs: Vec<Range<u64>>,
    pub(crate) pages: Vec<PageRoom>,
}

/// The pages up to the one of slot `end - 1` that have room, given the empty slots and the bytes in use.
fn page_room(runs: &[Range<u64>], end: u64, bytes: &BTreeMap<u64, u32>) -> Vec<PageRoom> {
    let mut rooms = Vec::new();
    if end <= 1 {
        return rooms;
    }
    let mut at = 0;
    for block in 0..=block_of(end - 1) {
        let (first, limit) = (slot_at(block, 1), slot_at(block + 1, 1).min(end));
        while runs.get(at).is_some_and(|run| run.end <= first) {
            at += 1;
        }
        let mut holes = Vec::new();
        let mut next = limit;
        for run in runs.iter().skip(at).take_while(|run| run.start < limit) {
            let (start, stop) = (run.start.max(first), run.end.min(limit));
            if stop == limit {
                next = start;
            } else {
                holes.push(offset_of(start)..offset_of(stop - 1) + 1);
            }
        }
        // PG truncates the unused line pointers at the end of the array.
        let next = u16::try_from(next - first + 1).unwrap_or(u16::MAX);
        let taken = bytes.get(&block).copied().unwrap_or(0).saturating_add(u32::from(next - 1) * LINE_POINTER);
        let free = CAPACITY.saturating_sub(taken);
        if free >= 32 && u64::from(next) <= ROWS_PER_BLOCK + 1 {
            rooms.push(PageRoom { block, free, next, holes });
        }
    }
    rooms
}

/// The slots from 1 to `end` outside `runs`.
fn gaps(mut runs: Vec<Range<u64>>, end: u64) -> Vec<Range<u64>> {
    runs.sort_unstable_by_key(|r| r.start);
    let mut gaps = Vec::new();
    let mut next = 1;
    for run in runs.into_iter().chain(std::iter::once(end..end)) {
        let start = run.start.min(end);
        if next < start {
            gaps.push(next..start);
        }
        next = next.max(run.end);
    }
    gaps
}

/// VACUUM is done with `relid`: new versions fill these slots first.
pub(crate) fn reuse(cx: &mut ExecContext, relid: Oid, room: &Room) -> Result<()> {
    let free = room.runs.as_slice();
    let key = positions_key(relid);
    if !free.is_empty() {
        cx.txn.put(&key, &encode_free_slots(free))?;
    } else if cx.txn.get(&key)?.is_some() {
        cx.txn.delete(&key)?;
    }
    let pages = page_room_key(relid);
    if !free.is_empty() || !room.pages.is_empty() {
        cx.txn.put(&pages, &encode_page_room(room.end, &room.pages))?;
    } else if cx.txn.get(&pages)?.is_some() {
        cx.txn.delete(&pages)?;
    }
    // The list now says what their records said.
    for run in free {
        delete_range(cx, Bound::Included(vacated_key(relid, run.start)), Bound::Excluded(vacated_key(relid, run.end)), true)?;
    }
    cx.txn.free_slots(relid, room.end, free, &room.pages);
    Ok(())
}

/// Which of the rows, given by row id in their physical order, may stay in place: the most that also
/// ascend by row id (the longest increasing subsequence).
pub(crate) fn in_place(rowids: impl ExactSizeIterator<Item = u64> + Clone) -> Vec<bool> {
    // `ends[n]`: index and row id of the smallest row a sequence of n + 1 rows can end with.
    let mut ends: Vec<(usize, u64)> = Vec::new();
    let mut before: Vec<Option<usize>> = Vec::with_capacity(rowids.len());
    for (i, rowid) in rowids.clone().enumerate() {
        let n = ends.partition_point(|&(_, end)| end < rowid);
        before.push(n.checked_sub(1).and_then(|p| ends.get(p)).map(|e| e.0));
        match ends.get_mut(n) {
            Some(end) => *end = (i, rowid),
            None => ends.push((i, rowid)),
        }
    }
    let mut stays = vec![false; before.len()];
    let mut next = ends.last().map(|e| e.0);
    while let Some(i) = next {
        stays[i] = true;
        next = before[i];
    }
    stays
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_ascending_part_stays_in_place() {
        let stays = |rowids: &[u64]| in_place(rowids.iter().copied());
        assert_eq!(stays(&[]), Vec::<bool>::new());
        assert_eq!(stays(&[1, 2, 5]), [true, true, true]);
        assert_eq!(stays(&[1, 2, 4, 5, 3]), [true, true, true, true, false]);
        assert_eq!(stays(&[9, 1, 2, 3]), [false, true, true, true]);
    }

    #[test]
    fn a_run_goes_on_at_the_start_of_the_next_page() {
        let at = |ids: &[u64]| ids.iter().map(|id| (*id, *id)).collect::<Vec<_>>();
        assert_eq!(run_length(&at(&[96, 97, slot_at(1, 1), slot_at(1, 2)])), 4);
        assert_eq!(run_length(&at(&[97, slot_at(1, 40)])), 1);
        assert_eq!(run_length(&at(&[97, slot_at(2, 1)])), 1);
        assert_eq!(run_length(&at(&[slot_at(1, 1), 97])), 1);
    }

    #[test]
    fn a_redirected_slot_is_not_free() {
        let mut used = UsedSlots { bytes: BTreeMap::new(), end: 14, runs: Vec::new(), free: vec![9..10, 12..13], vacated: Vec::new(), seen: (0, 0) };
        let at = |slot, root| RowHeader { root, ..RowHeader::new(9, 0, slot) };
        // The rows of PostgreSQL 18's answer to the statements of `vacuumed_space_is_filled_first`.
        for version in [at(7, 1), at(10, 10), at(8, 3), at(4, 4), at(5, 5), at(6, 6)] {
            used.add(&version, 32);
        }
        let runs = used.runs.clone();
        assert_eq!(used.free(false, u64::MAX).runs, [2..3, 9..10, 11..14]);
        assert_eq!(UsedSlots { bytes: BTreeMap::new(), end: 14, runs, free: vec![9..10, 12..13], vacated: Vec::new(), seen: (0, 0) }.free(true, u64::MAX).runs, [9..10, 12..13]);
        assert_eq!(gaps(Vec::new(), 1), []);
        // Only the versions ended by transactions that some snapshot does not see keep their slot.
        let used = UsedSlots { bytes: BTreeMap::new(), end: 6, runs: vec![1..2], free: vec![5..6], vacated: vec![(2, 7), (3, 8), (4, 9), (5, 9)], seen: (1, 32) };
        assert_eq!(used.free(false, 8).runs, [2..3]);
        // A version written since VACUUM started.
        assert_eq!(gaps(vec![5..6], 3), [1..3]);
    }

    #[test]
    fn runs_end_where_row_ids_jump_or_descend() {
        let run = |rowids: &[u64]| run_length(&rowids.iter().map(|r| (0, *r)).collect::<Vec<_>>());
        assert_eq!(run(&[7]), 1);
        assert_eq!(run(&[1, 2, 4, 8, 20]), 4);
        assert_eq!(run(&[3, 2, 1]), 1);
        assert_eq!(run(&[3, 3]), 1);
    }

    #[test]
    fn older_version_slots_are_reclaimed_while_newer_and_root_stay_reserved() {
        // Row A: slot 2 ended by xid 7 (< 10), slot 3 (root of live heap-only version at slot 4) ended by xid 11 (>= 10).
        // Row B: slot 5 live (root 5).
        // Row C: slot 6 ended by xid 8 (< 10), slot 7 ended by xid 12 (>= 10).
        let at = |slot, root| RowHeader { root, ..RowHeader::new(9, 0, slot) };
        let mut used = UsedSlots {
            bytes: BTreeMap::new(),
            end: 8,
            runs: Vec::new(),
            free: Vec::new(),
            vacated: vec![(2, 7), (3, 11), (6, 8), (7, 12)],
            seen: (0, 0),
        };
        used.add(&at(4, 3), 32);
        used.add(&at(5, 5), 32);
        let keep_dead_copy = UsedSlots {
            bytes: used.bytes.clone(),
            end: used.end,
            runs: used.runs.clone(),
            free: used.free.clone(),
            vacated: used.vacated.clone(),
            seen: used.seen,
        };
        // Slots 1 (unreferenced old slot), 2 (xid 7), and 6 (xid 8) are reclaimed;
        // slots 3 (root of live HOT slot 4 & xid 11), 4 (live), 5 (live), and 7 (xid 12) remain reserved.
        assert_eq!(used.free(false, 10).runs, [1..3, 6..7]);
        // When dead pointers must be kept (keep_dead = true), no previously occupied slot is reclaimed.
        assert_eq!(keep_dead_copy.free(true, 10).runs, []);
    }
}
