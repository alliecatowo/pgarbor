//! Where the row versions of a table go on its heap pages (PostgreSQL `RelationGetBufferForTuple`).
//!
//! A version's slot numbers its page and line pointer: `block * ROWS_PER_BLOCK + offset`, offsets from 1
//! (`pgarbor-types` `tid`). Slots are handed out so that a page takes as many versions as PostgreSQL's
//! heap puts on it: whoever numbers blocks (`ctid`, BRIN, `TABLESAMPLE`, relation sizes) reads them from
//! the slot.

/// Slots per block: PostgreSQL's `MaxHeapTuplesPerPage` at 8 kB pages.
pub const ROWS_PER_BLOCK: u64 = 291;

/// Bytes of a page for tuples and their line pointers.
const CAPACITY: usize = 8192 - 24;
const LINE_POINTER: usize = 4;
/// PG `nearlyEmptyFreeSpace` (`hio.c`): a page this empty takes a large tuple whatever the fill factor.
const NEARLY_EMPTY: usize = 8160 - (291 / 8) * 4;

/// Bytes a fill factor in percent keeps free on each page.
pub fn reserve_of(fillfactor: u32) -> u32 {
    8192 * 100u32.saturating_sub(fillfactor) / 100
}

/// Fill of the page that holds the last slot handed out.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PageFill {
    /// Free bytes; `None` when the counter was read from the file and nothing tells them.
    free: Option<u32>,
}

impl PageFill {
    /// The slot of a tuple of `size` bytes (`t_len`), where `next` is the first slot never handed out.
    pub fn place(&mut self, next: u64, size: u32, reserve: u32) -> u64 {
        let len = (size as usize).next_multiple_of(8);
        let mut used = next.saturating_sub(1) % ROWS_PER_BLOCK;
        let mut slot = next;
        // Unknown free space: taken to have been filled by tuples of this size.
        let mut free = match self.free {
            Some(free) => free as usize,
            None => CAPACITY.saturating_sub((used as usize).saturating_mul(len + LINE_POINTER)),
        };
        if used != 0 {
            let mut wanted = len + reserve as usize;
            if wanted > NEARLY_EMPTY {
                wanted = len.max(NEARLY_EMPTY);
            }
            if wanted + LINE_POINTER > free {
                slot = slot.saturating_add(ROWS_PER_BLOCK - used);
                used = 0;
            }
        }
        if used == 0 {
            free = CAPACITY;
        }
        self.free = Some(u32::try_from(free.saturating_sub(len + LINE_POINTER)).unwrap_or(0));
        slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fill(size: u32, reserve: u32, n: u64) -> u64 {
        let (mut fill, mut next, mut last) = (PageFill::default(), 1, 0);
        for _ in 0..n {
            last = fill.place(next, size, reserve);
            next = last + 1;
        }
        last
    }

    #[test]
    fn single_int_rows_go_226_to_a_page() {
        // PostgreSQL 18.6: row 583 of `(int)` rows (28 bytes) is (2,131).
        assert_eq!(fill(28, 0, 583), 2 * ROWS_PER_BLOCK + 131);
    }

    #[test]
    fn a_large_tuple_fits_a_nearly_empty_page() {
        let mut fill = PageFill::default();
        assert_eq!(fill.place(1, 32, reserve_of(10)), 1);
        assert_eq!(fill.place(2, 1030, reserve_of(10)), 2);
    }
}
