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
//! Candidates of a bucket are walked newest first (the order of PG's chains). Multiple matches produce multiple output rows; emit lazily (keep a pending-output queue so `next`
//! returns one row per call). Output row = `outer ++ inner` (Semi/Anti: outer only).
//! `rescan(params)`: rescan the outer child; the build side is reused when the epoch is unchanged,
//! otherwise rebuilt after rescanning the inner child.
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use pgarbor_common::{PgError, Result, FIRST_NORMAL_OID};
use pgarbor_plan::explain_fmt::{HashTableReport, ScanCounters};
use pgarbor_plan::plan::{HashJoinNode, JoinType, PlanNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::context::TypeEnv;
use pgarbor_types::join_key::{join_key_type, widen_join_key};
use pgarbor_types::keycodec::{encode_key_vec, KeyColumn};
use pgarbor_types::physical::{max_align, PAGE_SIZE};
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_exprs, eval_opt_qual};
use crate::hash_join_space::{self, Size};
use crate::memory_model::{hash_mem, raw_minimal_tuple};
use crate::runtime::{Executor, Row, RowSource};
use crate::spill::{estimate_row_bytes, hash_bytes_u32, SpillBatchReader, SpillBatchWriter, SpillDiskUsage};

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
    fn new(nbuckets: usize, nbatch: usize, space_allowed: usize) -> Self {
        let nbuckets = nbuckets.max(1).next_power_of_two();
        let nbatch = nbatch.clamp(1, MAX_BATCHES).next_power_of_two();
        let mut inner_spills = Vec::with_capacity(nbatch);
        inner_spills.resize_with(nbatch, SpillSlot::empty);
        let mut outer_spills = Vec::with_capacity(nbatch);
        outer_spills.resize_with(nbatch, SpillSlot::empty);
        Self {
            disk: SpillDiskUsage::new(),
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
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if let Some(built) = &state.built {
                return Ok(Arc::clone(built));
            }
            #[cfg(not(target_family = "wasm"))]
            {
                state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
            }
            #[cfg(target_family = "wasm")]
            {
                return Err(hash_worker_failed());
            }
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
        loop {
            if state.aborted {
                ex.check_interrupts()?;
                return Err(hash_worker_failed());
            }
            if state.probe_arrived == self.participants {
                return Ok(false);
            }
            #[cfg(not(target_family = "wasm"))]
            {
                state = self.cond.wait(state).map_err(|_| hash_worker_failed())?;
            }
            #[cfg(target_family = "wasm")]
            {
                return Err(hash_worker_failed());
            }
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

/// The outer row currently being probed.
struct Probe {
    row: Row,
    /// Key bytes of the outer row; `None` when a key value is NULL (or using `int_cand`).
    key: Option<Vec<u8>>,
    /// Next position in the candidate bucket (`TableData::Local` / `Shared`).
    next_cand: usize,
    /// Next entry index in the intrusive chain (`TableData::LocalInt`); `NO_NEXT` when exhausted.
    int_cand: usize,
    /// Some candidate satisfied the residual qual.
    matched: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// Keyless FULL JOIN with constant-false/null qual: emit unmatched inner rows before outer rows,
    /// matching PG 18.7 `Merge Full Join` (`mj_ConstFalseJoin`).
    InnerFirst,
    /// Pull outer rows and probe them.
    Probe,
    /// Outer side exhausted: emit never-matched inner rows (Right/Full).
    Tail,
    /// Exhausted; every further call returns `None`.
    Done,
}

/// Pre-computed direct output slot descriptor so `HashJoin` can emit a final projected row
/// without allocating an intermediate `outer ++ inner` row.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjSlot {
    FromOuter(usize),
    FromInner(usize),
}

#[cfg(test)]
impl ProjSlot {
    /// Build a projection plan from output expressions if every expression is an `InputRef`
    /// referencing either `0..outer_width` or `outer_width..(outer_width + inner_width)`.
    /// Returns `None` for non-trivial expressions or out-of-range references.
    fn compile(exprs: &[BoundExpr], outer_width: usize, inner_width: usize) -> Option<Vec<Self>> {
        let mut plan = Vec::with_capacity(exprs.len());
        for expr in exprs {
            let ExprKind::InputRef(slot) = expr.kind else {
                return None;
            };
            let idx = slot as usize;
            if idx < outer_width {
                plan.push(Self::FromOuter(idx));
            } else if idx - outer_width < inner_width {
                plan.push(Self::FromInner(idx - outer_width));
            } else {
                return None;
            }
        }
        Some(plan)
    }

    #[inline]
    fn project_match_into(plan: &[Self], outer: &[Datum], inner: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(i) => inner[i].clone(),
            });
        }
    }

    #[inline]
    fn project_outer_padded_into(plan: &[Self], outer: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(_) => Datum::Null,
            });
        }
    }

    #[inline]
    fn project_inner_padded_into(plan: &[Self], inner: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(_) => Datum::Null,
                Self::FromInner(i) => inner[i].clone(),
            });
        }
    }

    #[inline]
    fn project_outer_only_into(plan: &[Self], outer: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromOuter(i) => outer[i].clone(),
                Self::FromInner(_) => Datum::Null,
            });
        }
    }

    #[inline]
    fn project_inner_only_into(plan: &[Self], inner: &[Datum], out: &mut Row) {
        out.clear();
        out.reserve(plan.len());
        for &slot in plan {
            out.push(match slot {
                Self::FromInner(i) => inner[i].clone(),
                Self::FromOuter(_) => Datum::Null,
            });
        }
    }
}

/// The hash join operator. Owns both children and copies of every expression it needs.
struct HashJoinOp {
    join_type: JoinType,
    outer: Box<dyn RowSource>,
    inner: Box<dyn RowSource>,
    outer_keys: Vec<BoundExpr>,
    inner_keys: Vec<BoundExpr>,
    /// One ascending key column per join key, shared by both sides (`encode_key_vec` input).
    key_cols: Vec<KeyColumn>,
    qual: Option<BoundExpr>,
    outer_width: usize,
    inner_width: usize,
    /// Optional direct output projection plan (`FromOuter(i)` / `FromInner(i)`).
    #[cfg(test)]
    proj: Option<Vec<ProjSlot>>,
    /// Right/Full/RightAnti: NULL-key inner rows are kept in `entries` for the unmatched tail.
    need_tail: bool,
    /// Track `matched` flag on inner rows (only needed by Right/Full/RightSemi/RightAnti).
    track_matched: bool,
    /// The table in `data` is valid (built and not invalidated by a rescan).
    built: bool,
    /// `Executor::epoch()` observed when the table was built.
    built_epoch: u64,
    data: TableData,
    /// Set when participants of a `Gather` cooperatively build one shared hash table.
    shared: Option<SharedHandle>,
    phase: Phase,
    probe: Option<Probe>,
    /// Reusable outer row buffer for `next_outer_for_batch` / `next_into`.
    probe_buf: Row,
    /// Output rows produced but not yet returned by `next`.
    pending: VecDeque<Row>,
    /// Cursor over `entries` for the Right/Full tail.
    tail_pos: usize,
    /// Loop counter for interrupt polling (`Executor::tick`).
    ticks: u32,
    /// Pairs the qualification rejected.
    removed: u64,
    /// Whether to look for an outer row before the table is built (PG `ExecHashJoinImpl`, `HJ_BUILD_HASHTABLE`).
    outer_first: bool,
    /// The outer row found so.
    first_outer: Option<Row>,
    /// With statistics: the types of an inner row and the table planned for them.
    measured: Option<(Vec<TypeId>, Size)>,
    report: Option<HashTableReport>,
    /// Accumulated `HashTableReport` from prior builds across rescans.
    prior_report: Option<HashTableReport>,
    /// Single-worker FULL JOIN bucket count (PG `ExecChooseHashTableSize`) used to emit unmatched
    /// inner rows in bucket order (PG `ExecScanHashTableForUnmatched`).
    tail_nbuckets: Option<usize>,
    /// Inner entry indexes sorted by `(bucketno, Reverse(entry_idx))` when `tail_nbuckets` is set.
    tail_order: Vec<usize>,
    /// Override for `work_mem * hash_mem_multiplier` (populated from `ExecContext` in `build_hash_join`).
    hash_mem_limit: Option<usize>,
    /// Multi-batch grace hybrid hash join state (native single-worker keyed joins only).
    spill: Option<SpillState>,
    /// Fast path for single-integer-key joins: `(outer_col, inner_col)` when both keys are direct
    /// `InputRef`s widening losslessly to `INT2`/`INT4`/`INT8`.
    int_key: Option<(usize, usize)>,
    /// Planner estimate of inner rows (for pre-sizing hash table without rehashing).
    expected_inner_rows: usize,
}

/// Resolve a user-defined base type (e.g. `int8alias1` with `input = int8in`) to its underlying
/// builtin type so hash joins over user-defined alias operators can share the builtin key encoding.
fn alias_builtin_type(env: &dyn TypeEnv, ty: TypeId) -> Option<TypeId> {
    if ty.oid < FIRST_NORMAL_OID {
        return None;
    }
    let info = env.type_info(ty.oid)?;
    if info.typtype != b'b' {
        return None;
    }
    pgarbor_types::io::builtin_with_input(&info.input).map(|b| TypeId::of(b.oid))
}

fn resolve_hash_key_type(env: &dyn TypeEnv, o: TypeId, i: TypeId) -> Option<TypeId> {
    if let Some(ty) = join_key_type(o, i) {
        return Some(ty);
    }
    let oa = alias_builtin_type(env, o).unwrap_or(o);
    let ia = alias_builtin_type(env, i).unwrap_or(i);
    if oa == o && ia == i {
        return None;
    }
    join_key_type(oa, ia)
}

/// Bucket count chosen by PG `ExecChooseHashTableSize` (mirrors `hash_join_space::Size::choose`).
fn choose_hash_buckets(rows: f64, width: usize, base_allowed: usize, skew: bool) -> usize {
    const BUCKET: usize = 8;
    const LARGEST_ALLOC: usize = 0x3fff_ffff;
    let rows = if rows <= 0.0 { 1000.0 } else { rows };
    let tuple = hash_join_space::TUPLE_OVERHEAD + 16 + max_align(width);
    let bytes = rows * tuple as f64;
    let mut table = base_allowed;
    if skew {
        let value = tuple + 8 * 8 + 4 + 16;
        table = table.saturating_sub(table / value * 2 / 100 * value);
    }
    let raw_most = (table / BUCKET).min(LARGEST_ALLOC / BUCKET);
    let most = if raw_most == 0 { 1 } else { 1usize << raw_most.ilog2() }.min(1 << 30);
    let mut buckets = (rows.ceil().min(most as f64) as usize).max(1024).next_power_of_two();
    if bytes + (buckets * BUCKET) as f64 > table as f64 {
        let row = tuple + BUCKET;
        buckets = if table <= row { 1 } else { (table / row).next_power_of_two() }.min(most).next_power_of_two();
    }
    buckets.max(1)
}

impl HashJoinOp {
    /// Validate the key lists and build the operator. Key types are compared by type OID: keycodec
    /// encodes values by OID only, so a typmod difference (`numeric(10,2)` vs `numeric(12,2)`) cannot
    /// change the key bytes. Callers pass `outer_keys`/`inner_keys` in matching order.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn new(
        join_type: JoinType,
        outer: Box<dyn RowSource>,
        inner: Box<dyn RowSource>,
        outer_keys: Vec<BoundExpr>,
        inner_keys: Vec<BoundExpr>,
        qual: Option<BoundExpr>,
        outer_width: usize,
        inner_width: usize,
    ) -> Result<HashJoinOp> {
        Self::new_with_key_types(
            join_type,
            outer,
            inner,
            outer_keys,
            inner_keys,
            qual,
            outer_width,
            inner_width,
            |o, i| join_key_type(o, i),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_key_types(
        join_type: JoinType,
        outer: Box<dyn RowSource>,
        inner: Box<dyn RowSource>,
        outer_keys: Vec<BoundExpr>,
        inner_keys: Vec<BoundExpr>,
        qual: Option<BoundExpr>,
        outer_width: usize,
        inner_width: usize,
        mut key_type: impl FnMut(TypeId, TypeId) -> Option<TypeId>,
    ) -> Result<HashJoinOp> {
        if outer_keys.len() != inner_keys.len() {
            return Err(PgError::internal("hash join key count differs"));
        }
        let mut key_cols = Vec::with_capacity(outer_keys.len());
        for (o, i) in outer_keys.iter().zip(inner_keys.iter()) {
            let Some(ty) = key_type(o.ty, i.ty) else {
                return Err(PgError::internal("hash join key types differ"));
            };
            key_cols.push(KeyColumn::asc(ty));
        }
        Ok(HashJoinOp {
            join_type,
            outer,
            inner,
            outer_keys,
            inner_keys,
            key_cols,
            qual,
            outer_width,
            inner_width,
            #[cfg(test)]
            proj: None,
            need_tail: matches!(join_type, JoinType::Right | JoinType::Full | JoinType::RightAnti),
            track_matched: matches!(join_type, JoinType::Right | JoinType::Full | JoinType::RightSemi | JoinType::RightAnti),
            built: false,
            built_epoch: 0,
            data: TableData::empty(),
            shared: None,
            phase: Phase::Probe,
            probe: None,
            probe_buf: Vec::new(),
            pending: VecDeque::new(),
            tail_pos: 0,
            ticks: 0,
            removed: 0,
            outer_first: false,
            first_outer: None,
            measured: None,
            report: None,
            prior_report: None,
            tail_nbuckets: None,
            tail_order: Vec::new(),
            hash_mem_limit: None,
            spill: None,
            int_key: None,
            expected_inner_rows: 1024,
        })
    }

    /// Whether multi-batch disk spilling is active for this operator.
    /// Parallel `SharedHashTable`, keyless joins, and `wasm32` stay cleanly in memory.
    fn spill_enabled(&self) -> bool {
        cfg!(not(target_arch = "wasm32")) && self.shared.is_none() && !self.key_cols.is_empty()
    }

    fn pads_outer(&self) -> bool {
        matches!(self.join_type, JoinType::Left | JoinType::Full | JoinType::Anti)
    }

    /// Whether this is a single-worker keyless `FULL JOIN` with a constant FALSE/NULL join filter.
    /// PG 18.7 plans it as `Merge Full Join` (`mj_ConstFalseJoin`), which emits all unmatched inner
    /// rows before unmatched outer rows.
    fn keyless_inner_first(&self) -> bool {
        self.shared.is_none()
            && self.join_type == JoinType::Full
            && self.outer_keys.is_empty()
            && self.inner_keys.is_empty()
            && matches!(
                &self.qual,
                Some(q) if matches!(q.kind, ExprKind::Const(Datum::Bool(false) | Datum::Null))
            )
    }

    /// Whether the join has no rows, known without one of its inputs. PostgreSQL does not read that input then.
    fn start(&mut self, ex: &mut Executor) -> Result<bool> {
        let pads_outer = self.pads_outer();
        // Every participant of a parallel hash join must join the shared build barrier, even if its
        // own share of outer rows is empty.
        if self.shared.is_none() && !self.need_tail && (pads_outer || self.outer_first) {
            self.first_outer = self.outer.next(ex)?;
            if self.first_outer.is_none() {
                return Ok(true);
            }
        }
        self.build(ex)?;
        if self.keyless_inner_first() {
            self.phase = Phase::InnerFirst;
            self.tail_pos = 0;
        }
        let empty = self.data.is_empty();
        let multi_batch = self.spill.as_ref().is_some_and(|s| s.nbatch > 1);
        if let Some(handle) = &mut self.shared {
            handle.build_done = true;
            if !self.need_tail || empty {
                handle.probe_done = true;
            }
        }
        // In multi-batch mode, batch 0 may be empty while batches 1..nbatch still hold inner rows.
        Ok(empty && !pads_outer && !multi_batch)
    }

    /// Drain the inner child into the local or shared hash table (module docs, "Build").
    fn build(&mut self, ex: &mut Executor) -> Result<()> {
        if let Some(handle) = &self.shared {
            let mut local_rows = Vec::new();
            while let Some(row) = self.inner.next(ex)? {
                ex.tick(&mut self.ticks)?;
                let key = eval_key(ex, &self.inner_keys, &self.key_cols, &row)?;
                if key.is_some() || self.need_tail {
                    local_rows.push((row, key));
                }
            }
            let measured = &self.measured;
            let inner_keys = &self.inner_keys;
            let key_cols = &self.key_cols;
            let built = handle.table.build_and_sync(ex, local_rows, self.need_tail, |ex, rows| {
                measure_rows(ex, measured, inner_keys, key_cols, rows)
            })?;
            self.report = built.report;
            self.data = TableData::Shared(built);
            self.built = true;
            self.built_epoch = ex.epoch();
            return Ok(());
        }
        if self.shared.is_none()
            && self.key_cols.len() == 1
            && self.key_cols[0].collation == 0
            && matches!(self.key_cols[0].ty.oid, oids::INT2 | oids::INT4 | oids::INT8)
            && matches!(self.outer_keys[0].kind, ExprKind::InputRef(_))
            && matches!(self.inner_keys[0].kind, ExprKind::InputRef(_))
            && matches!(self.outer_keys[0].ty.oid, oids::INT2 | oids::INT4 | oids::INT8)
            && matches!(self.inner_keys[0].ty.oid, oids::INT2 | oids::INT4 | oids::INT8)
        {
            if let (ExprKind::InputRef(oc), ExprKind::InputRef(ic)) = (&self.outer_keys[0].kind, &self.inner_keys[0].kind) {
                self.int_key = Some((*oc as usize, *ic as usize));
                return self.build_int(ex, *ic as usize);
            }
        }
        self.int_key = None;
        let mut table: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
        let mut entries: Vec<InnerEntry> = Vec::new();
        let tail_nbuckets = self.tail_nbuckets.filter(|_| !self.keyless_inner_first() && self.need_tail);
        let key_types: Vec<TypeId> = self.key_cols.iter().map(|k| k.ty).collect();
        let mut tail_buckets: Vec<(usize, usize)> = Vec::new();
        let mut measured_sizes: Option<Vec<usize>> = self.measured.as_ref().map(|_| Vec::new());
        let mut measured_hashes: Vec<u32> = Vec::new();
        let mut measure_ok = self.measured.is_some();

        let mut spill = if self.spill_enabled() {
            let allowed = self.hash_mem_limit.unwrap_or_else(|| hash_mem(ex.cx));
            let (nbuckets, nbatch) = self
                .measured
                .as_ref()
                .map_or((1024, 1), |(_, size)| (size.buckets(), size.batches()));
            Some(SpillState::new(nbuckets, nbatch, allowed))
        } else {
            None
        };

        while let Some(row) = self.inner.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let (encoded, values) = eval_key_with_values(ex, &self.inner_keys, &self.key_cols, &row)?;
            if encoded.is_none() && !self.need_tail {
                continue;
            }
            if measure_ok {
                if let (Some((types, _)), Some(sizes)) = (&self.measured, &mut measured_sizes) {
                    match raw_minimal_tuple(ex.cx, types, &row) {
                        Some(tuple) => {
                            sizes.push(tuple + hash_join_space::TUPLE_OVERHEAD);
                            let widened: Vec<Datum> =
                                values.iter().cloned().zip(&key_types).map(|(v, ty)| widen_join_key(v, *ty)).collect();
                            measured_hashes.push(hash_join_space::hash_keys(ex, &key_types, &widened)?);
                        }
                        None => measure_ok = false,
                    }
                }
            }
            let hash = encoded.as_deref().map_or(0, hash_bytes_u32);
            if let Some(sp) = spill.as_mut() {
                sp.total_inner_rows += 1;
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != 0 {
                    sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
                let entry_size = estimate_row_bytes(&row)
                    .saturating_add(encoded.as_deref().map_or(0, <[u8]>::len))
                    .saturating_add(HASH_ENTRY_OVERHEAD);
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                if let Some(key) = encoded {
                    table.entry(key).or_default().push(idx);
                    if let Some(nbuckets) = tail_nbuckets {
                        if sp.nbatch == 1 {
                            let h = hash_join_space::hash_keys(ex, &key_types, &values)?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                    }
                } else if tail_nbuckets.is_some() && sp.nbatch == 1 {
                    // PG `ExecHashTableInsert` assigns hashvalue = 0 (bucket 0) to NULL keys.
                    tail_buckets.push((0, idx));
                }
                sp.entry_hashes.push(hash);
                sp.entry_sizes.push(entry_size);
                sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                sp.record_peak();
                if sp.needs_split() {
                    increase_num_batches(sp, &mut table, &mut entries)?;
                }
            } else {
                match encoded {
                    Some(key) => {
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        table.entry(key).or_default().push(idx);
                        if let Some(nbuckets) = tail_nbuckets {
                            let h = hash_join_space::hash_keys(ex, &key_types, &values)?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                    }
                    None => {
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        if tail_nbuckets.is_some() {
                            tail_buckets.push((0, idx));
                        }
                    }
                }
            }
        }
        let spilled = spill.as_ref().is_some_and(|s| s.nbatch > 1);
        self.tail_order = if !spilled && tail_nbuckets.is_some() {
            tail_buckets.sort_unstable_by_key(|&(bucket, idx)| (bucket, std::cmp::Reverse(idx)));
            tail_buckets.into_iter().map(|(_, idx)| idx).collect()
        } else {
            Vec::new()
        };
        self.built = true;
        self.built_epoch = ex.epoch();
        if let Some((_, size)) = &self.measured {
            if let Some(sizes) = measured_sizes.filter(|_| measure_ok) {
                let built = hash_join_space::report(*size, &sizes, || Ok(measured_hashes))?;
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            } else {
                self.report = None;
            }
        } else if spilled {
            if let Some(sp) = &spill {
                let built = sp.report();
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            }
        }
        self.spill = spill;
        self.data = TableData::Local { table, entries };
        Ok(())
    }

    /// Single-integer-key build using `HashMap<i64, usize, FastIntBuildHasher>` + intrusive chain.
    fn build_int(&mut self, ex: &mut Executor, inner_col: usize) -> Result<()> {
        let init_cap = self
            .measured
            .as_ref()
            .map_or(self.expected_inner_rows, |(_, s)| s.buckets().max(self.expected_inner_rows))
            .clamp(16, 1 << 20);
        let mut table: HashMap<i64, usize, FastIntBuildHasher> =
            HashMap::with_capacity_and_hasher(init_cap.min(1 << 20), FastIntBuildHasher);
        let mut next_link: Vec<usize> = Vec::with_capacity(init_cap.min(1 << 20));
        let mut entries: Vec<InnerEntry> = Vec::with_capacity(init_cap.min(1 << 20));
        let mut entry_keys: Vec<Option<i64>> = Vec::new();
        let tail_nbuckets = self.tail_nbuckets.filter(|_| !self.keyless_inner_first() && self.need_tail);
        let key_types: Vec<TypeId> = self.key_cols.iter().map(|k| k.ty).collect();
        let mut tail_buckets: Vec<(usize, usize)> = Vec::new();
        let mut measured_sizes: Option<Vec<usize>> = self.measured.as_ref().map(|_| Vec::new());
        let mut measured_hashes: Vec<u32> = Vec::new();
        let mut measure_ok = self.measured.is_some();

        let mut spill = if self.spill_enabled() {
            let allowed = self.hash_mem_limit.unwrap_or_else(|| hash_mem(ex.cx));
            let (nbuckets, nbatch) = self
                .measured
                .as_ref()
                .map_or((1024, 1), |(_, size)| (size.buckets(), size.batches()));
            Some(SpillState::new(nbuckets, nbatch, allowed))
        } else {
            None
        };

        while let Some(row) = self.inner.next(ex)? {
            ex.tick(&mut self.ticks)?;
            let key = extract_int_key(&row, inner_col)?;
            if key.is_none() && !self.need_tail {
                continue;
            }
            if measure_ok {
                if let (Some((types, _)), Some(sizes)) = (&self.measured, &mut measured_sizes) {
                    match raw_minimal_tuple(ex.cx, types, &row) {
                        Some(tuple) => {
                            sizes.push(tuple + hash_join_space::TUPLE_OVERHEAD);
                            let vd = match key {
                                Some(k) => widen_join_key(
                                    match key_types[0].oid {
                                        oids::INT2 => Datum::Int2(k as i16),
                                        oids::INT4 => Datum::Int4(k as i32),
                                        _ => Datum::Int8(k),
                                    },
                                    key_types[0],
                                ),
                                None => Datum::Null,
                            };
                            measured_hashes.push(hash_join_space::hash_keys(ex, &key_types, &[vd])?);
                        }
                        None => measure_ok = false,
                    }
                }
            }
            let hash = hash_int_key(key);
            if let Some(sp) = spill.as_mut() {
                sp.total_inner_rows += 1;
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != 0 {
                    sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
                let entry_size = estimate_row_bytes(&row).saturating_add(HASH_ENTRY_OVERHEAD);
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                entry_keys.push(key);
                if let Some(k) = key {
                    let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                    next_link.push(prev);
                    if let Some(nbuckets) = tail_nbuckets {
                        if sp.nbatch == 1 {
                            let vd = match key_types[0].oid {
                                oids::INT2 => Datum::Int2(k as i16),
                                oids::INT4 => Datum::Int4(k as i32),
                                _ => Datum::Int8(k),
                            };
                            let h = hash_join_space::hash_keys(ex, &key_types, &[vd])?;
                            tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                        }
                    }
                } else {
                    next_link.push(NO_NEXT);
                    if tail_nbuckets.is_some() && sp.nbatch == 1 {
                        tail_buckets.push((0, idx));
                    }
                }
                sp.entry_hashes.push(hash);
                sp.entry_sizes.push(entry_size);
                sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                sp.record_peak();
                if sp.needs_split() {
                    increase_num_batches_int(sp, &mut table, &mut next_link, &mut entry_keys, &mut entries)?;
                }
            } else {
                let idx = entries.len();
                entries.push(InnerEntry { row, matched: false });
                if let Some(k) = key {
                    let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                    next_link.push(prev);
                    if let Some(nbuckets) = tail_nbuckets {
                        let vd = match key_types[0].oid {
                            oids::INT2 => Datum::Int2(k as i16),
                            oids::INT4 => Datum::Int4(k as i32),
                            _ => Datum::Int8(k),
                        };
                        let h = hash_join_space::hash_keys(ex, &key_types, &[vd])?;
                        tail_buckets.push(((h as usize) & (nbuckets - 1), idx));
                    }
                } else {
                    next_link.push(NO_NEXT);
                    if tail_nbuckets.is_some() {
                        tail_buckets.push((0, idx));
                    }
                }
            }
        }
        let spilled = spill.as_ref().is_some_and(|s| s.nbatch > 1);
        self.tail_order = if !spilled && tail_nbuckets.is_some() {
            tail_buckets.sort_unstable_by_key(|&(bucket, idx)| (bucket, std::cmp::Reverse(idx)));
            tail_buckets.into_iter().map(|(_, idx)| idx).collect()
        } else {
            Vec::new()
        };
        self.built = true;
        self.built_epoch = ex.epoch();
        if let Some((_, size)) = &self.measured {
            if let Some(sizes) = measured_sizes.filter(|_| measure_ok) {
                let built = hash_join_space::report(*size, &sizes, || Ok(measured_hashes))?;
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            } else {
                self.report = None;
            }
        } else if spilled {
            if let Some(sp) = &spill {
                let built = sp.report();
                self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
            }
        }
        self.spill = spill;
        self.data = TableData::LocalInt { table, next_link, entries };
        Ok(())
    }

    /// Advance from `cur_batch` to the next batch with work to do (PG `ExecHashJoinNewBatch`).
    /// Returns `true` if a batch was loaded into `self.data` and `Phase::Probe` should resume.
    fn advance_batch(&mut self, ex: &mut Executor) -> Result<bool> {
        let pads_outer = self.pads_outer();
        loop {
            let (next_batch, nbatch) = match &mut self.spill {
                Some(sp) => {
                    sp.outer_reader = None;
                    let next = sp.cur_batch + 1;
                    if next >= sp.nbatch {
                        return Ok(false);
                    }
                    sp.cur_batch = next;
                    sp.batch_mem_used = 0;
                    sp.grow_enabled = true;
                    sp.entry_hashes.clear();
                    sp.entry_sizes.clear();
                    (next, sp.nbatch)
                }
                None => return Ok(false),
            };
            let _ = nbatch;

            self.data.clear_local();
            self.tail_order.clear();
            self.tail_pos = 0;

            let inner_reader = match &mut self.spill {
                Some(sp) => sp.inner_spills[next_batch].finish()?.map(|(r, _)| r),
                None => None,
            };

            let data = if let Some((_, inner_col)) = self.int_key {
                let mut table: HashMap<i64, usize, FastIntBuildHasher> = HashMap::with_hasher(FastIntBuildHasher);
                let mut next_link: Vec<usize> = Vec::new();
                let mut entries: Vec<InnerEntry> = Vec::new();
                let mut entry_keys: Vec<Option<i64>> = Vec::new();
                if let Some(mut reader) = inner_reader {
                    while let Some((hash, row)) = reader.next()? {
                        ex.tick(&mut self.ticks)?;
                        let Some(sp) = self.spill.as_mut() else { break };
                        let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                        if b != next_batch {
                            sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                            continue;
                        }
                        let key = extract_int_key(&row, inner_col)?;
                        if key.is_none() && !self.need_tail {
                            continue;
                        }
                        let entry_size = estimate_row_bytes(&row).saturating_add(HASH_ENTRY_OVERHEAD);
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        entry_keys.push(key);
                        if let Some(k) = key {
                            let prev = table.insert(k, idx).unwrap_or(NO_NEXT);
                            next_link.push(prev);
                        } else {
                            next_link.push(NO_NEXT);
                        }
                        sp.entry_hashes.push(hash);
                        sp.entry_sizes.push(entry_size);
                        sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                        sp.record_peak();
                        if sp.needs_split() {
                            increase_num_batches_int(sp, &mut table, &mut next_link, &mut entry_keys, &mut entries)?;
                        }
                    }
                }
                TableData::LocalInt { table, next_link, entries }
            } else {
                let mut table: HashMap<Vec<u8>, Vec<usize>> = HashMap::new();
                let mut entries: Vec<InnerEntry> = Vec::new();
                if let Some(mut reader) = inner_reader {
                    while let Some((hash, row)) = reader.next()? {
                        ex.tick(&mut self.ticks)?;
                        let Some(sp) = self.spill.as_mut() else { break };
                        let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                        if b != next_batch {
                            sp.inner_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                            continue;
                        }
                        let encoded = eval_key(ex, &self.inner_keys, &self.key_cols, &row)?;
                        if encoded.is_none() && !self.need_tail {
                            continue;
                        }
                        let entry_size = estimate_row_bytes(&row)
                            .saturating_add(encoded.as_deref().map_or(0, <[u8]>::len))
                            .saturating_add(HASH_ENTRY_OVERHEAD);
                        let idx = entries.len();
                        entries.push(InnerEntry { row, matched: false });
                        if let Some(key) = encoded {
                            table.entry(key).or_default().push(idx);
                        }
                        sp.entry_hashes.push(hash);
                        sp.entry_sizes.push(entry_size);
                        sp.batch_mem_used = sp.batch_mem_used.saturating_add(entry_size);
                        sp.record_peak();
                        if sp.needs_split() {
                            increase_num_batches(sp, &mut table, &mut entries)?;
                        }
                    }
                }
                TableData::Local { table, entries }
            };

            let outer_finished = match &mut self.spill {
                Some(sp) => sp.outer_spills[next_batch].finish()?,
                None => None,
            };
            let current_nbatch = self.spill.as_ref().map_or(1, |s| s.nbatch);
            if data.is_empty() && !pads_outer {
                // Inner batch is empty and unmatched outer rows are not emitted.
                // Still forward any outer rows that belong to a higher batch if `nbatch` grew
                // after `outer_spills[next_batch]` was first written.
                if let Some((mut outer_reader, min_written)) = outer_finished {
                    if min_written < current_nbatch {
                        while let Some((hash, row)) = outer_reader.next()? {
                            ex.tick(&mut self.ticks)?;
                            if let Some(sp) = self.spill.as_mut() {
                                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                                if b != next_batch {
                                    sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                                }
                            }
                        }
                    }
                }
                continue;
            }

            self.data = data;
            if let Some(sp) = &mut self.spill {
                sp.outer_reader = outer_finished.map(|(r, _)| r);
                if self.measured.is_none() {
                    let built = sp.report();
                    self.report = Some(self.prior_report.map_or(built, |before| before.and(built)));
                }
            }
            return Ok(true);
        }
    }

    /// Pull the next outer row destined for `cur_batch`, spilling rows for higher batches.
    #[inline]
    fn next_outer_for_batch(&mut self, ex: &mut Executor) -> Result<Option<(Row, Option<Vec<u8>>, usize)>> {
        loop {
            let cur_batch = self.spill.as_ref().map_or(0, |s| s.cur_batch);
            if cur_batch == 0 {
                let row = match self.first_outer.take() {
                    Some(row) => row,
                    None => {
                        let mut buf = std::mem::take(&mut self.probe_buf);
                        if !self.outer.next_into(ex, &mut buf)? {
                            self.probe_buf = buf;
                            return Ok(None);
                        }
                        buf
                    }
                };
                if let Some((outer_col, _)) = self.int_key {
                    let key = extract_int_key(&row, outer_col)?;
                    if let Some(sp) = self.spill.as_mut() {
                        if sp.nbatch > 1 {
                            let hash = hash_int_key(key);
                            let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                            if b != 0 {
                                sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                                self.probe_buf = row;
                                continue;
                            }
                        }
                    }
                    let head = key.map_or(NO_NEXT, |k| self.data.int_head(k));
                    return Ok(Some((row, None, head)));
                }
                let key = eval_key(ex, &self.outer_keys, &self.key_cols, &row)?;
                if let Some(sp) = self.spill.as_mut() {
                    if sp.nbatch > 1 {
                        let hash = key.as_deref().map_or(0, hash_bytes_u32);
                        let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                        if b != 0 {
                            sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                            self.probe_buf = row;
                            continue;
                        }
                    }
                }
                return Ok(Some((row, key, NO_NEXT)));
            }
            let next_spilled = match &mut self.spill {
                Some(sp) => match &mut sp.outer_reader {
                    Some(reader) => reader.next()?,
                    None => None,
                },
                None => None,
            };
            let Some((hash, row)) = next_spilled else {
                return Ok(None);
            };
            ex.tick(&mut self.ticks)?;
            if let Some(sp) = self.spill.as_mut() {
                let b = batch_of(hash, sp.nbuckets, sp.nbatch);
                if b != cur_batch {
                    sp.outer_spills[b].push(&sp.disk, sp.nbatch, hash, &row)?;
                    continue;
                }
            }
            if let Some((outer_col, _)) = self.int_key {
                let key = extract_int_key(&row, outer_col)?;
                let head = key.map_or(NO_NEXT, |k| self.data.int_head(k));
                return Ok(Some((row, None, head)));
            }
            let key = eval_key(ex, &self.outer_keys, &self.key_cols, &row)?;
            return Ok(Some((row, key, NO_NEXT)));
        }
    }
}

impl RowSource for HashJoinOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if matches!(self.phase, Phase::Done) && self.pending.is_empty() {
            return Ok(None);
        }
        let cap = match self.join_type {
            JoinType::Semi | JoinType::Anti => self.outer_width,
            JoinType::RightSemi | JoinType::RightAnti => self.inner_width,
            _ => self.outer_width + self.inner_width,
        };
        let mut row = Vec::with_capacity(cap);
        if self.next_into(ex, &mut row)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        if !self.built && self.phase != Phase::Done && self.start(ex)? {
            self.phase = Phase::Done;
        }
        loop {
            if let Some(row) = self.pending.pop_front() {
                *out = row;
                return Ok(true);
            }
            match self.phase {
                Phase::Done => return Ok(false),
                Phase::InnerFirst => {
                    if self.tail_pos < self.data.len() {
                        let i = self.tail_pos;
                        self.tail_pos += 1;
                        let inner = self.data.row(i);
                        #[cfg(test)]
                        if let Some(plan) = &self.proj {
                            ProjSlot::project_inner_padded_into(plan, inner, out);
                            return Ok(true);
                        }
                        fill_padded_inner(out, self.outer_width, inner);
                        return Ok(true);
                    }
                    self.phase = Phase::Probe;
                    self.tail_pos = 0;
                    continue;
                }
                Phase::Tail => {
                    let limit = if self.tail_order.is_empty() { self.data.len() } else { self.tail_order.len() };
                    while self.tail_pos < limit {
                        let i = if self.tail_order.is_empty() { self.tail_pos } else { self.tail_order[self.tail_pos] };
                        self.tail_pos += 1;
                        if !self.data.is_matched(i) {
                            let inner = self.data.row(i);
                            if self.join_type == JoinType::RightAnti {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_inner_only_into(plan, inner, out);
                                    return Ok(true);
                                }
                                out.clear();
                                out.extend(inner.iter().cloned());
                                return Ok(true);
                            }
                            #[cfg(test)]
                            if let Some(plan) = &self.proj {
                                ProjSlot::project_inner_padded_into(plan, inner, out);
                                return Ok(true);
                            }
                            fill_padded_inner(out, self.outer_width, inner);
                            return Ok(true);
                        }
                    }
                    if self.advance_batch(ex)? {
                        self.phase = Phase::Probe;
                        continue;
                    }
                    self.phase = Phase::Done;
                    return Ok(false);
                }
                Phase::Probe => {}
            }

            ex.tick(&mut self.ticks)?;
            let mut probe = match self.probe.take() {
                Some(p) => p,
                None => match self.next_outer_for_batch(ex)? {
                    Some((row, key, int_cand)) => Probe { row, key, next_cand: 0, int_cand, matched: false },
                    None => {
                        if self.need_tail && !self.data.is_empty() && !self.keyless_inner_first() {
                            let emit_tail = match &mut self.shared {
                                Some(handle) => {
                                    let winner = handle.table.finish_probe(ex)?;
                                    handle.probe_done = true;
                                    winner
                                }
                                None => true,
                            };
                            self.phase = if emit_tail { Phase::Tail } else { Phase::Done };
                        } else if self.advance_batch(ex)? {
                            self.phase = Phase::Probe;
                        } else {
                            self.phase = Phase::Done;
                        }
                        self.tail_pos = 0;
                        continue;
                    }
                },
            };

            // Examine the next candidate of this outer row's bucket (one per loop turn, so output
            // stays lazy and interrupts are polled between candidates). PG's `nodeHash.c` adds each
            // inner tuple at the head of its chain, so the newest inner row is the first candidate.
            // Keyless FULL JOIN stands in for PG's `Merge Full Join`: constant-false/null emits
            // inner rows first and skips probing; otherwise walk forward in scan order.
            let keyless_full = self.join_type == JoinType::Full && self.outer_keys.is_empty() && self.inner_keys.is_empty();
            let cand = if self.keyless_inner_first() {
                None
            } else if matches!(self.data, TableData::LocalInt { .. }) {
                if probe.int_cand == NO_NEXT {
                    None
                } else {
                    let idx = probe.int_cand;
                    probe.int_cand = self.data.int_next(idx);
                    Some(idx)
                }
            } else {
                probe
                    .key
                    .as_ref()
                    .and_then(|k| self.data.bucket(k))
                    .and_then(|bucket| {
                        let at = if keyless_full {
                            Some(probe.next_cand)
                        } else {
                            bucket.len().checked_sub(probe.next_cand + 1)
                        };
                        at.and_then(|i| bucket.get(i))
                    })
                    .copied()
            };
            match cand {
                Some(idx) => {
                    probe.next_cand += 1;
                    // PG `nodeHashjoin.c`: in a right-semijoin, skip inner rows already matched.
                    if self.join_type == JoinType::RightSemi && self.data.is_matched(idx) {
                        self.probe = Some(probe);
                        continue;
                    }
                    let (is_match, filled_concat) = match &self.qual {
                        None => (true, false),
                        Some(_) => {
                            fill_concat(out, &probe.row, self.data.row(idx));
                            (eval_opt_qual(ex, &self.qual, out)?, true)
                        }
                    };
                    let mut keep = true;
                    self.removed += u64::from(!is_match);
                    if is_match {
                        let first_match = if self.track_matched { self.data.mark_matched(idx) } else { false };
                        probe.matched = true;
                        match self.join_type {
                            JoinType::Semi => {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_outer_only_into(plan, &probe.row, out);
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                std::mem::swap(out, &mut probe.row);
                                self.probe_buf = probe.row;
                                return Ok(true);
                            }
                            JoinType::Anti => {
                                // A match disqualifies the outer row: nothing is emitted for it.
                                keep = false;
                            }
                            JoinType::RightSemi => {
                                // Emit each matching inner row at most once, even across parallel workers.
                                if first_match {
                                    let inner = self.data.row(idx);
                                    #[cfg(test)]
                                    if let Some(plan) = &self.proj {
                                        ProjSlot::project_inner_only_into(plan, inner, out);
                                        self.probe = Some(probe);
                                        return Ok(true);
                                    }
                                    out.clear();
                                    out.extend(inner.iter().cloned());
                                    self.probe = Some(probe);
                                    return Ok(true);
                                }
                            }
                            JoinType::RightAnti => {
                                // Keep scanning the bucket so every matching inner row gets marked.
                            }
                            _ => {
                                let chain_done =
                                    probe.int_cand == NO_NEXT && matches!(self.data, TableData::LocalInt { .. });
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_match_into(plan, &probe.row, self.data.row(idx), out);
                                    if chain_done {
                                        self.probe_buf = probe.row;
                                    } else {
                                        self.probe = Some(probe);
                                    }
                                    return Ok(true);
                                }
                                if chain_done {
                                    if !filled_concat {
                                        std::mem::swap(out, &mut probe.row);
                                        out.extend(self.data.row(idx).iter().cloned());
                                    }
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                if !filled_concat {
                                    fill_concat(out, &probe.row, self.data.row(idx));
                                }
                                self.probe = Some(probe);
                                return Ok(true);
                            }
                        }
                    }
                    if keep {
                        self.probe = Some(probe);
                    } else {
                        self.probe_buf = probe.row;
                    }
                }
                None => {
                    // Bucket exhausted: this outer row is finished.
                    if !probe.matched {
                        match self.join_type {
                            JoinType::Left | JoinType::Full => {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_outer_padded_into(plan, &probe.row, out);
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                std::mem::swap(out, &mut probe.row);
                                self.probe_buf = probe.row;
                                out.extend(std::iter::repeat_n(Datum::Null, self.inner_width));
                                return Ok(true);
                            }
                            JoinType::Anti => {
                                #[cfg(test)]
                                if let Some(plan) = &self.proj {
                                    ProjSlot::project_outer_only_into(plan, &probe.row, out);
                                    self.probe_buf = probe.row;
                                    return Ok(true);
                                }
                                std::mem::swap(out, &mut probe.row);
                                self.probe_buf = probe.row;
                                return Ok(true);
                            }
                            _ => {}
                        }
                    }
                    self.probe_buf = probe.row;
                }
            }
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        if self.shared.is_some() {
            return Err(PgError::internal("cannot rescan a parallel shared hash join"));
        }
        // The epoch is read before the children are rescanned: their own frames must not count as
        // a change of the build side's inputs. Parameterized rescans always rebuild.
        // Spilled joins drop earlier batch files as they advance, so they always rebuild on rescan.
        let single_batch = self.spill.as_ref().is_none_or(|s| s.nbatch == 1);
        let reuse = self.built && single_batch && params.is_empty() && ex.epoch() == self.built_epoch;
        self.outer.rescan(ex, params)?;
        if reuse {
            self.data.reset_matched_local();
        } else {
            self.prior_report = self.report;
            self.built = false;
            self.data.clear_local();
            self.tail_order.clear();
            self.spill = None;
            self.inner.rescan(ex, params)?;
        }
        self.phase = if self.keyless_inner_first() { Phase::InnerFirst } else { Phase::Probe };
        self.first_outer = None;
        self.probe = None;
        self.probe_buf.clear();
        self.pending.clear();
        self.tail_pos = 0;
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            hash_table: self.report,
            removed_by_join_filter: self.qual.as_ref().map(|_| self.removed),
            ..ScanCounters::default()
        }
    }
}

/// The table PostgreSQL has for `rows`, if statistics are collected.
fn measure_rows(
    ex: &mut Executor,
    measured: &Option<(Vec<TypeId>, Size)>,
    inner_keys: &[BoundExpr],
    key_cols: &[KeyColumn],
    rows: &[Row],
) -> Result<Option<HashTableReport>> {
    let Some((types, size)) = measured else { return Ok(None) };
    let sizes: Option<Vec<usize>> = rows
        .iter()
        .map(|row| raw_minimal_tuple(ex.cx, types, row).map(|tuple| tuple + hash_join_space::TUPLE_OVERHEAD))
        .collect();
    let Some(sizes) = sizes else {
        return Ok(None);
    };
    let key_types: Vec<TypeId> = key_cols.iter().map(|k| k.ty).collect();
    let built = hash_join_space::report(*size, &sizes, || {
        let hash = |row: &Row| {
            let keys = eval_exprs(ex, inner_keys, row)?;
            let keys: Vec<Datum> = keys.into_iter().zip(&key_types).map(|(v, ty)| widen_join_key(v, *ty)).collect();
            hash_join_space::hash_keys(ex, &key_types, &keys)
        };
        rows.iter().map(hash).collect()
    })?;
    Ok(Some(built))
}

/// Key bytes of `row` under `exprs` (module docs), `None` when any key value is NULL. Every key
/// expression is evaluated even after a NULL, as PG evaluates the whole key list.
fn eval_key(ex: &mut Executor, exprs: &[BoundExpr], cols: &[KeyColumn], row: &[Datum]) -> Result<Option<Vec<u8>>> {
    Ok(eval_key_with_values(ex, exprs, cols, row)?.0)
}

fn eval_key_with_values(ex: &mut Executor, exprs: &[BoundExpr], cols: &[KeyColumn], row: &[Datum]) -> Result<(Option<Vec<u8>>, Vec<Datum>)> {
    let mut values: Vec<Datum> = Vec::with_capacity(exprs.len());
    let mut has_null = false;
    for (e, col) in exprs.iter().zip(cols) {
        let v = widen_join_key(eval(ex, e, row)?, col.ty);
        has_null |= v.is_null();
        values.push(v);
    }
    if has_null {
        return Ok((None, values));
    }
    pgarbor_types::keycodec::refuse_indeterminate_hash(cols, &values)?;
    let bytes = encode_key_vec(&ex.se().env, cols, &values)?;
    Ok((Some(bytes), values))
}

/// Fill `out` with `left ++ right`, reusing its allocation.
#[inline]
fn fill_concat(out: &mut Row, left: &[Datum], right: &[Datum]) {
    out.clear();
    out.reserve(left.len() + right.len());
    out.extend(left.iter().cloned());
    out.extend(right.iter().cloned());
}

/// Fill `out` with `outer_width` NULLs followed by `inner`, reusing its allocation.
#[inline]
fn fill_padded_inner(out: &mut Row, outer_width: usize, inner: &[Datum]) {
    out.clear();
    out.reserve(outer_width + inner.len());
    out.resize(outer_width, Datum::Null);
    out.extend(inner.iter().cloned());
}

/// `left ++ right` as a new row.
#[cfg(test)]
fn concat(left: &[Datum], right: &[Datum]) -> Row {
    let mut row = Vec::with_capacity(left.len() + right.len());
    row.extend(left.iter().cloned());
    row.extend(right.iter().cloned());
    row
}

pub fn build_hash_join(node: &PlanNode, n: &HashJoinNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let outer = b.child(&n.outer)?;
    let inner = b.child(&n.inner)?;
    let mut idx = 0;
    let mut op = HashJoinOp::new_with_key_types(
        n.join_type,
        outer,
        inner,
        n.outer_keys.clone(),
        n.inner_keys.clone(),
        n.qual.clone(),
        n.outer.width(),
        n.inner.width(),
        |o, i| {
            let eq = n.eq_ops.get(idx);
            idx += 1;
            if let Some(ty) = join_key_type(o, i) {
                return Some(ty);
            }
            let eq = eq?;
            if b.cx.se.env.families_of(eq.op, 405, 1).is_empty() {
                return None;
            }
            let ty = resolve_hash_key_type(&b.cx.se.env, o, i)?;
            pgarbor_types::compare::has_equality_key(&b.cx.se.env, ty).ok()?.then_some(ty)
        },
    )?;
    op.outer_first = n.outer.est.startup_cost < n.inner.est.total_cost;
    if n.parallel {
        op.shared = b.participant.as_ref().and_then(|p| p.hash_table(node)).map(|table| SharedHandle {
            table,
            build_done: false,
            probe_done: false,
        });
    }
    let mem_limit = hash_mem(b.cx);
    op.hash_mem_limit = Some(mem_limit);
    op.expected_inner_rows = (n.inner.est.rows.max(1.0) as usize).clamp(16, 1 << 20);
    if n.join_type == JoinType::Full && op.shared.is_none() && !n.outer_keys.is_empty() {
        let skew = matches!(n.outer_keys.as_slice(), [key] if matches!(key.kind, ExprKind::InputRef(_)));
        op.tail_nbuckets = Some(choose_hash_buckets(n.inner.est.rows, n.inner.est.width as usize, mem_limit, skew));
    }
    let participants = op.shared.as_ref().map(|h| h.table.participants());
    op.measured = b.stats.is_some().then(|| (n.inner.out_types(), Size::new(b.cx, n, participants)));
    // Keys are equal under the collation of their operator, whatever that of the operands.
    for (key, eq) in op.key_cols.iter_mut().zip(&n.eq_ops) {
        key.collation = eq.collation;
    }
    Ok(Box::new(op))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// In-memory row source; `rescan` restarts it.
    struct VecSource {
        rows: Vec<Row>,
        pos: usize,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            match self.rows.get(self.pos) {
                Some(r) => {
                    self.pos += 1;
                    Ok(Some(r.clone()))
                }
                None => Ok(None),
            }
        }
        fn next_into(&mut self, _ex: &mut Executor, out: &mut Row) -> Result<bool> {
            match self.rows.get(self.pos) {
                Some(r) => {
                    self.pos += 1;
                    out.clear();
                    out.extend(r.iter().cloned());
                    Ok(true)
                }
                None => Ok(false),
            }
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.pos = 0;
            Ok(())
        }
    }

    fn src(rows: Vec<Row>) -> Box<dyn RowSource> {
        Box::new(VecSource { rows, pos: 0 })
    }

    /// `(key int4, payload int4)`; a NULL key when `k` is None.
    fn int_row(k: Option<i32>, payload: i32) -> Row {
        vec![k.map_or(Datum::Null, Datum::Int4), Datum::Int4(payload)]
    }

    /// `(key int4, flag bool)`.
    fn flag_row(k: Option<i32>, flag: bool) -> Row {
        vec![k.map_or(Datum::Null, Datum::Int4), Datum::Bool(flag)]
    }

    /// Run `f` with an executor over an empty in-memory transaction.
    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let mut txn = MemTxn::new();
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn drain(op: &mut HashJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    /// Hash join over column 0 of both sides (INT4 keys), two-column rows.
    fn join(join_type: JoinType, outer: Vec<Row>, inner: Vec<Row>, qual: Option<BoundExpr>) -> Result<HashJoinOp> {
        HashJoinOp::new(
            join_type,
            src(outer),
            src(inner),
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            qual,
            2,
            2,
        )
    }

    fn run(join_type: JoinType, outer: Vec<Row>, inner: Vec<Row>, qual: Option<BoundExpr>) -> Result<Vec<Row>> {
        let mut op = join(join_type, outer, inner, qual)?;
        with_executor(|ex| drain(&mut op, ex))
    }

    fn cat(a: Row, b: Row) -> Row {
        concat(&a, &b)
    }

    #[test]
    fn mismatched_key_types_are_rejected() {
        let r = HashJoinOp::new(
            JoinType::Inner,
            src(Vec::new()),
            src(Vec::new()),
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            vec![BoundExpr::input_ref(0, TypeId::TEXT)],
            None,
            2,
            2,
        );
        assert!(r.is_err());
    }

    #[test]
    fn key_count_mismatch_is_rejected() {
        let r = HashJoinOp::new(
            JoinType::Inner,
            src(Vec::new()),
            src(Vec::new()),
            vec![BoundExpr::input_ref(0, TypeId::INT4)],
            Vec::new(),
            None,
            2,
            2,
        );
        assert!(r.is_err());
    }

    #[test]
    fn inner_join_emits_cross_product_per_key() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22)];
        let got = run(JoinType::Inner, outer, inner, None)?;
        assert_eq!(
            got,
            // The newest inner row of a key comes first, as in PostgreSQL 18.6 (the chain head).
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 21)),
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(1), 11), int_row(Some(1), 21)),
                cat(int_row(Some(1), 11), int_row(Some(1), 20)),
            ]
        );
        Ok(())
    }

    #[test]
    fn left_join_pads_unmatched_outer_rows() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11)];
        let inner = vec![int_row(Some(1), 20)];
        let got = run(JoinType::Left, outer, inner, None)?;
        assert_eq!(
            got,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(3), 11), vec![Datum::Null, Datum::Null]),
            ]
        );
        Ok(())
    }

    #[test]
    fn right_join_emits_unmatched_inner_including_null_keys() -> Result<()> {
        let outer = vec![int_row(Some(1), 10)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
        let got = run(JoinType::Right, outer, inner, None)?;
        let nulls = || vec![Datum::Null, Datum::Null];
        assert_eq!(
            got,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(nulls(), int_row(Some(2), 21)),
                cat(nulls(), int_row(None, 22)),
            ]
        );
        Ok(())
    }

    #[test]
    fn full_join_combines_left_padding_and_right_tail() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11), int_row(None, 12)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
        let got = run(JoinType::Full, outer, inner, None)?;
        let nulls = || vec![Datum::Null, Datum::Null];
        assert_eq!(
            got,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(3), 11), nulls()),
                cat(int_row(None, 12), nulls()),
                cat(nulls(), int_row(Some(2), 21)),
                cat(nulls(), int_row(None, 22)),
            ]
        );
        Ok(())
    }

    #[test]
    fn semi_join_emits_each_outer_row_once() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21)];
        let got = run(JoinType::Semi, outer, inner, None)?;
        assert_eq!(got, vec![int_row(Some(1), 10), int_row(Some(1), 11)]);
        Ok(())
    }

    #[test]
    fn anti_join_emits_rows_without_match() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
        let inner = vec![int_row(Some(1), 20)];
        let got = run(JoinType::Anti, outer, inner, None)?;
        assert_eq!(got, vec![int_row(Some(2), 11), int_row(None, 12)]);
        Ok(())
    }

    #[test]
    fn null_keys_never_match() -> Result<()> {
        let outer = vec![int_row(None, 10)];
        let inner = vec![int_row(None, 20)];
        assert_eq!(run(JoinType::Inner, outer.clone(), inner.clone(), None)?, Vec::<Row>::new());
        assert_eq!(run(JoinType::Anti, outer, inner, None)?, vec![int_row(None, 10)]);
        Ok(())
    }

    #[test]
    fn residual_qual_failing_for_all_candidates_leaves_left_row_unmatched() -> Result<()> {
        // Combined row is [outer key, outer flag, inner key, inner flag]; qual = inner flag.
        let qual = Some(BoundExpr::input_ref(3, TypeId::BOOL));
        let outer = vec![flag_row(Some(1), true)];
        let inner = vec![flag_row(Some(1), false), flag_row(Some(1), false)];
        let got = run(JoinType::Left, outer, inner, qual)?;
        assert_eq!(got, vec![cat(flag_row(Some(1), true), vec![Datum::Null, Datum::Null])]);
        Ok(())
    }

    #[test]
    fn rescan_replays_full_join_output() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(3), 11)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21)];
        let mut op = join(JoinType::Full, outer, inner, None)?;
        with_executor(|ex| {
            let first = drain(&mut op, ex)?;
            op.rescan(ex, &[])?;
            let second = drain(&mut op, ex)?;
            assert_eq!(first, second);
            Ok(())
        })
    }

    #[test]
    fn keyless_full_join_matches_pg_merge_full_join_order() -> Result<()> {
        let nulls = || vec![Datum::Null, Datum::Null];
        let outer = vec![int_row(Some(1), 10), int_row(Some(2), 11)];
        let inner = vec![int_row(Some(3), 20), int_row(Some(4), 21)];
        for q in [BoundExpr::bool_const(false), BoundExpr::null(TypeId::BOOL)] {
            let mut op = HashJoinOp::new(
                JoinType::Full,
                src(outer.clone()),
                src(inner.clone()),
                Vec::new(),
                Vec::new(),
                Some(q),
                2,
                2,
            )?;
            let want = vec![
                cat(nulls(), int_row(Some(3), 20)),
                cat(nulls(), int_row(Some(4), 21)),
                cat(int_row(Some(1), 10), nulls()),
                cat(int_row(Some(2), 11), nulls()),
            ];
            with_executor(|ex| {
                assert_eq!(drain(&mut op, ex)?, want);
                assert_eq!(op.removed, 0);
                // Rescan with unchanged epoch reuses the built table and replays inner-first order.
                op.rescan(ex, &[])?;
                assert_eq!(drain(&mut op, ex)?, want);
                Ok(())
            })?;
        }
        // Empty outer and empty inner edge cases with ON FALSE.
        let mut empty_outer = HashJoinOp::new(
            JoinType::Full,
            src(Vec::new()),
            src(inner.clone()),
            Vec::new(),
            Vec::new(),
            Some(BoundExpr::bool_const(false)),
            2,
            2,
        )?;
        assert_eq!(
            with_executor(|ex| drain(&mut empty_outer, ex))?,
            vec![cat(nulls(), int_row(Some(3), 20)), cat(nulls(), int_row(Some(4), 21))]
        );
        let mut empty_inner = HashJoinOp::new(
            JoinType::Full,
            src(outer.clone()),
            src(Vec::new()),
            Vec::new(),
            Vec::new(),
            Some(BoundExpr::bool_const(false)),
            2,
            2,
        )?;
        assert_eq!(
            with_executor(|ex| drain(&mut empty_inner, ex))?,
            vec![cat(int_row(Some(1), 10), nulls()), cat(int_row(Some(2), 11), nulls())]
        );
        // ON TRUE walks the inner bucket in scan order.
        let mut on_true = HashJoinOp::new(
            JoinType::Full,
            src(outer),
            src(inner),
            Vec::new(),
            Vec::new(),
            None,
            2,
            2,
        )?;
        assert_eq!(
            with_executor(|ex| drain(&mut on_true, ex))?,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(3), 20)),
                cat(int_row(Some(1), 10), int_row(Some(4), 21)),
                cat(int_row(Some(2), 11), int_row(Some(3), 20)),
                cat(int_row(Some(2), 11), int_row(Some(4), 21)),
            ]
        );
        Ok(())
    }

    #[test]
    fn right_semi_emits_each_matching_inner_row_once() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(2), 12), int_row(None, 13)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(3), 22), int_row(None, 23)];
        let got = run(JoinType::RightSemi, outer, inner, None)?;
        // Newest inner row in the bucket is probed first; duplicates are distinct inner rows.
        assert_eq!(got, vec![int_row(Some(1), 21), int_row(Some(1), 20), int_row(Some(1), 20)]);
        Ok(())
    }

    #[test]
    fn right_semi_residual_qual_waits_for_matching_outer() -> Result<()> {
        let qual = Some(BoundExpr::input_ref(1, TypeId::BOOL));
        let outer = vec![flag_row(Some(1), false), flag_row(Some(1), true), flag_row(Some(1), true)];
        let inner = vec![flag_row(Some(1), true)];
        let mut op = join(JoinType::RightSemi, outer, inner, qual)?;
        let got = with_executor(|ex| drain(&mut op, ex))?;
        assert_eq!(got, vec![flag_row(Some(1), true)]);
        // Third outer row skips the already-matched inner row without re-evaluating qual.
        assert_eq!(op.removed, 1);
        Ok(())
    }

    #[test]
    fn right_anti_emits_unmatched_inner_including_null_keys() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(None, 11)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];
        assert_eq!(run(JoinType::RightAnti, outer, inner, None)?, vec![int_row(Some(2), 22), int_row(None, 23)]);
        assert_eq!(
            run(JoinType::RightAnti, Vec::new(), vec![int_row(Some(1), 20), int_row(None, 21)], None)?,
            vec![int_row(Some(1), 20), int_row(None, 21)]
        );
        assert_eq!(run(JoinType::RightAnti, vec![int_row(Some(1), 10)], Vec::new(), None)?, Vec::<Row>::new());
        Ok(())
    }

    #[test]
    fn right_semi_and_right_anti_rescan() -> Result<()> {
        for jt in [JoinType::RightSemi, JoinType::RightAnti] {
            let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11)];
            let inner = vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)];
            let mut op = join(jt, outer, inner, None)?;
            with_executor(|ex| {
                let first = drain(&mut op, ex)?;
                op.rescan(ex, &[])?;
                let second = drain(&mut op, ex)?;
                assert_eq!(first, second);
                Ok(())
            })?;
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn parallel_shared_hash_join_matches_serial() -> Result<()> {
        let sort_key = |r: &Row| format!("{r:?}");
        let inner_all = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(Some(4), 23), int_row(None, 24)];
        let outer_0 = vec![int_row(Some(1), 10), int_row(Some(2), 11), int_row(None, 12)];
        let outer_1 = vec![int_row(Some(1), 13), int_row(Some(3), 14), int_row(None, 15)];
        let mut outer_all = outer_0.clone();
        outer_all.extend(outer_1.clone());

        for jt in [JoinType::Inner, JoinType::Right, JoinType::Full, JoinType::RightSemi, JoinType::RightAnti] {
            let mut expected = run(jt, outer_all.clone(), inner_all.clone(), None)?;
            expected.sort_by_key(sort_key);

            let shared = Arc::new(SharedHashTable::new(2));
            let (mut rows_0, mut rows_1) = (Vec::new(), Vec::new());
            std::thread::scope(|scope| {
                let s0 = Arc::clone(&shared);
                let s1 = Arc::clone(&shared);
                let o0 = outer_0.clone();
                let o1 = outer_1.clone();
                let i0 = inner_all.clone();
                // Worker 0 supplies all inner rows; worker 1 supplies none, proving worker 1 waits
                // at the build barrier and never probes a partial/empty table.
                let t0 = scope.spawn(move || -> Result<Vec<Row>> {
                    let mut op = join(jt, o0, i0, None)?;
                    op.shared = Some(SharedHandle { table: s0, build_done: false, probe_done: false });
                    with_executor(|ex| drain(&mut op, ex))
                });
                let t1 = scope.spawn(move || -> Result<Vec<Row>> {
                    let mut op = join(jt, o1, Vec::new(), None)?;
                    op.shared = Some(SharedHandle { table: s1, build_done: false, probe_done: false });
                    with_executor(|ex| drain(&mut op, ex))
                });
                rows_0 = t0.join().expect("thread 0")?;
                rows_1 = t1.join().expect("thread 1")?;
                Ok::<(), PgError>(())
            })?;
            let mut got = rows_0;
            got.extend(rows_1);
            got.sort_by_key(sort_key);
            assert_eq!(got, expected, "mismatch for join type {jt:?}");
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn parallel_shared_hash_join_abort_wakes_waiter() -> Result<()> {
        let shared = Arc::new(SharedHashTable::new(2));
        let waiter = Arc::clone(&shared);
        std::thread::scope(|scope| {
            let t = scope.spawn(move || {
                with_executor(|ex| waiter.build_and_sync(ex, Vec::new(), false, |_, _| Ok(None)).map(|_| ()))
            });
            std::thread::yield_now();
            shared.abort();
            assert!(t.join().expect("waiter").is_err());
        });
        Ok(())
    }

    #[test]
    fn full_join_tail_follows_pg_bucket_order() -> Result<()> {
        let nulls = || vec![Datum::Null, Datum::Null];
        let outer = vec![int_row(Some(3), 20), int_row(Some(4), 40)];
        let inner = vec![int_row(Some(1), 10), int_row(Some(2), 20), int_row(Some(3), 30)];

        // 1024 buckets (analyzed small table, merge:1000,1013): hash(2)&1023=246 < hash(1)&1023=838.
        let mut op_1024 = join(JoinType::Full, outer.clone(), inner.clone(), None)?;
        op_1024.tail_nbuckets = Some(1024);
        assert_eq!(
            with_executor(|ex| drain(&mut op_1024, ex))?,
            vec![
                cat(int_row(Some(3), 20), int_row(Some(3), 30)),
                cat(int_row(Some(4), 40), nulls()),
                cat(nulls(), int_row(Some(2), 20)),
                cat(nulls(), int_row(Some(1), 10)),
            ]
        );

        // 4096 buckets (unanalyzed default estimate): hash(1)&4095=1862 < hash(2)&4095=3318.
        let mut op_4096 = join(JoinType::Full, outer, inner, None)?;
        op_4096.tail_nbuckets = Some(4096);
        assert_eq!(
            with_executor(|ex| drain(&mut op_4096, ex))?,
            vec![
                cat(int_row(Some(3), 20), int_row(Some(3), 30)),
                cat(int_row(Some(4), 40), nulls()),
                cat(nulls(), int_row(Some(1), 10)),
                cat(nulls(), int_row(Some(2), 20)),
            ]
        );

        // NULL keys land in bucket 0 ahead of non-NULL unmatched buckets.
        let mut with_null = join(
            JoinType::Full,
            vec![int_row(Some(1), 10), int_row(Some(3), 11), int_row(None, 12)],
            vec![int_row(Some(1), 20), int_row(Some(2), 21), int_row(None, 22)],
            None,
        )?;
        with_null.tail_nbuckets = Some(1024);
        assert_eq!(
            with_executor(|ex| drain(&mut with_null, ex))?,
            vec![
                cat(int_row(Some(1), 10), int_row(Some(1), 20)),
                cat(int_row(Some(3), 11), nulls()),
                cat(int_row(None, 12), nulls()),
                cat(nulls(), int_row(None, 22)),
                cat(nulls(), int_row(Some(2), 21)),
            ]
        );
        Ok(())
    }

    #[test]
    fn resolve_hash_key_type_handles_user_alias_base_type() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let tn = |name: &str| TypeName {
            schema: None,
            name: name.to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let mut alias_oid = 0;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            let shell = t.create_shell_type(&qn("int8alias1"))?;
            let mk_io = |name: &str, arg: u32, ret: u32, body: &str| pgarbor_catalog::model::Function {
                oid: 0,
                name: name.to_string(),
                namespace: 2200,
                owner: 10,
                kind: pgarbor_catalog::model::FuncKind::Function,
                language: 12,
                args: vec![pgarbor_catalog::model::FuncArg { name: String::new(), type_oid: arg, mode: pgarbor_catalog::model::ArgMode::In, default: None }],
                ret,
                retset: false,
                volatility: pgarbor_catalog::model::FuncVolatility::Immutable,
                strict: true,
                security_definer: false,
                leakproof: false,
                parallel: b's',
                cost: 1.0,
                rows: 0.0,
                support: 0,
                body: body.to_string(),
                probin: None,
                sql_body: None,
                extensions: Vec::new(),
                config: Vec::new(),
                acl: None,
                depends_on: Vec::new(),
            };
            t.create_function(&mk_io("int8alias1in", 2275, shell, "int8in"), false)?;
            t.create_function(&mk_io("int8alias1out", shell, 2275, "int8out"), false)?;
            alias_oid = t.create_base_type(
                &qn("int8alias1"),
                &[
                    def("input", Some(DefVal::Oper(qn("int8alias1in")))),
                    def("output", Some(DefVal::Oper(qn("int8alias1out")))),
                    def("like", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                ],
            )?;
            Ok(())
        })?;
        assert_eq!(resolve_hash_key_type(&env, TypeId::INT8, TypeId::of(alias_oid)), Some(TypeId::INT8));
        assert_eq!(resolve_hash_key_type(&env, TypeId::INT4, TypeId::TEXT), None);
        Ok(())
    }

    /// Sort rows into a canonical multiset order for spill vs unspilled parity checks.
    fn sorted_rows(mut rows: Vec<Row>) -> Vec<String> {
        let mut out: Vec<String> = rows.drain(..).map(|r| format!("{r:?}")).collect();
        out.sort_unstable();
        out
    }

    struct WorkMemGuc {
        work_mem: &'static str,
        multiplier: &'static str,
    }

    impl crate::context::GucAccess for WorkMemGuc {
        fn get(&self, name: &str) -> Option<String> {
            match name {
                "work_mem" => Some(self.work_mem.to_string()),
                "hash_mem_multiplier" => Some(self.multiplier.to_string()),
                _ => None,
            }
        }
        fn set(&self, _name: &str, _value: &str, _is_local: bool) -> Result<String> {
            Err(PgError::internal("WorkMemGuc is read-only"))
        }
        fn check_setting(&self, _name: &str, _value: &str) -> Result<()> {
            Err(PgError::internal("WorkMemGuc is read-only"))
        }
        fn check_reset(&self, _name: &str) -> Result<()> {
            Err(PgError::internal("WorkMemGuc is read-only"))
        }
        fn check_parameter_name(&self, _name: &str) -> Result<()> {
            Err(PgError::internal("WorkMemGuc is read-only"))
        }
        fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
            Ok(Vec::new())
        }
    }

    fn with_work_mem<T>(work_mem: &'static str, multiplier: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let mut txn = MemTxn::new();
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = WorkMemGuc { work_mem, multiplier };
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn spill_dataset() -> (Vec<Row>, Vec<Row>) {
        let mut inner = Vec::with_capacity(3200);
        let mut outer = Vec::with_capacity(1600);
        // Distinct matching and unmatched inner keys, including text payloads so rows exceed 64kB.
        for i in 0..2500i32 {
            inner.push(vec![Datum::Int4(i), Datum::Text(format!("inner-{i:05}-payload"))]);
        }
        // Duplicate keys on both sides.
        for d in 0..50i32 {
            for k in 0..5i32 {
                inner.push(vec![Datum::Int4(k * 7), Datum::Text(format!("dup-in-{k}-{d}"))]);
            }
        }
        // NULL keys on inner side.
        for n in 0..20i32 {
            inner.push(vec![Datum::Null, Datum::Text(format!("null-in-{n}"))]);
        }
        // Outer rows: overlapping, disjoint, duplicate, and NULL keys.
        for i in (0..3000i32).step_by(2) {
            outer.push(vec![Datum::Int4(i), Datum::Text(format!("outer-{i:05}-payload"))]);
        }
        for d in 0..10i32 {
            outer.push(vec![Datum::Int4(7), Datum::Text(format!("dup-out-{d}"))]);
        }
        for n in 0..15i32 {
            outer.push(vec![Datum::Null, Datum::Text(format!("null-out-{n}"))]);
        }
        (outer, inner)
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn multi_batch_spill_matches_unspilled_for_all_join_types() -> Result<()> {
        let (outer, inner) = spill_dataset();
        let all_types = [
            JoinType::Inner,
            JoinType::Left,
            JoinType::Right,
            JoinType::Full,
            JoinType::Semi,
            JoinType::Anti,
            JoinType::RightSemi,
            JoinType::RightAnti,
        ];
        for jt in all_types {
            let mut unspilled_op = join(jt, outer.clone(), inner.clone(), None)?;
            unspilled_op.hash_mem_limit = Some(64 << 20);
            let expected = with_executor(|ex| drain(&mut unspilled_op, ex))?;
            assert!(
                unspilled_op.spill.as_ref().is_some_and(|s| s.nbatch == 1),
                "unspilled run unexpectedly spilled for {jt:?}"
            );

            let mut spilled_op = join(jt, outer.clone(), inner.clone(), None)?;
            // Exercise work_mem = '64kB' with multiplier 1.0 (hash_mem = 64 KiB) via ExecContext GUC.
            let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled_op, ex))?;
            let report = spilled_op.scan_counters().hash_table.expect("spilled hash_table report");
            assert!(report.batches > 1, "expected batches > 1 for {jt:?}, got {}", report.batches);
            assert_eq!(report.first_batches, 1, "expected original_batches == 1 for {jt:?}");
            assert!(report.kilobytes > 0, "expected peak_memory_kb > 0 for {jt:?}");
            assert_eq!(
                sorted_rows(got),
                sorted_rows(expected),
                "row parity mismatch for spilled {jt:?} (batches={})",
                report.batches
            );
            assert_eq!(
                spilled_op.spill.as_ref().map(|s| s.disk.current_bytes()),
                Some(0),
                "temp spill files were not cleaned up for {jt:?}"
            );
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn multi_batch_spill_handles_skew_and_all_null_keys() -> Result<()> {
        // Heavy skew interleaved with distinct keys: must spill cleanly with batches > 1 and
        // preserve every duplicate and NULL-key row.
        let mut inner = Vec::with_capacity(2500);
        for i in 0..2000i32 {
            inner.push(vec![Datum::Int4(42), Datum::Text(format!("skew-{i:04}-xxxxxxxxxxxxxxxx"))]);
            if i % 4 == 0 {
                let k = 1000 + i;
                inner.push(vec![Datum::Int4(k), Datum::Text(format!("dist-{k:04}-yyyyyyyyyyyyyyyy"))]);
            }
        }
        let outer = vec![
            vec![Datum::Int4(42), Datum::Text("probe-skew".into())],
            vec![Datum::Int4(1040), Datum::Text("probe-dist".into())],
            vec![Datum::Int4(9999), Datum::Text("probe-miss".into())],
            vec![Datum::Null, Datum::Text("probe-null".into())],
        ];
        for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::RightAnti] {
            let mut unspilled = join(jt, outer.clone(), inner.clone(), None)?;
            unspilled.hash_mem_limit = Some(64 << 20);
            let want = with_executor(|ex| drain(&mut unspilled, ex))?;

            let mut spilled = join(jt, outer.clone(), inner.clone(), None)?;
            let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
            let report = spilled.scan_counters().hash_table.expect("spill report");
            assert!(report.batches > 1, "expected skew run to spill for {jt:?}");
            assert_eq!(sorted_rows(got), sorted_rows(want), "skew mismatch for {jt:?}");
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
        }

        // All-leading skew followed by distinct keys: PG disables growth when a split makes no
        // progress, terminating cleanly with exact parity.
        let mut leading_skew = Vec::with_capacity(2200);
        for i in 0..2000i32 {
            leading_skew.push(vec![Datum::Int4(42), Datum::Text(format!("lead-{i:04}-xxxxxxxx"))]);
        }
        for i in 1000..1200i32 {
            leading_skew.push(vec![Datum::Int4(i), Datum::Text(format!("tail-{i:04}-yyyyyyyy"))]);
        }
        let mut unspilled = join(JoinType::Full, outer.clone(), leading_skew.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;
        let mut guarded = join(JoinType::Full, outer, leading_skew, None)?;
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut guarded, ex))?;
        assert_eq!(sorted_rows(got), sorted_rows(want));
        assert_eq!(guarded.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));

        // All NULL inner keys: cannot be partitioned across batches, must terminate cleanly
        // and never lose unmatched NULL-key rows.
        let null_inner: Vec<Row> = (0..1500i32)
            .map(|i| vec![Datum::Null, Datum::Text(format!("null-inner-{i:04}-payload"))])
            .collect();
        let null_outer = vec![
            vec![Datum::Null, Datum::Text("null-outer".into())],
            vec![Datum::Int4(1), Datum::Text("non-null-outer".into())],
        ];
        for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::Anti, JoinType::RightAnti] {
            let mut unspilled = join(jt, null_outer.clone(), null_inner.clone(), None)?;
            unspilled.hash_mem_limit = Some(64 << 20);
            let want = with_executor(|ex| drain(&mut unspilled, ex))?;

            let mut spilled = join(jt, null_outer.clone(), null_inner.clone(), None)?;
            let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
            assert_eq!(sorted_rows(got), sorted_rows(want), "all-null mismatch for {jt:?}");
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn multi_batch_spill_rescan_replays_exact_rows_and_tracks_builds() -> Result<()> {
        let (outer, inner) = spill_dataset();
        for jt in [JoinType::Inner, JoinType::Left, JoinType::Full, JoinType::RightAnti] {
            let mut unspilled = join(jt, outer.clone(), inner.clone(), None)?;
            unspilled.hash_mem_limit = Some(64 << 20);
            let want = with_executor(|ex| drain(&mut unspilled, ex))?;

            let mut spilled = join(jt, outer.clone(), inner.clone(), None)?;
            with_work_mem("64kB", "1.0", |ex| {
                let first = drain(&mut spilled, ex)?;
                let r1 = spilled.scan_counters().hash_table.expect("report 1");
                assert!(r1.batches > 1, "first run did not spill for {jt:?}");
                assert_eq!(r1.builds, 1);
                assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));

                spilled.rescan(ex, &[])?;
                let second = drain(&mut spilled, ex)?;
                let r2 = spilled.scan_counters().hash_table.expect("report 2");
                assert!(r2.batches > 1, "second run did not spill for {jt:?}");
                assert_eq!(r2.builds, 2, "rescan should accumulate builds for {jt:?}");
                assert_eq!(sorted_rows(first), sorted_rows(want.clone()), "first mismatch for {jt:?}");
                assert_eq!(sorted_rows(second), sorted_rows(want), "second mismatch for {jt:?}");
                assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
                Ok(())
            })?;
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn multi_batch_spill_with_residual_qual_and_work_mem_multiplier() -> Result<()> {
        let inner: Vec<Row> = (0..3000i32)
            .map(|i| vec![Datum::Int4(i), Datum::Bool(i % 2 == 0)])
            .collect();
        let outer: Vec<Row> = (0..3000i32)
            .map(|i| vec![Datum::Int4(i), Datum::Bool(i % 3 == 0)])
            .collect();
        // Combined row is [outer key, outer flag, inner key, inner flag]; qual = inner flag.
        let qual = Some(BoundExpr::input_ref(3, TypeId::BOOL));
        for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full, JoinType::Semi, JoinType::Anti] {
            let mut unspilled = join(jt, outer.clone(), inner.clone(), qual.clone())?;
            unspilled.hash_mem_limit = Some(64 << 20);
            let want = with_executor(|ex| drain(&mut unspilled, ex))?;

            let mut spilled = join(jt, outer.clone(), inner.clone(), qual.clone())?;
            let got = with_work_mem("64kB", "2.0", |ex| drain(&mut spilled, ex))?;
            let report = spilled.scan_counters().hash_table.expect("report");
            assert!(report.batches > 1, "expected batches > 1 with 64kB * 2.0 for {jt:?}");
            assert_eq!(sorted_rows(got), sorted_rows(want), "qual mismatch for {jt:?}");
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
        }
        Ok(())
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn multi_batch_spill_empty_batch_zero_and_dynamic_resplit() -> Result<()> {
        // Construct inner keys that all hash to batch != 0 when nbatch = 4, leaving batch 0 empty.
        let nbuckets = 1024usize;
        let mut inner = Vec::new();
        let mut outer = Vec::new();
        let mut k = 0i32;
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        while inner.len() < 120 {
            let encoded = encode_key_vec(&env, &[KeyColumn::asc(TypeId::INT4)], &[Datum::Int4(k)])?;
            let h = hash_bytes_u32(&encoded);
            if batch_of(h, nbuckets, 4) != 0 {
                inner.push(vec![Datum::Int4(k), Datum::Text(format!("inner-{k}"))]);
                if inner.len() % 2 == 0 {
                    outer.push(vec![Datum::Int4(k), Datum::Text(format!("outer-{k}"))]);
                }
            }
            k += 1;
        }
        // Verify batch_of doubling invariant: moving from 2->4 only keeps b or moves to b+2.
        for h in [0u32, 1, 7, 42, 0xdead_beef, u32::MAX] {
            let b2 = batch_of(h, nbuckets, 2);
            let b4 = batch_of(h, nbuckets, 4);
            assert!(b4 == b2 || b4 == b2 + 2, "hash {h}: b2={b2}, b4={b4}");
        }
        // NULL key hash (0) always lands in batch 0 regardless of nbatch.
        for nb in [1, 2, 4, 8, 16, 64] {
            assert_eq!(batch_of(0, nbuckets, nb), 0);
        }

        // Run a large Inner join that forces multiple doublings (including secondary splits during
        // advance_batch) and verify exact parity vs unspilled.
        let mut big_inner: Vec<Row> = inner;
        let mut big_outer: Vec<Row> = outer;
        for i in 10_000..14_000i32 {
            big_inner.push(vec![Datum::Int4(i), Datum::Text(format!("big-i-{i:05}-padding-text"))]);
            if i % 3 == 0 {
                big_outer.push(vec![Datum::Int4(i), Datum::Text(format!("big-o-{i:05}-padding-text"))]);
            }
        }
        let mut unspilled = join(JoinType::Inner, big_outer.clone(), big_inner.clone(), None)?;
        unspilled.hash_mem_limit = Some(64 << 20);
        let want = with_executor(|ex| drain(&mut unspilled, ex))?;

        let mut spilled = join(JoinType::Inner, big_outer, big_inner, None)?;
        let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
        let report = spilled.scan_counters().hash_table.expect("report");
        assert!(report.batches >= 4, "expected >= 4 batches, got {}", report.batches);
        assert_eq!(sorted_rows(got), sorted_rows(want));
        assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
        Ok(())
    }

    #[test]
    fn direct_projection_matches_full_join_and_spill_semantics() -> Result<()> {
        let outer = vec![int_row(Some(1), 10), int_row(Some(1), 11), int_row(Some(3), 12), int_row(None, 13)];
        let inner = vec![int_row(Some(1), 20), int_row(Some(1), 21), int_row(Some(2), 22), int_row(None, 23)];

        // Project (inner.payload [slot 3], outer.payload [slot 1]).
        let proj_both = ProjSlot::compile(
            &[BoundExpr::input_ref(3, TypeId::INT4), BoundExpr::input_ref(1, TypeId::INT4)],
            2,
            2,
        )
        .expect("proj_both");
        assert_eq!(proj_both, vec![ProjSlot::FromInner(1), ProjSlot::FromOuter(1)]);
        // Out-of-range or non-InputRef falls back to None.
        assert!(ProjSlot::compile(&[BoundExpr::input_ref(4, TypeId::INT4)], 2, 2).is_none());
        assert!(ProjSlot::compile(&[BoundExpr::bool_const(true)], 2, 2).is_none());

        for jt in [JoinType::Inner, JoinType::Left, JoinType::Right, JoinType::Full] {
            let mut full_op = join(jt, outer.clone(), inner.clone(), None)?;
            let want: Vec<Row> = with_executor(|ex| drain(&mut full_op, ex))?
                .into_iter()
                .map(|r| vec![r[3].clone(), r[1].clone()])
                .collect();
            let mut proj_op = join(jt, outer.clone(), inner.clone(), None)?;
            proj_op.proj = Some(proj_both.clone());
            let got = with_executor(|ex| drain(&mut proj_op, ex))?;
            assert_eq!(got, want, "direct projection mismatch for {jt:?}");
        }

        // Semi and Anti project from outer slots only.
        let proj_outer = ProjSlot::compile(&[BoundExpr::input_ref(1, TypeId::INT4)], 2, 2).expect("proj_outer");
        for jt in [JoinType::Semi, JoinType::Anti] {
            let mut full_op = join(jt, outer.clone(), inner.clone(), None)?;
            let want: Vec<Row> = with_executor(|ex| drain(&mut full_op, ex))?
                .into_iter()
                .map(|r| vec![r[1].clone()])
                .collect();
            let mut proj_op = join(jt, outer.clone(), inner.clone(), None)?;
            proj_op.proj = Some(proj_outer.clone());
            let got = with_executor(|ex| drain(&mut proj_op, ex))?;
            assert_eq!(got, want, "direct projection mismatch for {jt:?}");
        }

        // Multi-batch disk spill with direct projection.
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (so, si) = spill_dataset();
            let mut unproj = join(JoinType::Inner, so.clone(), si.clone(), None)?;
            unproj.hash_mem_limit = Some(64 << 20);
            let want: Vec<Row> = with_executor(|ex| drain(&mut unproj, ex))?
                .into_iter()
                .map(|r| vec![r[3].clone(), r[1].clone()])
                .collect();

            let mut spilled = join(JoinType::Inner, so, si, None)?;
            spilled.proj = Some(proj_both);
            let got = with_work_mem("64kB", "1.0", |ex| drain(&mut spilled, ex))?;
            assert!(spilled.scan_counters().hash_table.expect("report").batches > 1);
            assert_eq!(sorted_rows(got), sorted_rows(want));
            assert_eq!(spilled.spill.as_ref().map(|s| s.disk.current_bytes()), Some(0));
        }
        Ok(())
    }

    fn drain_into(op: &mut HashJoinOp, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while op.next_into(ex, &mut buf)? {
            out.push(buf.clone());
        }
        Ok(out)
    }

    #[test]
    fn next_into_matches_next_across_all_join_types_and_reuses_buffers() -> Result<()> {
        let all_types = [
            JoinType::Inner,
            JoinType::Left,
            JoinType::Right,
            JoinType::Full,
            JoinType::Semi,
            JoinType::Anti,
            JoinType::RightSemi,
            JoinType::RightAnti,
        ];
        let outer = vec![
            flag_row(Some(1), true),
            flag_row(Some(1), false),
            flag_row(Some(2), true),
            flag_row(Some(3), false),
            flag_row(None, true),
        ];
        let inner = vec![
            flag_row(Some(1), true),
            flag_row(Some(1), false),
            flag_row(Some(2), false),
            flag_row(Some(4), true),
            flag_row(None, false),
        ];
        let quals = [None, Some(BoundExpr::input_ref(3, TypeId::BOOL))];
        for jt in all_types {
            for qual in &quals {
                let mut via_next = join(jt, outer.clone(), inner.clone(), qual.clone())?;
                let want = with_executor(|ex| drain(&mut via_next, ex))?;
                let mut via_into = join(jt, outer.clone(), inner.clone(), qual.clone())?;
                with_executor(|ex| {
                    let first = drain_into(&mut via_into, ex)?;
                    assert_eq!(first, want, "next_into mismatch for {jt:?} qual={qual:?}");
                    via_into.rescan(ex, &[])?;
                    let second = drain_into(&mut via_into, ex)?;
                    assert_eq!(second, want, "rescan next_into mismatch for {jt:?} qual={qual:?}");
                    Ok(())
                })?;
            }
        }
        // Verify zero reallocation on the hot LocalInt Inner no-qual path after warmup row.
        let hot_outer: Vec<Row> = (0..100i32).map(|i| int_row(Some(i), i)).collect();
        let hot_inner: Vec<Row> = (0..100i32).map(|i| int_row(Some(i), i * 10)).collect();
        let mut hot = join(JoinType::Inner, hot_outer, hot_inner, None)?;
        with_executor(|ex| {
            let mut buf = Vec::with_capacity(4);
            let mut count = 0usize;
            let mut prev_ptr = std::ptr::null();
            let mut prev_probe_ptr = std::ptr::null();
            while hot.next_into(ex, &mut buf)? {
                count += 1;
                if count >= 2 {
                    // Two pre-sized buffers alternate via swap with zero reallocations.
                    let cur = buf.as_ptr();
                    if count == 2 {
                        prev_ptr = cur;
                    } else if count == 3 {
                        prev_probe_ptr = cur;
                    } else {
                        assert!(cur == prev_ptr || cur == prev_probe_ptr, "unexpected realloc on row {count}");
                    }
                }
            }
            assert_eq!(count, 100);
            Ok(())
        })?;
        Ok(())
    }
}
