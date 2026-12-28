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
//! All of them call `ex.check_interrupts()` at least every 1024 rows pulled in a loop that can skip
//! rows (Filter).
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
            if let Some(child) = self.children.get_mut(self.idx) {
                if let Some(row) = child.prev(ex)? {
                    return Ok(Some(row));
                }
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
mod tests {
    use std::cell::Cell;
    use std::rc::Rc;

    use pgarbor_sql::ir::ExprKind;
    use pgarbor_types::context::IoConfig;
    use pgarbor_types::TypeId;

    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// Test source over a Vec of rows; counts pulls and rescans through shared cells.
    struct VecSource {
        rows: Vec<Row>,
        pos: usize,
        pulls: Rc<Cell<usize>>,
        rescans: Rc<Cell<usize>>,
    }

    impl VecSource {
        fn boxed(rows: Vec<Row>, pulls: &Rc<Cell<usize>>, rescans: &Rc<Cell<usize>>) -> Box<dyn RowSource> {
            Box::new(VecSource { rows, pos: 0, pulls: Rc::clone(pulls), rescans: Rc::clone(rescans) })
        }
    }

    impl RowSource for VecSource {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            self.pulls.set(self.pulls.get() + 1);
            if self.pos < self.rows.len() {
                let r = self.rows[self.pos].clone();
                self.pos += 1;
                Ok(Some(r))
            } else {
                Ok(None)
            }
        }

        fn next_into(&mut self, _ex: &mut Executor, out: &mut Row) -> Result<bool> {
            self.pulls.set(self.pulls.get() + 1);
            if let Some(r) = self.rows.get(self.pos) {
                self.pos += 1;
                out.clear();
                out.extend(r.iter().cloned());
                Ok(true)
            } else {
                Ok(false)
            }
        }

        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.rescans.set(self.rescans.get() + 1);
            self.pos = 0;
            Ok(())
        }
    }

    fn int_row(v: i32) -> Row {
        vec![Datum::Int4(v)]
    }

    /// Runs `f` with a fresh executor over an in-memory transaction and bootstrapped catalog.
    fn with_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut txn = MemTxn::new();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex)
    }

    fn drain(op: &mut dyn RowSource, ex: &mut Executor) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(r) = op.next(ex)? {
            out.push(r);
        }
        Ok(out)
    }

    #[test]
    fn append_drains_children_in_order_and_rescans_all() -> Result<()> {
        with_ex(|ex| {
            let p1 = Rc::new(Cell::new(0usize));
            let r1 = Rc::new(Cell::new(0usize));
            let p2 = Rc::new(Cell::new(0usize));
            let r2 = Rc::new(Cell::new(0usize));
            let mut op = AppendOp {
                children: vec![
                    VecSource::boxed(vec![int_row(1), int_row(2)], &p1, &r1),
                    VecSource::boxed(vec![], &p2, &r2),
                    VecSource::boxed(vec![int_row(3)], &p2, &r2),
                ],
                idx: 0,
                prune: None,
                live: None,
                cursor: None,
                place: None,
                partial_pos: 0,
            };
            let first = drain(&mut op, ex)?;
            assert_eq!(first, vec![int_row(1), int_row(2), int_row(3)]);
            assert_eq!(op.next(ex)?, None);
            op.rescan(ex, &[])?;
            assert_eq!(r1.get(), 1);
            assert_eq!(r2.get(), 2);
            let second = drain(&mut op, ex)?;
            assert_eq!(second, first);
            Ok(())
        })
    }

    #[test]
    fn append_with_no_children_is_empty() -> Result<()> {
        with_ex(|ex| {
            let mut op = AppendOp { children: Vec::new(), idx: 0, prune: None, live: None, cursor: None, place: None, partial_pos: 0 };
            assert_eq!(op.next(ex)?, None);
            op.rescan(ex, &[])?;
            assert_eq!(op.next(ex)?, None);
            Ok(())
        })
    }

    #[test]
    fn materialize_full_drain_then_replay_does_not_touch_child() -> Result<()> {
        with_ex(|ex| {
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let mut op = MaterializeOp {
                store: None,
                child: VecSource::boxed(vec![int_row(1), int_row(2), int_row(3)], &pulls, &rescans),
                buf: Vec::new(),
                walk: Walk::default(),
                child_done: false,
                epoch: None,
                param_free: false,
            };
            let first = drain(&mut op, ex)?;
            assert_eq!(first, vec![int_row(1), int_row(2), int_row(3)]);
            let pulls_after_fill = pulls.get();
            // Same epoch (no with_outer frame pushed since): replay from memory.
            op.rescan(ex, &[])?;
            let second = drain(&mut op, ex)?;
            assert_eq!(second, first);
            assert_eq!(pulls.get(), pulls_after_fill);
            assert_eq!(rescans.get(), 0);
            Ok(())
        })
    }

    #[test]
    fn materialize_partial_consumption_keeps_buffer_on_rescan() -> Result<()> {
        with_ex(|ex| {
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let mut op = MaterializeOp {
                store: None,
                child: VecSource::boxed(vec![int_row(1), int_row(2), int_row(3)], &pulls, &rescans),
                buf: Vec::new(),
                walk: Walk::default(),
                child_done: false,
                epoch: None,
                param_free: false,
            };
            assert_eq!(op.next(ex)?, Some(int_row(1)));
            op.rescan(ex, &[])?;
            assert_eq!(rescans.get(), 0);
            let all = drain(&mut op, ex)?;
            assert_eq!(all, vec![int_row(1), int_row(2), int_row(3)]);
            assert_eq!(rescans.get(), 0);
            // Every child row was pulled exactly once, plus the terminating None.
            assert_eq!(pulls.get(), 4);
            Ok(())
        })
    }

    #[test]
    fn materialize_refills_after_epoch_change() -> Result<()> {
        with_ex(|ex| {
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let mut op = MaterializeOp {
                store: None,
                child: VecSource::boxed(vec![int_row(7)], &pulls, &rescans),
                buf: Vec::new(),
                walk: Walk::default(),
                child_done: false,
                epoch: None,
                param_free: false,
            };
            let first = drain(&mut op, ex)?;
            assert_eq!(first, vec![int_row(7)]);
            // A parameter frame is pushed: the epoch changes, so the child must be rescanned.
            ex.with_outer(Rc::new(vec![Datum::Int4(1)]), |ex| op.rescan(ex, &[Datum::Int4(1)]))?;
            assert_eq!(rescans.get(), 1);
            let second = drain(&mut op, ex)?;
            assert_eq!(second, vec![int_row(7)]);
            Ok(())
        })
    }

    #[test]
    fn materialize_empty_child_replays_nothing_new() -> Result<()> {
        with_ex(|ex| {
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let mut op = MaterializeOp {
                store: None,
                child: VecSource::boxed(Vec::new(), &pulls, &rescans),
                buf: Vec::new(),
                walk: Walk::default(),
                child_done: false,
                epoch: None,
                param_free: false,
            };
            assert_eq!(op.next(ex)?, None);
            let pulls_after_fill = pulls.get();
            op.rescan(ex, &[])?;
            assert_eq!(op.next(ex)?, None);
            assert_eq!(pulls.get(), pulls_after_fill);
            assert_eq!(rescans.get(), 0);
            Ok(())
        })
    }

    #[test]
    fn filter_keeps_only_true_rows() -> Result<()> {
        with_ex(|ex| {
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let predicate = BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::BOOL, collation: 0 };
            let rows = vec![vec![Datum::Bool(true)], vec![Datum::Null], vec![Datum::Bool(false)]];
            let mut op = FilterOp { input: VecSource::boxed(rows, &pulls, &rescans), predicate, ticks: 0 };
            let out = drain(&mut op, ex)?;
            assert_eq!(out, vec![vec![Datum::Bool(true)]]);
            Ok(())
        })
    }

    #[test]
    fn project_evaluates_expressions_per_row() -> Result<()> {
        with_ex(|ex| {
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let exprs = vec![BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 }];
            let rows = vec![int_row(4), int_row(5)];
            let mut op = ProjectOp { input: VecSource::boxed(rows, &pulls, &rescans), picks: picked_slots(&exprs), exprs, buf: Vec::new() };
            let out = drain(&mut op, ex)?;
            assert_eq!(out, vec![int_row(4), int_row(5)]);
            Ok(())
        })
    }

    #[test]
    fn filter_and_project_next_into_reuse_buffers_and_match_next() -> Result<()> {
        with_ex(|ex| {
            // FilterOp::next_into skips non-true rows and reuses `out`.
            let pulls = Rc::new(Cell::new(0usize));
            let rescans = Rc::new(Cell::new(0usize));
            let pred = BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::BOOL, collation: 0 };
            let rows = vec![
                vec![Datum::Bool(false), Datum::Int4(1)],
                vec![Datum::Bool(true), Datum::Int4(2)],
                vec![Datum::Null, Datum::Int4(3)],
                vec![Datum::Bool(true), Datum::Int4(4)],
            ];
            let mut fop = FilterOp { input: VecSource::boxed(rows, &pulls, &rescans), predicate: pred, ticks: 0 };
            let mut buf = Vec::with_capacity(2);
            let ptr = buf.as_ptr();
            assert!(fop.next_into(ex, &mut buf)?);
            assert_eq!(buf, vec![Datum::Bool(true), Datum::Int4(2)]);
            assert!(fop.next_into(ex, &mut buf)?);
            assert_eq!(buf, vec![Datum::Bool(true), Datum::Int4(4)]);
            assert_eq!(buf.as_ptr(), ptr);
            assert!(!fop.next_into(ex, &mut buf)?);
            fop.rescan(ex, &[])?;
            assert!(fop.next_into(ex, &mut buf)?);
            assert_eq!(buf, vec![Datum::Bool(true), Datum::Int4(2)]);

            // ProjectOp::next_into with `picks = Some(...)` reuses both `self.buf` and `out`.
            let p_rows = vec![
                vec![Datum::Int4(10), Datum::Text("a".into()), Datum::Int4(20)],
                vec![Datum::Int4(30), Datum::Text("b".into()), Datum::Int4(40)],
            ];
            let exprs_pick = vec![
                BoundExpr { kind: ExprKind::InputRef(2), ty: TypeId::INT4, collation: 0 },
                BoundExpr { kind: ExprKind::InputRef(1), ty: TypeId::TEXT, collation: 0 },
            ];
            let mut pop_pick = ProjectOp {
                input: VecSource::boxed(p_rows.clone(), &pulls, &rescans),
                picks: picked_slots(&exprs_pick),
                exprs: exprs_pick,
                buf: Vec::new(),
            };
            let mut pbuf = Vec::with_capacity(2);
            let pptr = pbuf.as_ptr();
            assert!(pop_pick.next_into(ex, &mut pbuf)?);
            assert_eq!(pbuf, vec![Datum::Int4(20), Datum::Text("a".into())]);
            assert!(pop_pick.next_into(ex, &mut pbuf)?);
            assert_eq!(pbuf, vec![Datum::Int4(40), Datum::Text("b".into())]);
            assert_eq!(pbuf.as_ptr(), pptr);
            assert!(!pop_pick.next_into(ex, &mut pbuf)?);
            pop_pick.rescan(ex, &[])?;
            assert!(pop_pick.next_into(ex, &mut pbuf)?);
            assert_eq!(pbuf, vec![Datum::Int4(20), Datum::Text("a".into())]);

            // ProjectOp::next_into with duplicate slot (picks == None) evaluates exprs into `out`.
            let exprs_dup = vec![
                BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 },
                BoundExpr { kind: ExprKind::InputRef(0), ty: TypeId::INT4, collation: 0 },
            ];
            let mut pop_dup = ProjectOp {
                input: VecSource::boxed(p_rows, &pulls, &rescans),
                picks: picked_slots(&exprs_dup),
                exprs: exprs_dup,
                buf: Vec::new(),
            };
            assert!(pop_dup.picks.is_none());
            let mut dbuf = Vec::with_capacity(2);
            let dptr = dbuf.as_ptr();
            assert!(pop_dup.next_into(ex, &mut dbuf)?);
            assert_eq!(dbuf, vec![Datum::Int4(10), Datum::Int4(10)]);
            assert!(pop_dup.next_into(ex, &mut dbuf)?);
            assert_eq!(dbuf, vec![Datum::Int4(30), Datum::Int4(30)]);
            assert_eq!(dbuf.as_ptr(), dptr);
            assert!(!pop_dup.next_into(ex, &mut dbuf)?);
            Ok(())
        })
    }

    #[test]
    fn parallel_append_cursor_claims_nonpartial_children_exclusively() -> Result<()> {
        with_ex(|ex| {
            let cursor = Arc::new(crate::node_gather::ParallelAppendCursor::new(vec![0, 1, 2], vec![3]));
            let make_worker = |place: &Arc<AtomicU64>| {
                let p = Rc::new(Cell::new(0usize));
                let r = Rc::new(Cell::new(0usize));
                AppendOp {
                    children: vec![
                        VecSource::boxed(vec![int_row(10)], &p, &r),
                        VecSource::boxed(vec![int_row(20)], &p, &r),
                        VecSource::boxed(vec![int_row(30)], &p, &r),
                        VecSource::boxed(vec![int_row(99)], &p, &r),
                    ],
                    idx: usize::MAX,
                    prune: None,
                    live: None,
                    cursor: Some(Arc::clone(&cursor)),
                    place: Some(Arc::clone(place)),
                    partial_pos: 0,
                }
            };
            let place0 = Arc::new(AtomicU64::new(0));
            let place1 = Arc::new(AtomicU64::new(0));
            let mut w0 = make_worker(&place0);
            let mut w1 = make_worker(&place1);
            let mut seen_nonpartial = Vec::new();
            // Worker 0 claims child 0, worker 1 claims child 1, worker 0 claims child 2.
            assert_eq!(w0.next(ex)?, Some(int_row(10)));
            seen_nonpartial.push(10);
            assert_eq!(place0.load(Ordering::Relaxed), 0);
            assert_eq!(w1.next(ex)?, Some(int_row(20)));
            seen_nonpartial.push(20);
            assert_eq!(place1.load(Ordering::Relaxed), 1u64 << 48);
            assert_eq!(w0.next(ex)?, Some(int_row(30)));
            seen_nonpartial.push(30);
            assert_eq!(place0.load(Ordering::Relaxed), 2u64 << 48);
            // Both workers see the partial child once all nonpartial children are claimed.
            assert_eq!(w1.next(ex)?, Some(int_row(99)));
            assert_eq!(w0.next(ex)?, Some(int_row(99)));
            assert_eq!(w0.next(ex)?, None);
            assert_eq!(w1.next(ex)?, None);
            assert_eq!(seen_nonpartial, vec![10, 20, 30]);
            Ok(())
        })
    }
}
