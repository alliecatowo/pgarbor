//! Sizes of PostgreSQL's memory contexts, for the memory `EXPLAIN ANALYZE` reports. They are computed from the rows, as
//! page counts are from PostgreSQL's page layout; they say nothing about the memory PGArbor takes.
use pgarbor_types::physical::{max_align, tuple_size};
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
fn bytes(shown: &str) -> Option<usize> {
    let digits = shown.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let unit = match &shown[digits.len()..] {
        "B" => 1,
        "" | "kB" => 1 << 10,
        "MB" => 1 << 20,
        "GB" => 1 << 30,
        "TB" => 1 << 40,
        _ => return None,
    };
    digits.parse::<usize>().ok()?.checked_mul(unit)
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
