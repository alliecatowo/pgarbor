//! The memory hashed grouping takes, which `EXPLAIN ANALYZE` shows (PG `hash_agg_update_metrics`): that of PostgreSQL's
//! hash table and memory contexts for the same groups, as the page counts of EXPLAIN are those of its page layout.
use pgarbor_common::Oid;
use pgarbor_plan::plan::AggCall;
use pgarbor_types::catalog_data::builtin_aggregate;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::physical::{align_up, max_align, tuple_size};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::ExecContext;

/// The first two blocks of a memory context.
const FIRST_BLOCK: usize = 8 * 1024;
/// About what a block needs for itself.
const BLOCK_HEADER: usize = 48;
/// A larger chunk gets a block of its own, which is given back with it.
const CHUNK_LIMIT: usize = 8 * 1024;
/// The header of a chunk that can be freed.
const CHUNK_HEADER: usize = 8;
/// Context of the hash table itself, before its buckets.
const TABLE_CONTEXT: usize = 16 * 1024;
/// Buckets that fit in there.
const FREE_BUCKETS: usize = 4 * 1024;
/// `sizeof(TupleHashEntryData)`.
const BUCKET: usize = 16;
/// `sizeof(AggStatePerGroupData)`.
const CALL_STATE: usize = 16;
/// A heap tuple has a header larger than that of the `MinimalTuple` in a hash table by this.
const HEADER_DIFFERENCE: usize = 8;

/// A memory context whose blocks grow up to `largest`.
#[derive(Clone, Debug)]
struct Arena {
    allocated: usize,
    free: usize,
    next: usize,
    largest: usize,
}

impl Arena {
    fn new(largest: usize) -> Arena {
        Arena { allocated: FIRST_BLOCK, free: FIRST_BLOCK - BLOCK_HEADER, next: FIRST_BLOCK, largest }
    }

    fn add(&mut self, chunk: usize) {
        if chunk > self.free {
            let block = self.next.max(align_up(chunk + BLOCK_HEADER, 1024));
            self.allocated += block;
            self.free = block - BLOCK_HEADER;
            self.next = (self.next * 2).min(self.largest);
        }
        self.free -= chunk;
    }
}

/// Memory of one hash table with its groups.
#[derive(Clone, Debug)]
pub(crate) struct HashMemory {
    /// Buckets for the groups the planner expected.
    first_buckets: usize,
    buckets: usize,
    groups: usize,
    /// A block that stays although the buckets in it moved.
    left_behind: usize,
    tuples: Arena,
    values: Arena,
    /// Chunks of the values each group has outside of its tuple.
    chunks: Vec<usize>,
    calls: usize,
    /// Bytes of a table emptied by a rescan.
    peak: usize,
}

impl HashMemory {
    /// For grouping with `calls`; `expected` groups. `None` if a call keeps a state whose size is not known here.
    pub(crate) fn new(cx: &ExecContext, expected: f64, calls: &[AggCall]) -> Option<HashMemory> {
        let chunks: Option<Vec<usize>> = calls.iter().map(|c| state_chunk(cx, c.agg)).collect();
        let work_mem = cx.se.guc.get("work_mem").and_then(|v| bytes(&v)).unwrap_or(4 << 20);
        // PG `hash_create_memory`: a context grows by at most a sixteenth of work_mem at a time.
        let largest = previous_power_of_two(work_mem / 16).clamp(FIRST_BLOCK, 8 << 20);
        let buckets = (((expected.max(1.0) / 0.9) as usize).max(2)).next_power_of_two();
        Some(HashMemory {
            first_buckets: buckets,
            buckets,
            groups: 0,
            left_behind: 0,
            tuples: Arena::new(largest),
            values: Arena::new(largest),
            chunks: chunks?.into_iter().filter(|c| *c > 0).collect(),
            calls: calls.len(),
            peak: 0,
        })
    }

    /// A new group with these keys.
    pub(crate) fn add_group(&mut self, cx: &ExecContext, types: &[TypeId], keys: &[Datum]) -> pgarbor_common::Result<()> {
        // The table doubles when it is nine tenths full.
        if self.groups >= self.buckets * 9 / 10 {
            if self.buckets * BUCKET == CHUNK_LIMIT {
                self.left_behind = 2 * CHUNK_LIMIT;
            }
            self.buckets *= 2;
        }
        self.groups += 1;
        let tuple = tuple_size(&cx.se.env, types, keys)?.saturating_sub(HEADER_DIFFERENCE);
        self.tuples.add(max_align(tuple) + self.calls * CALL_STATE);
        for chunk in &self.chunks {
            self.values.add(*chunk);
        }
        Ok(())
    }

    /// The table is emptied to be filled again. The most it ever took is what counts.
    pub(crate) fn clear(&mut self) {
        self.peak = self.bytes();
        self.buckets = self.first_buckets;
        (self.groups, self.left_behind) = (0, 0);
        self.tuples = Arena::new(self.tuples.largest);
        self.values = Arena::new(self.values.largest);
    }

    fn bytes(&self) -> usize {
        let buckets = match self.buckets * BUCKET {
            n if n <= FREE_BUCKETS => 0,
            n if n <= CHUNK_LIMIT => 2 * CHUNK_LIMIT,
            n => n + BLOCK_HEADER,
        };
        (TABLE_CONTEXT + buckets + self.left_behind + self.tuples.allocated + self.values.allocated).max(self.peak)
    }

    pub(crate) fn kilobytes(&self) -> u64 {
        self.bytes().div_ceil(1024) as u64
    }
}

/// The chunk of a transition value outside of the group's tuple: 0 for one passed by value. `None` if it varies or is
/// kept in a way only the aggregate knows.
fn state_chunk(cx: &ExecContext, aggregate: Oid) -> Option<usize> {
    let def = builtin_aggregate(aggregate)?;
    let size = match def.transtype {
        oids::INTERNAL => return None,
        // An array of 8-byte numbers, as many as it starts with.
        oids::INT8_ARRAY | oids::FLOAT8_ARRAY => 24 + 8 * (def.initval?.matches(',').count() + 1),
        ty if cx.se.env.type_info(ty)?.byval => return Some(0),
        _ => return None,
    };
    Some(size.next_power_of_two() + CHUNK_HEADER)
}

/// A memory setting as SHOW prints it.
fn bytes(shown: &str) -> Option<usize> {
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

fn previous_power_of_two(n: usize) -> usize {
    if n.is_power_of_two() { n } else { n.next_power_of_two() / 2 }
}
