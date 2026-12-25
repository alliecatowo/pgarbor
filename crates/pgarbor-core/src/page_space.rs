//! Room on the heap pages of a table that new row versions may take: PostgreSQL's free line pointers, free
//! space map and page pruning (amendment `core-page-space`).
//!
//! VACUUM records, for every page with room, its free bytes and line pointers ([`PageRoom`]). Inserts take
//! from the lowest such page before the table grows. An update takes from the page of the old version, and
//! when it is full prunes it: versions ended by transactions that no snapshot needs any more give their
//! bytes back, and heap-only ones their line pointers too.
//!
//! The record is stored in the branch. What filled since is read from the position records when the file is
//! opened again; the room of pages that no VACUUM saw, and dead versions, are only known in memory.

use crate::rowmarks::RowMarks;
use crate::txn::Txn;
use pgarbor_common::page::{block_of, offset_of, slot_at, CAPACITY, LINE_POINTER, ROWS_PER_BLOCK};
use pgarbor_common::rowver::{
    decode_free_slots, decode_page_room, page_room_key, position_key, positions_key, split_position, PageRoom,
};
use pgarbor_common::{KvRead, RelId, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::{Bound, Range};

/// Pages are listed by their free bytes in steps of this size (PG `FSM_CAT_STEP`).
const CATEGORY: u32 = 32;

/// What the free space map records of a page with `free` bytes: the room for a tuple behind its line pointer.
fn category(free: u32) -> u32 {
    free.saturating_sub(LINE_POINTER) / CATEGORY
}

#[derive(Clone, Debug, Default)]
struct Page {
    /// Free bytes, without line pointers.
    free: u32,
    /// The lowest offset never used; 0 when nothing tells it, and then only holes are used.
    next: u16,
    /// Unused line pointers below `next`.
    holes: BTreeSet<u16>,
    /// Versions ended since: offset, the transaction, and whether the line pointer comes free with it.
    dead: Vec<(u16, u64, bool)>,
    /// Inserts may come here: PostgreSQL's free space map knows the page.
    listed: bool,
}

impl Page {
    /// The offset a version of `len` bytes would get.
    fn offset_for(&self, len: u32) -> Option<u16> {
        let fits = |bytes: u32| bytes <= self.free;
        match self.holes.first() {
            Some(&hole) if fits(len) => Some(hole),
            _ if self.next != 0 && u64::from(self.next) <= ROWS_PER_BLOCK && fits(len + LINE_POINTER) => Some(self.next),
            _ => None,
        }
    }

    fn take(&mut self, len: u32) -> Option<u16> {
        let offset = self.offset_for(len)?;
        let pointer = if self.holes.remove(&offset) {
            0
        } else {
            self.next = offset + 1;
            LINE_POINTER
        };
        self.free = self.free.saturating_sub(len + pointer);
        Some(offset)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct PageSpace {
    pages: BTreeMap<u64, Page>,
    /// `(category of free bytes, block)` of the listed pages.
    listed: BTreeSet<(u32, u64)>,
    /// Where the next search starts (PG `fp_next_slot`): behind the page it found last.
    cursor: u64,
}

impl PageSpace {
    fn put(&mut self, block: u64, page: Page) {
        if let Some(old) = self.pages.get(&block).filter(|p| p.listed) {
            self.listed.remove(&(category(old.free), block));
        }
        if page.listed && category(page.free) > 0 {
            self.listed.insert((category(page.free), block));
        }
        self.pages.insert(block, page);
    }

    fn change<T>(&mut self, block: u64, change: impl FnOnce(&mut Page) -> T) -> T {
        let page = self.pages.entry(block).or_default();
        let old = (category(page.free), block);
        let result = change(page);
        if page.listed {
            let new = (category(page.free), block);
            if new != old || category(page.free) == 0 {
                self.listed.remove(&old);
            }
            if category(page.free) > 0 {
                self.listed.insert(new);
            }
        }
        result
    }

    /// The pages VACUUM found room on.
    pub(crate) fn of_vacuum(rooms: &[PageRoom]) -> PageSpace {
        let mut space = PageSpace::default();
        for room in rooms {
            let holes = room.holes.iter().flat_map(|run| run.clone()).collect();
            let page = Page { free: room.free, next: room.next, holes, dead: Vec::new(), listed: true };
            space.put(room.block, page);
        }
        space
    }

    /// What is left of the room stored for `relid` in `tree`.
    pub(crate) fn load(tree: &dyn KvRead, relid: RelId, counter: u64) -> Result<PageSpace> {
        let mut space = match tree.get(&page_room_key(relid))? {
            Some(value) => {
                let (end, rooms) = decode_page_room(&value)?;
                let mut space = PageSpace::of_vacuum(&rooms);
                // Rows appended at the end since have no record: from the page that was last then, only
                // offsets the counter has not passed are still unused.
                if counter > end {
                    let from = block_of(end.saturating_sub(1));
                    let blocks: Vec<u64> = space.pages.range(from..).map(|p| *p.0).collect();
                    for block in blocks {
                        space.change(block, |page| {
                            page.next = if counter >= slot_at(block + 1, 1) || page.next == 0 {
                                0
                            } else if counter > slot_at(block, 1) {
                                page.next.max(offset_of(counter))
                            } else {
                                page.next
                            };
                        });
                    }
                }
                space
            }
            // A file of an older build lists empty slots, and tells nothing about their pages.
            None => match tree.get(&positions_key(relid))? {
                Some(value) => PageSpace::of_slots(&decode_free_slots(&value)?),
                None => return Ok(PageSpace::default()),
            },
        };
        let Some(&last) = space.pages.keys().next_back() else { return Ok(space) };
        let (from, to) = (position_key(relid, 1), position_key(relid, slot_at(last + 1, 1)));
        let mut filled: BTreeMap<u64, Vec<u16>> = BTreeMap::new();
        for entry in tree.scan(Bound::Included(&from), Bound::Excluded(&to))? {
            let (key, value) = entry?;
            let slot = split_position(&key, &value)?.0;
            filled.entry(block_of(slot)).or_default().push(offset_of(slot));
        }
        for (block, offsets) in filled {
            if !space.pages.contains_key(&block) {
                continue;
            }
            space.change(block, |page| {
                // Taken to be as large as the average of those that VACUUM saw there.
                let used = CAPACITY.saturating_sub(page.free);
                let len = (used / u32::from(page.next.max(2) - 1)).max(32);
                for offset in offsets {
                    if page.holes.remove(&offset) {
                        page.free = page.free.saturating_sub(len);
                    } else if page.next != 0 && offset >= page.next {
                        page.next = offset + 1;
                        page.free = page.free.saturating_sub(len);
                    }
                }
            });
        }
        Ok(space)
    }

    fn of_slots(runs: &[Range<u64>]) -> PageSpace {
        let mut pages: BTreeMap<u64, Page> = BTreeMap::new();
        for slot in runs.iter().flat_map(|run| run.clone()) {
            let page = pages.entry(block_of(slot)).or_insert_with(|| Page { free: CAPACITY, listed: true, ..Page::default() });
            page.holes.insert(offset_of(slot));
        }
        let mut space = PageSpace::default();
        pages.into_iter().for_each(|(block, page)| space.put(block, page));
        space
    }

    /// A slot on the next listed page with `wanted` bytes free behind its line pointer, for a version of
    /// `len` bytes.
    pub(crate) fn take(&mut self, len: u32, wanted: u32) -> Option<u64> {
        let mut category = wanted.div_ceil(CATEGORY).max(1);
        // The lowest page at or behind the cursor, and the lowest of all.
        let (mut ahead, mut any): (Option<u64>, Option<u64>) = (None, None);
        let fits = |block: u64| self.pages.get(&block).is_some_and(|p| p.offset_for(len).is_some());
        while let Some(&(found, _)) = self.listed.range((category, 0)..).next() {
            let in_category = |from: u64| self.listed.range((found, from)..=(found, u64::MAX)).map(|e| e.1).find(|b| fits(*b));
            ahead = ahead.into_iter().chain(in_category(self.cursor)).min();
            any = any.into_iter().chain(in_category(0)).min();
            category = found + 1;
        }
        let block = ahead.or(any)?;
        self.cursor = block + 1;
        self.change(block, |page| page.take(len)).map(|offset| slot_at(block, offset))
    }

    /// A slot on page `block` for a version of `len` bytes, if `wanted` bytes are free there.
    pub(crate) fn take_on(&mut self, block: u64, len: u32, wanted: u32) -> Option<u64> {
        self.pages.get(&block).filter(|p| p.free >= wanted.saturating_sub(LINE_POINTER))?.offset_for(len)?;
        self.change(block, |page| page.take(len)).map(|offset| slot_at(block, offset))
    }

    /// Whether `block` has less than `least` bytes free and versions that pruning could remove.
    pub(crate) fn due(&self, block: u64, least: u32) -> bool {
        self.pages.get(&block).is_some_and(|p| p.free < least && !p.dead.is_empty())
    }

    /// Whether inserts may go anywhere but the end.
    pub(crate) fn lists_pages(&self) -> bool {
        !self.listed.is_empty()
    }

    pub(crate) fn free(&self, block: u64) -> u32 {
        self.pages.get(&block).map_or(0, |p| p.free)
    }

    /// `block` is the page at the end: `free` bytes, if known, and no slot handed out from `next` on.
    pub(crate) fn at_end(&mut self, block: u64, free: Option<u32>, next: u16) {
        self.change(block, |page| {
            if let Some(free) = free {
                page.free = free;
            }
            if page.next == 0 {
                page.next = next;
            }
        });
    }

    /// The counter handed out line pointer `offset` of `block`.
    pub(crate) fn appended(&mut self, block: u64, offset: u16) {
        if let Some(page) = self.pages.get_mut(&block).filter(|p| p.next != 0 && p.next <= offset) {
            page.holes.extend(page.next..offset);
            page.next = offset + 1;
        }
    }

    /// PG `heap_page_prune`: the versions of `block` ended before `horizon` give up their room, taken to be
    /// `len` bytes each. Returns the offsets whose line pointers are free now.
    pub(crate) fn prune(&mut self, block: u64, horizon: u64, len: u32) -> Vec<u16> {
        self.change(block, |page| {
            let mut freed = Vec::new();
            page.dead.retain(|&(offset, xid, reusable)| {
                if xid >= horizon {
                    return true;
                }
                page.free = (page.free + len).min(CAPACITY);
                if reusable {
                    page.holes.insert(offset);
                    freed.push(offset);
                }
                false
            });
            freed
        })
    }

    /// Transaction `xid` ended the version in `slot` and committed.
    pub(crate) fn ended(&mut self, slot: u64, xid: u64, heap_only: bool) {
        self.change(block_of(slot), |page| page.dead.push((offset_of(slot), xid, heap_only)));
    }

    /// The table grew past page `block`, which keeps `free` bytes and line pointers from `next` on: room for
    /// updates of its rows.
    pub(crate) fn left(&mut self, block: u64, free: u32, next: u16, list: bool) {
        self.change(block, |page| {
            page.listed |= list;
            page.free = free;
            if page.next == 0 {
                page.next = next;
            }
        });
    }

    /// The slots that hold no version on pages with room, as ascending runs (see [`Txn::begin_free_slots`]).
    fn empty_slots(&self) -> Vec<Range<u64>> {
        let mut runs: Vec<Range<u64>> = Vec::new();
        for (&block, page) in &self.pages {
            let never = if page.next == 0 { ROWS_PER_BLOCK as u16 + 1 } else { page.next };
            let never = if page.listed { never } else { ROWS_PER_BLOCK as u16 + 1 };
            let tail = slot_at(block, never)..slot_at(block + 1, 1);
            let holes = page.holes.iter().map(|&offset| slot_at(block, offset)..slot_at(block, offset) + 1);
            for run in holes.chain(std::iter::once(tail)).filter(|r| !r.is_empty()) {
                match runs.last_mut() {
                    Some(last) if last.end == run.start => last.end = run.end,
                    _ => runs.push(run),
                }
            }
        }
        runs
    }
}

impl Txn {
    /// Before VACUUM looks for the room on the pages of `relid`, whose writers it has locked out for the
    /// moment: the first slot no version has had, and the slots known to be empty. Versions written from now
    /// on get that slot or later ones. The simple interface cannot reserve old versions.
    pub fn begin_free_slots(&mut self, relid: RelId) -> Result<Option<(u64, Vec<Range<u64>>)>> {
        self.begin_vacuum_slots(relid, None)
    }

    /// Also reserve every slot, HOT root and tuple size a pre-commit reader may need.
    /// As in finish_versions, check exported snapshots before surveying sessions.
    pub fn begin_vacuum_slots(
        &mut self,
        relid: RelId,
        mut reserve: Option<&mut dyn FnMut(u64, u64, u32)>,
    ) -> Result<Option<(u64, Vec<Range<u64>>)>> {
        let imported = self.engine.exported.horizon().unwrap_or(u64::MAX);
        let sessions = self.engine.transaction_sessions();
        let oldest = sessions.iter()
            .filter(|s| s.id != self.session.id && s.branch == self.branch && s.database_oid == self.database)
            .filter_map(|s| {
                let state = s.activity();
                // Between READ COMMITTED statements there is no reader unless
                // a cursor or exported snapshot keeps the older view alive.
                if state.state == crate::session::BackendState::IdleInTransaction && s.oldest_needed_xid().is_none() {
                    return None;
                }
                state.txn.map(|x| x.0)
            }).fold(imported, u64::min);
        // A reader may have handed off its snapshot during the session scan.
        let oldest = oldest.min(self.engine.exported.horizon().unwrap_or(u64::MAX));
        let retained = self.engine.row_marks().retained_slots(self.storage_key(relid), oldest);
        for run in retained {
            // Prepared records do not carry a footprint. Wait for those
            // readers to finish rather than guessing a tuple size or HOT root.
            let (Some(keep), Some((bytes, root))) = (reserve.as_mut(), run.footprint) else { return Ok(None) };
            for slot in run.first..=run.last {
                keep(slot, if root == 0 { slot } else { root }, bytes);
            }
        }
        let next = self.next_slot(relid)?;
        let space = self.engine.ids().set_page_space(&(self.branch, self.database, relid), PageSpace::default());
        Ok(Some((next, space.empty_slots())))
    }

    /// VACUUM found these empty slots and this room, which new versions fill first.
    pub fn free_slots(&mut self, relid: RelId, runs: &[Range<u64>], rooms: &[PageRoom]) {
        let key = self.storage_key(relid);
        let marks: &RowMarks = self.engine.row_marks();
        runs.iter().filter(|r| !r.is_empty()).for_each(|r| marks.forget_slots(&key, r.start, r.end - 1));
        self.engine.ids().set_page_space(&(self.branch, self.database, relid), PageSpace::of_vacuum(rooms));
        if !rooms.is_empty() {
            self.require_feature(pgarbor_storage::FEATURE_PAGE_ROOM);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_common::rowver::{encode_free_slots, position_value};
    use pgarbor_common::{KvWrite, MemKv};

    #[test]
    fn the_lowest_page_with_room_is_filled_first() {
        let room = |block, free, next, holes: &[Range<u16>]| PageRoom { block, free, next, holes: holes.to_vec() };
        let mut space = PageSpace::of_vacuum(&[room(0, 30, 200, &[3..4]), room(2, 80, 100, &[7..8]), room(5, 8000, 1, &[])]);
        assert_eq!(space.take(32, 32), Some(slot_at(2, 7)));
        // The next search starts behind the page found last.
        assert_eq!(space.take(32, 32), Some(slot_at(5, 1)));
        assert_eq!(space.take(32, 32), Some(slot_at(2, 100)));
    }

    #[test]
    fn pruning_frees_heap_only_line_pointers() {
        let mut space = PageSpace::default();
        space.left(0, 8, 227, false);
        space.ended(slot_at(0, 4), 10, false);
        space.ended(slot_at(0, 9), 11, true);
        assert_eq!(space.take_on(0, 32, 32), None);
        assert_eq!(space.prune(0, 11, 32), Vec::<u16>::new());
        assert_eq!(space.take_on(0, 32, 32), Some(slot_at(0, 227)));
        assert_eq!(space.prune(0, 12, 32), [9]);
        assert_eq!(space.take_on(0, 32, 32), Some(slot_at(0, 9)));
    }

    #[test]
    fn a_stored_list_of_an_older_file_leaves_out_the_slots_filled_since() -> Result<()> {
        let mut kv = MemKv::default();
        kv.put(&positions_key(16384), &encode_free_slots(&[2..4, 9..10]))?;
        kv.put(&position_key(16384, 3), &position_value(70))?;
        kv.put(&position_key(16384, 12), &position_value(5))?;
        kv.put(&position_key(16385, 2), &position_value(1))?;
        assert_eq!(PageSpace::load(&kv, 16384, 20)?.empty_slots().first(), Some(&(2..3)));
        assert!(PageSpace::load(&kv, 16385, 20)?.pages.is_empty());
        Ok(())
    }
}
