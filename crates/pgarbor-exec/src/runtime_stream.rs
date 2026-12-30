//! [`Instrumented`], [`PlanStream`], and table locking helpers, split from `runtime.rs`.

use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_catalog::CatalogSnapshot;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::explain_fmt::{NodeActual, ScanCounters, TriggerReport};
use pgarbor_plan::plan::{ColumnDesc, PlanKind};
use pgarbor_types::Datum;

use crate::context::ExecContext;
use crate::trigger_stats::TriggerStats;

use super::{Executor, Row, RowPosition, RowSource, Runtime};

/// Wrapper that records EXPLAIN ANALYZE actuals for one node (installed by `build::build_node` when
/// `ExecOptions::collect_stats` is on).
pub struct Instrumented {
    pub inner: Box<dyn RowSource>,
    pub index: usize,
    pub stats: Rc<RefCell<Vec<NodeActual>>>,
    started: bool,
}

impl Instrumented {
    pub fn new(inner: Box<dyn RowSource>, index: usize, stats: Rc<RefCell<Vec<NodeActual>>>) -> Instrumented {
        // A node that never runs still shows what it counted: nothing.
        if let Some(a) = stats.borrow_mut().get_mut(index) {
            a.scan = inner.scan_counters();
        }
        Instrumented { inner, index, stats, started: false }
    }

    fn record_next(&mut self, has_row: bool, used: pgarbor_common::iocounts::IoCounts, ms: f64) {
        let mut s = self.stats.borrow_mut();
        if let Some(a) = s.get_mut(self.index) {
            if !self.started {
                self.started = true;
                a.loops += 1;
                a.startup_ms += ms;
            }
            a.total_ms += ms;
            a.buffers = a.buffers.plus(used);
            if has_row {
                a.rows += 1.0;
            }
            a.removed_by_filter = self.inner.removed_by_filter().map(|n| n as f64);
            a.scan = self.inner.scan_counters();
            if let Some(n) = a.scan.bitmap_rows {
                a.rows = n as f64;
            }
        }
    }

    fn record_batch(&mut self, rows: u64, used: pgarbor_common::iocounts::IoCounts, ms: f64) {
        let mut s = self.stats.borrow_mut();
        if let Some(a) = s.get_mut(self.index) {
            if !self.started {
                self.started = true;
                a.loops += 1;
                a.startup_ms += ms;
            }
            a.total_ms += ms;
            a.buffers = a.buffers.plus(used);
            a.rows += rows as f64;
            a.removed_by_filter = self.inner.removed_by_filter().map(|n| n as f64);
            a.scan = self.inner.scan_counters();
            if let Some(n) = a.scan.bitmap_rows {
                a.rows = n as f64;
            }
        }
    }
}

impl RowSource for Instrumented {
    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        let t0 = pgarbor_common::time::Instant::now();
        let before = pgarbor_common::iocounts::current();
        let groups = self.inner.take_partial(ex)?;
        let used = pgarbor_common::iocounts::current().minus(before);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if let Some(a) = self.stats.borrow_mut().get_mut(self.index) {
            // The states of every participant, or of every partition below an Append.
            if !std::mem::replace(&mut self.started, true) {
                a.loops += 1;
                a.startup_ms += ms;
            }
            a.total_ms += ms;
            a.buffers = a.buffers.plus(used);
            a.removed_by_filter = self.inner.removed_by_filter().map(|n| n as f64);
            a.scan = self.inner.scan_counters();
            a.rows += groups.iter().flatten().map(crate::node_agg::PartialGroups::len).sum::<usize>() as f64;
        }
        Ok(groups)
    }
    fn read_both_ways(&mut self) -> bool {
        self.inner.read_both_ways()
    }
    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.inner.prev(ex)
    }
    fn stream_rows(&mut self) {
        self.inner.stream_rows();
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let t0 = pgarbor_common::time::Instant::now();
        let before = pgarbor_common::iocounts::current();
        let r = self.inner.next(ex)?;
        let used = pgarbor_common::iocounts::current().minus(before);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.record_next(r.is_some(), used, ms);
        Ok(r)
    }

    fn fold_plain_scalar(
        &mut self,
        ex: &mut Executor,
        col: Option<usize>,
        f: &mut dyn FnMut(u8, u64) -> Result<bool>,
    ) -> Result<Option<(u64, bool)>> {
        let t0 = pgarbor_common::time::Instant::now();
        let before = pgarbor_common::iocounts::current();
        let res = self.inner.fold_plain_scalar(ex, col, f)?;
        let used = pgarbor_common::iocounts::current().minus(before);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        if let Some((consumed, _)) = res {
            self.record_batch(consumed, used, ms);
        }
        Ok(res)
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        let t0 = pgarbor_common::time::Instant::now();
        let before = pgarbor_common::iocounts::current();
        let has_row = self.inner.next_into(ex, out)?;
        let used = pgarbor_common::iocounts::current().minus(before);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        self.record_next(has_row, used, ms);
        Ok(has_row)
    }
    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.started = false;
        self.inner.rescan(ex, params)
    }
    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.inner.set_tuple_bound(ex, bound)
    }
    fn affected_rows(&self) -> Option<u64> {
        self.inner.affected_rows()
    }
    fn positions(&self, out: &mut Vec<RowPosition>) {
        self.inner.positions(out);
    }
    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        self.inner.sort_memory(out);
    }
    fn scan_counters(&self) -> ScanCounters {
        self.inner.scan_counters()
    }
    fn removed_by_filter(&self) -> Option<u64> {
        self.inner.removed_by_filter()
    }
}

/// An open execution of one plan. Owns its operators; resumable (portals).
pub struct PlanStream {
    pub(crate) root: Box<dyn RowSource>,
    pub(crate) rt: Runtime,
    /// Statement kind (command tag).
    pub kind: PlanKind,
    /// The rows a fetch had produced when it failed.
    partial: Vec<Row>,
    /// Where the last fetch's notices were raised: `(n, r)` = the statement's first `n` queued
    /// notices were there before its row `r`.
    notice_marks: Vec<(usize, usize)>,
    /// Result columns (RowDescription); empty for DML without RETURNING.
    pub desc: Vec<ColumnDesc>,
    pub(crate) done: bool,
    pub(crate) returned: u64,
    pub(crate) affected: Option<u64>,
    /// The statement's read view (`build::open_plan`), installed while this stream runs.
    pub(crate) view: Option<pgarbor_core::overlay::ReadView>,
    /// Row events caused so far; they fire when the plan has run to its end (`crate::after`).
    after: Vec<crate::after::AfterEvent>,
    /// What the plan changed so far, for the triggers' transition tables.
    changes: Vec<crate::triggers::TableChange>,
    /// The plan writes (DML, or a data-modifying CTE) and has not run yet: the first fetch runs all of
    /// it and keeps the rows, however few the caller asked for (PG `PORTAL_ONE_RETURNING`,
    /// `PORTAL_ONE_MOD_WITH`).
    pub(crate) writes: bool,
    /// The plan has a `LockRows` node.
    pub(crate) locks_rows: bool,
    /// The stream also goes back ([`PlanStream::read_both_ways`]).
    both_ways: bool,
    /// The functions it calls (`StmtState::executable`).
    pub(crate) functions: Rc<[Oid]>,
    /// Keeps other commands from changing the relations of the plan.
    pub(crate) in_use: Option<crate::in_use::InUse>,
    /// The triggers it fires; `None` unless statistics are collected.
    pub(crate) trigger_stats: Option<TriggerStats>,
    /// Such a plan has run: its row events are due although rows may still be waiting.
    ran: bool,
    /// Set by `fetch_before_after`: the row events wait for `finish_after`.
    hold_after: bool,
    /// The read view the held events fire under: that of the first fetch, which installed it.
    after_view: Option<pgarbor_core::overlay::ReadView>,
}

/// The rows a writing plan produced, waiting to be fetched.
struct Completed {
    rows: std::vec::IntoIter<Row>,
    affected: Option<u64>,
}

impl RowSource for Completed {
    fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Ok(self.rows.next())
    }
    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        Err(PgError::internal("rescan of a finished writing plan"))
    }
    fn affected_rows(&self) -> Option<u64> {
        self.affected
    }
}

/// The table locks of a plan that is only explained: PostgreSQL holds them from planning on, to the
/// end of the transaction.
pub(crate) fn lock_plan_tables(cx: &mut ExecContext, plan: &pgarbor_plan::plan::Plan) -> Result<()> {
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, cx);
    let subplans = plan.subplans.iter().map(|s| &s.plan);
    std::iter::once(&plan.root).chain(subplans).try_for_each(|node| lock_tables(&mut ex, node))
}

/// Take the table locks the nodes under `node` take when they start.
fn lock_tables(ex: &mut Executor, node: &pgarbor_plan::plan::PlanNode) -> Result<()> {
    use pgarbor_plan::plan::NodeKind;
    let table = match &node.kind {
        NodeKind::SeqScan(n) => Some(&n.table),
        NodeKind::ForeignScan(n) => Some(&n.table),
        NodeKind::IndexScan(n) if pgarbor_plan::system_index::is_indexed_catalog(n.table.oid) => {
            return crate::node_scan::lock_virtual_relation(ex, n.table.oid)
        }
        NodeKind::IndexScan(n) => Some(&n.table),
        NodeKind::BitmapHeapScan(n) if pgarbor_plan::system_index::is_indexed_catalog(n.table.oid) => {
            return crate::node_scan::lock_virtual_relation(ex, n.table.oid)
        }
        NodeKind::BitmapHeapScan(n) => Some(&n.table),
        NodeKind::VirtualScan(n) => return crate::node_scan::lock_virtual_relation(ex, n.table.oid),
        NodeKind::LockRows(n) => {
            crate::node_lock::lock_target_tables(ex, &n.targets)?;
            None
        }
        _ => None,
    };
    if let Some(table) = table {
        crate::node_scan::lock_scan_relation(ex, table.oid, &table.name)?;
    }
    node.children().into_iter().try_for_each(|child| lock_tables(ex, child))
}

impl PlanStream {
    pub(crate) fn from_parts(root: Box<dyn RowSource>, rt: Runtime, kind: PlanKind, desc: Vec<ColumnDesc>) -> PlanStream {
        PlanStream { partial: Vec::new(), notice_marks: Vec::new(), root, rt, in_use: None, functions: Rc::default(), trigger_stats: None, kind, desc, done: false, returned: 0, affected: None, view: None, both_ways: false, hold_after: false, after_view: None, after: Vec::new(), changes: Vec::new(), writes: false, locks_rows: false, ran: false }
    }

    /// Fetch up to `max_rows` rows (`None` = all). Sets `is_done()` when the operator returned
    /// `None`. A DML plan without RETURNING returns no rows but performs all its writes on the
    /// first call, as does any plan that writes (RETURNING, data-modifying CTEs), whose row events
    /// fire before that call returns. A stream that is never fetched writes nothing.
    /// Safe to call again after completion (returns nothing).
    pub fn fetch(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Row>> {
        self.fetch_with(cx, max_rows, true)
    }

    /// What the failed [`Self::fetch`] had produced before its error.
    pub(crate) fn take_partial(&mut self) -> Vec<Row> {
        std::mem::take(&mut self.partial)
    }

    pub(crate) fn take_notice_marks(&mut self) -> Vec<(usize, usize)> {
        std::mem::take(&mut self.notice_marks)
    }

    /// `fetch` for a caller that writes each row out before the statement's row events fire: PG streams
    /// the RETURNING rows as ModifyTable produces them and fires the triggers when the query has ended.
    /// Such a caller calls [`PlanStream::finish_after`] once it has read the stream to its end.
    pub fn fetch_before_after(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Row>> {
        self.fetch_with(cx, max_rows, false)
    }

    /// Fire the row events that `fetch_before_after` held back.
    pub fn finish_after(&mut self, cx: &mut ExecContext) -> Result<()> {
        self.hold_after = false;
        let outer = std::mem::replace(&mut cx.stmt.after, std::mem::take(&mut self.after));
        let outer_changes = std::mem::replace(&mut cx.stmt.changes, std::mem::take(&mut self.changes));
        let outer_requeued = std::mem::take(&mut cx.stmt.requeued_after);
        let outer_stats = std::mem::replace(&mut cx.stmt.trigger_stats, self.trigger_stats.take());
        let outer_view = std::mem::replace(&mut cx.stmt.trigger_view, self.after_view.take());
        let out = crate::after::finish_query(cx);
        cx.stmt.trigger_view = outer_view;
        self.after = std::mem::replace(&mut cx.stmt.after, outer);
        self.changes = std::mem::replace(&mut cx.stmt.changes, outer_changes);
        cx.stmt.requeued_after = outer_requeued;
        self.trigger_stats = std::mem::replace(&mut cx.stmt.trigger_stats, outer_stats);
        out
    }

    fn fetch_with(&mut self, cx: &mut ExecContext, max_rows: Option<usize>, fire: bool) -> Result<Vec<Row>> {
        let out = self.run(cx, fire, |stream, cx| stream.fetch_rows(cx, max_rows));
        let Some(mask) = cx.masking().cloned() else { return out };
        match out {
            Ok(mut rows) => { crate::execute::apply_result_masking(&mask, &self.desc, &mut rows, cx)?; Ok(rows) }
            Err(e) => {
                if !self.partial.is_empty() && crate::execute::apply_result_masking(&mask, &self.desc, &mut self.partial, cx).is_err() { self.partial.clear(); }
                Err(e)
            }
        }
    }

    /// Go back over up to `max_rows` rows (`None` = all) in reverse order ([`Self::read_both_ways`]).
    pub(crate) fn fetch_back(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Row>> {
        let mut rows = self.run(cx, true, |stream, cx| {
            stream.done = false;
            let mut ex = Executor::new(&mut stream.rt, cx);
            let mut out = Vec::new();
            while max_rows.is_none_or(|most| out.len() < most) {
                let Some(row) = stream.root.prev(&mut ex)? else { break };
                out.push(row);
            }
            Ok(out)
        })?;
        if let Some(mask) = cx.masking().cloned() { crate::execute::apply_result_masking(&mask, &self.desc, &mut rows, cx)?; }
        Ok(rows)
    }

    /// Start over (PG `ExecutorRewind`), for a stream that [`Self::read_both_ways`] has prepared.
    pub(crate) fn rewind(&mut self, cx: &mut ExecContext) -> Result<()> {
        self.run(cx, true, |stream, cx| { stream.done = false; stream.root.rescan(&mut Executor::new(&mut stream.rt, cx), &[]).map(|()| Vec::new()) }).map(drop)
    }

    /// Before the first fetch: materialize if needed so the stream can also read backwards.
    pub(crate) fn read_both_ways(&mut self) {
        self.both_ways = true;
        if !self.root.read_both_ways() {
            let plan = std::mem::replace(&mut self.root, Box::new(Completed { rows: Vec::new().into_iter(), affected: None }));
            self.root = crate::node_basic::materialize(plan, true, None);
        }
    }

    /// The table rows behind the row returned last ([`RowSource::positions`]).
    pub(crate) fn position(&self) -> Vec<RowPosition> { let mut now = Vec::new(); self.root.positions(&mut now); now }

    /// Run `step` as part of this query: under its own view, rights and event queue.
    fn run(
        &mut self,
        cx: &mut ExecContext,
        fire: bool,
        step: impl FnOnce(&mut PlanStream, &mut ExecContext) -> Result<Vec<Row>>,
    ) -> Result<Vec<Row>> {
        // This may be a query run by a function of another query: its events are not that one's.
        let outer = std::mem::replace(&mut cx.stmt.after, std::mem::take(&mut self.after));
        let outer_changes = std::mem::replace(&mut cx.stmt.changes, std::mem::take(&mut self.changes));
        let outer_requeued = std::mem::take(&mut cx.stmt.requeued_after);
        let outer_stats = std::mem::replace(&mut cx.stmt.trigger_stats, self.trigger_stats.take());
        // Taken before the fetch drops the finished stream's view.
        let view = self.view.clone();
        if !fire && !self.hold_after {
            self.hold_after = true;
            self.after_view = view.clone();
        }
        let outer_functions = std::mem::replace(&mut cx.stmt.executable, Rc::clone(&self.functions));
        let mut out = self.run_in_view(cx, step);
        cx.stmt.executable = outer_functions;
        if fire && (self.done || self.ran) && out.is_ok() {
            let outer_view = std::mem::replace(&mut cx.stmt.trigger_view, view);
            if let Err(e) = crate::after::finish_query(cx) {
                out = Err(e);
            }
            cx.stmt.trigger_view = outer_view;
        }
        self.after = std::mem::replace(&mut cx.stmt.after, outer);
        self.changes = std::mem::replace(&mut cx.stmt.changes, outer_changes);
        cx.stmt.requeued_after = outer_requeued;
        self.trigger_stats = std::mem::replace(&mut cx.stmt.trigger_stats, outer_stats);
        out
    }

    /// Keep a query that is about to be suspended reading the data as it is now (PostgreSQL keeps
    /// the portal's snapshot): call before the first fetch. A stream that writes has run to its
    /// end by the time it suspends.
    pub fn pin_snapshot(&mut self, cx: &mut ExecContext) -> Result<()> {
        if !self.view.as_ref().is_some_and(|v| v.is_pinned()) && !self.writes && !self.done {
            // A STABLE function's query reads the data as its caller does.
            self.view = match self.view.as_ref().or(cx.stmt.view.as_ref()) {
                Some(view) => Some(cx.txn.pin_view(view)?),
                None => cx.txn.open_pinned_view()?,
            };
        }
        Ok(())
    }

    /// Get the query of a cursor ready to run later, row by row: it keeps its snapshot, its command id if
    /// it locks rows, and its table locks from now on.
    pub(crate) fn suspend(&mut self, plan: &pgarbor_plan::plan::Plan, cx: &mut ExecContext) -> Result<()> {
        self.pin_snapshot(cx)?;
        let mut ex = Executor::new(&mut self.rt, cx);
        if self.locks_rows {
            ex.output_command()?;
        }
        let subplans = plan.subplans.iter().map(|s| &s.plan);
        for node in std::iter::once(&plan.root).chain(subplans) {
            lock_tables(&mut ex, node)?;
        }
        Ok(())
    }

    fn run_in_view(
        &mut self,
        cx: &mut ExecContext,
        step: impl FnOnce(&mut PlanStream, &mut ExecContext) -> Result<Vec<Row>>,
    ) -> Result<Vec<Row>> {
        // Without a view of its own a stream reads through the caller's, if any.
        let Some(view) = self.view.clone() else { return step(self, cx) };
        let saved = cx.stmt.view.replace(view);
        let out = step(self, cx);
        cx.stmt.view = saved;
        // A finished stream reads nothing more, unless it goes back: stop collecting before-images for it.
        if (self.done && !self.both_ways) || self.ran {
            self.view = None;
        }
        out
    }

    fn fetch_rows(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Row>> {
        let mut out: Vec<Row> = Vec::new();
        if self.done {
            return Ok(out);
        }
        if std::mem::take(&mut self.writes) {
            self.run_to_completion(cx)?;
        }
        let PlanStream { root, rt, notice_marks, .. } = self;
        let mut ex = Executor::new(rt, cx);
        notice_marks.clear();
        let mut seen = ex.cx.se.notices.borrow().len();
        loop {
            if let Some(m) = max_rows
                && out.len() >= m {
                    break;
                }
            let next = root.next(&mut ex);
            let raised = ex.cx.se.notices.borrow().len();
            if raised > seen {
                notice_marks.push((raised, out.len()));
                seen = raised;
            }
            let next = match next {
                Ok(next) => next,
                Err(error) => {
                    self.partial = out;
                    return Err(error);
                }
            };
            match next {
                Some(r) => out.push(r),
                None => {
                    self.done = true;
                    self.affected = root.affected_rows();
                    break;
                }
            }
        }
        self.returned += out.len() as u64;
        Ok(out)
    }

    /// Run the whole plan, which runs a data-modifying CTE when it first reads it, then the CTEs it
    /// never read. Their row events share one queue: the stream's, which `fetch` has installed.
    fn run_to_completion(&mut self, cx: &mut ExecContext) -> Result<()> {
        let mut ex = Executor::new(&mut self.rt, cx);
        let mut rows = Vec::new();
        while let Some(row) = self.root.next(&mut ex)? {
            rows.push(row);
        }
        let affected = self.root.affected_rows();
        crate::node_cte::run_modify_ctes(&mut ex)?;
        self.root = Box::new(Completed { rows: rows.into_iter(), affected });
        self.ran = true;
        Ok(())
    }

    /// The operator returned `None`.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Rows returned to the caller so far.
    pub fn rows_returned(&self) -> u64 {
        self.returned
    }

    /// Rows inserted/updated/deleted (DML plans), once `is_done()`.
    pub fn rows_affected(&self) -> Option<u64> {
        self.affected
    }

    /// Command tag as PG prints it, valid once `is_done()`: `SELECT n`, `INSERT 0 n`, `UPDATE n`,
    /// `DELETE n`. (`Populate` plans are tagged by `execute`.)
    pub fn command_tag(&self) -> String {
        let n = self.affected.unwrap_or(self.returned);
        match self.kind {
            PlanKind::Select | PlanKind::Populate => format!("SELECT {}", self.returned),
            PlanKind::Insert => format!("INSERT 0 {n}"),
            PlanKind::Update => format!("UPDATE {n}"),
            PlanKind::Delete => format!("DELETE {n}"),
            PlanKind::Merge => format!("MERGE {n}"),
        }
    }

    /// The triggers fired so far, if they are counted.
    pub(crate) fn fired_triggers(&self, snap: &CatalogSnapshot) -> TriggerReport {
        self.trigger_stats.as_ref().map(|s| s.report(snap)).unwrap_or_default()
    }

    /// EXPLAIN ANALYZE actuals gathered so far (None unless `collect_stats` was on at open).
    pub fn actuals(&self) -> Option<Vec<NodeActual>> {
        let mut actuals = self.rt.stats.as_ref()?.borrow().clone();
        for (node, stores) in &self.rt.stores {
            if let Some(actual) = actuals.get_mut(*node) {
                actual.scan.storage = crate::store_space::report(stores);
            }
        }
        Some(actuals)
    }
}
