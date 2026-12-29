//! Simple pipeline operators (lease EXE-13, north-star): `Filter`, `Project`, `Append`,
//! `Materialize`. Layouts: plan.rs.
//!
//! * **Filter**: pulls rows from `input`, passes those for which `eval_qual(predicate, row)` is TRUE.
//!   Output row = input row.
//! * **Project**: output row = `eval_exprs(exprs, input_row)` (width = `exprs.len()`). Expressions
//!   may contain sub-plans and volatile functions: evaluate exactly once per input row, in order.
//! * **Append** (UNION ALL): drains `children` in order; a child exhausted moves to the next.
//!   `rescan(params)` rescans every child and restarts at the first. Children have identical
//!   slot types, so rows are forwarded unchanged.
//! * **Materialize**: buffers the input rows on first use and replays them from memory on later
//!   scans. `rescan(params)`: if `ex.epoch()` equals the epoch recorded when the buffer was filled
//!   (no `with_outer` frame was pushed since), restart the replay position at 0 WITHOUT touching the
//!   child; otherwise discard the buffer, `child.rescan(params)` and refill lazily. The buffer fills
//!   incrementally as rows are pulled (a partially consumed Materialize that is rescanned must not
//!   lose already buffered rows: finish filling from the child on the next pull).
//!   All of them call `ex.check_interrupts()` at least every 1024 rows pulled in a loop that can skip
//!   rows (Filter).
//!
//! PG reference (read only, not copied): `src/backend/executor/nodeResult.c` (qual handling),
//! `nodeAppend.c` (child switching and rescan), `nodeMaterial.c` (tuplestore replay and rescan).
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use pgarbor_plan::partprune::PruneTree;
use pgarbor_common::{PgError, Result};
use pgarbor_plan::plan::{AppendNode, FilterNode, MaterializeNode, PlanNode, ProjectNode};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::eval::{eval, eval_exprs, eval_qual};
use crate::runtime::{Executor, Row, RowPosition, RowSource, Walk};
use crate::store_space::SharedStore;

/// Filter operator: passes the input rows for which the predicate is TRUE.
struct FilterOp {
    input: Box<dyn RowSource>,
    predicate: BoundExpr,
    /// Rows pulled from `input`, for the interrupt poll (`Executor::tick`).
    ticks: u32,
}

impl RowSource for FilterOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        self.input.positions(out);
    }
    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        self.input.sort_memory(out);
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            let row = match self.input.next(ex)? {
                Some(r) => r,
                None => return Ok(None),
            };
            ex.tick(&mut self.ticks)?;
            if eval_qual(ex, &self.predicate, &row)? {
                return Ok(Some(row));
            }
        }
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        loop {
            if !self.input.next_into(ex, out)? {
                return Ok(false);
            }
            ex.tick(&mut self.ticks)?;
            if eval_qual(ex, &self.predicate, out)? {
                return Ok(true);
            }
        }
    }

    fn read_both_ways(&mut self) -> bool {
        self.input.read_both_ways()
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        while let Some(row) = self.input.prev(ex)? {
            ex.tick(&mut self.ticks)?;
            if eval_qual(ex, &self.predicate, &row)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.input.rescan(ex, params)
    }
}

/// Wraps `input` so that only the rows for which `predicate` is TRUE pass, evaluated on every pass.
pub(crate) fn filter(input: Box<dyn RowSource>, predicate: BoundExpr) -> Box<dyn RowSource> {
    Box::new(FilterOp { input, predicate, ticks: 0 })
}

/// Project operator: each output row is the list of expressions evaluated over one input row.
struct ProjectOp {
    input: Box<dyn RowSource>,
    exprs: Vec<BoundExpr>,
    /// The expressions only pick slots of the input, each at most once: these.
    picks: Option<Vec<usize>>,
    /// Reusable input row buffer for `next_into`.
    buf: Row,
}

/// The input slots `exprs` consist of, if they are nothing else and no slot comes twice.
fn picked_slots(exprs: &[BoundExpr]) -> Option<Vec<usize>> {
    let mut slots = Vec::with_capacity(exprs.len());
    for e in exprs {
        match e.kind {
            ExprKind::InputRef(i) if !slots.contains(&(i as usize)) => slots.push(i as usize),
            _ => return None,
        }
    }
    Some(slots)
}

impl ProjectOp {
    fn project(&self, ex: &mut Executor, mut row: Row) -> Result<Row> {
        if let Some(picks) = &self.picks {
            let mut out = Vec::with_capacity(picks.len());
            for &slot in picks {
                let value = row.get_mut(slot).ok_or_else(|| PgError::internal("a projection reads a slot its input does not have"))?;
                out.push(std::mem::replace(value, Datum::Null));
            }
            return Ok(out);
        }
        // Each expression is evaluated exactly once for this input row (eval_exprs).
        eval_exprs(ex, &self.exprs, &row)
    }

    fn project_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<()> {
        out.clear();
        if let Some(picks) = &self.picks {
            out.reserve(picks.len());
            for &slot in picks {
                let value = self
                    .buf
                    .get_mut(slot)
                    .ok_or_else(|| PgError::internal("a projection reads a slot its input does not have"))?;
                out.push(std::mem::replace(value, Datum::Null));
            }
            return Ok(());
        }
        out.reserve(self.exprs.len());
        for e in &self.exprs {
            out.push(eval(ex, e, &self.buf)?);
        }
        Ok(())
    }
}

impl RowSource for ProjectOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        self.input.positions(out);
    }
    fn sort_memory(&self, out: &mut Vec<(u64, u64, u64)>) {
        self.input.sort_memory(out);
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let row = self.input.next(ex)?;
        row.map(|row| self.project(ex, row)).transpose()
    }

    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        if !self.input.next_into(ex, &mut self.buf)? {
            return Ok(false);
        }
        self.project_into(ex, out)?;
        Ok(true)
    }

    fn read_both_ways(&mut self) -> bool {
        self.input.read_both_ways()
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let row = self.input.prev(ex)?;
        row.map(|row| self.project(ex, row)).transpose()
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.buf.clear();
        self.input.rescan(ex, params)
    }

    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.input.set_tuple_bound(ex, bound)
    }
}

/// Append operator (UNION ALL): drains the children in order.
struct AppendOp {
    children: Vec<Box<dyn RowSource>>,
    /// Index of the child currently being drained; `children.len()` once everything is exhausted.
    idx: usize,
    /// Steps that leave out children whenever the scan starts.
    prune: Option<Box<PruneTree>>,
    /// The children to read in this pass, once the steps have run.
    live: Option<BTreeSet<usize>>,
    /// Shared cursor when running as a worker's `Parallel Append` with exclusive nonpartial children.
    cursor: Option<Arc<crate::node_gather::ParallelAppendCursor>>,
    /// Participant's scan-order slot (set when claiming an exclusive nonpartial child).
    place: Option<Arc<AtomicU64>>,
    /// Next entry in `cursor.partial_children()` for this worker to drain.
    partial_pos: usize,
}

impl RowSource for AppendOp {
    fn positions(&self, out: &mut Vec<RowPosition>) {
        self.children.iter().for_each(|c| c.positions(out));
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if let (Some(tree), None) = (&self.prune, &self.live) {
            self.live = Some(crate::part_prune::live_children(ex, tree)?);
        }
        if let Some(cursor) = &self.cursor {
            loop {
                if self.idx < self.children.len() {
                    if self.live.as_ref().is_some_and(|live| !live.contains(&self.idx)) {
                        self.idx = usize::MAX;
                        continue;
                    }
                    match self.children[self.idx].next(ex)? {
                        Some(row) => return Ok(Some(row)),
                        None => self.idx = usize::MAX,
                    }
                } else if let Some(next) = cursor.next_nonpartial() {
                    self.idx = next;
                    if let Some(place) = &self.place {
                        place.store((next as u64) << 48, Ordering::Relaxed);
                    }
                } else if let Some(&next) = cursor.partial_children().get(self.partial_pos) {
                    self.partial_pos += 1;
                    self.idx = next;
                } else {
                    return Ok(None);
                }
            }
        }
        while self.idx < self.children.len() {
            if self.live.as_ref().is_some_and(|live| !live.contains(&self.idx)) {
                self.idx += 1;
                continue;
            }
            match self.children[self.idx].next(ex)? {
                Some(row) => return Ok(Some(row)),
                None => self.idx += 1,
            }
        }
        Ok(None)
    }

    /// The partitions of a partitionwise aggregation, each with its states.
    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        if let (Some(tree), None) = (&self.prune, &self.live) {
            self.live = Some(crate::part_prune::live_children(ex, tree)?);
        }
        if let Some(cursor) = &self.cursor {
            let mut parts = Vec::new();
            while let Some(i) = cursor.next_nonpartial() {
                if self.live.as_ref().is_some_and(|live| !live.contains(&i)) {
                    continue;
                }
                if let Some(place) = &self.place {
                    place.store((i as u64) << 48, Ordering::Relaxed);
                }
                let Some(of_child) = self.children[i].take_partial(ex)? else { return Ok(None) };
                parts.extend(of_child);
            }
            for &i in cursor.partial_children() {
                if self.live.as_ref().is_some_and(|live| !live.contains(&i)) {
                    continue;
                }
                let Some(of_child) = self.children[i].take_partial(ex)? else { return Ok(None) };
                parts.extend(of_child);
            }
            return Ok(Some(parts));
        }
        let mut parts = Vec::with_capacity(self.children.len());
        for (i, child) in self.children.iter_mut().enumerate() {
            if self.live.as_ref().is_some_and(|live| !live.contains(&i)) {
                continue;
            }
            let Some(of_child) = child.take_partial(ex)? else { return Ok(None) };
            parts.extend(of_child);
        }
        Ok(Some(parts))
    }

    fn read_both_ways(&mut self) -> bool {
        self.children.iter_mut().all(|c| c.read_both_ways())
    }

    /// A child left behind stands after its last row, and one not reached yet before its first.
    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        loop {
            if let Some(child) = self.children.get_mut(self.idx)
                && let Some(row) = child.prev(ex)? {
                    return Ok(Some(row));
                }
            if self.idx == 0 {
                return Ok(None);
            }
            self.idx -= 1;
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        for child in self.children.iter_mut() {
            child.rescan(ex, params)?;
        }
        self.idx = if self.cursor.is_some() { usize::MAX } else { 0 };
        self.partial_pos = 0;
        self.live = None;
        Ok(())
    }

    fn set_tuple_bound(&mut self, ex: &mut Executor, bound: Option<u64>) -> Result<()> {
        self.children.iter_mut().try_for_each(|child| child.set_tuple_bound(ex, bound))
    }
}

/// Materialize operator: buffers the child's rows and replays them on rescans whose epoch is
/// unchanged (module docs).
struct MaterializeOp {
    child: Box<dyn RowSource>,
    /// Rows pulled from the child so far (kept across rescans while the epoch is unchanged).
    buf: Vec<Row>,
    /// Which buffered row was returned last.
    walk: Walk,
    /// The child returned `None`; the buffer is complete.
    child_done: bool,
    /// Epoch recorded when the buffer started to be filled; `None` when the buffer is invalid
    /// (never filled, or discarded by a rescan).
    epoch: Option<u64>,
    /// The child reads no outer parameters, so the buffer stays valid across parameter frames.
    param_free: bool,
    /// With statistics: what it takes.
    store: Option<SharedStore>,
}

/// A `MaterializeOp` over `child`; see the fields for `param_free`.
pub(crate) fn materialize(child: Box<dyn RowSource>, param_free: bool, store: Option<SharedStore>) -> Box<dyn RowSource> {
    Box::new(MaterializeOp { child, buf: Vec::new(), walk: Walk::default(), child_done: false, epoch: None, param_free, store })
}

impl RowSource for MaterializeOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if let Some(at) = self.walk.next(self.buf.len()) {
            return Ok(Some(self.buf[at].clone()));
        }
        if self.child_done {
            self.walk.end(self.buf.len());
            return Ok(None);
        }
        if self.epoch.is_none() {
            self.epoch = Some(ex.epoch());
            if let Some(store) = &self.store {
                store.borrow_mut().open();
            }
        }
        match self.child.next(ex)? {
            Some(row) => {
                if let Some(store) = &self.store {
                    store.borrow_mut().add(ex.cx, &row);
                }
                self.buf.push(row.clone());
                self.walk = Walk::at(self.buf.len());
                Ok(Some(row))
            }
            None => {
                self.child_done = true;
                self.walk.end(self.buf.len());
                Ok(None)
            }
        }
    }

    fn read_both_ways(&mut self) -> bool {
        true
    }

    fn prev(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Ok(self.walk.prev().map(|at| self.buf[at].clone()))
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        if self.epoch.is_some() && (self.param_free || self.epoch == Some(ex.epoch())) {
            // Same parameter frame as when the buffer was filled: replay from memory. The child is
            // not touched; if it was only partially consumed, the next pull continues it.
            self.walk = Walk::default();
            if let Some(store) = &self.store {
                store.borrow_mut().rewind();
            }
            return Ok(());
        }
        // PostgreSQL starts over with a new store.
        if let Some(store) = &self.store {
            store.borrow_mut().renew();
        }
        self.buf.clear();
        self.walk = Walk::default();
        self.child_done = false;
        self.epoch = None;
        self.child.rescan(ex, params)
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.child.removed_by_filter()
    }
}

/// Builds a Filter operator (module docs).
pub fn build_filter(_node: &PlanNode, n: &FilterNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let input = b.child(&n.input)?;
    if n.gate {
        return Ok(Box::new(crate::node_gate::GateOp::new(input, n.predicate.clone())));
    }
    Ok(Box::new(FilterOp { input, predicate: n.predicate.clone(), ticks: 0 }))
}

/// Builds a Project operator (module docs).
pub fn build_project(_node: &PlanNode, n: &ProjectNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let input = b.child(&n.input)?;
    Ok(Box::new(ProjectOp { input, picks: picked_slots(&n.exprs), exprs: n.exprs.clone(), buf: Vec::new() }))
}

/// Builds an Append operator (module docs).
pub fn build_append(node: &PlanNode, n: &AppendNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let mut children: Vec<Box<dyn RowSource>> = Vec::with_capacity(n.children.len());
    for c in &n.children {
        children.push(b.child(c)?);
    }
    let prune = n.prune.as_ref().filter(|p| p.any_steps(false)).cloned();
    let (cursor, place) = match b.participant.as_ref().and_then(|p| p.append_cursor(node).map(|c| (c, Arc::clone(&p.place)))) {
        Some((c, p)) => (Some(c), Some(p)),
        None => (None, None),
    };
    let idx = if cursor.is_some() { usize::MAX } else { 0 };
    Ok(Box::new(AppendOp { children, idx, prune, live: None, cursor, place, partial_pos: 0 }))
}

/// Builds a Materialize operator (module docs).
pub fn build_materialize(node: &PlanNode, n: &MaterializeNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let keeps_rows = std::mem::take(&mut b.keeps_rows);
    let store = b.store(node.out_types());
    let child = b.child(&n.input)?;
    Ok(materialize(child, keeps_rows, store))
}

#[cfg(test)]
#[path = "node_basic_tests.rs"]
mod tests;
