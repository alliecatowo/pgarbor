//! Sizes of PostgreSQL's memory contexts, for the memory `EXPLAIN ANALYZE` reports. They are computed from the rows, as
//! page counts are from PostgreSQL's page layout; they say nothing about the memory PGArbor takes.
use pgarbor_types::physical::{max_align, raw_tuple_size, tuple_size};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;

/// The header of a chunk (`MemoryChunk`).
pub(crate) const CHUNK_HEADER: usize = 8;
/// A larger chunk gets a block of its own.
pub(crate) const CHUNK_LIMIT: usize = 8 * 1024;
/// A heap tuple has a header larger than that of a `MinimalTuple` by this.
const HEADER_DIFFERENCE: usize = 8;

/// `GetMemoryChunkSpace` of `size` bytes in an allocation set: a power of two, up to the limit.
pub(crate) fn set_chunk(size: usize) -> usize {
    if size > CHUNK_LIMIT { generation_chunk(size) } else { size.max(8).next_power_of_two() + CHUNK_HEADER }
}

/// `GetMemoryChunkSpace` of `size` bytes in a generation context, which does not round up as much.
pub(crate) fn generation_chunk(size: usize) -> usize {
    max_align(size) + CHUNK_HEADER
}

/// `t_len` of the `MinimalTuple` of a row. `None` if it has a value whose size is not known here, like an anonymous
/// record: what depends on it is not shown then.
pub(crate) fn minimal_tuple(cx: &ExecContext, types: &[TypeId], row: &[Datum]) -> Option<usize> {
    tuple_size(&cx.se.env, types, row.get(..types.len())?).ok().map(|n| n.saturating_sub(HEADER_DIFFERENCE))
}

/// `t_len` of a detoasted, uncompressed in-memory `MinimalTuple` (used by hash join accounting).
pub(crate) fn raw_minimal_tuple(cx: &ExecContext, types: &[TypeId], row: &[Datum]) -> Option<usize> {
    raw_tuple_size(&cx.se.env, types, row.get(..types.len())?).ok().map(|n| n.saturating_sub(HEADER_DIFFERENCE))
}

/// `work_mem` in bytes.
pub(crate) fn work_mem(cx: &ExecContext) -> usize {
    cx.se.guc.get("work_mem").and_then(|v| bytes(&v)).unwrap_or(4 << 20)
}

/// What a hash table may take (PG `get_hash_memory_limit`).
pub(crate) fn hash_mem(cx: &ExecContext) -> usize {
    let multiplier = cx.se.guc.get("hash_mem_multiplier").and_then(|v| v.parse::<f64>().ok()).unwrap_or(2.0);
    (work_mem(cx) as f64 * multiplier) as usize
}

/// A memory setting as SHOW prints it.
pub(crate) fn bytes(shown: &str) -> Option<usize> {
    let digits = shown.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit: u64 = match &shown[digits.len()..] {
        "B" => 1,
        "" | "kB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    usize::try_from(digits.parse::<u64>().ok()?.checked_mul(unit)?).ok()
}

/// The first block of a memory context, and the one after it.
pub(crate) const FIRST_BLOCK: usize = 8 * 1024;
/// What an allocation set has in its first block besides chunks (`AllocSetContext` and `AllocBlockData`).
const SET_HEADER: usize = 240;
/// `AllocBlockData`.
const BLOCK_HEADER: usize = 40;

/// A memory context that gives out the chunks freed in it again (PG `aset.c`), and how much it has allocated.
#[derive(Clone, Debug)]
pub(crate) struct AllocSet {
    allocated: usize,
    /// Room in the block chunks are taken from.
    room: usize,
    next_block: usize,
    largest_block: usize,
    chunk_limit: usize,
    /// Free chunks of 8, 16, ... 8192 bytes.
    free: [usize; 11],
}

impl AllocSet {
    pub(crate) fn new(largest_block: usize) -> AllocSet {
        let mut chunk_limit = CHUNK_LIMIT;
        while chunk_limit + CHUNK_HEADER > (largest_block - BLOCK_HEADER) / 4 && chunk_limit > 8 {
            chunk_limit /= 2;
        }
        AllocSet {
            allocated: FIRST_BLOCK,
            room: FIRST_BLOCK - SET_HEADER,
            next_block: FIRST_BLOCK,
            largest_block,
            chunk_limit,
            free: [0; 11],
        }
    }

    /// Position in `free` of the chunks for `size` bytes, at most `CHUNK_LIMIT`.
    fn class(size: usize) -> usize {
        (size.clamp(8, CHUNK_LIMIT).next_power_of_two().trailing_zeros() - 3) as usize
    }

    pub(crate) fn alloc(&mut self, size: usize) {
        if size > self.chunk_limit {
            self.allocated += max_align(size) + BLOCK_HEADER + CHUNK_HEADER;
            return;
        }
        let class = Self::class(size);
        if self.free[class] > 0 {
            self.free[class] -= 1;
            return;
        }
        let chunk = (8 << class) + CHUNK_HEADER;
        if chunk > self.room {
            // The rest of the block becomes free chunks.
            while self.room >= 8 + CHUNK_HEADER {
                let class = (self.room - CHUNK_HEADER).min(CHUNK_LIMIT).ilog2() as usize - 3;
                self.free[class] += 1;
                self.room -= (8 << class) + CHUNK_HEADER;
            }
            let mut block = self.next_block;
            self.next_block = (block * 2).min(self.largest_block);
            while block < chunk + BLOCK_HEADER {
                block *= 2;
            }
            self.allocated += block;
            self.room = block - BLOCK_HEADER;
        }
        self.room -= chunk;
    }

    pub(crate) fn free(&mut self, size: usize) {
        if size > self.chunk_limit {
            self.allocated -= max_align(size) + BLOCK_HEADER + CHUNK_HEADER;
        } else {
            self.free[Self::class(size)] += 1;
        }
    }

    /// `repalloc` of a chunk for `old` bytes. It keeps its place while it is large enough.
    pub(crate) fn grow(&mut self, old: usize, new: usize) {
        let holds = if old > self.chunk_limit { max_align(old) } else { 8 << Self::class(old) };
        if new > holds {
            self.alloc(new);
            self.free(old);
        }
    }

    /// Everything is freed, and the first block kept.
    pub(crate) fn reset(&mut self) {
        *self = AllocSet::new(self.largest_block);
    }

    pub(crate) fn allocated(&self) -> usize {
        self.allocated
    }
}

/// The array of pointers or sort entries that grows with the rows held (PG `grow_memtuples`), and the memory accounted
/// for it and for the rows.
#[derive(Clone, Debug)]
pub(crate) struct Slots {
    allowed: i64,
    /// Below zero where PostgreSQL gives back memory it has not counted.
    pub(crate) used: i64,
    count: usize,
    width: usize,
    grows: bool,
}

impl Slots {
    pub(crate) fn new(allowed: usize, count: usize, width: usize) -> Slots {
        let mut slots = Slots { allowed: allowed as i64, used: 0, count, width, grows: true };
        slots.used = slots.space();
        slots
    }

    /// Memory of the array.
    pub(crate) fn space(&self) -> i64 {
        set_chunk(self.count * self.width) as i64
    }

    pub(crate) fn allowed(&self) -> i64 {
        self.allowed
    }

    pub(crate) fn exhausted(&self) -> bool {
        self.used > self.allowed
    }

    /// Whether `rows` leave no room for another one.
    pub(crate) fn full(&self, rows: usize) -> bool {
        rows >= self.count
    }

    /// Make room for one more than `rows`, if the memory allows it.
    pub(crate) fn reserve(&mut self, rows: usize) {
        if !self.grows || rows + 1 < self.count {
            return;
        }
        let available = self.allowed - self.used;
        let count = if self.used <= available {
            self.count * 2
        } else {
            // The last time, up to all of the memory.
            self.grows = false;
            (self.count as f64 * (self.allowed as f64 / self.used as f64)) as usize
        };
        if count <= self.count || available < ((count - self.count) * self.width) as i64 {
            self.grows = false;
            return;
        }
        self.used -= self.space();
        self.count = count;
        self.used += self.space();
    }
}
