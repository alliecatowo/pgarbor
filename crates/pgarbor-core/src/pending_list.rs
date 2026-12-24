//! The size of a GIN index's pending list (PostgreSQL `GinMetaPageData`). As there, it grows with every
//! insert, whether or not the insert commits. It is held in memory only.

/// Usable bytes of a page of the list (PG `GinListPageSize`, `GIN_PAGE_FREESIZE`).
const PAGE_BYTES: u64 = 8192 - 24 - 8;
/// Bytes of a line pointer.
const ITEM_ID: u64 = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PendingList {
    pub pages: u64,
    tail_free: u64,
}

impl PendingList {
    /// Add the index tuples of one heap row, of `sizes` bytes each (PG `ginHeapTupleFastInsert`), and
    /// merge the list if it has passed `limit` bytes.
    pub fn add(&mut self, sizes: &[u64], limit: u64) {
        if sizes.is_empty() {
            return;
        }
        let total: u64 = sizes.iter().map(|size| size + ITEM_ID).sum();
        if self.pages == 0 || total > PAGE_BYTES || total > self.tail_free {
            // A sublist of its own (PG `makeSublist`).
            let (mut pages, mut used) = (1, 0);
            for size in sizes {
                if used + size + ITEM_ID > PAGE_BYTES {
                    (pages, used) = (pages + 1, 0);
                }
                used += size + ITEM_ID;
            }
            self.pages += pages;
            self.tail_free = PAGE_BYTES.saturating_sub(used);
        } else {
            self.tail_free -= total;
        }
        if self.pages.saturating_mul(PAGE_BYTES) > limit {
            *self = PendingList::default();
        }
    }
}
