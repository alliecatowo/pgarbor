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
        if let Some(counted) = space
            && !counted.add(ex, &self.keys, keys, row)? {
                *space = None;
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
        let trace_sort = ex.cx.se.guc.get("trace_sort").as_deref() == Some("on");
        let trace_t0 = trace_sort.then(pgarbor_common::time::Instant::now);
        if trace_sort {
            ex.cx.se.services.server_log(&format!(
                "LOG:  begin tuple sort: nkeys = {}, workMem = {}, randomAccess = {}",
                self.keys.len(),
                allowed_mem / 1024,
                if self.rewinds || self.scrollable { 't' } else { 'f' },
            ));
        }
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
                    if trace_sort {
                        let tapes = tuplesort_merge_order(allowed_mem);
                        ex.cx.se.services.server_log(&format!(
                            "LOG:  switching to external sort with {tapes} tapes: {}kB",
                            self.spill_disk.peak_block_kilobytes(),
                        ));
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
        if let Some(t0) = trace_t0 {
            let (method, space_kind, kb) = match self.report {
                Some(r) => (sort_method_name(r.method), if r.space.disk { "Disk" } else { "Memory" }, r.space.kilobytes),
                None if self.spill_disk.used_disk() => {
                    let m = match &self.spilled {
                        Some(SpilledSort::SingleRun { .. }) => "external sort",
                        _ => "external merge",
                    };
                    (m, "Disk", self.spill_disk.peak_block_kilobytes())
                }
                None => {
                    let m = if limit.is_some() { "top-N heapsort" } else { "quicksort" };
                    let bytes = rows.iter().fold(0usize, |acc, r| acc.saturating_add(estimate_row_bytes(r)));
                    (m, "Memory", (bytes / 1024) as u64)
                }
            };
            ex.cx.se.services.server_log(&format!(
                "LOG:  {method} ended, {space_kind}: {kb}kB, elapsed {:.6}s",
                t0.elapsed().as_secs_f64(),
            ));
        }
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

fn sort_method_name(method: SortMethod) -> &'static str {
    match method {
        SortMethod::InProgress => "quicksort",
        SortMethod::TopN => "top-N heapsort",
        SortMethod::Quicksort => "quicksort",
        SortMethod::ExternalSort => "external sort",
        SortMethod::ExternalMerge => "external merge",
    }
}

#[path = "node_sort_limit.rs"]
mod node_sort_limit;
pub use node_sort_limit::{build_limit, build_sort};
#[cfg(test)]
use node_sort_limit::{LimitOp, Over};

#[cfg(test)]
#[path = "node_sort_tests.rs"]
mod tests;

#[cfg(test)]
mod trace_sort_tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    use pgarbor_catalog::session::SettingRow;
    use pgarbor_plan::plan::SortKeySpec;
    use pgarbor_types::context::IoConfig;

    use super::*;
    use crate::context::{EngineServices, ExecContext, GucAccess, NoGuc, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    struct TraceGuc(&'static [(&'static str, &'static str)]);

    impl GucAccess for TraceGuc {
        fn get(&self, name: &str) -> Option<String> {
            self.0.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| (*v).to_string())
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
        fn settings(&self) -> Result<Vec<SettingRow>> {
            NoGuc.settings()
        }
    }

    struct LogCapture(Rc<RefCell<Vec<String>>>);

    impl EngineServices for LogCapture {
        fn server_log(&self, message: &str) {
            self.0.borrow_mut().push(message.to_string());
        }
    }

    struct VecInput(VecDeque<Row>);

    impl RowSource for VecInput {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            Ok(self.0.pop_front())
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            Ok(())
        }
    }

    fn run_sort_with_guc(guc_pairs: &'static [(&'static str, &'static str)], input: Vec<Row>, limit: Option<usize>) -> Vec<String> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().unwrap();
        let guc = TraceGuc(guc_pairs);
        let logs = Rc::new(RefCell::new(Vec::new()));
        let services = LogCapture(Rc::clone(&logs));
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        let key_spec = SortKeySpec {
            expr: BoundExpr::input_ref(0, TypeId::INT8),
            descending: false,
            nulls_first: false,
            collation: 0,
            using_op: None,
        };
        let mut op = SortOp {
            locks: Vec::new(),
            current: None,
            input: Box::new(VecInput(VecDeque::from(input))),
            keys: vec![SortKeyRt::from_spec(&key_spec)],
            limit,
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
        while op.next(&mut ex).unwrap().is_some() {}
        logs.borrow().clone()
    }

    #[test]
    fn trace_sort_silent_when_off() {
        let rows = vec![vec![Datum::Int8(3)], vec![Datum::Int8(1)], vec![Datum::Int8(2)]];
        assert!(run_sort_with_guc(&[], rows.clone(), None).is_empty());
        assert!(run_sort_with_guc(&[("trace_sort", "off")], rows, None).is_empty());
    }

    #[test]
    fn trace_sort_logs_in_memory_and_top_n() {
        let rows = vec![vec![Datum::Int8(3)], vec![Datum::Int8(1)], vec![Datum::Int8(2)]];
        let logs = run_sort_with_guc(&[("trace_sort", "on")], rows.clone(), None);
        assert_eq!(logs.len(), 2);
        assert!(logs[0].starts_with("LOG:  begin tuple sort: nkeys = 1, workMem = "));
        assert!(logs[0].ends_with(", randomAccess = f"));
        assert!(logs[1].starts_with("LOG:  quicksort ended, Memory: "));

        let top_logs = run_sort_with_guc(&[("trace_sort", "on")], rows, Some(2));
        assert_eq!(top_logs.len(), 2);
        assert!(top_logs[1].starts_with("LOG:  top-N heapsort ended, Memory: "));
    }

    #[test]
    fn trace_sort_empty_measured_never_logs_in_progress() {
        assert_eq!(sort_method_name(SortMethod::InProgress), "quicksort");
        let logs = run_sort_with_guc(&[("trace_sort", "on")], Vec::new(), None);
        assert_eq!(logs.len(), 2);
        assert!(!logs.iter().any(|l| l.contains("still in progress")), "{logs:?}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn trace_sort_logs_external_sort_runs() {
        let rows: Vec<Row> = (1..=2500i64)
            .map(|i| vec![Datum::Int8((i * 7919) % 2500), Datum::Text("zzzzzzzzzzzzzzzzzzzz".to_string())])
            .collect();
        let logs = run_sort_with_guc(&[("trace_sort", "on"), ("work_mem", "64kB")], rows, None);
        assert!(logs.iter().any(|l| l.starts_with("LOG:  begin tuple sort: nkeys = 1, workMem = 64, randomAccess = f")));
        assert!(logs.iter().any(|l| l.starts_with("LOG:  switching to external sort with ") && l.contains(" tapes: ")));
        assert!(logs.iter().any(|l| l.starts_with("LOG:  external merge ended, Disk: ")));
    }
}
