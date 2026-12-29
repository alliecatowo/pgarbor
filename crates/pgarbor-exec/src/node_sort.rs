//! `Sort` and `Limit` operators (lease EXE-23, north-star). PG: `nodeSort.c`, `nodeLimit.c`.
//!
//! ## Sort
//! Blocking: on the first `next` drain the input, then emit in key order. Keys = `SortKeyRt::from_spec`
//! of `keys` (evaluated ONCE per row), compared with `sortutil::compare_keys`; `sortutil::sort_rows` for
//! the full sort. With `limit: Some(n)` (top-N: offset already added) keep only the best `n` rows with
//! `sortutil::TopN`. Output row = input row. `rescan(params)`: if `ex.epoch()` is unchanged since the
//! sort was done and the input is parameter-independent re-emit from the start without re-reading;
//! otherwise rescan the input and sort again.
//!
//! ## Limit
//! `count`/`offset` expressions are evaluated ONCE per scan over the empty row (`Param`/`Const`/stable):
//! `count` NULL = no limit; `offset` NULL = 0; negative `count` -> `error::limit_negative()` (2201W),
//! negative `offset` -> `error::offset_negative()` (2201X) (checked when the scan starts, before the
//! first row). Skip `offset` rows, then emit up to `count` rows. `count == 0` must NOT pull any input
//! row. `with_ties`: after `count` rows continue emitting while the next input row's `ties_keys` values
//! are equal (`compare_keys` == Equal) to the LAST emitted row's (input is sorted by them); `count == 0`
//! with ties emits nothing. Output row = input row. Int8 limit values (`Datum::Int8`).
use std::cmp::Ordering;

use pgarbor_common::{PgError, Result};
use pgarbor_plan::explain_fmt::{ScanCounters, SortMethod, SortReport, Space};
use pgarbor_plan::plan::{LimitNode, PlanNode, SortNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::error;
use crate::eval::eval;
use crate::memory_model::work_mem;
use crate::runtime::{Executor, Row, RowPosition, RowSource, Walk};
use crate::sort_space::SortSpace;
use crate::sortutil::{compare_keys, eval_keys, sort_rows, SortKeyRt, TopN};
use crate::spill::{estimate_row_bytes, tuplesort_merge_order, SpillDiskUsage, SpillRunReader, SpillRunWriter};

/// 8-byte compact sort key entry for non-null 32-bit scalar keys (`int2`/`int4`/`bool`).
#[derive(Clone, Copy)]
struct ScalarEntry32 {
    key: u32,
    idx: u32,
}

/// Compact sort key entry used by the single-column scalar fast path.
/// 16 bytes (`8 + 4 + 1 + 3 pad`) for cache-friendly sorting.
#[derive(Clone, Copy)]
struct ScalarEntry {
    key: u64,
    idx: u32,
    null_rank: u8,
}

#[derive(Clone, Copy)]
enum ScalarKind {
    Int2,
    Int4,
    Int8,
    Float8,
    Bool,
}

impl ScalarKind {
    fn from_type(ty: TypeId) -> Option<Self> {
        match ty.oid {
            oids::INT2 => Some(Self::Int2),
            oids::INT4 => Some(Self::Int4),
            oids::INT8 => Some(Self::Int8),
            oids::FLOAT8 => Some(Self::Float8),
            oids::BOOL => Some(Self::Bool),
            _ => None,
        }
    }
}

/// Convert an `f64` into an order-preserving `u64` matching PostgreSQL `float8_cmp_internal`:
/// `-Inf < ... < -0.0 == +0.0 < ... < +Inf < NaN` (all NaNs equal).
#[inline]
fn float8_order_key(v: f64) -> u64 {
    if v.is_nan() {
        return u64::MAX;
    }
    if v == 0.0 {
        return 1u64 << 63;
    }
    let bits = v.to_bits();
    if bits >> 63 != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    }
}

/// Convert a signed `i64` into an order-preserving `u64` (`i64::MIN -> 0`, `i64::MAX -> u64::MAX`).
#[inline]
fn i64_order_key(v: i64) -> u64 {
    (v as u64) ^ (1u64 << 63)
}

/// Convert a signed `i32` into an order-preserving `u32` (`i32::MIN -> 0`, `i32::MAX -> u32::MAX`).
#[inline]
fn i32_order_key(v: i32) -> u32 {
    (v as u32) ^ (1u32 << 31)
}

/// Fast path for non-null 32-bit scalar keys (`int2`/`int4`/`bool`) using 8-byte entries.
/// Returns `Ok(true)` if sorted, `Ok(false)` if a NULL was seen (caller falls back to 16-byte path),
/// or `Err(())` if a row was missing/mismatched type.
fn try_fast_scalar32_nonnull(
    kind: ScalarKind,
    col_idx: usize,
    descending: bool,
    rows: &mut Vec<Row>,
) -> std::result::Result<bool, ()> {
    let mut entries: Vec<ScalarEntry32> = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let Some(datum) = row.get(col_idx) else {
            return Err(());
        };
        let raw_key = match (kind, datum) {
            (_, Datum::Null) => return Ok(false),
            (ScalarKind::Int2, Datum::Int2(v)) => i32_order_key(i32::from(*v)),
            (ScalarKind::Int4, Datum::Int4(v)) => i32_order_key(*v),
            (ScalarKind::Bool, Datum::Bool(v)) => u32::from(*v),
            _ => return Err(()),
        };
        let ord_key = if descending { !raw_key } else { raw_key };
        entries.push(ScalarEntry32 { key: ord_key, idx: i as u32 });
    }
    entries.sort_unstable_by_key(|e| e.key);
    let mut src = std::mem::take(rows);
    rows.reserve(entries.len());
    for e in entries {
        rows.push(std::mem::take(&mut src[e.idx as usize]));
    }
    Ok(true)
}

/// Fast in-memory sort for a single scalar `InputRef` key (`int2`/`int4`/`int8`/`float8`/`bool`,
/// no custom `USING` operator or collation). Returns `false` (leaving `rows` intact) if not eligible.
fn try_fast_scalar_sort(keys: &[SortKeyRt], rows: &mut Vec<Row>) -> bool {
    if keys.len() != 1 || rows.len() > u32::MAX as usize {
        return false;
    }
    let key = &keys[0];
    if key.using_op.is_some() || key.collation != 0 {
        return false;
    }
    let Some(kind) = ScalarKind::from_type(key.ty) else {
        return false;
    };
    let ExprKind::InputRef(col) = key.expr.kind else {
        return false;
    };
    let col_idx = col as usize;
    if rows.len() <= 1 {
        return rows.first().is_none_or(|r| col_idx < r.len());
    }
    let descending = key.descending;
    if matches!(kind, ScalarKind::Int2 | ScalarKind::Int4 | ScalarKind::Bool) {
        match try_fast_scalar32_nonnull(kind, col_idx, descending, rows) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(()) => return false,
        }
    }
    let null_ord: u8 = if key.nulls_first { 0 } else { 2 };

    let mut entries: Vec<ScalarEntry> = Vec::with_capacity(rows.len());
    let mut has_nulls = false;
    for (i, row) in rows.iter().enumerate() {
        let Some(datum) = row.get(col_idx) else {
            return false;
        };
        let (null_rank, raw_key) = match (kind, datum) {
            (_, Datum::Null) => {
                has_nulls = true;
                (null_ord, 0)
            }
            (ScalarKind::Int2, Datum::Int2(v)) => (1, i64_order_key(i64::from(*v))),
            (ScalarKind::Int4, Datum::Int4(v)) => (1, i64_order_key(i64::from(*v))),
            (ScalarKind::Int8, Datum::Int8(v)) => (1, i64_order_key(*v)),
            (ScalarKind::Bool, Datum::Bool(v)) => (1, u64::from(*v)),
            (ScalarKind::Float8, Datum::Float8(v)) => (1, float8_order_key(*v)),
            _ => return false,
        };
        let ord_key = if null_rank == 1 && descending { !raw_key } else { raw_key };
        entries.push(ScalarEntry { key: ord_key, idx: i as u32, null_rank });
    }

    if has_nulls {
        entries.sort_unstable_by_key(|e| (e.null_rank, e.key));
    } else {
        entries.sort_unstable_by_key(|e| e.key);
    }

    let mut src = std::mem::take(rows);
    rows.reserve(entries.len());
    for e in entries {
        rows.push(std::mem::take(&mut src[e.idx as usize]));
    }
    true
}

/// One active run head in a k-way external merge min-heap.
struct MergeEntry {
    keys: Vec<Datum>,
    row: Row,
    run_idx: usize,
}

/// Spilled sort output backed by temporary run files.
enum SpilledSort {
    /// Materialized single sorted run on disk (PG `TSS_SORTEDONTAPE`), supporting rewind and backward scroll.
    SingleRun { reader: SpillRunReader, at_end: bool },
    /// Live k-way merge over the final pass runs (PG `TSS_FINALMERGE`).
    FinalMerge { readers: Vec<SpillRunReader>, heap: Vec<MergeEntry>, finished: bool },
}

/// PG `tuplesort_heap_insert`: push `entry` into the min-heap keyed by `sort`.
fn merge_heap_insert(ex: &mut Executor, sort: &[SortKeyRt], heap: &mut Vec<MergeEntry>, entry: MergeEntry) -> Result<()> {
    heap.push(entry);
    let mut at = heap.len() - 1;
    while at > 0 {
        let parent = (at - 1) / 2;
        if compare_keys(ex, sort, &heap[at].keys, &heap[parent].keys)? != Ordering::Less {
            break;
        }
        heap.swap(at, parent);
        at = parent;
    }
    Ok(())
}

/// Restore min-heap order starting at index 0 (PG `tuplesort_heap_compact` / sift-down).
fn merge_heap_sift_down(ex: &mut Executor, sort: &[SortKeyRt], heap: &mut [MergeEntry]) -> Result<()> {
    let mut at = 0;
    loop {
        let mut child = 2 * at + 1;
        if child >= heap.len() {
            break;
        }
        if child + 1 < heap.len()
            && compare_keys(ex, sort, &heap[child + 1].keys, &heap[child].keys)? == Ordering::Less
        {
            child += 1;
        }
        if compare_keys(ex, sort, &heap[child].keys, &heap[at].keys)? != Ordering::Less {
            break;
        }
        heap.swap(at, child);
        at = child;
    }
    Ok(())
}

/// PG `tuplesort_heap_replace_top`: replace the root and sift down, returning the old root.
fn merge_heap_replace_top(
    ex: &mut Executor,
    sort: &[SortKeyRt],
    heap: &mut [MergeEntry],
    entry: MergeEntry,
) -> Result<MergeEntry> {
    let old = std::mem::replace(&mut heap[0], entry);
    merge_heap_sift_down(ex, sort, heap)?;
    Ok(old)
}

/// PG `tuplesort_heap_delete_top`: remove and return the root, restoring min-heap order.
fn merge_heap_delete_top(ex: &mut Executor, sort: &[SortKeyRt], heap: &mut Vec<MergeEntry>) -> Result<Option<MergeEntry>> {
    if heap.is_empty() {
        return Ok(None);
    }
    let old = heap.swap_remove(0);
    if !heap.is_empty() {
        merge_heap_sift_down(ex, sort, heap)?;
    }
    Ok(Some(old))
}

/// PG `beginmerge`: seed the merge heap with the first row of each active run reader.
fn begin_merge(ex: &mut Executor, sort: &[SortKeyRt], readers: &mut [SpillRunReader]) -> Result<Vec<MergeEntry>> {
    let mut heap = Vec::with_capacity(readers.len());
    for (run_idx, reader) in readers.iter_mut().enumerate() {
        if let Some(row) = reader.next()? {
            let keys = eval_keys(ex, sort, &row)?;
            merge_heap_insert(ex, sort, &mut heap, MergeEntry { keys, row, run_idx })?;
        }
    }
    Ok(heap)
}

/// Pull the next row from a live k-way merge heap, refilling from that run's reader.
fn merge_next(
    ex: &mut Executor,
    sort: &[SortKeyRt],
    readers: &mut [SpillRunReader],
    heap: &mut Vec<MergeEntry>,
) -> Result<Option<Row>> {
    let Some(top_idx) = heap.first().map(|e| e.run_idx) else {
        return Ok(None);
    };
    let next_row = readers[top_idx].next()?;
    let popped = match next_row {
        Some(row) => {
            let keys = eval_keys(ex, sort, &row)?;
            merge_heap_replace_top(ex, sort, heap, MergeEntry { keys, row, run_idx: top_idx })?
        }
        None => match merge_heap_delete_top(ex, sort, heap)? {
            Some(entry) => entry,
            None => return Ok(None),
        },
    };
    Ok(Some(popped.row))
}

/// Sort operator state (module docs).
struct SortOp {
    /// The locks of each input row, when the input locks rows. Buffered rows then end in a slot with
    /// their index here.
    locks: Vec<Vec<RowPosition>>,
    /// The locks of the row returned last.
    current: Option<Vec<RowPosition>>,
    input: Box<dyn RowSource>,
    keys: Vec<SortKeyRt>,
    /// Top-N bound (`SortNode::limit`), converted to `usize`.
    limit: Option<usize>,
    /// Sorted output of the current pass when kept in memory; valid when `filled` and `spilled.is_none()`.
    rows: Vec<Row>,
    /// Sorted output when the sort spilled to temporary disk runs.
    spilled: Option<SpilledSort>,
    /// Peak/current disk bytes used by temporary runs of the current pass.
    spill_disk: SpillDiskUsage,
    /// Whether the parent may read the sorted output more than once.
    rewinds: bool,
    /// Whether backward reading (`prev`) was requested via `read_both_ways`.
    scrollable: bool,
    /// Which of `rows` was returned last.
    walk: Walk,
    filled: bool,
    /// Epoch observed when `rows` was built.
    filled_epoch: u64,
    /// Whether the pass that built `rows` had no parameters.
    filled_no_params: bool,
    /// Whether the current pass has no parameters (set by `rescan`; true before the first rescan).
    cur_no_params: bool,
    ticks: u32,
    /// With statistics: the types of a row, and whether the parent reads the result more than once.
    measured: Option<(Vec<TypeId>, bool)>,
    report: Option<SortReport>,
}

impl SortOp {
    fn input_locks(&self) -> Vec<RowPosition> {
        let mut all = Vec::new();
        self.input.positions(&mut all);
        all.retain(|p| p.locked);
        all
    }

    /// Note which rows an input row locked.
    fn note_locks(&mut self, locking: bool, row: &mut Row) {
        if locking {
            row.push(Datum::Int8(self.locks.len() as i64));
            self.locks.push(self.input_locks());
        }
    }

    /// Count a row in `space`, which is given up where the size of a row is not known.
    fn measure(&self, ex: &mut Executor, space: &mut Option<SortSpace>, keys: &[Datum], row: &[Datum]) -> Result<()> {
        if let Some(counted) = space {
            if !counted.add(ex, &self.keys, keys, row)? {
                *space = None;
            }
        }
        Ok(())
    }

    /// PG `dumptuples`: sort the accumulated in-memory buffer and write it as a new run on disk.
    fn spill_run(
        &mut self,
        ex: &mut Executor,
        buf: &mut Vec<Row>,
        buf_bytes: &mut usize,
        runs: &mut Vec<SpillRunReader>,
    ) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        if buf.len() < 64 || !try_fast_scalar_sort(&self.keys, buf) {
            sort_rows(ex, &self.keys, buf)?;
        }
        let mut writer = SpillRunWriter::create(self.spill_disk.clone(), false)?;
        for row in buf.drain(..) {
            ex.tick(&mut self.ticks)?;
            writer.push(&row)?;
        }
        runs.push(writer.finish()?);
        *buf_bytes = 0;
        Ok(())
    }

    /// PG `mergeonerun`: merge a slice of input runs into one new run file.
    fn merge_runs_to_file(
        &mut self,
        ex: &mut Executor,
        mut inputs: Vec<SpillRunReader>,
        random_access: bool,
    ) -> Result<SpillRunReader> {
        let mut heap = begin_merge(ex, &self.keys, &mut inputs)?;
        let mut writer = SpillRunWriter::create(self.spill_disk.clone(), random_access)?;
        while let Some(row) = merge_next(ex, &self.keys, &mut inputs, &mut heap)? {
            ex.tick(&mut self.ticks)?;
            writer.push(&row)?;
        }
        // `inputs` are dropped on return, immediately reclaiming their temp files.
        writer.finish()
    }

    /// PG `mergeruns`: reduce `runs` via balanced k-way merge passes into either a single
    /// materialized run (`ExternalSort`) or a live final merge (`ExternalMerge`).
    fn merge_all_runs(&mut self, ex: &mut Executor, mut runs: Vec<SpillRunReader>, allowed_mem: usize) -> Result<SpilledSort> {
        let max_tapes = tuplesort_merge_order(allowed_mem);
        while runs.len() > max_tapes {
            let take = max_tapes.min(runs.len());
            let batch: Vec<SpillRunReader> = runs.drain(..take).collect();
            let merged = self.merge_runs_to_file(ex, batch, false)?;
            runs.push(merged);
        }
        if self.rewinds || self.scrollable || runs.len() <= 1 {
            let reader = if runs.len() == 1 && !self.scrollable {
                match runs.pop() { Some(r) => r, None => SpillRunWriter::create(self.spill_disk.clone(), false)?.finish()? }
            } else {
                self.merge_runs_to_file(ex, runs, self.scrollable)?
            };
            Ok(SpilledSort::SingleRun { reader, at_end: false })
        } else {
            let heap = begin_merge(ex, &self.keys, &mut runs)?;
            Ok(SpilledSort::FinalMerge { readers: runs, heap, finished: false })
        }
    }

    /// Pop lock position marker from a returned row when the input locks rows.
    fn finish_row_locks(&mut self, row: &mut Row) -> Result<()> {
        if !self.locks.is_empty() {
            let noted = match row.pop() {
                Some(Datum::Int8(i)) => self.locks.get(i as usize).cloned(),
                _ => None,
            };
            self.current = Some(noted.ok_or_else(|| PgError::internal("sorted row lost its row locks"))?);
        }
        Ok(())
    }

    /// Drain the input and sort it into `rows` (or `spilled` when exceeding `work_mem`).
    fn fill(&mut self, ex: &mut Executor) -> Result<()> {
        let limit = self.limit;
        let locking = !self.input_locks().is_empty();
        self.locks.clear();
        self.spilled = None;
        self.spill_disk = SpillDiskUsage::from_context(ex.cx);
        let allowed_mem = work_mem(ex.cx).max(64 << 10);
        let mut space = self
            .measured
            .as_ref()
            .map(|(types, rewinds)| SortSpace::new(ex.cx, types.clone(), limit.map(|n| n as u64), *rewinds));
        let mut rows: Vec<Row> = Vec::new();
        match limit {
            None => {
                let mut all: Vec<Row> = Vec::new();
                let mut buf_bytes: usize = 0;
                let mut runs: Vec<SpillRunReader> = Vec::new();
                while let Some(mut row) = self.input.next(ex)? {
                    ex.tick(&mut self.ticks)?;
                    self.measure(ex, &mut space, &[], &row)?;
                    buf_bytes = buf_bytes.saturating_add(estimate_row_bytes(&row));
                    self.note_locks(locking, &mut row);
                    all.push(row);
                    if cfg!(not(target_arch = "wasm32")) && buf_bytes > allowed_mem && all.len() > 1 {
                        self.spill_run(ex, &mut all, &mut buf_bytes, &mut runs)?;
                    }
                }
                if runs.is_empty() {
                    if all.len() < 64 || !try_fast_scalar_sort(&self.keys, &mut all) {
                        sort_rows(ex, &self.keys, &mut all)?;
                    }
                    rows = all;
                } else {
                    if !all.is_empty() {
                        self.spill_run(ex, &mut all, &mut buf_bytes, &mut runs)?;
                    }
                    let spilled = self.merge_all_runs(ex, runs, allowed_mem)?;
                    self.spill_disk.flush_logs(ex.cx.se.services);
                    self.spilled = Some(spilled);
                }
            }
            Some(n) => {
                let mut top = TopN::new(n);
                while let Some(mut row) = self.input.next(ex)? {
                    ex.tick(&mut self.ticks)?;
                    let kv = eval_keys(ex, &self.keys, &row)?;
                    self.measure(ex, &mut space, &kv, &row)?;
                    self.note_locks(locking, &mut row);
                    top.push(ex, &self.keys, kv, row)?;
                }
                rows = top.into_sorted(ex, &self.keys)?;
            }
        }
        let simulated = space.map(SortSpace::finish);
        self.report = if self.measured.is_some() && self.spill_disk.used_disk() {
            match simulated {
                Some(r) if r.space.disk => Some(r),
                _ => {
                    let method = match &self.spilled {
                        Some(SpilledSort::SingleRun { .. }) => SortMethod::ExternalSort,
                        _ => SortMethod::ExternalMerge,
                    };
                    Some(SortReport {
                        method,
                        space: Space { disk: true, kilobytes: self.spill_disk.peak_block_kilobytes() },
                    })
                }
            }
        } else {
            simulated
        };
        self.rows = rows;
        self.walk = Walk::default();
        self.filled = true;
        self.filled_epoch = ex.epoch();
        self.filled_no_params = self.cur_no_params;
        Ok(())
    }

    /// True if the last pass produced spilled disk storage.
    #[cfg(test)]
    pub(crate) fn did_spill(&self) -> bool {
        self.spill_disk.peak_bytes() > 0
    }

    #[cfg(test)]
    pub(crate) fn spill_peak_kilobytes(&self) -> u64 {
        self.spill_disk.peak_block_kilobytes()
    }
}

impl RowSource for SortOp {
    /// Locked rows alone: PG locks above a sort, while a scan below one is out of a cursor's reach.
    fn positions(&self, out: &mut Vec<RowPosition>) {
        match &self.current {
            Some(locks) => out.extend(locks),
            None => out.extend(self.input_locks().into_iter().map(|p| RowPosition { rowid: None, ..p })),
        }
    }

    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        if !self.filled || self.spilled.is_some() || self.rows.is_empty() {
            return;
        }
        // Model PG 18.7 `BumpContext` (`src/backend/utils/mmgr/bump.c`, `tuplesort.c` "Caller tuples"):
        // dedicated blocks for chunks exceeding `allocChunkLimit` (8 KiB), doubling blocks for the rest.
        const INIT_BLOCK: u64 = 8 * 1024;
        const MAX_BLOCK: u64 = 8 * 1024 * 1024;
        const BLOCK_HDR: u64 = 32;
        const CHUNK_HDR: u64 = 8;
        let mut total_bytes: u64 = 0;
        let mut blocks: u64 = 0;
        let mut free_bytes: u64 = 0;
        let mut cur_free: u64 = 0;
        let mut next_block: u64 = INIT_BLOCK;
        for row in &self.rows {
            let payload: u64 = estimate_row_bytes(row) as u64;
            let chunk = ((payload + CHUNK_HDR) + 7) & !7;
            if chunk > INIT_BLOCK {
                let block = chunk + BLOCK_HDR;
                total_bytes += block;
                blocks += 1;
            } else if cur_free >= chunk {
                cur_free -= chunk;
                free_bytes -= chunk;
            } else {
                let block = next_block;
                next_block = (next_block * 2).min(MAX_BLOCK);
                total_bytes += block;
                blocks += 1;
                let avail = block.saturating_sub(BLOCK_HDR);
                let left = avail.saturating_sub(chunk);
                cur_free = left;
                free_bytes += left;
            }
        }
        out.push((total_bytes, blocks, free_bytes));
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.filled {
            self.fill(ex)?;
        }
        if let Some(spilled) = &mut self.spilled {
            let next_row = match spilled {
                SpilledSort::SingleRun { reader, at_end } => {
                    if *at_end {
                        None
                    } else {
                        match reader.next()? {
                            Some(row) => Some(row),
                            None => {
                                *at_end = true;
                                None
                            }
                        }
                    }
                }
                SpilledSort::FinalMerge { readers, heap, finished } => {
                    if *finished {
                        None
                    } else {
                        match merge_next(ex, &self.keys, readers, heap)? {
                            Some(row) => Some(row),
                            None => {
                                *finished = true;
                                // Reclaim temporary run files as soon as the merge finishes.
                                readers.clear();
                                self.spill_disk.flush_logs(ex.cx.se.services);
                                None
                            }
                        }
                    }
                }
            };
            let Some(mut row) = next_row else {
                self.current = None;
                return Ok(None);
            };
            self.finish_row_locks(&mut row)?;
            return Ok(Some(row));
        }
        let Some(at) = self.walk.next(self.rows.len()) else {
            self.walk.end(self.rows.len());
            self.current = None;
            return Ok(None);
        };
        // Clone instead of taking: a rescan may re-emit the buffered rows.
        let mut row = self.rows[at].clone();
        self.finish_row_locks(&mut row)?;
        Ok(Some(row))
    }

    /// But for row locks, which no cursor takes that goes back.
    fn read_both_ways(&mut self) -> bool {
        let ok = self.input_locks().is_empty();
        if ok {
            self.scrollable = true;
        }
        ok
    }

    fn prev(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        if let Some(SpilledSort::SingleRun { reader, at_end }) = &mut self.spilled {
            if *at_end {
                *at_end = false;
                let end = reader.pos();
                let row = reader.prev()?;
                reader.seek_pos(end)?;
                return Ok(row);
            }
            if reader.prev()?.is_none() {
                return Ok(None);
            }
            let end = reader.pos();
            let row = reader.prev()?;
            reader.seek_pos(end)?;
            return Ok(row);
        }
        Ok(self.walk.prev().map(|at| self.rows[at].clone()))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        let no_params = params.is_empty();
        let can_reuse_storage = !matches!(self.spilled, Some(SpilledSort::FinalMerge { .. }));
        let reuse = self.filled && self.filled_no_params && no_params && self.filled_epoch == ex.epoch() && can_reuse_storage;
        self.cur_no_params = no_params;
        self.walk = Walk::default();
        self.current = None;
        if reuse {
            if let Some(SpilledSort::SingleRun { reader, at_end }) = &mut self.spilled {
                reader.rewind()?;
                *at_end = false;
            }
            return Ok(());
        }
        self.input.rescan(ex, params)?;
        self.rows.clear();
        self.spilled = None;
        self.filled = false;
        Ok(())
    }

    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        let bound = bound.map(|b| usize::try_from(b).unwrap_or(usize::MAX));
        // Rows kept from the last pass do for the same bound only, or a smaller one.
        let too_few = match (self.limit, bound) {
            (None, _) => false,
            (Some(kept), Some(needed)) => needed > kept,
            (Some(_), None) => true,
        };
        if self.filled && too_few {
            self.input.rescan(ex, &[])?;
            self.rows.clear();
            self.spilled = None;
            self.walk = Walk::default();
            self.filled = false;
        }
        self.limit = bound;
        Ok(())
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { sort: self.report, ..ScanCounters::default() }
    }

    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        // Pass partial aggregate states through when Sort sits between Gather Merge and Partial
        // HashAggregate; AggregateOp::combine orders the combined groups by its merge keys, while
        // Instrumented::take_partial records loops, rows, buffers, and timing on this Sort node.
        if self.limit.is_some() {
            return Ok(None);
        }
        self.input.take_partial(ex)
    }
}

pub fn build_sort(node: &PlanNode, n: &SortNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let rewinds = b.take_rewinds();
    let measured = b.stats.is_some().then(|| (node.out_types(), rewinds));
    let input = b.child(&n.input)?;
    let limit = match n.limit {
        Some(l) => Some(usize::try_from(l).unwrap_or(usize::MAX)),
        None => None,
    };
    let keys: Vec<SortKeyRt> = n.keys.iter().map(SortKeyRt::from_spec).collect();
    let sort = SortOp {
        locks: Vec::new(),
        current: None,
        input,
        keys,
        limit,
        rows: Vec::new(),
        spilled: None,
        spill_disk: SpillDiskUsage::new(),
        rewinds,
        scrollable: false,
        walk: Walk::default(),
        filled: false,
        filled_epoch: 0,
        filled_no_params: true,
        cur_no_params: true,
        ticks: 0,
        measured,
        report: None,
    };
    Ok(Box::new(sort))
}

/// Why a limit gives no more rows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Over {
    #[default]
    No,
    /// It never gave one (PG `LIMIT_EMPTY`).
    Empty,
    /// The input has ended, with a row after the last tie read or not.
    Input,
    Ties,
    /// All that were wanted.
    Count,
}

/// What a limit keeps to be read backwards.
#[derive(Default)]
struct LastRow {
    row: Option<Row>,
    /// The reader has gone back from the first row: the input still stands on it (PG `LIMIT_WINDOWSTART`).
    before: bool,
}

/// Limit operator state (module docs).
struct LimitOp {
    input: Box<dyn RowSource>,
    count: Option<BoundExpr>,
    offset: Option<BoundExpr>,
    with_ties: bool,
    ties_keys: Vec<SortKeyRt>,
    /// The scan has evaluated its bounds (reset by `rescan`).
    started: bool,
    /// Whether the scan is over; further calls return `None` without pulling input.
    over: Over,
    last: Option<LastRow>,
    /// Effective row limit of this scan; `None` = no limit.
    limit: Option<u64>,
    /// Input rows still to discard for OFFSET.
    to_skip: u64,
    /// Rows emitted by this scan so far.
    emitted: u64,
    /// Tie keys of the last row counted by LIMIT (WITH TIES).
    last_keys: Vec<Datum>,
    ticks: u32,
}

/// Integer value of a LIMIT/OFFSET result.
fn int8_value(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        Datum::Int4(v) => Ok(i64::from(*v)),
        Datum::Int2(v) => Ok(i64::from(*v)),
        _ => Err(PgError::internal("LIMIT/OFFSET value is not an integer")),
    }
}

impl LimitOp {
    /// Evaluate OFFSET and LIMIT for this scan (offset first, as PostgreSQL does).
    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        let offset_value = match &self.offset {
            Some(e) => eval(ex, e, &[])?,
            None => Datum::Null,
        };
        let skip: u64 = match offset_value {
            Datum::Null => 0,
            d => {
                let v = int8_value(&d)?;
                if v < 0 {
                    return Err(error::offset_negative());
                }
                v as u64
            }
        };
        let count_value = match &self.count {
            Some(e) => eval(ex, e, &[])?,
            None => Datum::Null,
        };
        let limit: Option<u64> = match count_value {
            Datum::Null => None,
            d => {
                let v = int8_value(&d)?;
                if v < 0 {
                    return Err(error::limit_negative());
                }
                Some(v as u64)
            }
        };
        self.to_skip = skip;
        self.limit = limit;
        self.started = true;
        // PG `compute_tuples_needed`: ties need rows after the last one counted.
        let needed = limit.filter(|_| !self.with_ties).map(|n| n.saturating_add(skip));
        self.input.set_tuple_bound(ex, needed)
    }

    fn advance(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.over != Over::No {
            return Ok(None);
        }
        if !self.started {
            self.start(ex)?;
        }
        // LIMIT 0 (with or without ties) emits nothing and must not touch the input.
        if self.limit == Some(0) {
            self.over = Over::Empty;
            return Ok(None);
        }
        while self.to_skip > 0 {
            ex.tick(&mut self.ticks)?;
            match self.input.next(ex)? {
                Some(_) => self.to_skip -= 1,
                None => {
                    self.over = Over::Empty;
                    return Ok(None);
                }
            }
        }
        let reached = match self.limit {
            Some(n) => self.emitted >= n,
            None => false,
        };
        if !reached {
            return match self.input.next(ex)? {
                Some(row) => {
                    self.emitted += 1;
                    if self.with_ties && self.limit == Some(self.emitted) {
                        self.last_keys = eval_keys(ex, &self.ties_keys, &row)?;
                    }
                    Ok(Some(row))
                }
                None => {
                    self.over = if self.emitted == 0 { Over::Empty } else { Over::Input };
                    Ok(None)
                }
            };
        }
        // The count is reached: only WITH TIES continues, while rows tie with the last counted row.
        if !self.with_ties {
            self.over = Over::Count;
            return Ok(None);
        }
        match self.input.next(ex)? {
            None => {
                self.over = Over::Input;
                Ok(None)
            }
            Some(row) => {
                let keys = eval_keys(ex, &self.ties_keys, &row)?;
                if compare_keys(ex, &self.ties_keys, &self.last_keys, &keys)? == Ordering::Equal {
                    self.emitted += 1;
                    Ok(Some(row))
                } else {
                    self.over = Over::Ties;
                    Ok(None)
                }
            }
        }
    }
}

impl RowSource for LimitOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        self.input.positions(out);
    }
    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        self.input.sort_memory(out);
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if let Some(last) = self.last.as_mut().filter(|l| l.before) {
            last.before = false;
            return Ok(last.row.clone());
        }
        let row = self.advance(ex)?;
        if let (Some(last), Some(row)) = (&mut self.last, &row) {
            last.row = Some(row.clone());
        }
        Ok(row)
    }

    fn read_both_ways(&mut self) -> bool {
        self.last = Some(LastRow::default());
        self.input.read_both_ways()
    }

    /// PG `ExecLimit`, which returns the last row as it is after the end of the window.
    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let last = self.last.as_mut().ok_or_else(|| PgError::internal("a limit was not asked to go back"))?;
        match self.over {
            Over::Empty => return Ok(None),
            Over::Count => {
                self.over = Over::No;
                return Ok(last.row.clone());
            }
            // The input stands after the row returned last.
            Over::Input | Over::Ties => self.over = Over::No,
            Over::No if self.emitted <= 1 => {
                last.before = self.emitted == 1;
                return Ok(None);
            }
            Over::No => self.emitted -= 1,
        }
        let row = self.input.prev(ex)?.ok_or_else(|| PgError::internal("LIMIT subplan failed to run backwards"))?;
        last.row = Some(row.clone());
        Ok(Some(row))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.started = false;
        self.over = Over::No;
        self.last = self.last.take().map(|_| LastRow::default());
        self.limit = None;
        self.to_skip = 0;
        self.emitted = 0;
        self.last_keys.clear();
        self.input.rescan(ex, params)
    }
}

pub fn build_limit(node: &PlanNode, n: &LimitNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let _ = node;
    let input = b.child(&n.input)?;
    Ok(Box::new(LimitOp {
        input,
        count: n.count.clone(),
        offset: n.offset.clone(),
        with_ties: n.with_ties,
        ties_keys: n.ties_keys.iter().map(SortKeyRt::from_spec).collect(),
        started: false,
        over: Over::No,
        last: None,
        limit: None,
        to_skip: 0,
        emitted: 0,
        last_keys: Vec::new(),
        ticks: 0,
    }))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::VecDeque;

    use pgarbor_sql::ir::{ExprKind, BoundExpr};
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{ExecContext, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use crate::{NoGuc, NoServices};

    /// Input operator that yields preset rows and counts how many were pulled.
    struct VecSource {
        rows: VecDeque<Row>,
        pulls: std::rc::Rc<Cell<u32>>,
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            self.pulls.set(self.pulls.get() + 1);
            Ok(self.rows.pop_front())
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            Ok(())
        }
    }

    fn row(v: i64) -> Row {
        vec![Datum::Int8(v)]
    }

    fn int8_const(v: i64) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Int8(v)), ty: TypeId::INT8, collation: 0 }
    }

    fn with_executor<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn limit_op(input: Box<dyn RowSource>, count: Option<BoundExpr>, offset: Option<BoundExpr>) -> LimitOp {
        LimitOp {
            input,
            count,
            offset,
            with_ties: false,
            ties_keys: Vec::new(),
            started: false,
            over: Over::No,
            last: None,
            limit: None,
            to_skip: 0,
            emitted: 0,
            last_keys: Vec::new(),
            ticks: 0,
        }
    }

    fn drain(op: &mut dyn RowSource, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    #[test]
    fn limit_without_bounds_passes_rows_through() {
        let pulls = std::rc::Rc::new(Cell::new(0));
        let src = VecSource { rows: VecDeque::from(vec![row(1), row(2)]), pulls: pulls.clone() };
        let out = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), None, None);
            drain(&mut op, ex)
        });
        assert_eq!(out.ok().expect("limit without bounds"), vec![row(1), row(2)]);
        assert_eq!(pulls.get(), 3);
    }

    #[test]
    fn limit_zero_pulls_no_input_row() {
        let pulls = std::rc::Rc::new(Cell::new(0));
        let src = VecSource { rows: VecDeque::from(vec![row(1), row(2)]), pulls: pulls.clone() };
        let out = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), Some(int8_const(0)), None);
            drain(&mut op, ex)
        });
        assert!(out.ok().expect("limit 0").is_empty());
        assert_eq!(pulls.get(), 0);
    }

    #[test]
    fn negative_limit_is_2201w() {
        let src = VecSource { rows: VecDeque::from(vec![row(1)]), pulls: std::rc::Rc::new(Cell::new(0)) };
        let err = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), Some(int8_const(-1)), None);
            drain(&mut op, ex)
        });
        assert!(err.is_err());
    }

    #[test]
    fn offset_skips_rows_then_limits() {
        let src = VecSource {
            rows: VecDeque::from(vec![row(1), row(2), row(3), row(4)]),
            pulls: std::rc::Rc::new(Cell::new(0)),
        };
        let out = with_executor(|ex| {
            let mut op = limit_op(Box::new(src), Some(int8_const(2)), Some(int8_const(1)));
            drain(&mut op, ex)
        });
        assert_eq!(out.ok().expect("offset"), vec![row(2), row(3)]);
    }

    struct WorkMemGuc(&'static str);

    impl crate::context::GucAccess for WorkMemGuc {
        fn get(&self, name: &str) -> Option<String> {
            if name.eq_ignore_ascii_case("work_mem") { Some(self.0.to_string()) } else { None }
        }
        fn set(&self, name: &str, value: &str, is_local: bool) -> Result<String> {
            NoGuc.set(name, value, is_local)
        }
        fn check_setting(&self, name: &str, value: &str) -> Result<()> {
            NoGuc.check_setting(name, value)
        }
        fn check_reset(&self, name: &str) -> Result<()> {
            NoGuc.check_reset(name)
        }
        fn check_parameter_name(&self, name: &str) -> Result<()> {
            NoGuc.check_parameter_name(name)
        }
        fn settings(&self) -> Result<Vec<pgarbor_catalog::session::SettingRow>> {
            NoGuc.settings()
        }
    }

    struct ReplaySource {
        original: Vec<Row>,
        at: usize,
    }

    impl RowSource for ReplaySource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            let r = self.original.get(self.at).cloned();
            if r.is_some() {
                self.at += 1;
            }
            Ok(r)
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.at = 0;
            Ok(())
        }
    }

    fn with_work_mem<T>(work_mem: &'static str, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let guc = WorkMemGuc(work_mem);
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn make_sort_op(rows: Vec<Row>, rewinds: bool, measured: bool) -> SortOp {
        let key_spec = pgarbor_plan::plan::SortKeySpec {
            expr: BoundExpr::input_ref(0, TypeId::INT8),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };
        SortOp {
            locks: Vec::new(),
            current: None,
            input: Box::new(ReplaySource { original: rows, at: 0 }),
            keys: vec![SortKeyRt::from_spec(&key_spec)],
            limit: None,
            rows: Vec::new(),
            spilled: None,
            spill_disk: SpillDiskUsage::new(),
            rewinds,
            scrollable: false,
            walk: Walk::default(),
            filled: false,
            filled_epoch: 0,
            filled_no_params: true,
            cur_no_params: true,
            ticks: 0,
            measured: measured.then(|| (vec![TypeId::INT8, TypeId::TEXT], rewinds)),
            report: None,
        }
    }

    #[test]
    fn external_merge_sort_spills_and_matches_in_memory() {
        let count = 2500i64;
        let input: Vec<Row> = (1..=count)
            .map(|i| vec![Datum::Int8((i * 7919) % count), Datum::Text("xxxxxxxxxxxxxxxxxxxx".to_string())])
            .collect();
        let mut expected = input.clone();
        expected.sort_by_key(|r| match &r[0] {
            Datum::Int8(v) => *v,
            _ => -1,
        });

        let (got, spilled, disk_kb, report) = with_work_mem("64kB", |ex| {
            let mut op = make_sort_op(input.clone(), false, true);
            let out = drain(&mut op, ex)?;
            assert_eq!(op.spill_disk.current_bytes(), 0);
            Ok((out, op.did_spill(), op.spill_peak_kilobytes(), op.report))
        })
        .expect("external merge sort");

        assert!(spilled);
        assert!(disk_kb > 0);
        assert_eq!(got, expected);
        let report = report.expect("sort report");
        assert_eq!(report.method, SortMethod::ExternalMerge);
        assert!(report.space.disk);
        assert!(report.space.kilobytes > 0);
    }

    #[test]
    fn external_sort_supports_rescan_and_backward_scroll() {
        let count = 2500i64;
        let input: Vec<Row> = (1..=count)
            .map(|i| vec![Datum::Int8((i * 7919) % count), Datum::Text("yyyyyyyyyyyyyyyyyyyy".to_string())])
            .collect();
        let mut expected = input.clone();
        expected.sort_by_key(|r| match &r[0] {
            Datum::Int8(v) => *v,
            _ => -1,
        });

        with_work_mem("64kB", |ex| {
            let mut op = make_sort_op(input, true, true);
            assert!(op.read_both_ways());
            let forward = drain(&mut op, ex)?;
            assert!(op.did_spill());
            assert_eq!(forward, expected);
            let report = op.report.expect("report");
            assert_eq!(report.method, SortMethod::ExternalSort);
            assert!(report.space.disk);

            // Backward scan from EOF returns all rows in exact reverse order.
            let mut backward = Vec::new();
            while let Some(r) = op.prev(ex)? {
                backward.push(r);
            }
            backward.reverse();
            assert_eq!(backward, expected);

            // Rescan reuses the materialized single run.
            op.rescan(ex, &[])?;
            let second = drain(&mut op, ex)?;
            assert_eq!(second, expected);
            Ok(())
        })
        .expect("scrollable external sort");
    }

    struct PartialTestSource {
        called: std::rc::Rc<Cell<usize>>,
    }

    impl RowSource for PartialTestSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            Ok(None)
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            Ok(())
        }
        fn take_partial(&mut self, _ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
            self.called.set(self.called.get() + 1);
            Ok(Some(Vec::new()))
        }
    }

    #[test]
    fn sort_take_partial_passes_through_only_without_limit() -> Result<()> {
        with_work_mem("64kB", |ex| {
            let called = std::rc::Rc::new(Cell::new(0usize));
            let mut unlimited = SortOp {
                locks: Vec::new(),
                current: None,
                input: Box::new(PartialTestSource { called: std::rc::Rc::clone(&called) }),
                keys: Vec::new(),
                limit: None,
                rows: Vec::new(),
                spilled: None,
                spill_disk: SpillDiskUsage::new(),
                rewinds: false,
                scrollable: false,
                walk: Walk::default(),
                filled: false,
                filled_epoch: 0,
                filled_no_params: true,
                cur_no_params: true,
                ticks: 0,
                measured: None,
                report: None,
            };
            assert!(unlimited.take_partial(ex)?.is_some());
            assert_eq!(called.get(), 1);

            let mut limited = SortOp {
                limit: Some(5),
                input: Box::new(PartialTestSource { called: std::rc::Rc::clone(&called) }),
                ..unlimited
            };
            assert!(limited.take_partial(ex)?.is_none());
            assert_eq!(called.get(), 1);
            Ok(())
        })
    }

    fn make_typed_sort_op(
        rows: Vec<Row>,
        ty: TypeId,
        descending: bool,
        nulls_first: bool,
        limit: Option<usize>,
        rewinds: bool,
    ) -> SortOp {
        let key_spec = pgarbor_plan::plan::SortKeySpec {
            expr: BoundExpr::input_ref(0, ty),
            descending,
            nulls_first,
            collation: 0,
            using_op: None,
        };
        SortOp {
            locks: Vec::new(),
            current: None,
            input: Box::new(ReplaySource { original: rows, at: 0 }),
            keys: vec![SortKeyRt::from_spec(&key_spec)],
            limit,
            rows: Vec::new(),
            spilled: None,
            spill_disk: SpillDiskUsage::new(),
            rewinds,
            scrollable: false,
            walk: Walk::default(),
            filled: false,
            filled_epoch: 0,
            filled_no_params: true,
            cur_no_params: true,
            ticks: 0,
            measured: None,
            report: None,
        }
    }

    #[test]
    fn fast_scalar_sort_matches_reference_all_types_and_directions() -> Result<()> {
        let datasets: Vec<(TypeId, Vec<Row>)> = vec![
            (
                TypeId::INT2,
                vec![
                    vec![Datum::Int2(3), Datum::Int4(0)],
                    vec![Datum::Null, Datum::Int4(1)],
                    vec![Datum::Int2(i16::MIN), Datum::Int4(2)],
                    vec![Datum::Int2(i16::MAX), Datum::Int4(3)],
                    vec![Datum::Int2(0), Datum::Int4(4)],
                    vec![Datum::Int2(-1), Datum::Int4(5)],
                    vec![Datum::Int2(3), Datum::Int4(6)],
                ],
            ),
            (
                TypeId::INT4,
                vec![
                    vec![Datum::Int4(i32::MAX), Datum::Int4(0)],
                    vec![Datum::Null, Datum::Int4(1)],
                    vec![Datum::Int4(-42), Datum::Int4(2)],
                    vec![Datum::Int4(i32::MIN), Datum::Int4(3)],
                    vec![Datum::Int4(0), Datum::Int4(4)],
                    vec![Datum::Null, Datum::Int4(5)],
                    vec![Datum::Int4(7), Datum::Int4(6)],
                ],
            ),
            (
                TypeId::INT8,
                vec![
                    vec![Datum::Int8(i64::MAX), Datum::Int4(0)],
                    vec![Datum::Int8(i64::MIN), Datum::Int4(1)],
                    vec![Datum::Null, Datum::Int4(2)],
                    vec![Datum::Int8(-1), Datum::Int4(3)],
                    vec![Datum::Int8(0), Datum::Int4(4)],
                    vec![Datum::Int8(1), Datum::Int4(5)],
                    vec![Datum::Int8(i64::MIN + 1), Datum::Int4(6)],
                    vec![Datum::Int8(i64::MAX - 1), Datum::Int4(7)],
                ],
            ),
            (
                TypeId::BOOL,
                vec![
                    vec![Datum::Bool(true), Datum::Int4(0)],
                    vec![Datum::Null, Datum::Int4(1)],
                    vec![Datum::Bool(false), Datum::Int4(2)],
                    vec![Datum::Bool(true), Datum::Int4(3)],
                    vec![Datum::Null, Datum::Int4(4)],
                ],
            ),
        ];

        with_executor(|ex| {
            for (ty, input) in &datasets {
                for desc in [false, true] {
                    for nulls_first in [false, true] {
                        let key_spec = pgarbor_plan::plan::SortKeySpec {
                            expr: BoundExpr::input_ref(0, *ty),
                            descending: desc,
                            nulls_first,
                            collation: 0,
                            using_op: None,
                        };
                        let keys = vec![SortKeyRt::from_spec(&key_spec)];
                        let mut fast = input.clone();
                        assert!(try_fast_scalar_sort(&keys, &mut fast), "expected fast path for {ty:?}");

                        let mut reference = input.clone();
                        sort_rows(ex, &keys, &mut reference)?;

                        // Verify key ordering matches reference datum-by-datum (ties allowed to reorder).
                        let fast_keys: Vec<Datum> = fast.iter().map(|r| r[0].clone()).collect();
                        let ref_keys: Vec<Datum> = reference.iter().map(|r| r[0].clone()).collect();
                        assert_eq!(fast_keys, ref_keys, "mismatch for {ty:?} desc={desc} nf={nulls_first}");
                    }
                }
            }
            Ok(())
        })
    }

    #[test]
    fn fast_scalar_sort_float8_special_values_pg_total_order() -> Result<()> {
        let input: Vec<Row> = vec![
            vec![Datum::Float8(1.0)],
            vec![Datum::Null],
            vec![Datum::Float8(f64::NAN)],
            vec![Datum::Float8(f64::NEG_INFINITY)],
            vec![Datum::Float8(-0.0)],
            vec![Datum::Float8(f64::INFINITY)],
            vec![Datum::Float8(0.0)],
            vec![Datum::Float8(-f64::MAX)],
            vec![Datum::Float8(-f64::NAN)],
            vec![Datum::Float8(f64::MAX)],
            vec![Datum::Float8(-1e-308)],
            vec![Datum::Float8(1e-308)],
        ];
        // Canonical PG ASC order of non-NULL float8 values (bits checked for -0.0/0.0 grouping and NaN equality).
        let rank = |d: &Datum| -> (u8, u64) {
            match d {
                Datum::Null => (2, 0),
                Datum::Float8(v) => (0, float8_order_key(*v)),
                _ => (3, 0),
            }
        };

        for desc in [false, true] {
            for nulls_first in [false, true] {
                let mut rows = input.clone();
                let key_spec = pgarbor_plan::plan::SortKeySpec {
                    expr: BoundExpr::input_ref(0, TypeId::FLOAT8),
                    descending: desc,
                    nulls_first,
                    collation: 0,
                    using_op: None,
                };
                let keys = vec![SortKeyRt::from_spec(&key_spec)];
                assert!(try_fast_scalar_sort(&keys, &mut rows));

                let mut prev: Option<(u8, u64)> = None;
                for r in &rows {
                    let cur = rank(&r[0]);
                    let cur_key = match (&r[0], nulls_first) {
                        (Datum::Null, true) => (0u8, 0u64),
                        (Datum::Null, false) => (2u8, 0u64),
                        _ if desc => (1u8, !cur.1),
                        _ => (1u8, cur.1),
                    };
                    if let Some(p) = prev {
                        assert!(p <= cur_key, "out of order for desc={desc} nf={nulls_first}: {p:?} > {cur_key:?}");
                    }
                    prev = Some(cur_key);
                }

                // Specifically assert NaN > +Inf and -0.0 == +0.0 ordering.
                let non_null: Vec<f64> = rows
                    .iter()
                    .filter_map(|r| match r[0] {
                        Datum::Float8(v) => Some(v),
                        _ => None,
                    })
                    .collect();
                if !desc {
                    assert_eq!(non_null[0], f64::NEG_INFINITY);
                    assert!(non_null[non_null.len() - 1].is_nan());
                    assert!(non_null[non_null.len() - 2].is_nan());
                    assert_eq!(non_null[non_null.len() - 3], f64::INFINITY);
                    let z = non_null.iter().position(|v| *v == 0.0).expect("zero");
                    assert_eq!(non_null[z + 1], 0.0);
                } else {
                    assert!(non_null[0].is_nan());
                    assert!(non_null[1].is_nan());
                    assert_eq!(non_null[2], f64::INFINITY);
                    assert_eq!(non_null[non_null.len() - 1], f64::NEG_INFINITY);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn fast_scalar_sort_scroll_rescan_topn_and_fallbacks() -> Result<()> {
        let input: Vec<Row> = [40i64, 10, 30, 20, 50, 10]
            .into_iter()
            .map(|v| vec![Datum::Int8(v)])
            .collect();
        let expected: Vec<Row> = [10i64, 10, 20, 30, 40, 50]
            .into_iter()
            .map(|v| vec![Datum::Int8(v)])
            .collect();

        // Scrollable + rescan on fast sort path.
        with_executor(|ex| {
            let mut op = make_typed_sort_op(input.clone(), TypeId::INT8, false, false, None, true);
            assert!(op.read_both_ways());
            let fwd = drain(&mut op, ex)?;
            assert_eq!(fwd, expected);

            let mut back = Vec::new();
            while let Some(r) = op.prev(ex)? {
                back.push(r);
            }
            back.reverse();
            assert_eq!(back, expected);

            op.rescan(ex, &[])?;
            assert_eq!(drain(&mut op, ex)?, expected);

            // Top-N still keeps best N in exact order.
            let mut top = make_typed_sort_op(input.clone(), TypeId::INT8, false, false, Some(3), false);
            assert_eq!(drain(&mut top, ex)?, expected[..3].to_vec());
            Ok(())
        })?;

        // Fallback checks: multi-column, text/collation, non-InputRef.
        let int_key = SortKeyRt::from_spec(&pgarbor_plan::plan::SortKeySpec {
            expr: BoundExpr::input_ref(0, TypeId::INT4),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        });
        let mut two = vec![vec![Datum::Int4(2), Datum::Int4(1)], vec![Datum::Int4(1), Datum::Int4(2)]];
        assert!(!try_fast_scalar_sort(&[int_key.clone(), int_key.clone()], &mut two));

        let mut text_key = int_key.clone();
        text_key.ty = TypeId::TEXT;
        let mut txt = vec![vec![Datum::Text("b".into())], vec![Datum::Text("a".into())]];
        assert!(!try_fast_scalar_sort(&[text_key], &mut txt));

        let mut coll_key = int_key.clone();
        coll_key.collation = 100;
        assert!(!try_fast_scalar_sort(&[coll_key], &mut two));

        let mut const_key = int_key;
        const_key.expr = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
        assert!(!try_fast_scalar_sort(&[const_key], &mut two));

        Ok(())
    }
}
