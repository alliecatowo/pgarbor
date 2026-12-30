//! Hash join (lease EXE-17, north-star). PG: `nodeHashjoin.c`, `nodeHash.c`. Layout: plan.rs
//! `HashJoinNode` (INNER child = build side).
//!
//! ## Build
//! On the first `next` (and again after `rescan` if `ex.epoch()` changed since the build, otherwise
//! the table is reused): drain the inner child; for each inner row evaluate `inner_keys` over it; a row
//! with ANY NULL key can never match (`=` semantics) and is not inserted (but it is remembered for
//! `Right`/`Full` unmatched output). Hash table: `HashMap<Vec<u8>, Vec<usize>>` from the key bytes to
//! indexes into `Vec<InnerEntry{row, matched: bool}>`, where the key bytes are
//! `keycodec::encode_key_vec(env, [KeyColumn::asc(ty_i)], key values)` (equal SQL values <=> equal
//! bytes by the keycodec contract, so no separate hash/eq callbacks are needed). `outer_keys[i].ty`
//! and `inner_keys[i].ty` must be identical (the planner inserts casts); if not, XX000
//! `hash join key types differ`.
//!
//! ## Probe, per outer row `o`
//! Evaluate `outer_keys` over `o`. NULL key (any column) -> no match. Candidates = the bucket; for each
//! candidate evaluate the residual `qual` over `o ++ inner` (`eval_opt_qual`); a candidate satisfying it
//! is a match (mark `matched`).
//! * `Inner`: emit `o ++ inner` per match.   * `Left`: matches, else `o ++ NULLs` if none.
//! * `Semi`: emit `o` at the first match.   * `Anti`: emit `o` if there was no match.
//! * `Right`: matches as Inner; after the outer side is exhausted emit `NULLs ++ inner` for every inner
//!   entry (including NULL-key rows) never matched.   * `Full`: Left behavior plus the Right tail.
//!   Candidates of a bucket are walked newest first (the order of PG's chains). Multiple matches produce multiple output rows; emit lazily (keep a pending-output queue so `next`
//!   returns one row per call). Output row = `outer ++ inner` (Semi/Anti: outer only).
//!   `rescan(params)`: rescan the outer child; the build side is reused when the epoch is unchanged,
//!   otherwise rebuilt after rescanning the inner child.
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::HashTableReport;
use pgarbor_types::physical::PAGE_SIZE;
use pgarbor_types::Datum;

use crate::runtime::{Executor, Row};
use crate::spill::{hash_bytes_u32, SpillBatchReader, SpillBatchWriter, SpillDiskUsage};

/// Upper bound on grace hash join batches so extreme skew cannot exhaust OS file descriptors.
const MAX_BATCHES: usize = 1024;
/// Per-entry memory overhead accounted for `InnerEntry` + `HashMap` bucket slot.
const HASH_ENTRY_OVERHEAD: usize = 24;
/// Per-bucket pointer overhead (PG `sizeof(HashJoinTuple)`).
const BUCKET_BYTES: usize = 8;

/// Deterministic power-of-two batch assignment matching PG `ExecHashGetBucketAndBatch`.
///
/// `nbuckets` stays fixed once `nbatch > 1` so doubling `nbatch` only introduces higher bits:
/// any row previously placed in batch `k` under `B` either stays in `k` or moves to a strictly
/// higher batch `b > k` under `2^m * B`. NULL keys use `hash == 0`, so they always stay in batch 0.
#[inline]
fn batch_of(hash: u32, nbuckets: usize, nbatch: usize) -> usize {
    if nbatch <= 1 {
        0
    } else {
        hash.rotate_right(nbuckets.trailing_zeros()) as usize & (nbatch - 1)
    }
}

/// One lazy temp-file partition slot for inner or outer spilled rows.
struct SpillSlot {
    writer: Option<SpillBatchWriter>,
    /// Minimum `nbatch` at which any tuple in this slot was written.
    min_written_nbatch: usize,
}

impl SpillSlot {
    fn empty() -> Self {
        Self { writer: None, min_written_nbatch: usize::MAX }
    }

    fn push(&mut self, disk: &SpillDiskUsage, current_nbatch: usize, hash: u32, row: &[Datum]) -> Result<()> {
        if self.writer.is_none() {
            self.writer = Some(SpillBatchWriter::create(disk.clone())?);
            self.min_written_nbatch = current_nbatch;
        }
        if let Some(w) = &mut self.writer {
            w.push(hash, row)?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<Option<(SpillBatchReader, usize)>> {
        let min_nbatch = self.min_written_nbatch;
        self.min_written_nbatch = usize::MAX;
        match self.writer.take() {
            Some(w) => Ok(Some((w.finish()?, min_nbatch))),
            None => Ok(None),
        }
    }
}

/// Multi-batch grace hybrid hash join state (PG `nodeHash.c` / `nodeHashjoin.c`).
struct SpillState {
    disk: SpillDiskUsage,
    nbuckets: usize,
    orig_nbuckets: usize,
    nbatch: usize,
    orig_nbatch: usize,
    cur_batch: usize,
    space_allowed: usize,
    batch_mem_used: usize,
    peak_mem_bytes: usize,
    total_inner_rows: u64,
    grow_enabled: bool,
    /// Per-row batch hash for entries currently resident in batch `cur_batch`.
    entry_hashes: Vec<u32>,
    /// Per-row estimated memory bytes for entries currently resident in batch `cur_batch`.
    entry_sizes: Vec<usize>,
    inner_spills: Vec<SpillSlot>,
    outer_spills: Vec<SpillSlot>,
    /// Active reader for the current batch's spilled outer rows (`cur_batch > 0`).
    outer_reader: Option<SpillBatchReader>,
}

impl SpillState {
    fn new(cx: &crate::context::ExecContext, nbuckets: usize, nbatch: usize, space_allowed: usize) -> Self {
        let nbuckets = nbuckets.max(1).next_power_of_two();
        let nbatch = nbatch.clamp(1, MAX_BATCHES).next_power_of_two();
        let mut inner_spills = Vec::with_capacity(nbatch);
        inner_spills.resize_with(nbatch, SpillSlot::empty);
        let mut outer_spills = Vec::with_capacity(nbatch);
        outer_spills.resize_with(nbatch, SpillSlot::empty);
        Self {
            disk: SpillDiskUsage::from_context(cx),
            nbuckets,
            orig_nbuckets: nbuckets,
            nbatch,
            orig_nbatch: nbatch,
            cur_batch: 0,
            space_allowed: space_allowed.max(PAGE_SIZE),
            batch_mem_used: 0,
            peak_mem_bytes: 0,
            total_inner_rows: 0,
            grow_enabled: true,
            entry_hashes: Vec::new(),
            entry_sizes: Vec::new(),
            inner_spills,
            outer_spills,
            outer_reader: None,
        }
    }

    fn record_peak(&mut self) {
        let total = self.batch_mem_used.saturating_add(self.nbuckets.saturating_mul(BUCKET_BYTES));
        if total > self.peak_mem_bytes {
            self.peak_mem_bytes = total;
        }
    }

    fn needs_split(&self) -> bool {
        self.grow_enabled
            && self.batch_mem_used.saturating_add(self.nbuckets.saturating_mul(BUCKET_BYTES)) > self.space_allowed
    }

    fn report(&self) -> HashTableReport {
        HashTableReport {
            buckets: self.nbuckets as u64,
            first_buckets: self.orig_nbuckets as u64,
            batches: self.nbatch as u64,
            first_batches: self.orig_nbatch as u64,
            kilobytes: self.peak_mem_bytes.div_ceil(1024) as u64,
            rows: self.total_inner_rows,
            builds: 1,
        }
    }
}

/// PG `ExecHashIncreaseNumBatches`: double `nbatch` and evict resident entries from `cur_batch`
/// that now belong to a strictly higher batch. Disables growth when splitting makes no progress
/// (all rows share the same hash bit, e.g. NULL keys or heavy skew).
fn increase_num_batches(
    spill: &mut SpillState,
    table: &mut HashMap<Vec<u8>, Vec<usize>>,
    entries: &mut Vec<InnerEntry>,
) -> Result<()> {
    if !spill.grow_enabled || spill.nbatch >= MAX_BATCHES {
        spill.grow_enabled = false;
        return Ok(());
    }
    // PG avoids buffer thrashing when batch I/O buffers would consume half of space_allowed.
    if spill.space_allowed <= spill.nbatch.saturating_mul(2 * PAGE_SIZE) {
        spill.space_allowed = spill.space_allowed.saturating_mul(2);
        return Ok(());
    }
    let new_nbatch = spill.nbatch.saturating_mul(2);
    let cur_batch = spill.cur_batch;
    let total = entries.len();
    let to_move = spill
        .entry_hashes
        .iter()
        .filter(|&&h| batch_of(h, spill.nbuckets, new_nbatch) != cur_batch)
        .count();
    if to_move == 0 || to_move == total {
        spill.grow_enabled = false;
        return Ok(());
    }
    spill.nbatch = new_nbatch;
    spill.inner_spills.resize_with(new_nbatch, SpillSlot::empty);
    spill.outer_spills.resize_with(new_nbatch, SpillSlot::empty);

    let old_entries = std::mem::take(entries);
    let old_hashes = std::mem::take(&mut spill.entry_hashes);
    let old_sizes = std::mem::take(&mut spill.entry_sizes);
    let old_table = std::mem::take(table);

    let mut new_index = vec![None; old_entries.len()];
    let mut new_mem = 0usize;
    for (old_idx, ((entry, hash), size)) in old_entries.into_iter().zip(old_hashes).zip(old_sizes).enumerate() {
        let b = batch_of(hash, spill.nbuckets, new_nbatch);
        if b == cur_batch {
            let idx = entries.len();
            new_index[old_idx] = Some(idx);
            entries.push(entry);
            spill.entry_hashes.push(hash);
            spill.entry_sizes.push(size);
            new_mem = new_mem.saturating_add(size);
        } else {
            spill.inner_spills[b].push(&spill.disk, new_nbatch, hash, &entry.row)?;
        }
    }
    let mut new_table = HashMap::with_capacity(old_table.len());
    for (key, idxs) in old_table {
        let mut mapped = Vec::new();
        for old_idx in idxs {
            if let Some(new_idx) = new_index[old_idx] {
                mapped.push(new_idx);
            }
        }
        if !mapped.is_empty() {
            new_table.insert(key, mapped);
        }
    }
    *table = new_table;
    spill.batch_mem_used = new_mem;
    spill.record_peak();
    Ok(())
}

/// One inner (build side) row.
struct InnerEntry {
    row: Row,
    /// Satisfied the residual qual for at least one outer row (Right/Full/RightSemi/RightAnti).
    matched: bool,
}

/// Shared hash table built cooperatively by all participants of a `Gather` (PG `Parallel Hash`).
struct SharedHashState {
    table: HashMap<Vec<u8>, Vec<usize>>,
    rows: Vec<Row>,
    build_arrived: usize,
    built: Option<Arc<SharedBuilt>>,
    probe_arrived: usize,
    aborted: bool,
}

struct SharedBuilt {
    table: HashMap<Vec<u8>, Vec<usize>>,
    rows: Vec<Row>,
    matched: Vec<AtomicBool>,
    report: Option<HashTableReport>,
}

/// Coordinator for one parallel `HashJoin` node under a `Gather`.
pub(crate) struct SharedHashTable {
    participants: usize,
    state: Mutex<SharedHashState>,
    cond: Condvar,
}

fn hash_worker_failed() -> PgError {
    PgError::internal("a parallel worker failed during a hash join")
}

impl SharedHashTable {
    pub(crate) fn new(participants: usize) -> SharedHashTable {
        SharedHashTable {
            participants: participants.max(1),
            state: Mutex::new(SharedHashState {
                table: HashMap::new(),
                rows: Vec::new(),
                build_arrived: 0,
                built: None,
                probe_arrived: 0,
                aborted: false,
            }),
            cond: Condvar::new(),
        }
    }

    fn participants(&self) -> usize {
        self.participants
    }

    /// Wake any participant waiting at the build or probe barrier so errors never deadlock.
    pub(crate) fn abort(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.aborted = true;
            self.cond.notify_all();
        }
    }

    fn build_and_sync(
        &self,
        ex: &mut Executor,
        local_rows: Vec<(Row, Option<Vec<u8>>)>,
        need_tail: bool,
        measure: impl FnOnce(&mut Executor, &[Row]) -> Result<Option<HashTableReport>>,
    ) -> Result<Arc<SharedBuilt>> {
        let finalized = {
            #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            for (row, key) in local_rows {
                match key {
                    Some(key) => {
                        let idx = state.rows.len();
                        state.rows.push(row);
                        state.table.entry(key).or_default().push(idx);
                    }
                    None if need_tail => state.rows.push(row),
                    None => {}
                }
            }
            state.build_arrived += 1;
            if state.build_arrived == self.participants {
                Some((std::mem::take(&mut state.table), std::mem::take(&mut state.rows)))
            } else {
                None
            }
        };
        if let Some((table, rows)) = finalized {
            let report = match measure(ex, &rows) {
                Ok(report) => report,
                Err(err) => {
                    self.abort();
                    return Err(err);
                }
            };
            let matched = (0..rows.len()).map(|_| AtomicBool::new(false)).collect();
            let built = Arc::new(SharedBuilt { table, rows, matched, report });
            #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            state.built = Some(Arc::clone(&built));
            self.cond.notify_all();
            return Ok(built);
        }
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
        #[cfg(not(target_family = "wasm"))]
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if let Some(built) = &state.built {
                return Ok(Arc::clone(built));
            }
            state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
        }
        #[cfg(target_family = "wasm")]
        {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if let Some(built) = &state.built {
                return Ok(Arc::clone(built));
            }
            Err(hash_worker_failed())
        }
    }

    /// Wait until every participant has finished probing; returns `true` for exactly one
    /// participant (the last to arrive), which emits the unmatched inner rows.
    fn finish_probe(&self, ex: &Executor) -> Result<bool> {
        #[cfg_attr(target_family = "wasm", allow(unused_mut))]
        let mut state = self.state.lock().map_err(|_| hash_worker_failed())?;
        if state.aborted {
            ex.check_interrupts()?;
            return Err(hash_worker_failed());
        }
        state.probe_arrived += 1;
        if state.probe_arrived == self.participants {
            self.cond.notify_all();
            return Ok(true);
        }
        #[cfg(not(target_family = "wasm"))]
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if state.probe_arrived == self.participants {
                return Ok(false);
            }
            state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
        }
        #[cfg(target_family = "wasm")]
        {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if state.probe_arrived == self.participants {
                return Ok(false);
            }
            Err(hash_worker_failed())
        }
    }
}

/// Ensures an early drop (e.g. error or unwind) aborts any sibling waiting at a barrier.
struct SharedHandle {
    table: Arc<SharedHashTable>,
    build_done: bool,
    probe_done: bool,
}

impl Drop for SharedHandle {
    fn drop(&mut self) {
        if !self.build_done || !self.probe_done {
            self.table.abort();
        }
    }
}

/// Fast deterministic hasher for integer join keys (no SipHash overhead).
#[derive(Clone, Copy, Default)]
struct FastIntBuildHasher;

struct FastIntHasher(u64);

impl BuildHasher for FastIntBuildHasher {
    type Hasher = FastIntHasher;
    #[inline]
    fn build_hasher(&self) -> Self::Hasher {
        FastIntHasher(0)
    }
}

impl Hasher for FastIntHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ u64::from(b);
        }
        self.0 = h;
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, mut x: u64) {
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        self.0 = x ^ (x >> 31);
    }
}

const NO_NEXT: usize = usize::MAX;

#[inline]
fn hash_int_key(key: Option<i64>) -> u32 {
    match key {
        Some(k) => hash_bytes_u32(&k.to_le_bytes()),
        None => 0,
    }
}

#[inline]
fn extract_int_key(row: &[Datum], col: usize) -> Result<Option<i64>> {
    match row.get(col) {
        Some(Datum::Null) | None => Ok(None),
        Some(Datum::Int2(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int4(v)) => Ok(Some(i64::from(*v))),
        Some(Datum::Int8(v)) => Ok(Some(*v)),
        Some(other) => Err(PgError::internal(format!("expected integer join key, got {other:?}"))),
    }
}

/// PG `ExecHashIncreaseNumBatches` for the single-integer-key fast path (intrusive chain).
fn increase_num_batches_int(
    spill: &mut SpillState,
    table: &mut HashMap<i64, usize, FastIntBuildHasher>,
    next_link: &mut Vec<usize>,
    entry_keys: &mut Vec<Option<i64>>,
    entries: &mut Vec<InnerEntry>,
) -> Result<()> {
    if !spill.grow_enabled || spill.nbatch >= MAX_BATCHES {
        spill.grow_enabled = false;
        return Ok(());
    }
    if spill.space_allowed <= spill.nbatch.saturating_mul(2 * PAGE_SIZE) {
        spill.space_allowed = spill.space_allowed.saturating_mul(2);
        return Ok(());
    }
    let new_nbatch = spill.nbatch.saturating_mul(2);
    let cur_batch = spill.cur_batch;
    let total = entries.len();
    let to_move = spill
        .entry_hashes
        .iter()
        .filter(|&&h| batch_of(h, spill.nbuckets, new_nbatch) != cur_batch)
        .count();
    if to_move == 0 || to_move == total {
        spill.grow_enabled = false;
        return Ok(());
    }
    spill.nbatch = new_nbatch;
    spill.inner_spills.resize_with(new_nbatch, SpillSlot::empty);
    spill.outer_spills.resize_with(new_nbatch, SpillSlot::empty);

    let old_entries = std::mem::take(entries);
    let old_keys = std::mem::take(entry_keys);
    let old_hashes = std::mem::take(&mut spill.entry_hashes);
    let old_sizes = std::mem::take(&mut spill.entry_sizes);
    next_link.clear();
    table.clear();

    let mut new_mem = 0usize;
    for (((entry, key), hash), size) in old_entries.into_iter().zip(old_keys).zip(old_hashes).zip(old_sizes) {
        let b = batch_of(hash, spill.nbuckets, new_nbatch);
        if b == cur_batch {
            let idx = entries.len();
            entries.push(entry);
            entry_keys.push(key);
            if let Some(k) = key {
                let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                next_link.push(prev);
            } else {
                next_link.push(NO_NEXT);
            }
            spill.entry_hashes.push(hash);
            spill.entry_sizes.push(size);
            new_mem = new_mem.saturating_add(size);
        } else {
            spill.inner_spills[b].push(&spill.disk, new_nbatch, hash, &entry.row)?;
        }
    }
    spill.batch_mem_used = new_mem;
    spill.record_peak();
    Ok(())
}

/// Backing storage for either a local single-worker table or a shared parallel table.
enum TableData {
    Local { table: HashMap<Vec<u8>, Vec<usize>>, entries: Vec<InnerEntry> },
    /// Single-integer-key table with intrusive newest-first chains (zero per-bucket `Vec` allocs).
    LocalInt {
        table: HashMap<i64, usize, FastIntBuildHasher>,
        next_link: Vec<usize>,
        entries: Vec<InnerEntry>,
    },
    Shared(Arc<SharedBuilt>),
}

impl TableData {
    fn empty() -> TableData {
        TableData::Local { table: HashMap::new(), entries: Vec::new() }
    }

    fn len(&self) -> usize {
        match self {
            TableData::Local { entries, .. } => entries.len(),
            TableData::LocalInt { entries, .. } => entries.len(),
            TableData::Shared(built) => built.rows.len(),
        }
    }

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn bucket(&self, key: &[u8]) -> Option<&[usize]> {
        match self {
            TableData::Local { table, .. } => table.get(key).map(Vec::as_slice),
            TableData::LocalInt { .. } => None,
            TableData::Shared(built) => built.table.get(key).map(Vec::as_slice),
        }
    }

    #[inline]
    fn int_head(&self, key: i64) -> usize {
        match self {
            TableData::LocalInt { table, .. } => table.get(&key).copied().unwrap_or(NO_NEXT),
            _ => NO_NEXT,
        }
    }

    #[inline]
    fn int_next(&self, idx: usize) -> usize {
        match self {
            TableData::LocalInt { next_link, .. } => next_link.get(idx).copied().unwrap_or(NO_NEXT),
            _ => NO_NEXT,
        }
    }

    #[inline]
    fn row(&self, idx: usize) -> &[Datum] {
        match self {
            TableData::Local { entries, .. } => &entries[idx].row,
            TableData::LocalInt { entries, .. } => &entries[idx].row,
            TableData::Shared(built) => &built.rows[idx],
        }
    }

    #[inline]
    fn is_matched(&self, idx: usize) -> bool {
        match self {
            TableData::Local { entries, .. } => entries[idx].matched,
            TableData::LocalInt { entries, .. } => entries[idx].matched,
            TableData::Shared(built) => built.matched[idx].load(Ordering::Acquire),
        }
    }

    /// Mark `idx` matched and return `true` iff this call transitioned it from unmatched to matched.
    #[inline]
    fn mark_matched(&mut self, idx: usize) -> bool {
        match self {
            TableData::Local { entries, .. } => !std::mem::replace(&mut entries[idx].matched, true),
            TableData::LocalInt { entries, .. } => !std::mem::replace(&mut entries[idx].matched, true),
            TableData::Shared(built) => !built.matched[idx].swap(true, Ordering::AcqRel),
        }
    }

    fn clear_local(&mut self) {
        *self = TableData::empty();
    }

    fn reset_matched_local(&mut self) {
        match self {
            TableData::Local { entries, .. } | TableData::LocalInt { entries, .. } => {
                for entry in entries.iter_mut() {
                    entry.matched = false;
                }
            }
            TableData::Shared(_) => {}
        }
    }
}

#[path = "node_hashjoin_build.rs"]
mod build;
#[path = "node_hashjoin_probe.rs"]
mod probe;

pub use self::build::build_hash_join;
use self::build::{eval_key, HashJoinOp, OuterEntry};
use self::probe::{Phase, Probe};
#[cfg(test)]
use pgarbor_plan::plan::JoinType;
#[cfg(test)]
use pgarbor_sql::ir::BoundExpr;
#[cfg(test)]
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};
#[cfg(test)]
use crate::runtime::RowSource;
#[cfg(test)]
use self::build::resolve_hash_key_type;
#[cfg(test)]
use self::probe::{concat, ProjSlot};

#[cfg(test)]
#[path = "node_hashjoin_tests.rs"]
mod tests;
