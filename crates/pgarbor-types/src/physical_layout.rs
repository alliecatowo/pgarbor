//! Heap page placement and btree page estimation (part of [`super`]).

use super::{max_align, LINE_POINTER, PAGE_HEADER, PAGE_SIZE};

/// Assigns heap positions to rows inserted one after the other (`RelationPutHeapTuple` with the free
/// space rule of `RelationGetBufferForTuple`).
#[derive(Clone, Debug)]
pub struct HeapLayout {
    reserve: usize,
    blocks: u32,
    offset: u16,
    free: usize,
}

impl HeapLayout {
    /// `fillfactor` in percent (100 = the default for tables).
    pub fn new(fillfactor: u32) -> HeapLayout {
        HeapLayout { reserve: PAGE_SIZE * (100 - fillfactor.min(100) as usize) / 100, blocks: 0, offset: 0, free: 0 }
    }

    /// `(block, offset number)` of the next row; blocks count from 0 and offsets from 1.
    pub fn place(&mut self, tuple_size: usize) -> (u32, u16) {
        let need = max_align(tuple_size) + LINE_POINTER;
        // An empty page takes any row, whatever the fill factor.
        if self.blocks == 0 || (self.offset > 0 && need + self.reserve > self.free) {
            self.blocks = self.blocks.saturating_add(1);
            self.offset = 0;
            self.free = PAGE_SIZE - PAGE_HEADER;
        }
        self.offset += 1;
        self.free = self.free.saturating_sub(need);
        (self.blocks - 1, self.offset)
    }

    /// Pages used so far.
    pub fn pages(&self) -> u32 {
        self.blocks
    }
}

/// Assigns heap positions as inserts with a free space map do (`RelationGetBufferForTuple`): a row that
/// does not fit the page in use goes to the first page left earlier with room for it. TOAST tables.
#[derive(Clone, Debug, Default)]
pub struct FreeSpaceLayout {
    /// Free bytes and rows of each page.
    pages: Vec<(usize, u16)>,
    current: usize,
}

impl FreeSpaceLayout {
    /// `(block, offset number)` of the next row.
    pub fn place(&mut self, tuple_size: usize) -> (u32, u16) {
        let need = max_align(tuple_size) + LINE_POINTER;
        if self.pages.get(self.current).is_none_or(|(free, _)| *free < need) {
            // The map records free space in steps of 32 bytes, without room for a line pointer.
            let wanted = max_align(tuple_size).div_ceil(32);
            self.current = self.pages.iter().position(|(free, _)| free.saturating_sub(LINE_POINTER) / 32 >= wanted).unwrap_or_else(|| {
                self.pages.push((PAGE_SIZE - PAGE_HEADER, 0));
                self.pages.len() - 1
            });
        }
        let Some((free, offset)) = self.pages.get_mut(self.current) else { return (0, 0) };
        *free = free.saturating_sub(need);
        *offset += 1;
        (u32::try_from(self.current).unwrap_or(u32::MAX), *offset)
    }
}

/// Estimated pages of a btree over `entries` keys of `key_size` bytes each: the metapage, leaves filled to
/// 90 %, and the levels above. An empty index has only the metapage.
pub fn btree_pages(entries: u64, key_size: usize) -> u32 {
    if entries == 0 {
        return 1;
    }
    // Index tuple header 8; page header 24 and btree special space 16.
    let item = max_align(8 + key_size) + LINE_POINTER;
    let usable = PAGE_SIZE - PAGE_HEADER - 16;
    let per_leaf = (usable * 9 / 10 / item).max(1) as u64;
    let per_inner = (usable * 7 / 10 / item).max(2) as u64;
    let mut level = entries.div_ceil(per_leaf);
    let mut pages = 1 + level;
    while level > 1 {
        level = level.div_ceil(per_inner);
        pages += level;
    }
    u32::try_from(pages).unwrap_or(u32::MAX)
}

/// Estimated pages of a btree built with deduplication (PG `_bt_load`, `_bt_dedup_save_htid`): the row ids of
/// equal keys, `groups` of them per key, share posting list tuples of at most a tenth of a page.
pub fn btree_dedup_pages(groups: impl Iterator<Item = u64>, key_size: usize) -> u32 {
    let base = max_align(8 + key_size);
    let usable = PAGE_SIZE - PAGE_HEADER - 16;
    let leaf = (usable * 9 / 10) as u64;
    let max_posting = (PAGE_SIZE / 10) / 8 * 8 - LINE_POINTER;
    let max_ids = (max_posting / 8 * 8).saturating_sub(base) / 6;
    let max_ids = max_ids.max(1) as u64;
    let posting = |ids: u64| {
        let ids = usize::try_from(ids).unwrap_or(1);
        (if ids > 1 { max_align(base + 6 * ids) } else { base } + LINE_POINTER) as u64
    };
    // How many tuples of each length there are: a page takes a whole number of them.
    let mut tuples = std::collections::BTreeMap::<u64, u64>::new();
    for group in groups {
        if group >= max_ids {
            *tuples.entry(posting(max_ids)).or_default() += group / max_ids;
        }
        if group % max_ids > 0 {
            *tuples.entry(posting(group % max_ids)).or_default() += 1;
        }
    }
    let filled: f64 = tuples.iter().map(|(size, n)| *n as f64 / (leaf / size).max(1) as f64).sum();
    let leaves = (filled - 1e-9).ceil().max(0.0) as u64;
    if leaves == 0 {
        return 1;
    }
    let item = base + LINE_POINTER;
    let per_inner = (usable * 7 / 10 / item).max(2) as u64;
    let mut level = leaves;
    let mut pages = 1 + level;
    while level > 1 {
        level = level.div_ceil(per_inner);
        pages += level;
    }
    u32::try_from(pages).unwrap_or(u32::MAX)
}
