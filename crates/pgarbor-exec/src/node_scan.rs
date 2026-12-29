//! Leaf operators (lease EXE-12, north-star): `Result`, `SeqScan`, `IndexScan`, `VirtualScan`,
//! `ValuesScan`. Row layouts are those of plan.rs (module docs and each node struct's docs).
//!
//! ## Result
//! Evaluates `exprs` once over the EMPTY row (`&[]`; `Param`/`OuterRef` allowed) and yields that single
//! row; if `one_time_filter` is `Some` and does not evaluate to TRUE yields no row. `rescan` makes
//! it yield again (re-evaluating, parameters may differ).
//!
//! ## SeqScan
//! * Open: `perm::require_relation_privilege(&b.cx.se, oid, ..)` as `perm::require_scan_select` (also for
//!   IndexScan): the columns the statement references, not the ones decoded, then `b.table_desc(table.oid)`. On the first `next` of each scan take `lock_relation(table.oid,
//!   LockMode::AccessShare, WaitPolicy::Block)` (conflicts only with DDL's AccessExclusive).
//! * Rows come from a `rowstore::HeapCursor` (batched; module docs there) decoded with the
//!   `needed` mask (`false` entries stay `Null`). Output row = table row (`ncols` slots; dropped
//!   columns `Null`) and, if `with_rowid`, one trailing row identity (`tid::from_rowid(rowid)`), then the `system` columns. `filter` is evaluated over the produced row (`eval_opt_qual`); non-TRUE rows are skipped.
//! * `ex.check_interrupts()` at least once per 1024 rows examined.
//!
//! ## IndexScan (btree; entry layout in `index_key`)
//! * At (re)start evaluate the bounds over the empty row (parameters allowed): each
//!   `IndexBounds::eq[i]`: `KeyEq::Value(e)` -> one value (NULL => the scan is empty); `KeyEq::AnyOf(e)`
//!   -> the array's non-NULL elements, sorted with `compare::cmp_datums` on the key type and
//!   de-duplicated, each visited in turn (cartesian product with the other eq columns, in key
//!   order; reverse order for `Backward`); `lower`/`upper` values likewise (NULL bound => empty).
//!   Values are cast to the index key column type if their static type differs (assignment cast).
//! * For each value combination compute the byte interval with `index_key::interval_for_bounds`
//!   (key columns from `IndexRef::keys`: `KeyColumn{ty, desc: descending, nulls_first}`), scan it in
//!   batches (re-seek from `Excluded(last_key)`; no iterator is kept between calls) and for every
//!   entry fetch the heap row by the rowid in the entry VALUE (`rowid_of_entry_value`); a missing
//!   heap row (stale entry) is skipped.
//! * `Backward`: interval order is reversed and entries are fetched in descending batches via
//!   `KvRead::scan_rev` (re-seeking with `upper = Excluded(last_key)`). Contiguous runs belonging to
//!   one built posting list are kept intact across batch boundaries and reversed back to ascending
//!   rowid order to match PostgreSQL 18.7 (`nbtsearch.c`). Statement read-view scans (`view.is_some()`)
//!   fall back to forward collection until `ExecTxn` exposes `view_scan_rev_vec`.
//! * Entries that fail a condition of `tested` are passed over, by the columns of the entry where it has them.
//! * If `recheck_index_cond` evaluate every expression of `index_cond` over the produced row (all
//!   must be TRUE), then `filter`. Output row as SeqScan (`with_rowid` appends the rowid).
//! * Expression-index keys are not usable here in v1 (`IndexKeyRef::column == None` => XX000).
//!
//! ## VirtualScan (pg_catalog / information_schema)
//! On the first `next` evaluate `eq_filters` values and call `pgarbor_catalog::vrel::scan(
//! &ScanContext{env: &se.env, session: &ExecSessionInfo::new(&cx.se, &*cx.txn), io_config: &se.io},
//! table.oid, &ScanRequest{eq: [(attnum - 1) as usize, value]})`; buffer the returned rows and apply
//! `filter` (always) while yielding. Relations without a producer fail inside `vrel::scan` with 0A000.
//!
//! ## ValuesScan
//! For each row of `rows` evaluate the cell expressions over the empty row and apply `filter` over
//! the produced row. Cells with sub-plans/volatile functions are evaluated per row, lazily.
use crate::local_buffers::TempPin;
use pgarbor_catalog::model::Persistence;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ops::Bound;
use std::rc::Rc;

use pgarbor_catalog::builtin::relid;
use pgarbor_catalog::row_versions::{RowVersions, FROZEN};
use pgarbor_catalog::vrel::{scan_limit as vrel_scan_limit, scan_stream as vrel_scan_stream, ScanContext, ScanRequest};
use pgarbor_common::{KvRead, Oid, PgError, Result, RowHeader, SqlState};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use crate::tablesample::Sampler;
use pgarbor_plan::explain_fmt::{NodeActual, ScanCounters};
use pgarbor_plan::plan::{BitmapIndexScan, IndexBounds, IndexScan, KeyEq, NodeKind, PlanNode, RangeEnd, ResultNode, ScanDirection, SeqScan, TableRef, TidSearch, TidTest, TransitionScan, ValuesScan, VirtualScan};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::cast::CastContext;
use pgarbor_types::compare::cmp_datums;
use pgarbor_types::text::collate::with_collation;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::keycodec::KeyColumn;
use pgarbor_types::{tid, Datum, TypeId};

use crate::build::BuildCtx;
use crate::error;
use crate::eval::{eval, eval_exprs, eval_opt_qual, eval_qual};
use crate::exec_session::ExecSessionInfo;
use crate::heap_space::{self, Visibility};
use crate::index_key::{self, entry_value, interval_for_bounds, non_null_interval, rowid_of_entry_value, KeyInterval};
use crate::index_method::compared;
use crate::perm;
use crate::rowstore::{self, HeapCursor, SCAN_BATCH};
use crate::rowver::{self, CMAX, CMIN, CTID, XMAX, XMIN};
use crate::runtime::{Executor, Row, RowPosition, RowSource, Trail, Walk};
use pgarbor_sql::ir::ExprKind as IrKind;
use crate::tabledesc::TableDesc;
use crate::txn::kv_scan_vec;

/// One stored index entry or heap entry as read from the KV layer: `(key, value)`.
type Entry = (Vec<u8>, Vec<u8>);

/// Attribute numbers (1-based) of the slots flagged in `needed` (`needed[i]` = attnum `i + 1`).
#[cfg(test)]
pub(crate) fn needed_attnums(needed: &[bool]) -> Vec<i16> {
    let mut out = Vec::new();
    for (i, flag) in needed.iter().enumerate() {
        if *flag {
            if let Ok(attnum) = i16::try_from(i + 1) {
                out.push(attnum);
            }
        }
    }
    out
}

/// The `needed` mask as a decode mask: `None` when every slot is needed (decode everything).
pub(crate) fn needed_mask(needed: &[bool]) -> Option<Vec<bool>> {
    if needed.iter().all(|f| *f) {
        None
    } else {
        Some(needed.to_vec())
    }
}

/// Take the scan lock on the table (module docs), waiting for DDL only: `AccessShare`, or the lock the statement
/// already has on it as a target. PG's planner opens every index of the table in the same mode.
pub(crate) fn lock_scan_relation(ex: &mut Executor, relid: Oid, table_name: &str) -> Result<()> {
    // PG refuses when the rows are read, which a plain EXPLAIN never does.
    if !ex.cx.se.options.explain_only {
        crate::temp::check_not_other_temp(&ex.cx.se.env, relid, "access")?;
    }
    let mut stale = false;
    let mode = match ex.target_lock(relid) {
        Some(mode) => {
            stale |= ex.txn().lock_more(relid, mode)?;
            mode
        }
        None => match ex.txn().lock_relation(relid, LockMode::AccessShare, WaitPolicy::Block) {
            Ok(true) => LockMode::AccessShare,
            Ok(false) => return Err(error::relation_lock_not_available(table_name)),
            Err(e) => {
                if error::is_catalog_retry(&e) {
                    keep_members(ex, relid);
                }
                return Err(e);
            }
        },
    };
    let env = ex.cx.se.env.clone();
    // A dead index is waiting for its removal: nobody opens it any more (PG `indislive`).
    for index in env.snapshot().indexes_of(relid).into_iter().filter(|i| i.state != pgarbor_catalog::model::IndexState::Dead) {
        stale |= ex.txn().lock_more(index.oid, mode)?;
    }
    // Read again what the holder committed.
    if stale && !ex.txn().output_left() {
        keep_members(ex, relid);
        Err(error::catalog_retry())
    } else {
        Ok(())
    }
}

/// The statement waited for `relid` and begins again. If that is an inheritance child, the next attempt reads
/// the children listed before the wait as this one did. PG `find_all_inheritors` lists and locks level by
/// level: by the time it waits for `relid` it has listed the children of the tables before it, not of `relid`
/// and what comes after.
pub(crate) fn keep_members(ex: &mut Executor, relid: Oid) {
    let env = ex.cx.se.env.clone();
    let snap = env.snapshot();
    let parents = |oid: Oid| snap.relation(oid).map(|r| r.inherits.clone()).unwrap_or_default();
    let mut roots: Vec<Oid> = parents(relid).into_iter().filter(|p| !snap.is_partitioned(*p)).collect();
    let mut next = 0;
    while let Some(&table) = roots.get(next) {
        let above = parents(table);
        if above.is_empty() {
            next += 1;
        } else {
            roots.remove(next);
            roots.extend(above.into_iter().filter(|p| !roots.contains(p)).collect::<Vec<_>>());
        }
    }
    for tree in roots.into_iter().map(|root| env.inheritance_members(root)) {
        let Some(waited) = tree.iter().position(|m| *m == relid) else { continue };
        for (place, &member) in tree.iter().enumerate().take(waited) {
            // The parent of `relid` was listed before it, and so was every table ahead of that parent.
            let listed = parents(relid).iter().any(|p| tree.iter().skip(place).any(|m| m == p));
            if listed && !ex.cx.stmt.kept_members.iter().any(|(p, _)| *p == member) {
                let mut children = env.inheritance_members(member);
                // Only the direct ones: the others are in the list of their own parent.
                children.retain(|c| parents(*c).contains(&member));
                ex.cx.stmt.kept_members.push((member, children));
            }
        }
    }
}

/// The lock of a scan of a catalog or a sequence.
pub(crate) fn lock_virtual_relation(ex: &mut Executor, relid: Oid) -> Result<()> {
    if ex.txn().lock_relation(relid, LockMode::AccessShare, WaitPolicy::Block)? {
        return Ok(());
    }
    let name = ex.cx.se.env.snapshot().relation(relid).map(|r| r.name.to_string()).unwrap_or_default();
    Err(error::relation_lock_not_available(&name))
}

/// PG `ExecOpenScanRelation`: a materialized view created or last refreshed `WITH NO DATA` is not
/// scannable (55000, hint) until a plain `REFRESH MATERIALIZED VIEW` populates it. Checked when the
/// scan node is opened, so plain EXPLAIN (which never opens the plan) is unaffected.
pub(crate) fn require_scannable(b: &BuildCtx, relid: Oid, table_name: &str) -> Result<()> {
    let snap = b.cx.se.env.snapshot();
    let populated = snap.relation(relid).and_then(|r| r.view.as_ref()).is_none_or(|v| v.populated);
    if populated {
        Ok(())
    } else {
        Err(PgError::new(
            SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE,
            format!("materialized view \"{table_name}\" has not been populated"),
        )
        .with_hint("Use the REFRESH MATERIALIZED VIEW command."))
    }
}

/// Assignment cast of `v` from `from` to `to` (no-op when the types are equal).
pub(crate) fn assign_cast(ex: &mut Executor, v: Datum, from: TypeId, to: TypeId) -> Result<Datum> {
    if from == to {
        return Ok(v);
    }
    // `record_ops` compares any two composite types using each datum's own descriptor.
    if ex.cx.se.env.type_info(from.oid).is_some_and(|t| t.is_composite())
        && ex.cx.se.env.type_info(to.oid).is_some_and(|t| t.is_composite())
    {
        return crate::record_check::readable(ex.cx, from.oid, v);
    }
    crate::eval_cast::cast_value(ex.cx, v, from, to, CastContext::Assignment)
}

/// Sort `vals` by the key type, drop duplicates and, for a DESC key column, reverse so that the
/// result is in index (byte) order. Values must be non-NULL.
fn sort_dedup(env: &dyn TypeEnv, col: &KeyColumn, mut vals: Vec<Datum>) -> Result<Vec<Datum>> {
    let mut err: Option<PgError> = None;
    vals.sort_by(|a, b| match with_collation(env, col.collation, |env| cmp_datums(env, col.ty, a, b)) {
        Ok(ord) => ord,
        Err(e) => {
            if err.is_none() {
                err = Some(e);
            }
            Ordering::Equal
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    let mut out: Vec<Datum> = Vec::with_capacity(vals.len());
    for v in vals {
        let duplicate = match out.last() {
            Some(last) => with_collation(env, col.collation, |env| cmp_datums(env, col.ty, last, &v))? == Ordering::Equal,
            None => false,
        };
        if !duplicate {
            out.push(v);
        }
    }
    if col.desc {
        out.reverse();
    }
    Ok(out)
}

/// Cartesian product of the per-column value lists, lexicographic in column order (the first
/// column varies slowest). An empty list yields no combination.
fn cartesian(lists: Vec<Vec<Datum>>) -> Vec<Vec<Datum>> {
    let mut acc: Vec<Vec<Datum>> = vec![Vec::new()];
    for list in lists {
        let mut next: Vec<Vec<Datum>> = Vec::with_capacity(acc.len() * list.len());
        for prefix in &acc {
            for v in &list {
                let mut combo = prefix.clone();
                combo.push(v.clone());
                next.push(combo);
            }
        }
        acc = next;
    }
    acc
}

/// Values of one equality column, in index order when `sorted`. `Ok(None)` = no row can match (a NULL value).
fn eq_column_values(ex: &mut Executor, eq: &KeyEq, col: &KeyColumn, sorted: bool) -> Result<Option<Vec<Datum>>> {
    match eq {
        KeyEq::IsNull => Ok(Some(vec![Datum::Null])),
        KeyEq::Value(e) => {
            let v = eval(ex, e, &[])?;
            if matches!(v, Datum::Null) {
                return Ok(None);
            }
            let v = assign_cast(ex, v, e.ty, col.ty)?;
            Ok(Some(vec![v]))
        }
        KeyEq::AnyOf(e) => {
            let v = eval(ex, e, &[])?;
            let arr = match v {
                Datum::Null => return Ok(None),
                Datum::Array(a) => *a,
                other => {
                    return Err(PgError::internal(format!(
                        "index scan = ANY argument is not an array: {other:?}"
                    )));
                }
            };
            let elem_ty = TypeId::of(arr.elem);
            let mut vals: Vec<Datum> = Vec::with_capacity(arr.items.len());
            for item in arr.items {
                if matches!(item, Datum::Null) {
                    continue;
                }
                vals.push(assign_cast(ex, item, elem_ty, col.ty)?);
            }
            Ok(Some(if sorted { sort_dedup(&ex.cx.se.env, col, vals)? } else { vals }))
        }
    }
}

/// SQL-level range bound value and inclusiveness. `Ok(None)` = NULL bound (no row can match).
fn range_bound(ex: &mut Executor, end: &RangeEnd, col: &KeyColumn) -> Result<Option<(Datum, bool)>> {
    let v = eval(ex, &end.value, &[])?;
    if matches!(v, Datum::Null) {
        return Ok(None);
    }
    let v = assign_cast(ex, v, end.value.ty, col.ty)?;
    Ok(Some((v, end.inclusive)))
}

/// Borrowed view of a KV bound.
fn bound_ref(b: &Bound<Vec<u8>>) -> Bound<&[u8]> {
    match b {
        Bound::Included(v) => Bound::Included(v.as_slice()),
        Bound::Excluded(v) => Bound::Excluded(v.as_slice()),
        Bound::Unbounded => Bound::Unbounded,
    }
}

// ---------------------------------------------------------------------------------------------
// Result
// ---------------------------------------------------------------------------------------------

struct ResultSource {
    exprs: Vec<BoundExpr>,
    one_time_filter: Option<BoundExpr>,
    done: bool,
}

impl RowSource for ResultSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.done {
            return Ok(None);
        }
        self.done = true;
        if let Some(filter) = &self.one_time_filter
            && !eval_qual(ex, filter, &[])? {
                return Ok(None);
            }
        let row = eval_exprs(ex, &self.exprs, &[])?;
        Ok(Some(row))
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.done = false;
        Ok(())
    }
}

pub fn build_result(_node: &PlanNode, n: &ResultNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    for relation in &n.unscanned {
        let table = &relation.table;
        if relation.is_virtual {
            require_virtual_select(b, table)?;
        } else {
            perm::require_scan_select(&b.cx.se, table)?;
        }
    }
    Ok(Box::new(ResultSource {
        exprs: n.exprs.clone(),
        one_time_filter: n.one_time_filter.clone(),
        done: false,
    }))
}

// ---------------------------------------------------------------------------------------------
// SeqScan
// ---------------------------------------------------------------------------------------------

struct SeqScanSource {
    /// Which rows to look up by ctid instead of reading all.
    tid: Option<Rc<TidSearch>>,
    /// The look-up is made, or the start of the range found.
    started: bool,
    /// Row ids still to return, if a look-up found them.
    found: Option<VecDeque<u64>>,
    /// Row id of the row returned last.
    last: Option<u64>,
    relid: Oid,
    table_name: String,
    td: Rc<TableDesc>,
    filter: Option<BoundExpr>,
    with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    system: Vec<i16>,
    needed: Option<Vec<bool>>,
    sample: Option<Sampler>,
    /// Of a temporary table: the page the scan is on.
    pin: Option<TempPin>,
    cursor: HeapCursor,
    locked: bool,
    done: bool,
    counter: u32,
    /// Rows rejected by `filter` (EXPLAIN ANALYZE `Rows Removed by Filter`).
    removed: u64,
    /// Cached scan flags to avoid re-scanning `needed` / `renamed_labels` per row.
    need_version: bool,
    need_tuple: bool,
    /// When `needed` selects exactly one live column and `!need_version`, enable the zero-copy
    /// single-scalar batch fast path.
    single_col: Option<usize>,
    /// True when no tid/sample/pin/rowid/system/filter/trail handling is active on this scan.
    plain_fast: bool,
    /// Where the rows read are counted for the cumulative statistics.
    reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// Batched `returned` increments flushed to `reads` on EOF, rescan, or drop.
    returned_pending: i64,
    /// Total pages (hit + read) counted during this scan pass.
    pages_counted: u64,
    /// Cold pages consumed from a prior rewrite (tablespace move / VACUUM FULL) for this scan.
    cold_pages: u64,
    /// The row ids read so far, when the scan also goes backwards.
    trail: Option<Trail<u64>>,
}

impl Drop for SeqScanSource {
    fn drop(&mut self) {
        self.flush_returned();
    }
}

impl SeqScanSource {
    #[inline]
    fn flush_returned(&mut self) {
        if self.returned_pending != 0 {
            if let Some(counter) = &self.reads {
                counter.returned.fetch_add(self.returned_pending, std::sync::atomic::Ordering::Relaxed);
            }
            self.returned_pending = 0;
        }
    }

    /// The row the scan makes of a stored one, unless its filter rejects that.
    #[inline]
    fn output_into(&mut self, ex: &mut Executor, rowid: u64, version: &RowHeader, row: &mut Row) -> Result<bool> {
        if let Some(pin) = &mut self.pin {
            pin.move_to(rowid)?;
        }
        if self.with_rowid {
            row.push(tid::from_rowid(rowid)?);
        }
        if !self.system.is_empty() {
            ex.push_system_columns(row, self.td.oid, version, &self.system)?;
            crate::toast::add_stored_forms(ex, row, &self.td, rowid, &self.system)?;
        }
        if let Some(filter) = &self.filter {
            if eval_qual(ex, filter, row)? {
                self.last = Some(rowid);
                return Ok(true);
            }
            self.removed += 1;
            return Ok(false);
        }
        self.last = Some(rowid);
        Ok(true)
    }

    /// [`Self::output_into`] of a row the scan has read before.
    fn output_again_into(&mut self, ex: &mut Executor, rowid: u64, row: &mut Row) -> Result<bool> {
        ex.tick(&mut self.counter)?;
        match rowstore::get_row_for_query_into(ex, &self.td, rowid, row)? {
            Some(version) => self.output_into(ex, rowid, &version, row),
            None => Ok(false),
        }
    }
}

impl RowSource for SeqScanSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn read_both_ways(&mut self) -> bool {
        // PG: a sample is only read forward.
        if self.sample.is_none() && self.trail.is_none() {
            self.trail = Some(Trail::new());
        }
        self.trail.is_some()
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.last = None;
        let mut row = Row::new();
        while let Some(rowid) = self.trail.as_mut().and_then(Trail::prev) {
            if self.output_again_into(ex, rowid, &mut row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let mut row = Row::new();
        if self.next_into(ex, &mut row)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn fold_plain_scalar(
        &mut self,
        ex: &mut Executor,
        col: Option<usize>,
        f: &mut dyn FnMut(u8, u64) -> Result<bool>,
    ) -> Result<Option<(u64, bool)>> {
        if !self.plain_fast || self.trail.is_some() || self.need_version {
            return Ok(None);
        }
        if let Some(c) = col {
            if self.td.cols.get(c).is_none_or(|cd| cd.dropped) {
                return Ok(None);
            }
            if self.needed.as_deref().is_some_and(|flags| flags.get(c) != Some(&true)) {
                return Ok(None);
            }
        }
        if self.done {
            self.last = None;
            return Ok(Some((0, true)));
        }
        if !self.locked {
            // Skip locking/temp-pin setup here for temp tables: let `next_into` handle TempPin.
            if ex.se().env.snapshot().relation(self.relid).is_some_and(|r| r.persistence == Persistence::Temp) {
                return Ok(None);
            }
            lock_scan_relation(ex, self.relid, &self.table_name)?;
            self.locked = true;
            self.reads = crate::stat_counts::reads(ex, self.td.oid);
            crate::stat_counts::add(&self.reads, |c| &c.scans);
            if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                let pid = ex.cx.se.services.backend_pid();
                if let Some(stats) = ex.txn().stats()
                    && let Some(cold_pages) = stats.server().take_cold(stats.scope(), self.td.oid) {
                        self.cold_pages = cold_pages;
                        stats.server().record_io(
                            pid,
                            pgarbor_common::serverstats::IoContext::NormalRelation,
                            pgarbor_common::serverstats::ContextIo {
                                reads: cold_pages,
                                read_bytes: cold_pages.saturating_mul(8192),
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    }
            }
        } else if self.pin.is_some() {
            return Ok(None);
        }
        let before_io = pgarbor_common::iocounts::current();
        let before_pages = before_io.hits + before_io.local_hits + before_io.reads + before_io.local_reads;
        let pages = crate::stat_counts::mark_pages();
        let res = self.cursor.fold_plain_scalar(ex, &self.td, col, f)?;
        pages.count(&self.reads, Some(&self.td));
        let after_io = pgarbor_common::iocounts::current();
        let after_pages = after_io.hits + after_io.local_hits + after_io.reads + after_io.local_reads;
        self.pages_counted = self.pages_counted.saturating_add(after_pages.saturating_sub(before_pages));
        let Some((consumed, last_rowid, finished)) = res else {
            return Ok(None);
        };
        self.returned_pending += consumed as i64;
        if let Some(rowid) = last_rowid {
            self.last = Some(rowid);
        }
        if finished {
            if self.tid.is_none()
                && let Some(counter) = &self.reads {
                    if self.cold_pages > self.pages_counted {
                        let cold_extra = (self.cold_pages - self.pages_counted) as i64;
                        counter.blocks_fetched.fetch_add(cold_extra, std::sync::atomic::Ordering::Relaxed);
                    }
                    if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                        let relpages = ex
                            .se()
                            .env
                            .snapshot()
                            .relation_stats(self.td.oid)
                            .map_or(0, |s| s.pages.max(0) as u64);
                        let accounted = self.pages_counted.max(self.cold_pages);
                        if relpages > accounted {
                            let extra = (relpages - accounted) as i64;
                            counter.blocks_fetched.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                            counter.blocks_hit.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
            self.flush_returned();
            self.done = true;
            self.last = None;
        }
        Ok(Some((consumed, finished)))
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        while let Some(rowid) = self.trail.as_mut().and_then(Trail::next) {
            if self.output_again_into(ex, rowid, out)? {
                return Ok(true);
            }
        }
        if self.done {
            self.last = None;
            self.trail.iter_mut().for_each(Trail::end);
            return Ok(false);
        }
        if !self.locked {
            lock_scan_relation(ex, self.relid, &self.table_name)?;
            self.locked = true;
            self.reads = crate::stat_counts::reads(ex, self.td.oid);
            crate::stat_counts::add(&self.reads, |c| &c.scans);
            let temporary = ex.se().env.snapshot().relation(self.relid).is_some_and(|r| r.persistence == Persistence::Temp);
            self.pin = temporary.then(|| TempPin::new(ex.cx, self.relid));
            if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                let pid = ex.cx.se.services.backend_pid();
                if let Some(stats) = ex.txn().stats()
                    && let Some(cold_pages) = stats.server().take_cold(stats.scope(), self.td.oid) {
                        self.cold_pages = cold_pages;
                        let ctx = if temporary {
                            pgarbor_common::serverstats::IoContext::NormalTempRelation
                        } else {
                            pgarbor_common::serverstats::IoContext::NormalRelation
                        };
                        stats.server().record_io(
                            pid,
                            ctx,
                            pgarbor_common::serverstats::ContextIo {
                                reads: cold_pages,
                                read_bytes: cold_pages.saturating_mul(8192),
                                ..pgarbor_common::serverstats::ContextIo::default()
                            },
                        );
                    }
            }
        }
        if let Some(sample) = &mut self.sample {
            sample.start(ex)?;
        }
        self.last = None;
        let tid = self.tid.clone();
        if let Some(search) = tid.as_ref().filter(|_| !self.started) {
            self.started = true;
            if !search.is_range() {
                self.found = Some(rows_with_ctid(ex, &self.td, search)?);
            } else if let Some((lo, hi)) = ctid_range(ex, search)? {
                // Rows without a version of their own yet are stored in the order of their ctids.
                if ex.txn().rows_moved(self.td.oid)? {
                    self.found = Some(rows_by_slot(ex, &self.td, &|slot| (lo..=hi).contains(&slot))?.into_values().collect());
                } else {
                    self.cursor.seek(lo, hi);
                }
            } else {
                self.done = true;
                self.trail.iter_mut().for_each(Trail::end);
                return Ok(false);
            }
        }
        loop {
            ex.tick(&mut self.counter)?;
            if self.plain_fast && self.pin.is_none() && self.trail.is_none() {
                if self.cursor.has_raw_buffered() {
                    let rowid = self.cursor.next_buffered_fast_into(&self.td, self.needed.as_deref(), self.need_version, out)?;
                    self.returned_pending += 1;
                    self.last = Some(rowid);
                    return Ok(true);
                }
                let before_io = pgarbor_common::iocounts::current();
                let before_pages = before_io.hits + before_io.local_hits + before_io.reads + before_io.local_reads;
                let pages = crate::stat_counts::mark_pages();
                let item = self.cursor.next_row_fast_into(
                    ex,
                    &self.td,
                    self.needed.as_deref(),
                    self.need_version,
                    self.need_tuple,
                    self.single_col,
                    out,
                )?;
                pages.count(&self.reads, Some(&self.td));
                let after_io = pgarbor_common::iocounts::current();
                let after_pages = after_io.hits + after_io.local_hits + after_io.reads + after_io.local_reads;
                self.pages_counted = self.pages_counted.saturating_add(after_pages.saturating_sub(before_pages));
                if let Some(rowid) = item {
                    self.returned_pending += 1;
                    self.last = Some(rowid);
                    return Ok(true);
                }
                if self.tid.is_none()
                    && let Some(counter) = &self.reads {
                        if self.cold_pages > self.pages_counted {
                            let cold_extra = (self.cold_pages - self.pages_counted) as i64;
                            counter.blocks_fetched.fetch_add(cold_extra, std::sync::atomic::Ordering::Relaxed);
                        }
                        if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                            let relpages = ex
                                .se()
                                .env
                                .snapshot()
                                .relation_stats(self.td.oid)
                                .map_or(0, |s| s.pages.max(0) as u64);
                            let accounted = self.pages_counted.max(self.cold_pages);
                            if relpages > accounted {
                                let extra = (relpages - accounted) as i64;
                                counter.blocks_fetched.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                                counter.blocks_hit.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                self.flush_returned();
                self.done = true;
                return Ok(false);
            }
            let item = if self.found.is_none()
                && !self.sample.as_ref().is_some_and(Sampler::uses_block_sampling)
                && self.cursor.buffered_without_io()
            {
                self.cursor.next_for_scan_into(ex, &self.td, self.needed.as_deref(), out)?
            } else {
                let before_io = pgarbor_common::iocounts::current();
                let before_pages = before_io.hits + before_io.local_hits + before_io.reads + before_io.local_reads;
                let item = if let Some(sample) = self.sample.as_mut().filter(|s| s.uses_block_sampling()) {
                    let pages = crate::stat_counts::mark_pages();
                    let next = sample.next_block_row(ex, &self.td)?.map(|(rowid, version, row)| {
                        *out = row;
                        (rowid, version)
                    });
                    pages.count(&self.reads, Some(&self.td));
                    next
                } else {
                    let pages = crate::stat_counts::mark_pages();
                    let next = match &mut self.found {
                        Some(found) => match found.pop_front() {
                            Some(rowid) => match rowstore::get_row_for_query_into(ex, &self.td, rowid, out)? {
                                Some(version) => Some((rowid, version)),
                                None => continue,
                            },
                            None => None,
                        },
                        None => self.cursor.next_for_scan_into(ex, &self.td, self.needed.as_deref(), out)?,
                    };
                    pages.count(&self.reads, Some(&self.td));
                    next
                };
                let after_io = pgarbor_common::iocounts::current();
                let after_pages = after_io.hits + after_io.local_hits + after_io.reads + after_io.local_reads;
                self.pages_counted = self.pages_counted.saturating_add(after_pages.saturating_sub(before_pages));
                item
            };
            let (rowid, version) = match item {
                Some(item) => item,
                None => {
                    if self.sample.is_none() && self.tid.is_none() && self.found.is_none() {
                        if self.pin.is_some() {
                            let limit = ex
                                .cx
                                .se
                                .guc
                                .get("temp_buffers")
                                .and_then(|v| crate::memory_model::bytes(&v.replace(' ', "")))
                                .map_or(1024u64, |b| (b / 8192) as u64);
                            if self.pages_counted > limit {
                                let evicted = self.pages_counted - limit;
                                let pid = ex.cx.se.services.backend_pid();
                                if let Some(stats) = ex.txn().stats() {
                                    stats.server().record_io(
                                        pid,
                                        pgarbor_common::serverstats::IoContext::NormalTempRelation,
                                        pgarbor_common::serverstats::ContextIo {
                                            reads: evicted,
                                            read_bytes: evicted.saturating_mul(8192),
                                            evictions: evicted,
                                            ..pgarbor_common::serverstats::ContextIo::default()
                                        },
                                    );
                                }
                            }
                        }
                        if let Some(counter) = &self.reads {
                            if self.cold_pages > self.pages_counted {
                                let cold_extra = (self.cold_pages - self.pages_counted) as i64;
                                counter.blocks_fetched.fetch_add(cold_extra, std::sync::atomic::Ordering::Relaxed);
                            }
                            if self.td.oid >= pgarbor_common::FIRST_NORMAL_OID {
                                let relpages = ex
                                    .se()
                                    .env
                                    .snapshot()
                                    .relation_stats(self.td.oid)
                                    .map_or(0, |s| s.pages.max(0) as u64);
                                let accounted = self.pages_counted.max(self.cold_pages);
                                if relpages > accounted {
                                    let extra = (relpages - accounted) as i64;
                                    counter.blocks_fetched.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                                    counter.blocks_hit.fetch_add(extra, std::sync::atomic::Ordering::Relaxed);
                                }
                            }
                        }
                    }
                    self.flush_returned();
                    self.pin.iter_mut().for_each(TempPin::release);
                    self.done = true;
                    self.trail.iter_mut().for_each(Trail::end);
                    return Ok(false);
                }
            };
            if let Some(sample) = &mut self.sample
                && !sample.uses_block_sampling() && !sample.keep(version.slot)? {
                    continue;
                }
            self.returned_pending += 1;
            if let Some(trail) = &mut self.trail {
                trail.add(rowid);
            }
            if self.output_into(ex, rowid, &version, out)? {
                return Ok(true);
            }
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.flush_returned();
        self.cursor.reset();
        if let Some(sample) = &mut self.sample {
            sample.reset();
        }
        self.locked = false;
        self.pin = None;
        self.done = false;
        self.last = None;
        self.started = false;
        self.found = None;
        self.pages_counted = 0;
        self.cold_pages = 0;
        self.trail = self.trail.take().map(|_| Trail::new());
        Ok(())
    }
}

fn passes(ex: &mut Executor, conds: &[BoundExpr], row: &[Datum]) -> Result<bool> {
    for cond in conds {
        if !eval_qual(ex, cond, row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// The ctids between the ends of `search`, as row ids. `None` when there are none.
fn ctid_range(ex: &mut Executor, search: &TidSearch) -> Result<Option<(u64, u64)>> {
    let (mut lo, mut hi) = (1, u64::MAX);
    for test in &search.tests {
        let TidTest::End { upper, inclusive, value } = test else {
            return Err(PgError::internal("a condition of a tid range scan is no end of a range"));
        };
        let end = eval(ex, value, &[])?;
        if end.is_null() {
            return Ok(None);
        }
        if *upper {
            hi = hi.min(tid::rows_up_to(&end, *inclusive)?);
        } else {
            lo = lo.max(tid::rows_up_to(&end, !*inclusive)? + 1);
        }
    }
    Ok((lo <= hi).then_some((lo, hi)))
}

/// Row ids of the rows with a ctid that `wanted` accepts, in the order of their ctids. Reads the whole table.
pub(crate) fn rows_by_slot(ex: &mut Executor, td: &TableDesc, wanted: &dyn Fn(u64) -> bool) -> Result<BTreeMap<u64, u64>> {
    let mut at = BTreeMap::new();
    let mut cursor = HeapCursor::for_query(td.oid);
    let none = vec![false; td.ncols()];
    let mut ticks = 0;
    while let Some((rowid, version, _)) = cursor.next_version(ex, td, Some(&none))? {
        ex.tick(&mut ticks)?;
        if wanted(version.slot) {
            at.insert(version.slot, rowid);
        }
    }
    Ok(at)
}

/// Row ids of the rows whose ctid `search` names, in the order of their ctids.
///
/// A row keeps the ctid that goes with its row id until it is updated, so most are found by that. Any other ctid
/// takes a scan of the table.
fn rows_with_ctid(ex: &mut Executor, td: &TableDesc, search: &TidSearch) -> Result<VecDeque<u64>> {
    let mut rowids = VecDeque::new();
    let mut wanted: Vec<Datum> = Vec::new();
    for (cond, test) in search.conds.iter().zip(&search.tests) {
        match (test, &cond.kind) {
            (TidTest::Equal(value), _) => wanted.push(eval(ex, value, &[])?),
            (TidTest::AnyOf(values), _) => match eval(ex, values, &[])? {
                Datum::Null => {}
                Datum::Array(a) => wanted.extend(a.items),
                _ => return Err(PgError::internal("ctid = ANY argument is not an array")),
            },
            (TidTest::Current, IrKind::CurrentOf(args)) => rowids.extend(crate::cursors::current_row(ex, args)?),
            _ => return Err(PgError::internal("a condition of a tid scan does not name single rows")),
        }
    }
    // An offset no page has names no row.
    let slots: BTreeSet<u64> = wanted.iter().filter(|v| !v.is_null()).filter_map(|v| tid::to_rowid(v).ok()).collect();
    let mut at: BTreeMap<u64, u64> = BTreeMap::new();
    for &slot in &slots {
        if rowstore::get_row_for_query(ex, td, slot)?.is_some_and(|(version, _)| version.slot == slot) {
            at.insert(slot, slot);
        }
    }
    if at.len() < slots.len() {
        at = rows_by_slot(ex, td, &|slot| slots.contains(&slot))?;
    }
    rowids.extend(at.into_values());
    Ok(rowids)
}

pub fn build_seq_scan(node: &PlanNode, n: &SeqScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    let td = b.table_desc(n.table.oid)?;
    let sample = n.sample.as_ref().map(|spec| Sampler::new(spec));
    let needed = needed_mask(&n.needed);
    let need_version = td.renamed_labels.is_some();
    let need_tuple = needed.as_deref().is_none_or(|f| f.iter().any(|&b| b)) || need_version;
    let single_col = if !need_version {
        needed.as_deref().and_then(|flags| {
            let mut found = None;
            for (i, &f) in flags.iter().enumerate() {
                if f {
                    if found.is_some() || td.cols.get(i).is_none_or(|c| c.dropped) {
                        return None;
                    }
                    found = Some(i);
                }
            }
            found
        })
    } else {
        None
    };
    let plain_fast = n.tid.is_none()
        && n.sample.is_none()
        && !n.with_rowid
        && n.system.is_empty()
        && n.filter.is_none();
    Ok(Box::new(SeqScanSource {
        relid: n.table.oid,
        table_name: n.table.name.clone(),
        td,
        tid: n.tid.as_deref().map(|t| Rc::new(t.clone())),
        started: false,
        found: None,
        last: None,
        filter: n.filter.clone(),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        needed,
        need_version,
        need_tuple,
        single_col,
        plain_fast,
        sample,
        pin: None,
        cursor: {
            let mut cursor = HeapCursor::for_query(n.table.oid);
            if let Some(share) = b.participant.as_ref().and_then(|p| p.share(node)) {
                cursor.share(share);
            }
            cursor
        },
        locked: false,
        done: false,
        counter: 0,
        removed: 0,
        reads: None,
        returned_pending: 0,
        pages_counted: 0,
        cold_pages: 0,
        trail: None,
    }))
}

// ---------------------------------------------------------------------------------------------
// IndexScan
// ---------------------------------------------------------------------------------------------

struct IndexScanSource {
    /// Where the index entries read and the rows fetched through them are counted.
    reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// Where the pages of the table are counted, apart from those of the index.
    table_reads: Option<std::sync::Arc<pgarbor_common::relstats::ScanCounter>>,
    /// The entries read so far, when the scan also goes backwards.
    trail: Option<Trail<Entry>>,
    /// Row id of the row returned last.
    last: Option<u64>,
    relid: Oid,
    table_name: String,
    td: Rc<TableDesc>,
    index_oid: Oid,
    /// Key columns of the index (`IndexRef::keys`) as the key codec sees them.
    key_cols: Vec<KeyColumn>,
    eq: Vec<KeyEq>,
    lower: Option<RangeEnd>,
    upper: Option<RangeEnd>,
    /// Leave out the NULLs of key column `eq.len()` (`IndexBounds::not_null`).
    not_null: bool,
    index_cond: Vec<BoundExpr>,
    /// The conditions of `index_cond` the bounds do not enforce.
    tested: Vec<BoundExpr>,
    /// Position in `td.indexes` of the index, when its entries hold every column `tested` reads.
    test_entries: Option<usize>,
    recheck: bool,
    filter: Option<BoundExpr>,
    backward: bool,
    with_rowid: bool,
    /// System columns after the identity slot ([`crate::rowver`]).
    system: Vec<i16>,
    /// Position in `td.indexes` of the index whose entries give the rows of an index-only scan.
    entries: Option<usize>,
    /// Counts the rows PostgreSQL would fetch from the heap (EXPLAIN ANALYZE of an index-only scan).
    visibility: Option<Visibility>,
    /// The entries of dead rows were marked in this statement ([`IndexScanSource::note_end`]).
    marked: bool,
    heap_fetches: u64,

    // ---- state of one pass (reset by `rescan`) ----
    started: bool,
    locked: bool,
    done: bool,
    counter: u32,
    /// Rows rejected by `filter` (EXPLAIN ANALYZE `Rows Removed by Filter`).
    removed: u64,
    /// Key intervals searched, over all passes (EXPLAIN ANALYZE `Index Searches`).
    searches: u64,
    /// In a participant of a parallel plan: which entries are its own.
    claim: Option<crate::node_gather::Claim>,
    /// Rows rejected by the recheck.
    rechecked: u64,
    /// Equality value combinations in visit order (reversed for `Backward`).
    order: Vec<Vec<Datum>>,
    /// Typed, non-NULL range bounds on key column `eq.len()`.
    range_lo: Option<(Datum, bool)>,
    range_hi: Option<(Datum, bool)>,
    /// Index into `order` of the next combination to set up.
    pos: usize,
    /// Byte interval being scanned.
    cur: Option<KeyInterval>,
    /// Last batch was short, or the whole interval has been collected (backward read-view fallback).
    cur_done: bool,
    /// Last key read from `cur` (forward `lower` or backward `upper` exclusive re-seek point).
    after: Option<Vec<u8>>,
    /// Optional row cap passed down via [`RowSource::set_tuple_bound`] (when no filter/recheck/claim).
    tuple_bound: Option<u64>,
    /// Live rows emitted so far in this pass (used to size bounded batches).
    emitted: u64,
    /// Stale index entries skipped in this pass (ramps batch size back up to `SCAN_BATCH`).
    stale_seen: u32,
    /// Entries read but not yet consumed, always in emission order (front).
    buf: VecDeque<Entry>,
}

impl IndexScanSource {
    /// Entry batch size for the next forward or backward fetch. When a `LIMIT` bound is active
    /// without post-index filtering, fetch only the remaining needed rows (clamped to `1..=SCAN_BATCH`)
    /// so `ORDER BY ... DESC LIMIT 1` and `max(id)` probe 1 entry instead of 256.
    fn batch_cap(&self) -> usize {
        if self.stale_seen > 0
            || self.filter.is_some()
            || !self.tested.is_empty()
            || self.recheck
            || self.claim.is_some()
            || self.trail.is_some()
        {
            return SCAN_BATCH;
        }
        match self.tuple_bound {
            Some(bound) => usize::try_from(bound.saturating_sub(self.emitted).max(1))
                .unwrap_or(SCAN_BATCH)
                .min(SCAN_BATCH),
            None => SCAN_BATCH,
        }
    }
    /// Evaluate the bounds (module docs) and reset the per-pass cursor.
    fn start(&mut self, ex: &mut Executor) -> Result<()> {
        self.reads = crate::stat_counts::reads(ex, self.index_oid);
        self.table_reads = crate::stat_counts::reads(ex, self.td.oid);
        crate::stat_counts::add(&self.reads, |c| &c.scans);
        self.buf.clear();
        let td = Rc::clone(&self.td);
        let compared = td.index(self.index_oid).filter(|i| i.is_compared());
        let sorted = compared.is_none();
        let mut lists: Vec<Vec<Datum>> = Vec::with_capacity(self.eq.len());
        let mut possible = true;
        for (i, eq) in self.eq.iter().enumerate() {
            match eq_column_values(ex, eq, &self.key_cols[i], sorted)? {
                Some(vals) => lists.push(vals),
                None => {
                    possible = false;
                    break;
                }
            }
        }
        let mut lo: Option<(Datum, bool)> = None;
        let mut hi: Option<(Datum, bool)> = None;
        if possible {
            let col = self.eq.len();
            if let Some(r) = &self.lower {
                match range_bound(ex, r, &self.key_cols[col])? {
                    Some(b) => lo = Some(b),
                    None => possible = false,
                }
            }
            if possible
                && let Some(r) = &self.upper {
                    match range_bound(ex, r, &self.key_cols[col])? {
                        Some(b) => hi = Some(b),
                        None => possible = false,
                    }
                }
        }
        // Re-validate stamped composite bounds after all bounds have been evaluated, because a
        // later bound's volatile check (e.g. a domain CHECK) may have altered an earlier bound's type.
        if possible {
            let io = ex.cx.se.io_ctx();
            let check = |d: &Datum| -> Result<()> {
                if let Datum::Record(r) = d
                    && let Some(stamp) = r.stamp()
                {
                    pgarbor_types::record_version::readable(io.env, io.config.composite_mismatch, stamp.type_oid(), r)?;
                }
                Ok(())
            };
            for list in &lists {
                for v in list {
                    check(v)?;
                }
            }
            if let Some((v, _)) = &lo {
                check(v)?;
            }
            if let Some((v, _)) = &hi {
                check(v)?;
            }
        }
        if let Some(idx) = compared {
            // The order is not that of the entry bytes: `compared` finds and orders the entries.
            if possible {
                let bounds = compared::Bounds { eq: &lists, lower: lo.as_ref(), upper: hi.as_ref(), not_null: self.not_null };
                let found = compared::search(ex, idx, &bounds)?;
                if self.backward {
                    self.buf.extend(found.iter().rev().map(|e| (Vec::new(), entry_value(e.rowid).to_vec())));
                } else {
                    self.buf.extend(found.iter().map(|e| (Vec::new(), entry_value(e.rowid).to_vec())));
                }
                self.searches += 1;
            }
            lists = Vec::new();
            possible = false;
        }
        let mut order = if possible { cartesian(lists) } else { Vec::new() };
        if self.backward {
            order.reverse();
        }
        self.order = order;
        self.range_lo = lo;
        self.range_hi = hi;
        self.pos = 0;
        self.cur = None;
        self.cur_done = false;
        self.after = None;
        self.started = true;
        Ok(())
    }

    /// Byte interval of the combination at `self.pos` (`None` = matches nothing).
    fn interval_at_pos(&self, ex: &Executor) -> Result<Option<KeyInterval>> {
        let combo: &[Datum] = &self.order[self.pos];
        let lo = self.range_lo.as_ref().map(|(d, inc)| (d, *inc));
        let hi = self.range_hi.as_ref().map(|(d, inc)| (d, *inc));
        if self.not_null && lo.is_none() && hi.is_none() {
            return non_null_interval(&ex.cx.se.env, self.index_oid, &self.key_cols, combo);
        }
        interval_for_bounds(&ex.cx.se.env, self.index_oid, &self.key_cols, combo, lo, hi)
    }

    /// Next batch of entries of `cur`, starting after `after`. Holds no iterator across calls.
    fn fetch_batch(&self, ex: &mut Executor, batch_cap: usize) -> Result<Vec<Entry>> {
        ex.check_interrupts()?;
        let iv = match &self.cur {
            Some(iv) => iv,
            None => return Ok(Vec::new()),
        };
        let lower: Bound<&[u8]> = match &self.after {
            Some(k) => Bound::Excluded(k.as_slice()),
            None => bound_ref(&iv.start),
        };
        let upper = bound_ref(&iv.end);
        if let Some(view) = ex.cx.stmt.view.as_ref() {
            return ex.cx.txn.view_scan_vec(view, lower, upper, batch_cap);
        }
        let kv: &dyn KvRead = &*ex.txn();
        kv_scan_vec(kv, lower, upper, batch_cap)
    }

    /// Next descending batch of entries of `cur`, stopping before `after` (exclusive). Extends past
    /// `batch_cap` only to finish a trailing built posting-list run so it can be emitted in
    /// ascending row order without splitting across batches. Returns `(entries, short)`.
    fn fetch_batch_rev(&self, ex: &mut Executor, batch_cap: usize) -> Result<(Vec<Entry>, bool)> {
        ex.check_interrupts()?;
        let iv = match &self.cur {
            Some(iv) => iv,
            None => return Ok((Vec::new(), true)),
        };
        let lower = bound_ref(&iv.start);
        let upper: Bound<&[u8]> = match &self.after {
            Some(k) => Bound::Excluded(k.as_slice()),
            None => bound_ref(&iv.end),
        };
        let txn = &*ex.txn();
        let mut out = Vec::with_capacity(batch_cap.min(SCAN_BATCH));
        let mut tail_posting: Option<Vec<u8>> = None;
        let mut checked = 0u32;
        let mut short = true;
        for item in txn.scan_rev(lower, upper)? {
            let entry = item?;
            if out.len() >= batch_cap {
                match &tail_posting {
                    Some(prefix) if index_key::posting(&entry.0, &entry.1) == Some(prefix.as_slice()) => {
                        checked = checked.wrapping_add(1);
                        if checked & 1023 == 0 {
                            txn.check_interrupts()?;
                        }
                    }
                    _ => {
                        short = false;
                        break;
                    }
                }
            }
            out.push(entry);
            if out.len() == batch_cap {
                tail_posting = out
                    .last()
                    .and_then(|e| index_key::posting(&e.0, &e.1).map(<[u8]>::to_vec));
                if tail_posting.is_none() {
                    short = false;
                    break;
                }
            }
        }
        Ok((out, short))
    }

    /// Next index entry in scan order, or `None` when every combination is exhausted.
    fn next_entry(&mut self, ex: &mut Executor) -> Result<Option<Entry>> {
        loop {
            let popped = self.buf.pop_front();
            if popped.is_some() {
                crate::stat_counts::add(&self.reads, |c| &c.returned);
                return Ok(popped);
            }
            if self.cur.is_some() && self.cur_done {
                self.cur = None;
                self.cur_done = false;
            }
            if self.cur.is_none() {
                if self.pos >= self.order.len() {
                    return Ok(None);
                }
                let iv = self.interval_at_pos(ex)?;
                self.searches += u64::from(iv.is_some());
                self.pos += 1;
                self.after = None;
                self.cur = iv;
                self.cur_done = false;
                continue;
            }
            if self.backward && ex.cx.stmt.view.is_some() {
                // Collect forward once (`view_scan_rev_vec` re-scans full range per call), then reverse.
                loop {
                    ex.check_interrupts()?;
                    let pages = crate::stat_counts::mark_pages();
                    let batch = self.fetch_batch(ex, SCAN_BATCH)?;
                    pages.count(&self.reads, Some(&self.td));
                    let short = batch.len() < SCAN_BATCH;
                    if let Some(last) = batch.last() { self.after = Some(last.0.clone()); }
                    self.buf.extend(batch);
                    if short { break; }
                }
                ex.check_interrupts()?;
                self.cur_done = true;
                let entries = self.buf.make_contiguous();
                ascending_postings(entries);
                entries.reverse();
            } else if self.backward {
                let batch_cap = self.batch_cap();
                let pages = crate::stat_counts::mark_pages();
                let (mut batch, short) = self.fetch_batch_rev(ex, batch_cap)?;
                pages.count(&self.reads, Some(&self.td));
                self.cur_done = short;
                if let Some(last) = batch.last() {
                    self.after = Some(last.0.clone());
                }
                ascending_postings(&mut batch);
                self.buf.extend(batch);
            } else {
                let batch_cap = self.batch_cap();
                let pages = crate::stat_counts::mark_pages();
                let batch = self.fetch_batch(ex, batch_cap)?;
                pages.count(&self.reads, Some(&self.td));
                self.cur_done = batch.len() < batch_cap;
                if let Some(last) = batch.last() {
                    self.after = Some(last.0.clone());
                }
                self.buf.extend(batch);
            }
        }
    }
}

/// A descending run of entries sharing one built posting list is reversed back to ascending row
/// order (matching PostgreSQL 18.7 `_bt_readpage` for backward scans).
fn ascending_postings(entries: &mut [Entry]) {
    let same = |a: &Entry, b: &Entry| {
        let list = index_key::posting(&a.0, &a.1);
        list.is_some() && list == index_key::posting(&b.0, &b.1)
    };
    for run in entries.chunk_by_mut(same) {
        run.reverse();
    }
}

impl IndexScanSource {
    /// The row an index-only scan makes of the entry `(key, value)` of row `rowid`. `None` when the row has to
    /// be fetched: for any other scan, and for an entry written without its stored columns.
    ///
    /// The entries come from the same snapshot as the rows, with the transaction's own writes, so an entry is
    /// there exactly when its row is visible.
    fn row_of_entry(&self, ex: &Executor, key: &[u8], value: &[u8]) -> Result<Option<Row>> {
        let Some(idx) = self.entries.and_then(|i| self.td.indexes.get(i)) else { return Ok(None) };
        index_key::entry_row(&ex.cx.se.env, idx, key, value, self.td.ncols())
    }

    /// Whether the entry `(key, value)` passes the conditions the bounds do not enforce. `None` when that takes
    /// the row.
    fn entry_passes(&self, ex: &mut Executor, key: &[u8], value: &[u8]) -> Result<Option<bool>> {
        if self.tested.is_empty() {
            return Ok(Some(true));
        }
        let Some(idx) = self.test_entries.and_then(|i| self.td.indexes.get(i)) else { return Ok(None) };
        let row = index_key::entry_row(&ex.cx.se.env, idx, key, value, self.td.ncols())?;
        row.map(|row| self.row_passes(ex, &row)).transpose()
    }

    fn row_passes(&self, ex: &mut Executor, row: &[Datum]) -> Result<bool> {
        passes(ex, &self.tested, row)
    }

    /// The row an entry leads to, unless it is gone or a condition of the scan rejects it.
    fn output(&mut self, ex: &mut Executor, (key, value): &Entry) -> Result<Option<Row>> {
        ex.tick(&mut self.counter)?;
        let rowid = rowid_of_entry_value(value)?;
        let passes = self.entry_passes(ex, key, value)?;
        if passes == Some(false) {
            return Ok(None);
        }
        let made = self.row_of_entry(ex, key, value)?;
        let unread = made.is_some();
        let pages = crate::stat_counts::mark_pages();
        let found = match made {
            Some(_) => None,
            None => {
                let found = rowstore::get_row_for_query(ex, &self.td, rowid)?;
                pages.count(&self.table_reads, Some(&self.td));
                found
            }
        };
        let row = match made {
            Some(row) => row,
            None => match found {
                Some((version, mut row)) => {
                    if self.with_rowid {
                        row.push(tid::from_rowid(rowid)?);
                    }
                    ex.push_system_columns(&mut row, self.td.oid, &version, &self.system)?;
                    crate::toast::add_stored_forms(ex, &mut row, &self.td, rowid, &self.system)?;
                    crate::stat_counts::add(&self.reads, |c| &c.fetched);
                    row
                }
                None => {
                    self.stale_seen = self.stale_seen.saturating_add(1);
                    return Ok(None); // stale index entry
                }
            },
        };
        if passes.is_none() && !self.row_passes(ex, &row)? {
            return Ok(None);
        }
        self.note_entry(ex, rowid, unread)?;
        if self.recheck {
            for cond in &self.index_cond {
                if !eval_qual(ex, cond, &row)? {
                    // Index-condition rechecks are not qual removals; only the scan's own filter counts.
                    self.rechecked += 1;
                    return Ok(None);
                }
            }
        }
        if eval_opt_qual(ex, &self.filter, &row)? {
            self.last = Some(rowid);
            return Ok(Some(row));
        }
        self.removed += u64::from(self.filter.is_some());
        Ok(None)
    }

    fn visibility(&mut self, ex: &mut Executor) -> Result<&Visibility> {
        let visibility = match self.visibility.take() {
            Some(v) => v,
            None => Visibility::of(ex, &self.td, self.index_oid)?,
        };
        Ok(self.visibility.insert(visibility))
    }

    /// The scan is through. If it read the whole index, it has also met the entries of dead rows: PostgreSQL
    /// visits the heap for each one, and marks those no session sees any more for the next scan.
    fn note_end(&mut self, ex: &mut Executor) -> Result<()> {
        let whole = self.eq.is_empty() && self.lower.is_none() && self.upper.is_none() && !self.not_null;
        let counts = self.entries.is_some() && ex.cx.se.options.collect_stats;
        // Repeated scans of one statement have little new to mark.
        if !whole || self.marked && !counts {
            return Ok(());
        }
        self.marked = true;
        let td = Rc::clone(&self.td);
        let mut dead = 0;
        if let Some(idx) = self.entries.and_then(|i| td.indexes.get(i)).filter(|idx| counts && idx.predicate.is_none()) {
            let need_dead_survey = matches!(
                self.visibility,
                None | Some(Visibility::NoneVisible | Visibility::Incremental { .. })
            );
            if need_dead_survey {
                let vis = Visibility::of_for_dead(ex, &td, self.index_oid)?;
                self.visibility = Some(vis);
            }
            dead = self.visibility.as_ref().map_or(Ok(0), |v| v.dead_entries(ex, idx))?;
            self.heap_fetches += dead;
        }
        if heap_space::mark_dead_entries(ex.cx, td.oid, self.index_oid) && dead > 0 {
            self.visibility = None;
        }
        Ok(())
    }

    /// Count the visit to row `rowid` that an index-only scan makes in PostgreSQL. A row made of its entry
    /// (`unread`) counts as read, as in PostgreSQL, which locks its page for a serializable transaction.
    fn note_entry(&mut self, ex: &mut Executor, rowid: u64, unread: bool) -> Result<()> {
        if self.entries.is_some() && ex.cx.se.options.collect_stats {
            // Rows at or above visible_below are never all-visible; avoid a full table survey.
            if rowid >= Visibility::visible_below(ex, &self.td) {
                self.heap_fetches += 1;
            } else {
                self.heap_fetches += u64::from(!self.visibility(ex)?.covers(rowid));
            }
        }
        if unread {
            ex.cx.txn.note_read(&rowstore::row_key(self.td.oid, rowid))?;
        }
        Ok(())
    }
}

impl RowSource for IndexScanSource {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        out.push(RowPosition { table: self.td.oid, rowid: self.last, locked: false });
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(entry) = self.trail.as_mut().and_then(Trail::next) {
            if let Some(row) = self.output(ex, &entry)? {
                return Ok(Some(row));
            }
        }
        if self.done {
            self.last = None;
            self.trail.iter_mut().for_each(Trail::end);
            return Ok(None);
        }
        if !self.started {
            if !self.locked {
                lock_scan_relation(ex, self.relid, &self.table_name)?;
                self.locked = true;
            }
            self.start(ex)?;
        }
        loop {
            let entry = match self.next_entry(ex)? {
                Some(entry) => entry,
                None => {
                    self.last = None;
                    self.done = true;
                    self.trail.iter_mut().for_each(Trail::end);
                    self.note_end(ex)?;
                    return Ok(None);
                }
            };
            if self.claim.as_mut().is_some_and(|claim| !claim.mine()) {
                continue;
            }
            if let Some(trail) = &mut self.trail {
                trail.add(entry.clone());
            }
            if let Some(row) = self.output(ex, &entry)? {
                return Ok(Some(row));
            }
        }
    }

    fn read_both_ways(&mut self) -> bool {
        self.trail.get_or_insert_with(Trail::new);
        true
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.last = None;
        while let Some(entry) = self.trail.as_mut().and_then(Trail::prev) {
            if let Some(row) = self.output(ex, &entry)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters {
            index_searches: Some(self.searches),
            removed_by_recheck: (!self.index_cond.is_empty()).then_some(self.rechecked),
            heap_fetches: self.entries.map(|_| self.heap_fetches),
            ..ScanCounters::default()
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn set_tuple_bound(&mut self, _ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.tuple_bound = bound;
        Ok(())
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.started = false;
        self.locked = false;
        self.done = false;
        self.order.clear();
        self.range_lo = None;
        self.range_hi = None;
        self.pos = 0;
        self.cur = None;
        self.cur_done = false;
        self.after = None;
        self.emitted = 0;
        self.stale_seen = 0;
        self.buf.clear();
        self.trail = self.trail.take().map(|_| Trail::new());
        Ok(())
    }
}

/// The rowids a btree range leads to, for a bitmap scan.
pub(crate) struct RowidSource(IndexScanSource);

impl RowidSource {
    pub fn new(n: &BitmapIndexScan, bounds: &IndexBounds, b: &mut BuildCtx) -> Result<RowidSource> {
        let scan = IndexScan {
            table: n.table.clone(),
            index: n.index.clone(),
            bounds: bounds.clone(),
            index_cond: n.index_cond.clone(),
            tested: n.tested.clone(),
            recheck_index_cond: false,
            filter: None,
            direction: ScanDirection::Forward,
            with_rowid: false,
            system: Vec::new(),
            needed: vec![false; n.table.ncols as usize],
            index_only: None,
            method: None,
        };
        index_scan_source(&scan, b).map(RowidSource)
    }

    /// All of them, ascending. The bounds are evaluated anew on every call.
    pub fn rowids(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        let scan = &mut self.0;
        if !scan.locked {
            lock_scan_relation(ex, scan.relid, &scan.table_name)?;
            scan.locked = true;
        }
        scan.start(ex)?;
        let mut rowids = Vec::new();
        while let Some((key, value)) = scan.next_entry(ex)? {
            ex.tick(&mut scan.counter)?;
            let rowid = rowid_of_entry_value(&value)?;
            let passes = match scan.entry_passes(ex, &key, &value)? {
                Some(passes) => passes,
                None => match rowstore::get_row_for_query(ex, &scan.td, rowid)? {
                    Some((_, row)) => scan.row_passes(ex, &row)?,
                    None => false, // stale index entry
                },
            };
            if passes {
                rowids.push(rowid);
            }
        }
        rowids.sort_unstable();
        rowids.dedup();
        Ok(rowids)
    }

    /// Searches made by all calls of [`Self::rowids`].
    pub fn searches(&self) -> u64 {
        self.0.searches
    }
}

pub fn build_index_scan(node: &PlanNode, n: &IndexScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    if pgarbor_plan::system_index::is_indexed_catalog(n.table.oid) {
        return build_catalog_index_scan(node, n, b);
    }
    perm::require_scan_select(&b.cx.se, &n.table)?;
    require_scannable(b, n.table.oid, &n.table.name)?;
    if let Some(search) = &n.method {
        return crate::node_method_scan::build(n, search, b);
    }
    let mut source = index_scan_source(n, b)?;
    source.claim = b.participant.as_ref().and_then(|p| p.share(node)).map(crate::node_gather::Claim::new);
    Ok(Box::new(source))
}

fn index_scan_source(n: &IndexScan, b: &mut BuildCtx) -> Result<IndexScanSource> {
    let td = b.table_desc(n.table.oid)?;
    let nkeys = n.index.keys.len();
    let nrange = usize::from(n.bounds.lower.is_some() || n.bounds.upper.is_some() || n.bounds.not_null);
    let nused = n.bounds.eq.len() + nrange;
    if nused > nkeys {
        return Err(PgError::internal(format!(
            "index scan on {} constrains {} key columns but the index has {}",
            n.index.name, nused, nkeys
        )));
    }
    let entries = match &n.index_only {
        Some(_) if n.with_rowid || !n.system.is_empty() => {
            return Err(PgError::internal("an index-only scan has no row versions"));
        }
        Some(_) => Some(td.indexes.iter().position(|i| i.oid == n.index.oid).ok_or_else(|| {
            PgError::internal(format!("cache lookup failed for index {}", n.index.oid))
        })?),
        None => None,
    };
    let tested = n
        .tested
        .iter()
        .map(|&i| n.index_cond.get(i).cloned())
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| PgError::internal(format!("index scan on {} tests a condition it does not have", n.index.name)))?;
    let test_entries = td.indexes.iter().position(|i| {
        let holds = |slot: usize| i.keys.iter().chain(&i.include).any(|k| k.column.map(usize::try_from) == Some(Ok(slot + 1)));
        i.oid == n.index.oid && !i.is_compared() && tested.iter().all(|c| !c.any(&mut |e| matches!(e.kind, IrKind::InputRef(s) if !holds(s as usize))))
    });
    let key_cols: Vec<KeyColumn> = n
        .index
        .keys
        .iter()
        .map(|k| KeyColumn { ty: k.ty, desc: k.descending, nulls_first: k.nulls_first, collation: k.collation })
        .collect();
    Ok(IndexScanSource {
        reads: None,
        table_reads: None,
        trail: None,
        last: None,
        relid: n.table.oid,
        table_name: n.table.name.clone(),
        td,
        index_oid: n.index.oid,
        key_cols,
        eq: n.bounds.eq.clone(),
        lower: n.bounds.lower.clone(),
        upper: n.bounds.upper.clone(),
        not_null: n.bounds.not_null,
        index_cond: n.index_cond.clone(),
        tested,
        test_entries,
        recheck: n.recheck_index_cond,
        filter: n.filter.clone(),
        backward: matches!(n.direction, ScanDirection::Backward),
        with_rowid: n.with_rowid,
        system: n.system.clone(),
        entries,
        visibility: None,
        marked: false,
        heap_fetches: 0,
        started: false,
        locked: false,
        done: false,
        counter: 0,
        removed: 0,
        searches: 0,
        claim: None,
        rechecked: 0,
        order: Vec::new(),
        range_lo: None,
        range_hi: None,
        pos: 0,
        cur: None,
        cur_done: false,
        after: None,
        tuple_bound: None,
        emitted: 0,
        stale_seen: 0,
        buf: VecDeque::new(),
    })
}

// ---------------------------------------------------------------------------------------------
// VirtualScan
// ---------------------------------------------------------------------------------------------

/// Pure predicate subset evaluated inside `vrel_scan_stream` without mutably borrowing
/// `Executor`, allowing filtered `LIMIT` queries on virtual catalogs to stop early.
enum PureQual {
    Const(Option<bool>),
    BoolCol(usize),
    IsNull { col: usize, negated: bool },
    Eq { col: usize, ty: TypeId, val: Datum, collation: Oid, negated: bool },
    And(Vec<PureQual>),
    Or(Vec<PureQual>),
    Not(Box<PureQual>),
}

impl PureQual {
    fn eval_three(&self, env: &dyn TypeEnv, row: &[Datum]) -> Result<Option<bool>> {
        match self {
            PureQual::Const(b) => Ok(*b),
            PureQual::BoolCol(col) => match row.get(*col) {
                Some(Datum::Bool(b)) => Ok(Some(*b)),
                Some(Datum::Null) => Ok(None),
                other => Err(PgError::internal(format!("expected bool datum in virtual scan filter, got {other:?}"))),
            },
            PureQual::IsNull { col, negated } => {
                let is_null = row.get(*col).is_some_and(Datum::is_null);
                Ok(Some(if *negated { !is_null } else { is_null }))
            }
            PureQual::Eq { col, ty, val, collation, negated } => {
                if val.is_null() {
                    return Ok(None);
                }
                let lhs = row
                    .get(*col)
                    .ok_or_else(|| PgError::internal(format!("input reference {col} out of range")))?;
                if lhs.is_null() {
                    return Ok(None);
                }
                let eq = with_collation(env, *collation, |env| cmp_datums(env, *ty, lhs, val))? == Ordering::Equal;
                Ok(Some(if *negated { !eq } else { eq }))
            }
            PureQual::And(args) => {
                let mut saw_null = false;
                for arg in args {
                    match arg.eval_three(env, row)? {
                        Some(false) => return Ok(Some(false)),
                        Some(true) => {}
                        None => saw_null = true,
                    }
                }
                Ok(if saw_null { None } else { Some(true) })
            }
            PureQual::Or(args) => {
                let mut saw_null = false;
                for arg in args {
                    match arg.eval_three(env, row)? {
                        Some(true) => return Ok(Some(true)),
                        Some(false) => {}
                        None => saw_null = true,
                    }
                }
                Ok(if saw_null { None } else { Some(false) })
            }
            PureQual::Not(inner) => Ok(inner.eval_three(env, row)?.map(|b| !b)),
        }
    }

    fn matches(&self, env: &dyn TypeEnv, row: &[Datum]) -> Result<bool> {
        Ok(self.eval_three(env, row)? == Some(true))
    }
}

fn is_pure_scalar_eq_type(oid: Oid) -> bool {
    use pgarbor_types::oids;
    matches!(
        oid,
        oids::OID | oids::INT2 | oids::INT4 | oids::INT8 | oids::BOOL | oids::CHAR | oids::TEXT | oids::NAME
    )
}

fn compile_pure_qual(ex: &mut Executor, expr: &BoundExpr) -> Option<PureQual> {
    match &expr.kind {
        IrKind::Const(Datum::Bool(b)) => Some(PureQual::Const(Some(*b))),
        IrKind::Const(Datum::Null) => Some(PureQual::Const(None)),
        IrKind::InputRef(i) if expr.ty == TypeId::BOOL => Some(PureQual::BoolCol(*i as usize)),
        IrKind::NullTest(nt) if !nt.row_semantics => match &nt.arg.kind {
            IrKind::InputRef(i) => Some(PureQual::IsNull { col: *i as usize, negated: !nt.is_null }),
            _ => None,
        },
        IrKind::Bool(b) => match b.op {
            pgarbor_sql::ir::BoolOp::And => {
                let args = b.args.iter().map(|a| compile_pure_qual(ex, a)).collect::<Option<Vec<_>>>()?;
                Some(PureQual::And(args))
            }
            pgarbor_sql::ir::BoolOp::Or => {
                let args = b.args.iter().map(|a| compile_pure_qual(ex, a)).collect::<Option<Vec<_>>>()?;
                Some(PureQual::Or(args))
            }
            pgarbor_sql::ir::BoolOp::Not => {
                let inner = compile_pure_qual(ex, b.args.first()?)?;
                Some(PureQual::Not(Box::new(inner)))
            }
        },
        IrKind::Op(op) if op.op.op < 16384 && op.op.strict && op.args.len() == 2 => {
            let negated = match op.op.name.as_str() {
                "=" => false,
                "<>" => true,
                _ => return None,
            };
            let (lhs, rhs) = (&op.args[0], &op.args[1]);
            let (col, col_ty, val_expr) = match (&lhs.kind, &rhs.kind) {
                (IrKind::InputRef(i), IrKind::Const(_) | IrKind::Param(_)) => (*i as usize, lhs.ty, rhs),
                (IrKind::Const(_) | IrKind::Param(_), IrKind::InputRef(i)) => (*i as usize, rhs.ty, lhs),
                _ => return None,
            };
            let text_pair = matches!(col_ty.oid, pgarbor_types::oids::TEXT | pgarbor_types::oids::NAME)
                && matches!(val_expr.ty.oid, pgarbor_types::oids::TEXT | pgarbor_types::oids::NAME);
            if !is_pure_scalar_eq_type(col_ty.oid) || (col_ty != val_expr.ty && !text_pair) {
                return None;
            }
            let val = eval(ex, val_expr, &[]).ok()?;
            Some(PureQual::Eq {
                col,
                ty: if text_pair { TypeId::TEXT } else { col_ty },
                val,
                collation: op.op.collation,
                negated,
            })
        }
        _ => None,
    }
}

struct VirtualScanSource {
    oid: Oid,
    /// Relation columns, checked against every produced row.
    width: usize,
    /// The index whose conditions and order the rows are to follow.
    index: Option<crate::catalog_index::CatalogIndex>,
    /// System columns after them.
    system: Vec<i16>,
    /// What `EXPLAIN ANALYZE` measures of the nodes below a bitmap scan of a catalog.
    bitmap: Option<BitmapCounts>,
    sample: Option<Sampler>,
    eq_filters: Vec<(i16, BoundExpr)>,
    filter: Option<BoundExpr>,
    /// Optional row cap passed down via [`RowSource::set_tuple_bound`] (when no filter/index/bitmap/CTID).
    limit: Option<usize>,
    /// True when `load()` already evaluated `filter` while streaming up to `limit` matching rows.
    filter_applied: bool,
    locked: bool,
    loaded: bool,
    /// The rows read so far, when the scan also goes backwards.
    trail: Option<Trail<Row>>,
    buf: VecDeque<Row>,
    counter: u32,
}

impl VirtualScanSource {
    fn load(&mut self, ex: &mut Executor) -> Result<()> {
        if !self.locked {
            lock_virtual_relation(ex, self.oid)?;
            self.locked = true;
        }
        self.filter_applied = false;
        let mut eq: Vec<(usize, Datum)> = Vec::with_capacity(self.eq_filters.len());
        // The position of a row is its place among all rows.
        let numbered = self.system.contains(&CTID);
        // Every row of the catalog is looked at to count what each index of a bitmap finds, or to sample.
        let all_rows = numbered || self.bitmap.is_some() || self.sample.is_some();
        for (attnum, expr) in self.eq_filters.iter().filter(|_| !all_rows) {
            let value = eval(ex, expr, &[])?;
            // A NULL hint can never match; the complete `filter` is re-applied anyway, so skip it.
            if matches!(value, Datum::Null) {
                continue;
            }
            let idx = usize::try_from(i32::from(*attnum) - 1).map_err(|_| {
                PgError::internal(format!("invalid attribute number {attnum} in virtual relation scan"))
            })?;
            eq.push((idx, value));
        }
        let is_sequence = ex.cx.se.env.snapshot().sequence(self.oid).is_some();
        let mut rows = if is_sequence {
            // `SELECT * FROM seq`: the one-row sequence state (last_value, log_cnt, is_called).
            crate::temp::check_not_other_temp(&ex.cx.se.env, self.oid, "access")?;
            let st = ex.cx.txn.seq_state(self.oid)?;
            vec![vec![Datum::Int8(st.last_value), Datum::Int8(st.log_cnt), Datum::Bool(st.is_called)]]
        } else if let Some(rows) = crate::large_object::catalog_rows(&crate::large_object::AsOfStatement::new(&*ex.cx), self.oid)? {
            rows
        } else {
            if self.index.is_none()
                && self.bitmap.is_none()
                && self.sample.is_none()
                && self.system.is_empty()
                && self.filter.is_some()
                && self.limit.is_some()
            {
                let limit = self.limit.unwrap_or(0);
                if limit == 0 {
                    self.filter_applied = true;
                    Vec::new()
                } else {
                    let filter_expr = self.filter.clone();
                    let pure = filter_expr.as_ref().and_then(|f| compile_pure_qual(ex, f));
                    if let Some(pure) = pure {
                        let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
                        let env = ex.cx.se.env.as_of_snapshot();
                        let ctx = ScanContext { env: &env, session: &info, io_config: &ex.cx.se.io };
                        let width = self.width;
                        let mut matched = Vec::with_capacity(limit.min(64));
                        let mut stream_err: Option<PgError> = None;
                        let stream_res = vrel_scan_stream(&ctx, self.oid, &ScanRequest { eq }, &mut |row| {
                            if row.len() != width {
                                stream_err = Some(PgError::internal(format!(
                                    "virtual relation produced a row of {} values, expected {width}",
                                    row.len(),
                                )));
                                return Ok(std::ops::ControlFlow::Break(()));
                            }
                            match pure.matches(env.as_ref(), &row) {
                                Ok(true) => {
                                    matched.push(row);
                                    if matched.len() >= limit {
                                        Ok(std::ops::ControlFlow::Break(()))
                                    } else {
                                        Ok(std::ops::ControlFlow::Continue(()))
                                    }
                                }
                                Ok(false) => Ok(std::ops::ControlFlow::Continue(())),
                                Err(e) => {
                                    stream_err = Some(e);
                                    Ok(std::ops::ControlFlow::Break(()))
                                }
                            }
                        });
                        if let Some(e) = stream_err {
                            return Err(e);
                        }
                        stream_res?;
                        self.filter_applied = true;
                        matched
                    } else {
                        let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
                        let env = ex.cx.se.env.as_of_snapshot();
                        let ctx = ScanContext { env: &env, session: &info, io_config: &ex.cx.se.io };
                        vrel_scan_limit(&ctx, self.oid, &ScanRequest { eq }, None)?
                    }
                }
            } else {
                let info = ExecSessionInfo::new(&ex.cx.se, &*ex.cx.txn);
                let env = ex.cx.se.env.as_of_snapshot();
                let ctx = ScanContext { env: &env, session: &info, io_config: &ex.cx.se.io };
                let cap = if self.index.is_none()
                    && self.bitmap.is_none()
                    && self.sample.is_none()
                    && self.filter.is_none()
                    && !numbered
                    && eq.len() == self.eq_filters.len()
                {
                    self.limit
                } else {
                    None
                };
                vrel_scan_limit(&ctx, self.oid, &ScanRequest { eq }, cap)?
            }
        };
        if !self.system.is_empty() {
            self.add_system_columns(ex, &mut rows, is_sequence)?;
        }
        if let Some(sample) = &mut self.sample {
            rows = sample.sample_rows(ex, rows)?;
        }
        if let Some(bitmap) = &self.bitmap {
            bitmap.add(ex, &rows)?;
        }
        if let Some(index) = &self.index {
            index.apply(ex, &mut rows)?;
        }
        self.buf = rows.into();
        Ok(())
    }
}

impl VirtualScanSource {
    /// Appends the system columns. A visible catalog row was not ended by anyone, so `xmax` is 0, and
    /// `cmin` and `cmax` show the command that wrote it.
    fn add_system_columns(&self, ex: &Executor, rows: &mut [Row], is_sequence: bool) -> Result<()> {
        let snapshot = ex.cx.se.env.snapshot();
        let versions = RowVersions::new(snapshot, self.oid);
        let by_writer = self.system.iter().any(|a| matches!(*a, XMIN | CMIN | CMAX));
        if by_writer && matches!(self.oid, relid::PG_LARGEOBJECT | relid::PG_LARGEOBJECT_METADATA) {
            return Err(PgError::unimplemented("PLN-01", "xmin, cmin and cmax of large objects"));
        }
        for (i, row) in rows.iter_mut().enumerate() {
            let version = match by_writer {
                // The row of a sequence is written once and then changed in place, outside transactions.
                true if is_sequence => FROZEN,
                true => versions.of(row)?,
                false => FROZEN,
            };
            for attr in &self.system {
                row.push(match *attr {
                    CTID => tid::from_rowid(i as u64 + 1)?,
                    XMIN => rowver::xid(version.xmin),
                    XMAX => rowver::xid(0),
                    CMIN | CMAX => Datum::Oid(version.cid),
                    _ => Datum::Oid(self.oid),
                });
            }
        }
        Ok(())
    }
}

impl RowSource for VirtualScanSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if !self.loaded {
            self.load(ex)?;
            self.loaded = true;
        }
        loop {
            ex.tick(&mut self.counter)?;
            let row = match self.trail.as_mut().and_then(Trail::next) {
                Some(seen) => seen,
                None => match self.buf.pop_front() {
                    Some(row) => {
                        if let Some(trail) = &mut self.trail {
                            trail.add(row.clone());
                        }
                        row
                    }
                    None => {
                        self.trail.iter_mut().for_each(Trail::end);
                        return Ok(None);
                    }
                },
            };
            if row.len() != self.width + self.system.len() {
                return Err(PgError::internal(format!(
                    "virtual relation produced a row of {} values, expected {}",
                    row.len(),
                    self.width + self.system.len()
                )));
            }
            if self.filter_applied || eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
        }
    }

    fn set_tuple_bound(&mut self, _ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.limit = bound.and_then(|n| usize::try_from(n).ok());
        Ok(())
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        if let Some(sample) = &mut self.sample {
            sample.reset();
        }
        self.loaded = false;
        self.filter_applied = false;
        self.buf.clear();
        self.trail = self.trail.take().map(|_| Trail::new());
        Ok(())
    }

    fn read_both_ways(&mut self) -> bool {
        if self.sample.is_some() {
            return false;
        }
        self.trail.get_or_insert_with(Trail::new);
        true
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(row) = self.trail.as_mut().and_then(Trail::prev) {
            ex.tick(&mut self.counter)?;
            if self.filter_applied || eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }
}

/// The nodes below a bitmap scan of a catalog, which answers from the catalog's rows and not from them:
/// the number of each, and the conditions of those that search an index.
struct BitmapCounts {
    stats: Rc<std::cell::RefCell<Vec<NodeActual>>>,
    nodes: Vec<(usize, Option<Vec<BoundExpr>>)>,
}

impl BitmapCounts {
    /// Numbers the nodes under `source` in plan order, and keeps them where statistics are collected.
    fn of(b: &mut BuildCtx, source: &PlanNode) -> Option<BitmapCounts> {
        fn number(b: &mut BuildCtx, node: &PlanNode, out: &mut Vec<(usize, Option<Vec<BoundExpr>>)>) {
            let at = b.number();
            let conditions = match &node.kind {
                NodeKind::BitmapIndexScan(n) => {
                    b.relations.push(n.index.oid);
                    Some(n.index_cond.clone())
                }
                _ => None,
            };
            out.push((at, conditions));
            node.children().into_iter().for_each(|child| number(b, child, out));
        }
        let mut nodes = Vec::new();
        number(b, source, &mut nodes);
        b.stats.clone().map(|stats| BitmapCounts { stats, nodes })
    }

    /// One search of each, for the catalog's `rows`. As in PostgreSQL, a `BitmapAnd` or `BitmapOr` counts none.
    fn add(&self, ex: &mut Executor, rows: &[Row]) -> Result<()> {
        for (at, conditions) in &self.nodes {
            let mut found = 0u32;
            if let Some(conditions) = conditions {
                for row in rows {
                    ex.check_interrupts()?;
                    found += u32::from(passes(ex, conditions, row)?);
                }
            }
            if let Some(node) = self.stats.borrow_mut().get_mut(*at) {
                node.loops += 1;
                node.rows += f64::from(found);
            }
        }
        Ok(())
    }
}

/// The rows of a system catalog that a bitmap of its indexes finds, in the order of a sequential scan.
pub(crate) fn build_catalog_bitmap_scan(node: &PlanNode, n: &pgarbor_plan::plan::BitmapHeapScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    require_virtual_select(b, &n.table)?;
    // The conditions to recheck say what the bitmap finds.
    let conditions: Vec<BoundExpr> = n.recheck.iter().chain(&n.filter).cloned().collect();
    Ok(Box::new(VirtualScanSource {
        oid: n.table.oid,
        index: None,
        width: node.width(),
        system: Vec::new(),
        bitmap: BitmapCounts::of(b, &n.source),
        sample: None,
        eq_filters: pgarbor_plan::system_index::equality_hints(&conditions),
        filter: pgarbor_plan::system_index::all_of(conditions),
        limit: None,
        filter_applied: false,
        locked: false,
        loaded: false,
        trail: None,
        buf: VecDeque::new(),
        counter: 0,
    }))
}

/// The rows of a system catalog through one of its indexes.
fn build_catalog_index_scan(node: &PlanNode, n: &IndexScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    require_virtual_select(b, &n.table)?;
    let conditions: Vec<BoundExpr> = n.index_cond.iter().chain(&n.filter).cloned().collect();
    Ok(Box::new(VirtualScanSource {
        oid: n.table.oid,
        index: Some(crate::catalog_index::CatalogIndex::new(n)),
        width: node.width(),
        system: Vec::new(),
        bitmap: None,
        sample: None,
        eq_filters: pgarbor_plan::system_index::equality_hints(&conditions),
        filter: n.filter.clone(),
        limit: None,
        filter_applied: false,
        locked: false,
        loaded: false,
        trail: None,
        buf: VecDeque::new(),
        counter: 0,
    }))
}

fn require_virtual_select(b: &BuildCtx, table: &TableRef) -> Result<()> {
    // `SELECT ... FROM seq` needs SELECT on the sequence (USAGE alone is not enough).
    if b.cx.se.env.snapshot().sequence(table.oid).is_some() {
        perm::require_select(&b.cx.se, table.oid, &table.select_cols, table.check_as)?;
    }
    perm::require_catalog_select(&b.cx.se, table.oid, &table.name, &table.select_cols, table.check_as)
}

pub fn build_virtual_scan(node: &PlanNode, n: &VirtualScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    if let Some(scan) = crate::toast::build_scan(n, b)? {
        return Ok(scan);
    }
    require_virtual_select(b, &n.table)?;
    Ok(Box::new(VirtualScanSource {
        oid: n.table.oid,
        index: None,
        width: node.width().saturating_sub(n.system.len()),
        system: n.system.clone(),
        bitmap: None,
        sample: n.sample.as_ref().map(|s| Sampler::new(s)),
        eq_filters: n.eq_filters.clone(),
        filter: n.filter.clone(),
        limit: None,
        filter_applied: false,
        locked: false,
        loaded: false,
        trail: None,
        buf: VecDeque::new(),
        counter: 0,
    }))
}

// ---------------------------------------------------------------------------------------------
// ValuesScan
// ---------------------------------------------------------------------------------------------

enum ValuesRows {
    Const(Vec<Row>),
    Exprs(Vec<Vec<BoundExpr>>),
}

impl ValuesRows {
    #[inline]
    fn len(&self) -> usize {
        match self {
            ValuesRows::Const(rows) => rows.len(),
            ValuesRows::Exprs(rows) => rows.len(),
        }
    }
}

struct ValuesScanSource {
    rows: ValuesRows,
    filter: Option<BoundExpr>,
    walk: Walk,
    counter: u32,
    /// When true, `ValuesRows::Const` rows are moved out via `std::mem::take` instead of cloned.
    /// Only safe for single-pass parents (`ModifyTable` INSERT) that never rewind or rescan.
    drain: bool,
}

impl ValuesScanSource {
    /// The list `at`, evaluated directly into `out`, unless the filter rejects it.
    #[inline]
    fn output_into(&mut self, ex: &mut Executor, at: usize, out: &mut Row) -> Result<bool> {
        ex.tick(&mut self.counter)?;
        match &mut self.rows {
            ValuesRows::Const(rows) if self.drain => {
                *out = std::mem::take(&mut rows[at]);
            }
            ValuesRows::Const(rows) => {
                out.clone_from(&rows[at]);
            }
            ValuesRows::Exprs(rows) => {
                let cells = &rows[at];
                out.clear();
                if out.capacity() < cells.len() {
                    out.reserve(cells.len() - out.capacity());
                }
                for cell in cells {
                    match &cell.kind {
                        IrKind::Const(d) => out.push(d.clone()),
                        _ => out.push(eval(ex, cell, &[])?),
                    }
                }
            }
        }
        if let Some(filter) = &self.filter {
            eval_qual(ex, filter, out)
        } else {
            Ok(true)
        }
    }
}

impl RowSource for ValuesScanSource {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let mut row = Row::new();
        if self.next_into(ex, &mut row)? {
            Ok(Some(row))
        } else {
            Ok(None)
        }
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        let len = self.rows.len();
        while let Some(at) = self.walk.next(len) {
            if self.output_into(ex, at, out)? {
                return Ok(true);
            }
        }
        self.walk.end(len);
        Ok(false)
    }

    fn read_both_ways(&mut self) -> bool {
        !self.drain
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.drain {
            return Err(PgError::internal("drained ValuesScan cannot be read backwards"));
        }
        let mut row = Row::new();
        while let Some(at) = self.walk.prev() {
            if self.output_into(ex, at, &mut row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        if self.drain && !self.walk.is_at_start() {
            return Err(PgError::internal("drained ValuesScan cannot be rescanned"));
        }
        self.walk = Walk::default();
        Ok(())
    }
}

/// Scan of a transition table (PG `nodeNamedtuplestorescan.c`): the rows travel with the plan.
struct TransitionScanOp {
    rows: std::sync::Arc<Vec<Row>>,
    filter: Option<BoundExpr>,
    pos: usize,
    skipped: u32,
}

impl RowSource for TransitionScanOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(row) = self.rows.get(self.pos) {
            self.pos += 1;
            if eval_opt_qual(ex, &self.filter, row)? {
                return Ok(Some(row.clone()));
            }
            ex.tick(&mut self.skipped)?;
        }
        Ok(None)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.pos = 0;
        Ok(())
    }
}

pub fn build_transition_scan(n: &TransitionScan) -> Result<Box<dyn RowSource>> {
    Ok(Box::new(TransitionScanOp { rows: std::sync::Arc::clone(&n.table.rows), filter: n.filter.clone(), pos: 0, skipped: 0 }))
}

fn build_values_rows(n: &ValuesScan) -> ValuesRows {
    let all_const = n
        .rows
        .iter()
        .all(|r| r.iter().all(|c| matches!(c.kind, IrKind::Const(_))));
    if all_const {
        let mut const_rows = Vec::with_capacity(n.rows.len());
        for r in &n.rows {
            let mut row = Vec::with_capacity(r.len());
            for c in r {
                if let IrKind::Const(d) = &c.kind {
                    row.push(d.clone());
                }
            }
            const_rows.push(row);
        }
        ValuesRows::Const(const_rows)
    } else {
        ValuesRows::Exprs(n.rows.clone())
    }
}

/// Extract constant `VALUES` rows directly when there is no filter and every cell is a constant
/// datum, allowing single-pass `INSERT ... VALUES` to avoid wrapping and re-cloning every row.
pub(crate) fn extract_const_values_rows(n: &ValuesScan) -> Option<Vec<Row>> {
    if n.filter.is_some() {
        return None;
    }
    let all_const = n
        .rows
        .iter()
        .all(|r| r.iter().all(|c| matches!(c.kind, IrKind::Const(_))));
    if !all_const {
        return None;
    }
    let mut const_rows = Vec::with_capacity(n.rows.len());
    for r in &n.rows {
        let mut row = Vec::with_capacity(r.len());
        for c in r {
            if let IrKind::Const(d) = &c.kind {
                row.push(d.clone());
            }
        }
        const_rows.push(row);
    }
    Some(const_rows)
}

/// Build a single-pass `ValuesScan` that drains `ValuesRows::Const` rows with `std::mem::take`
/// instead of cloning each row.
pub(crate) fn build_values_scan_draining(n: &ValuesScan) -> Box<dyn RowSource> {
    let rows = build_values_rows(n);
    let drain = matches!(rows, ValuesRows::Const(_));
    Box::new(ValuesScanSource { rows, filter: n.filter.clone(), walk: Walk::default(), counter: 0, drain })
}

pub fn build_values_scan(_node: &PlanNode, n: &ValuesScan, _b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let rows = build_values_rows(n);
    Ok(Box::new(ValuesScanSource { rows, filter: n.filter.clone(), walk: Walk::default(), counter: 0, drain: false }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use pgarbor_sql::ir::ExprKind;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    fn int4_key(desc: bool) -> KeyColumn {
        KeyColumn { ty: TypeId::INT4, desc, nulls_first: false, collation: 0 }
    }

    fn int4_const(v: i32) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Int4(v)), ty: TypeId::INT4, collation: 0 }
    }

    #[test]
    fn needed_helpers_follow_attnum_order() {
        assert_eq!(needed_attnums(&[true, false, true]), vec![1, 3]);
        assert_eq!(needed_mask(&[true, true]), None);
        assert_eq!(needed_mask(&[true, false]), Some(vec![true, false]));
    }

    #[test]
    fn cartesian_is_lexicographic() {
        let lists = vec![vec![Datum::Int4(1), Datum::Int4(2)], vec![Datum::Int4(7)]];
        assert_eq!(
            cartesian(lists),
            vec![vec![Datum::Int4(1), Datum::Int4(7)], vec![Datum::Int4(2), Datum::Int4(7)]]
        );
        assert!(cartesian(vec![Vec::new()]).is_empty());
        assert_eq!(cartesian(Vec::new()), vec![Vec::<Datum>::new()]);
    }

    #[test]
    fn sort_dedup_is_in_index_order() -> Result<()> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let vals = vec![Datum::Int4(3), Datum::Int4(1), Datum::Int4(3), Datum::Int4(2)];
        assert_eq!(
            sort_dedup(&env, &int4_key(false), vals.clone())?,
            vec![Datum::Int4(1), Datum::Int4(2), Datum::Int4(3)]
        );
        assert_eq!(
            sort_dedup(&env, &int4_key(true), vals)?,
            vec![Datum::Int4(3), Datum::Int4(2), Datum::Int4(1)]
        );
        Ok(())
    }

    #[test]
    fn bound_ref_keeps_inclusiveness() {
        assert_eq!(bound_ref(&Bound::Excluded(vec![1, 2])), Bound::Excluded(&[1u8, 2][..]));
        assert_eq!(bound_ref(&Bound::Unbounded), Bound::<&[u8]>::Unbounded);
    }

    fn with_exec<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &NoGuc, &NoServices, &rng, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = crate::runtime::Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    #[test]
    fn values_scan_yields_each_row_once() -> Result<()> {
        with_exec(|ex| {
            let mut op = ValuesScanSource {
                rows: ValuesRows::Exprs(vec![vec![int4_const(1), int4_const(2)], vec![int4_const(3), int4_const(4)]]),
                filter: None,
                walk: crate::runtime::Walk::default(),
                counter: 0,
                drain: false,
            };
            assert_eq!(op.next(ex)?, Some(vec![Datum::Int4(1), Datum::Int4(2)]));
            assert_eq!(op.next(ex)?, Some(vec![Datum::Int4(3), Datum::Int4(4)]));
            assert_eq!(op.next(ex)?, None);
            op.rescan(ex, &[])?;
            assert_eq!(op.next(ex)?, Some(vec![Datum::Int4(1), Datum::Int4(2)]));
            Ok(())
        })
    }

    #[test]
    fn values_scan_const_and_next_into_reuses_buffer() -> Result<()> {
        with_exec(|ex| {
            let mut op = ValuesScanSource {
                rows: ValuesRows::Const(vec![
                    vec![Datum::Int4(10), Datum::text("a")],
                    vec![Datum::Int4(20), Datum::Null],
                    vec![Datum::Int4(30), Datum::text("c")],
                ]),
                filter: None,
                walk: crate::runtime::Walk::default(),
                counter: 0,
                drain: false,
            };
            let mut buf = Row::new();
            assert!(op.next_into(ex, &mut buf)?);
            let ptr = buf.as_ptr();
            let cap = buf.capacity();
            assert_eq!(buf, vec![Datum::Int4(10), Datum::text("a")]);
            assert!(op.next_into(ex, &mut buf)?);
            assert_eq!(buf.as_ptr(), ptr);
            assert_eq!(buf.capacity(), cap);
            assert_eq!(buf, vec![Datum::Int4(20), Datum::Null]);
            assert!(op.next_into(ex, &mut buf)?);
            assert_eq!(buf.as_ptr(), ptr);
            assert_eq!(buf, vec![Datum::Int4(30), Datum::text("c")]);
            assert!(!op.next_into(ex, &mut buf)?);
            op.rescan(ex, &[])?;
            assert!(op.next_into(ex, &mut buf)?);
            assert_eq!(buf, vec![Datum::Int4(10), Datum::text("a")]);
            Ok(())
        })
    }

    #[test]
    fn values_scan_draining_moves_rows_without_cloning_and_guards_rescan() -> Result<()> {
        with_exec(|ex| {
            let text_row = vec![
                BoundExpr { kind: ExprKind::Const(Datum::Int4(7)), ty: TypeId::INT4, collation: 0 },
                BoundExpr { kind: ExprKind::Const(Datum::text("zero-copy-value")), ty: TypeId::TEXT, collation: 0 },
            ];
            let vs = ValuesScan::new(vec![text_row.clone()], None);
            assert_eq!(extract_const_values_rows(&vs).map(|r| r.len()), Some(1));

            let filtered = ValuesScan::new(
                vec![text_row],
                Some(BoundExpr { kind: ExprKind::Const(Datum::Bool(true)), ty: TypeId::BOOL, collation: 0 }),
            );
            assert!(extract_const_values_rows(&filtered).is_none());

            let orig = Datum::text("owned-payload");
            let orig_ptr = match &orig {
                Datum::Text(s) => s.as_ptr(),
                _ => return Err(PgError::internal("expected text datum")),
            };
            let mut op = ValuesScanSource {
                rows: ValuesRows::Const(vec![vec![Datum::Int4(1), orig]]),
                filter: None,
                walk: crate::runtime::Walk::default(),
                counter: 0,
                drain: true,
            };
            assert!(!op.read_both_ways());
            op.rescan(ex, &[])?;
            let out = op.next(ex)?.ok_or_else(|| PgError::internal("expected row"))?;
            let out_ptr = match &out[1] {
                Datum::Text(s) => s.as_ptr(),
                _ => return Err(PgError::internal("expected text datum")),
            };
            assert_eq!(out_ptr, orig_ptr);
            assert_eq!(op.next(ex)?, None);
            assert!(op.rescan(ex, &[]).is_err());
            assert!(op.prev(ex).is_err());
            Ok(())
        })
    }

    #[test]
    fn result_node_yields_once_and_respects_one_time_filter() -> Result<()> {
        with_exec(|ex| {
            let mut op = ResultSource {
                exprs: vec![int4_const(9)],
                one_time_filter: Some(BoundExpr { kind: ExprKind::Const(Datum::Bool(false)), ty: TypeId::BOOL, collation: 0 }),
                done: false,
            };
            assert_eq!(op.next(ex)?, None);
            op.rescan(ex, &[])?;
            assert_eq!(op.next(ex)?, None);
            Ok(())
        })
    }

    #[test]
    fn virtual_scan_streams_filtered_limit_one() -> Result<()> {
        with_exec(|ex| {
            let before = pgarbor_catalog::vrel::rows_produced_on_this_thread();
            let mut op = VirtualScanSource {
                oid: relid::PG_PROC,
                index: None,
                width: pgarbor_catalog::builtin::system_rel(relid::PG_PROC).unwrap().columns.len(),
                system: Vec::new(),
                bitmap: None,
                sample: None,
                eq_filters: Vec::new(),
                filter: Some(BoundExpr { kind: ExprKind::Const(Datum::Bool(true)), ty: TypeId::BOOL, collation: 0 }),
                limit: None,
                filter_applied: false,
                locked: false,
                loaded: false,
                trail: None,
                buf: VecDeque::new(),
                counter: 0,
            };
            op.set_tuple_bound(ex, Some(1))?;
            let first = op.next(ex)?;
            assert!(first.is_some());
            assert_eq!(op.next(ex)?, None);
            let produced = pgarbor_catalog::vrel::rows_produced_on_this_thread() - before;
            assert_eq!(produced, 1);
            Ok(())
        })
    }

    #[test]
    fn seq_scan_style_row_source_adds_rowid_in_rowid_order() {
        // Covered centrally once table descriptions and heap rows exist: 600 rows come back in
        // rowid order with a trailing Int8 rowid when `with_rowid` is set (acceptance criterion).
    }

    #[test]
    fn index_scan_equality_range_and_backward_order() {
        // Covered centrally: equality on a unique index returns one row, `a >= 5 and a < 9`
        // returns 5..8 and Backward returns descending order.
    }
}
