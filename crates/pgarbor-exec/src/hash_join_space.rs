//! The hash table of a hash join in `EXPLAIN ANALYZE` (PG `show_hash_info`): the buckets, batches and memory PostgreSQL's
//! `nodeHash.c` has for the same rows. PGArbor itself keeps all rows in memory.
use pgarbor_catalog::partition::hash_extended_proc;
use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::HashTableReport;
use pgarbor_plan::plan::HashJoinNode;
use pgarbor_sql::ir::ExprKind;
use pgarbor_types::func;
use pgarbor_types::physical::{max_align, PAGE_SIZE};
use pgarbor_types::{Datum, TypeId};

use crate::context::ExecContext;
use crate::eval_call::with_func_ctx;
use crate::memory_model::hash_mem;
use crate::runtime::Executor;

/// `HJTUPLE_OVERHEAD`.
pub(crate) const TUPLE_OVERHEAD: usize = 16;
/// `sizeof(HashJoinTuple)`: a bucket.
const BUCKET: usize = 8;
/// `MaxAllocSize`.
const LARGEST_ALLOC: usize = 0x3fff_ffff;

/// Inputs describing a hash join build for [`Size::choose`].
#[derive(Clone, Copy)]
struct SizeRequest {
    rows: f64,
    width: usize,
    base_allowed: usize,
    skew: bool,
    parallel: bool,
    nparticipants: usize,
    parallel_workers: usize,
}

/// The table the planner's estimate of the rows asks for (PG `ExecChooseHashTableSize`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Size {
    allowed: usize,
    base_allowed: usize,
    buckets: usize,
    batches: usize,
    parallel: bool,
    nparticipants: usize,
}

impl Size {
    pub(crate) fn buckets(&self) -> usize {
        self.buckets
    }

    pub(crate) fn batches(&self) -> usize {
        self.batches
    }

    pub(crate) fn new(cx: &ExecContext, node: &HashJoinNode, parallel_participants: Option<usize>) -> Size {
        let base_allowed = hash_mem(cx);
        if let Some(nparticipants) = parallel_participants {
            let leader = cx.se.guc.get("parallel_leader_participation").is_none_or(|v| v == "on");
            let workers = nparticipants.saturating_sub(usize::from(leader));
            let mut divisor = workers as f64;
            if leader {
                divisor += (1.0 - 0.3 * workers as f64).max(0.0);
            }
            let rows_total = node.inner.est.rows * divisor.max(1.0);
            // PG `ExecHashTableCreate` disables skew optimization for Parallel Hash and tries combined hash_mem first.
            return Size::choose(SizeRequest {
                rows: rows_total,
                width: node.inner.est.width as usize,
                base_allowed,
                skew: false,
                parallel: true,
                nparticipants,
                parallel_workers: workers,
            });
        }
        // The most common values of one column can get buckets of their own.
        let skew = matches!(node.outer_keys.as_slice(), [key] if matches!(key.kind, ExprKind::InputRef(_)));
        Size::choose(SizeRequest {
            rows: node.inner.est.rows,
            width: node.inner.est.width as usize,
            base_allowed,
            skew,
            parallel: false,
            nparticipants: 1,
            parallel_workers: 0,
        })
    }

    fn choose(req: SizeRequest) -> Size {
        Self::choose_inner(req, req.parallel)
    }

    fn choose_inner(req: SizeRequest, try_combined: bool) -> Size {
        let SizeRequest { rows, width, base_allowed, skew, parallel, nparticipants, parallel_workers } = req;
        let rows = if rows <= 0.0 { 1000.0 } else { rows };
        let tuple = TUPLE_OVERHEAD + 16 + max_align(width);
        let bytes = rows * tuple as f64;
        let mut allowed = if try_combined {
            base_allowed.saturating_mul(parallel_workers + 1)
        } else {
            base_allowed
        };
        let mut table = allowed;
        if skew {
            let value = tuple + 8 * 8 + 4 + 16;
            table -= table / value * 2 / 100 * value;
        }
        let most = previous_power_of_two((table / BUCKET).min(LARGEST_ALLOC / BUCKET)).min(1 << 30);
        let mut buckets = (rows.ceil().min(most as f64) as usize).max(1024).next_power_of_two();
        let mut batches = 1;
        if bytes + (buckets * BUCKET) as f64 > table as f64 {
            if try_combined {
                return Self::choose_inner(req, false);
            }
            let row = tuple + BUCKET;
            buckets = if table <= row { 1 } else { (table / row).next_power_of_two() }.min(most).next_power_of_two();
            let left = table.saturating_sub(buckets * BUCKET).max(1);
            batches = ((bytes / left as f64).ceil().min(most as f64) as usize).max(2).next_power_of_two();
        }
        // Fewer batches in a larger table, while the buffers of the batches take more than the table.
        while batches > 1 && buckets <= LARGEST_ALLOC / BUCKET / 2 && batches >= allowed / PAGE_SIZE {
            buckets *= 2;
            allowed *= 2;
            batches /= 2;
        }
        Size { allowed, base_allowed, buckets, batches, parallel, nparticipants }
    }
}

/// Rows go to several batches, for which their hash values are needed.
struct NeedsHashes;

struct Table<'a> {
    /// Memory of each row, and its hash value.
    rows: &'a [usize],
    hashes: Option<&'a [u32]>,
    allowed: usize,
    base_allowed: usize,
    buckets: usize,
    /// Buckets for the rows there are.
    wanted: usize,
    batches: usize,
    batch: usize,
    parallel: bool,
    nparticipants: usize,
    grows: bool,
    /// The rows of the current batch, and those kept for later ones.
    loaded: Vec<usize>,
    saved: Vec<Vec<usize>>,
    seen: usize,
    used: usize,
    peak: usize,
}

impl Table<'_> {
    fn batch_of(&self, row: usize) -> std::result::Result<usize, NeedsHashes> {
        if self.batches == 1 {
            return Ok(0);
        }
        let hash = self.hashes.and_then(|h| h.get(row)).ok_or(NeedsHashes)?;
        Ok(hash.rotate_right(self.buckets.trailing_zeros()) as usize & (self.batches - 1))
    }

    fn insert(&mut self, row: usize) -> std::result::Result<(), NeedsHashes> {
        let batch = self.batch_of(row)?;
        if batch != self.batch {
            self.saved[batch].push(row);
            return Ok(());
        }
        self.loaded.push(row);
        if self.batches == 1 && self.seen > self.wanted && self.wanted * 2 <= LARGEST_ALLOC / BUCKET {
            self.wanted *= 2;
        }
        self.used += self.rows[row];
        self.peak = self.peak.max(self.used);
        if self.used + self.wanted * BUCKET > self.allowed {
            self.add_batches()?;
        }
        Ok(())
    }

    /// PG `ExecHashIncreaseNumBatches` / `ExecParallelHashIncreaseNumBatches`.
    fn add_batches(&mut self) -> std::result::Result<(), NeedsHashes> {
        if !self.grows || self.batches > LARGEST_ALLOC / 16 {
            return Ok(());
        }
        if self.parallel {
            if self.batches == 1 {
                // Switching from combined hash_mem to per-batch hash_mem: try 2 batches per participant.
                self.allowed = self.base_allowed;
                self.batches = self.nparticipants.saturating_mul(2).max(2).next_power_of_two();
            } else {
                self.batches *= 2;
            }
        } else {
            if self.allowed <= self.batches * 2 * PAGE_SIZE {
                self.allowed *= 2;
                return Ok(());
            }
            self.batches *= 2;
        }
        self.saved.resize_with(self.batches, Vec::new);
        self.buckets = self.wanted;
        let loaded = std::mem::take(&mut self.loaded);
        let before = loaded.len();
        for row in loaded {
            let batch = self.batch_of(row)?;
            if batch == self.batch {
                self.loaded.push(row);
            } else {
                self.used -= self.rows[row];
                self.saved[batch].push(row);
            }
        }
        // Rows with the same hash value cannot be told apart.
        self.grows = !self.loaded.is_empty() && self.loaded.len() < before;
        Ok(())
    }

    fn fill(mut self) -> std::result::Result<(usize, usize, usize), NeedsHashes> {
        for row in 0..self.rows.len() {
            self.insert(row)?;
            self.seen += 1;
        }
        self.buckets = self.wanted;
        self.used += self.buckets * BUCKET;
        self.peak = self.peak.max(self.used);
        while self.batch + 1 < self.batches {
            self.batch += 1;
            self.used = 0;
            self.loaded.clear();
            for row in std::mem::take(&mut self.saved[self.batch]) {
                self.insert(row)?;
            }
        }
        Ok((self.buckets, self.batches, self.peak))
    }
}

/// The table of `rows`, given the memory of each. `hashes` computes their hash values.
pub(crate) fn report(size: Size, rows: &[usize], hashes: impl FnOnce() -> Result<Vec<u32>>) -> Result<HashTableReport> {
    let fill = |hashes: Option<&[u32]>| {
        Table {
            rows,
            hashes,
            allowed: size.allowed,
            base_allowed: size.base_allowed,
            buckets: size.buckets,
            wanted: size.buckets,
            batches: size.batches,
            batch: 0,
            parallel: size.parallel,
            nparticipants: size.nparticipants,
            grows: true,
            loaded: Vec::new(),
            saved: vec![Vec::new(); size.batches],
            seen: 0,
            used: 0,
            peak: 0,
        }
        .fill()
    };
    let filled = match fill(None) {
        Ok(filled) => Ok(filled),
        Err(NeedsHashes) => fill(Some(&hashes()?)),
    };
    let (buckets, batches, peak) = filled.map_err(|NeedsHashes| PgError::internal("hash join row without a hash value"))?;
    Ok(HashTableReport {
        buckets: buckets as u64,
        first_buckets: size.buckets as u64,
        batches: batches as u64,
        first_batches: size.batches as u64,
        kilobytes: peak.div_ceil(1024) as u64,
        rows: rows.len() as u64,
        builds: 1,
    })
}

/// The hash value of join keys (PG `ExecBuildHash32Expr`). The function with a seed gives the value of the one without
/// in its lower half when the seed is 0. A type without one gets the same value for every row.
pub(crate) fn hash_keys(ex: &mut Executor, types: &[TypeId], keys: &[Datum]) -> Result<u32> {
    let mut hash = 0u32;
    for (ty, key) in types.iter().zip(keys) {
        hash = hash.rotate_left(1);
        let Some(function) = hash_extended_proc(&ex.cx.se.env, ty.oid).filter(|_| !key.is_null()) else { continue };
        let handle = func::implementation(function)?;
        let args = [key.clone(), Datum::Int8(0)];
        match with_func_ctx(&*ex.cx, &[*ty, TypeId::INT8], TypeId::INT8, |fcx| handle.call(&args, fcx))? {
            Datum::Int8(value) => hash ^= value as u32,
            _ => return Err(PgError::internal("extended hash function did not return bigint")),
        }
    }
    Ok(hash)
}

fn previous_power_of_two(n: usize) -> usize {
    if n == 0 { 1 } else { 1 << n.ilog2() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn size_follows_the_estimate() {
        let size = |rows, width, memory| {
            let s = Size::choose(SizeRequest {
                rows,
                width,
                base_allowed: memory,
                skew: true,
                parallel: false,
                nparticipants: 1,
                parallel_workers: 0,
            });
            (s.buckets, s.batches)
        };
        assert_eq!(size(5.0, 36, 8 << 20), (1024, 1));
        assert_eq!(size(10000.0, 8, 8 << 20), (16384, 1));
    }
}
