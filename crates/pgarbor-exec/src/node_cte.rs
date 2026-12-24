//! CTE execution (lease EXE-15, sonnet): `CteScan`, `WorkTableScan`, the CTE runtime and eager
//! data-modifying CTEs. PG: `nodeCtescan.c`, `nodeRecursiveunion.c`, `nodeWorktablescan.c`,
//! `ExecPostprocessPlan` (data-modifying CTEs run to completion).
//!
//! ## Runtime state (`runtime::CteRt`)
//! One `CteRt` per `Plan::ctes[id]`, built by [`build_cte_rt`]: the body operators are built with
//! `b.child(..)` (pre-order numbering continues after sub-plans), `state = Pending`, `rows` empty,
//! `worktable` empty.
//!
//! ## `ensure_cte(ex, id)` (lazy evaluation)
//! * `Done`: nothing. `Running` (a non-recursive CTE referencing itself cannot happen): XX000.
//! * `CteBodyRt::Query(op)` (WITH RECURSIVE; PG semantics):
//!   take the operator out (see runtime module docs), set `Running`, drain it
//!   into a `Vec<Row>`, store `rows = Rc::new(..)`, `Done`.
//! * `CteBodyRt::Recursive{non_recursive, recursive, union_all}` (WITH RECURSIVE; PG semantics):
//!   `result = []`; run the non-recursive term fully: its rows (de-duplicated against everything so far
//!   when `!union_all`, using `keycodec` keys of ALL columns with NULLs equal) become both `result`
//!   and the first working table. Loop: while the working table is non-empty: set
//!   `worktable = previous iteration's rows`, `recursive.rescan(ex, &[])`, drain it into `new_rows`
//!   (de-duplicate against `result` and itself when `!union_all`), append to `result`,
//!   `worktable = new_rows`. Check `ex.check_interrupts()` per iteration and per 1024 rows. Finally
//!   `rows = result`.
//! * `CteBodyRt::Modify(op)`: data-modifying CTE; its readers pull it one RETURNING row at a time
//!   (the row is changed when it is pulled), and [`run_modify_ctes`] runs whatever is left.
//!
//! ## [`run_modify_ctes`]
//! Called once, after the main query has run to its end: every data-modifying CTE still pending
//! runs then, the last one first (PG `ExecPostprocessPlan`).
//!
//! ## CteScan / WorkTableScan operators
//! * `CteScan{cte_id, filter}`: on first `next` after (re)start call `ensure_cte`, then iterate a
//!   shared `Rc<Vec<Row>>` clone of `rows` (`rescan` restarts the position only). Output row = CTE
//!   columns; `filter` over it.
//! * `WorkTableScan{cte_id, filter}`: yields the rows currently in `ctes[cte_id].worktable` (a snapshot
//!   cloned at (re)scan time); `rescan` re-reads the work table. Output row = CTE columns.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::time::Instant;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::plan::{BindCtesNode, CteBind, CteBodyPlan, CteDef, CteScan, OutCol, Plan, PlanNode, WorkTableScan};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_types::compare::check_record_hash;
use pgarbor_types::{oids, Datum, TypeId};

use crate::build::BuildCtx;
use crate::eval::{eval, eval_opt_qual};
use crate::runtime::{CteBodyRt, CteRt, CteState, Executor, RecStream, Row, RowSource, UnionStats, Walk};
use crate::sortutil::row_key_bytes;

/// `CteScan` operator (module docs).
struct CteScanOp {
    cte_id: u32,
    filter: Option<BoundExpr>,
    walk: Walk,
    skipped: u32,
    /// Rows the filter rejected.
    removed: u64,
}

impl RowSource for CteScanOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let idx = cte_index(ex, self.cte_id)?;
        if let Some(store) = ex.rt.ctes[idx].store.as_ref().filter(|_| self.walk.is_at_start() && !ex.rt.ctes[idx].rows.is_empty()) {
            store.borrow_mut().rewind();
        }
        loop {
            let row = loop {
                for table in ex.rt.ctes[idx].reads.clone() {
                    read_working_table(ex, table);
                }
                let kept = &ex.rt.ctes[idx].rows;
                if let Some(at) = self.walk.next(kept.len()) {
                    break kept[at].clone();
                }
                match ex.rt.ctes[idx].state {
                    CteState::Done => {
                        for table in ex.rt.ctes[idx].reads.clone() {
                            read_working_table(ex, table);
                        }
                        self.walk.end(ex.rt.ctes[idx].rows.len());
                        return Ok(None);
                    }
                    // The rows are made as they are read: a `LIMIT` above can leave the rest.
                    _ if matches!(ex.rt.ctes[idx].body, CteBodyRt::Modify(_) | CteBodyRt::Query(_)) => advance_rows(ex, idx)?,
                    CteState::Streaming => advance_recursive(ex, idx)?,
                    _ if matches!(ex.rt.ctes[idx].body, CteBodyRt::Recursive { .. }) => advance_recursive(ex, idx)?,
                    _ => ensure_cte(ex, self.cte_id)?,
                }
            };
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
            self.removed += 1;
            ex.tick(&mut self.skipped)?;
        }
    }

    fn read_both_ways(&mut self) -> bool {
        true
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let idx = cte_index(ex, self.cte_id)?;
        while let Some(at) = self.walk.prev() {
            let row = ex.rt.ctes[idx].rows.get(at).cloned();
            let row = row.ok_or_else(|| PgError::internal("a WITH query lost a row its reader has seen"))?;
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
            ex.tick(&mut self.skipped)?;
        }
        Ok(None)
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.walk = Walk::default();
        Ok(())
    }
}

/// `WorkTableScan` operator (module docs).
struct WorkTableScanOp {
    cte_id: u32,
    filter: Option<BoundExpr>,
    /// Snapshot of the work table, taken at (re)scan time.
    snap: Option<Vec<Row>>,
    pos: usize,
    skipped: u32,
    /// Rows the filter rejected.
    removed: u64,
}

impl RowSource for WorkTableScanOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.snap.is_none() {
            self.snap = Some(snapshot_worktable(ex, self.cte_id)?);
        }
        loop {
            let row = match self.snap.as_ref().and_then(|r| r.get(self.pos)) {
                Some(r) => r.clone(),
                None => return Ok(None),
            };
            self.pos += 1;
            if eval_opt_qual(ex, &self.filter, &row)? {
                return Ok(Some(row));
            }
            self.removed += 1;
            ex.tick(&mut self.skipped)?;
        }
    }

    fn removed_by_filter(&self) -> Option<u64> {
        self.filter.as_ref().map(|_| self.removed)
    }

    fn rescan(&mut self, ex: &mut Executor, _params: &[Datum]) -> Result<()> {
        self.snap = Some(snapshot_worktable(ex, self.cte_id)?);
        self.pos = 0;
        Ok(())
    }
}

/// `BindCtes` operator: gives the WITH queries of a query level the outer columns they read.
struct BindCtesOp {
    input: Box<dyn RowSource>,
    binds: Vec<CteBind>,
    ctes: Vec<u32>,
    subplans: Vec<u32>,
    /// The frame the values are of ([`Executor::epoch`]).
    bound: Option<u64>,
}

impl BindCtesOp {
    /// Take the present values of the outer columns, unless they are those of the last time.
    fn bind(&mut self, ex: &mut Executor) -> Result<()> {
        let epoch = ex.epoch();
        if self.bound.replace(epoch) == Some(epoch) {
            return Ok(());
        }
        for id in &self.ctes {
            let idx = cte_index(ex, *id)?;
            restart_cte(ex, idx);
        }
        for bind in &self.binds {
            let values = bind.params.iter().map(|p| eval(ex, p, &[])).collect::<Result<Vec<Datum>>>()?;
            let idx = cte_index(ex, bind.cte_id)?;
            ex.rt.ctes[idx].params = Some(Rc::new(values));
        }
        for id in &self.subplans {
            let plan = ex.rt.subplans.get_mut(*id as usize);
            plan.ok_or_else(|| PgError::internal(format!("sub-plan {id} is not in the runtime")))?.cache = None;
        }
        Ok(())
    }
}

impl RowSource for BindCtesOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.bound.is_none() {
            self.bind(ex)?;
        }
        self.input.next(ex)
    }

    fn read_both_ways(&mut self) -> bool {
        self.input.read_both_ways()
    }

    fn prev(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        self.input.prev(ex)
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.bind(ex)?;
        self.input.rescan(ex, params)
    }
}

/// Builds the operator that gives CTEs their outer columns.
pub fn build_bind_ctes(n: &BindCtesNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let input = b.child(&n.input)?;
    Ok(Box::new(BindCtesOp { input, binds: n.binds.clone(), ctes: n.ctes.clone(), subplans: n.subplans.clone(), bound: None }))
}

/// The bodies that are running inside that of CTE `idx` depend on its working table. Those around it only read what
/// the whole recursion returns.
fn read_working_table(ex: &mut Executor, idx: usize) {
    let rt = &mut ex.rt;
    let Some(own) = rt.running_ctes.iter().position(|&running| running == idx) else { return };
    for &reader in rt.running_ctes.iter().skip(own + 1) {
        if let Some(cte) = rt.ctes.get_mut(reader).filter(|c| !c.reads.contains(&idx)) {
            cte.reads.push(idx);
        }
    }
}

/// Forget what CTE `idx` returned: its next reader runs it from the start.
fn restart_cte(ex: &mut Executor, idx: usize) {
    let epoch = ex.new_epoch();
    let cte = &mut ex.rt.ctes[idx];
    cte.restart |= cte.state != CteState::Pending;
    cte.state = CteState::Pending;
    cte.rows = Rc::new(Vec::new());
    cte.worktable.borrow_mut().clear();
    cte.stream = RecStream::default();
    cte.epoch = epoch;
    let union = cte.union.iter().flat_map(|u| [&u.working, &u.next]);
    for store in cte.store.iter().chain(union) {
        store.borrow_mut().clear();
    }
}

/// Run `f` as the body of CTE `idx`: with the outer columns it reads, and apart from its readers, for what those do
/// between two rows does not outdate what the operators of the body have buffered.
fn in_body<T>(ex: &mut Executor, idx: usize, f: impl FnOnce(&mut Executor) -> Result<T>) -> Result<T> {
    let readers = std::mem::replace(&mut ex.rt.epoch, ex.rt.ctes[idx].epoch);
    let params = ex.rt.ctes[idx].params.clone();
    let framed = params.is_some();
    ex.rt.outer.extend(params);
    ex.rt.outer_epochs.extend(framed.then_some(ex.rt.ctes[idx].epoch));
    ex.rt.running_ctes.push(idx);
    let result = f(ex);
    ex.rt.running_ctes.pop();
    if framed {
        ex.rt.outer.pop();
        ex.rt.outer_epochs.pop();
    }
    ex.rt.ctes[idx].epoch = std::mem::replace(&mut ex.rt.epoch, readers);
    result
}

/// Index of CTE `id` in `Runtime::ctes` (normally `id` itself).
fn cte_index(ex: &Executor, id: u32) -> Result<usize> {
    if let Some(c) = ex.rt.ctes.get(id as usize) {
        if c.id == id {
            return Ok(id as usize);
        }
    }
    ex.rt
        .ctes
        .iter()
        .position(|c| c.id == id)
        .ok_or_else(|| PgError::internal(format!("unknown CTE id {id}")))
}

/// Copy of the current work table of CTE `id`.
fn snapshot_worktable(ex: &mut Executor, id: u32) -> Result<Vec<Row>> {
    let idx = cte_index(ex, id)?;
    read_working_table(ex, idx);
    let guard = ex.rt.ctes[idx].worktable.borrow();
    Ok((*guard).clone())
}

/// Definition of CTE `id` in the plan.
fn def_for(plan: &Plan, id: u32) -> Result<&CteDef> {
    plan.ctes
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| PgError::internal(format!("unknown CTE id {id} in plan")))
}

/// The scan node must produce exactly the CTE's columns.
fn check_width(node: &PlanNode, def: &CteDef) -> Result<()> {
    if node.width() != def.columns.len() {
        return Err(PgError::internal(format!(
            "scan of CTE \"{}\" produces {} columns but the CTE has {}",
            def.name,
            node.width(),
            def.columns.len()
        )));
    }
    Ok(())
}

pub fn build_cte_scan(node: &PlanNode, n: &CteScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let def = def_for(b.plan, n.cte_id)?;
    check_width(node, def)?;
    if let Some(store) = b.cte_store(def) {
        b.stores.push((b.node(), vec![store]));
    }
    Ok(Box::new(CteScanOp { cte_id: n.cte_id, filter: n.filter.clone(), walk: Walk::default(), skipped: 0, removed: 0 }))
}

pub fn build_worktable_scan(node: &PlanNode, n: &WorkTableScan, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let def = def_for(b.plan, n.cte_id)?;
    if !matches!(def.body, CteBodyPlan::Recursive { .. }) {
        return Err(PgError::internal(format!(
            "work table scan of CTE \"{}\" outside a recursive CTE",
            def.name
        )));
    }
    check_width(node, def)?;
    Ok(Box::new(WorkTableScanOp { cte_id: n.cte_id, filter: n.filter.clone(), snap: None, pos: 0, skipped: 0, removed: 0 }))
}

/// Runtime form of one CTE definition (module docs).
pub fn build_cte_rt(def: &CteDef, b: &mut BuildCtx) -> Result<CteRt> {
    let mut union = None;
    let body = match &def.body {
        CteBodyPlan::Query(node) => CteBodyRt::Query(b.child(node)?),
        CteBodyPlan::Recursive { non_recursive, recursive, union_all, collations } => {
            let node = b.add_node();
            let types: Vec<TypeId> = def.columns.iter().map(|c| c.ty).collect();
            // PostgreSQL has made both tables before it runs.
            if let (Some(working), Some(next)) = (b.open_store(types.clone()), b.open_store(types)) {
                b.stores.push((node, vec![Rc::clone(&working), Rc::clone(&next)]));
                union = Some(UnionStats { node, working, next });
            }
            let nr = b.child(non_recursive)?;
            let rec = b.repeated(true, |b| b.child(recursive))?;
            CteBodyRt::Recursive { non_recursive: nr, recursive: rec, union_all: *union_all, collations: collations.clone() }
        }
        CteBodyPlan::Modify(node) => {
            let mut op = b.child(node)?;
            op.stream_rows();
            CteBodyRt::Modify(op)
        }
    };
    Ok(CteRt {
        id: def.id,
        name: def.name.clone(),
        columns: def.columns.clone(),
        materialize: def.materialize,
        body,
        state: CteState::Pending,
        rows: Rc::new(Vec::new()),
        worktable: Rc::new(RefCell::new(Vec::new())),
        stream: RecStream::default(),
        epoch: 0,
        reads: Vec::new(),
        params: None,
        restart: false,
        store: b.cte_store(def),
        union,
    })
}

/// `true` when `row` is new for the CTE (and remembers it). Always `true` for `UNION ALL`.
fn admit(ex: &Executor, stream: &mut RecStream, columns: &[OutCol], collations: &[Oid], union_all: bool, row: &[Datum]) -> Result<bool> {
    if union_all {
        return Ok(true);
    }
    let types: Vec<TypeId> = columns.iter().map(|c| c.ty).collect();
    if stream.seen.is_empty() {
        for ty in types.iter().filter(|ty| matches!(ty.oid, oids::RECORD | oids::RECORD_ARRAY)) {
            check_record_hash(&ex.se().env, *ty)?;
        }
    }
    let slots: Vec<usize> = (0..columns.len()).collect();
    let key = row_key_bytes(ex, &types, collations, &slots, row)?;
    Ok(stream.seen.insert(key))
}

/// Add a row to those of CTE `idx`.
fn keep_row(ex: &mut Executor, idx: usize, row: Row) {
    if let Some(store) = &ex.rt.ctes[idx].store {
        store.borrow_mut().add(ex.cx, &row);
    }
    Rc::make_mut(&mut ex.rt.ctes[idx].rows).push(row);
}

/// Pull one row of a query, or one RETURNING row of a data-modifying CTE, into `rows`; the CTE is `Done` when none is
/// left.
fn advance_rows(ex: &mut Executor, idx: usize) -> Result<()> {
    let mut body = std::mem::replace(&mut ex.rt.ctes[idx].body, CteBodyRt::Taken);
    ex.rt.ctes[idx].state = CteState::Running;
    let restart = std::mem::take(&mut ex.rt.ctes[idx].restart);
    let result = in_body(ex, idx, |ex| match &mut body {
        CteBodyRt::Modify(op) | CteBodyRt::Query(op) => {
            if restart {
                op.rescan(ex, &[])?;
            }
            op.next(ex)
        }
        _ => Err(PgError::internal("CTE body is already being evaluated")),
    });
    ex.rt.ctes[idx].body = body;
    ex.rt.ctes[idx].state = CteState::Streaming;
    match result? {
        Some(row) => keep_row(ex, idx, row),
        None => ex.rt.ctes[idx].state = CteState::Done,
    }
    Ok(())
}

/// Run one step of a recursive CTE: the non-recursive term first, then one iteration of the
/// recursive term per call, appending the new rows to `rows`. When the work table runs dry the CTE
/// is `Done`. Consumers call this only when they have read every buffered row, so a `LIMIT` above
/// an infinite recursion terminates (PG produces the rows lazily as well).
fn advance_recursive(ex: &mut Executor, idx: usize) -> Result<()> {
    let mut body = std::mem::replace(&mut ex.rt.ctes[idx].body, CteBodyRt::Taken);
    let prev = ex.rt.ctes[idx].state;
    ex.rt.ctes[idx].state = CteState::Running;
    let node = ex.rt.ctes[idx].union.as_ref().map(|u| u.node);
    let began = node.map(|_| Instant::now());
    let restart = std::mem::take(&mut ex.rt.ctes[idx].restart);
    let result = in_body(ex, idx, |ex| match &mut body {
        CteBodyRt::Recursive { non_recursive, recursive, union_all, collations } => {
            if restart {
                non_recursive.rescan(ex, &[])?;
            }
            step_recursive(ex, idx, &mut **non_recursive, &mut **recursive, *union_all, collations)
        }
        _ => Err(PgError::internal("advance of a CTE that is not recursive")),
    });
    ex.rt.ctes[idx].body = body;
    if let (Some(began), Some(node)) = (began, node) {
        let ms = began.elapsed().as_secs_f64() * 1000.0;
        if let Some(stats) = &ex.rt.stats {
            if let Some(actual) = stats.borrow_mut().get_mut(node) {
                if actual.loops == 0 {
                    (actual.loops, actual.startup_ms) = (1, ms);
                }
                actual.total_ms += ms;
                actual.rows += if matches!(result, Ok(false)) { 1.0 } else { 0.0 };
            }
        }
    }
    match result {
        Ok(true) => {
            ex.rt.ctes[idx].state = CteState::Done;
            ex.rt.ctes[idx].worktable.borrow_mut().clear();
            ex.rt.ctes[idx].stream = RecStream::default();
            Ok(())
        }
        Ok(false) => {
            ex.rt.ctes[idx].state = CteState::Streaming;
            Ok(())
        }
        Err(e) => {
            ex.rt.ctes[idx].state = prev;
            Err(e)
        }
    }
}

/// One step; returns `true` when the recursion is finished.
fn step_recursive(
    ex: &mut Executor,
    idx: usize,
    non_recursive: &mut dyn RowSource,
    recursive: &mut dyn RowSource,
    union_all: bool,
    collations: &[Oid],
) -> Result<bool> {
    let columns = ex.rt.ctes[idx].columns.clone();
    let mut stream = std::mem::take(&mut ex.rt.ctes[idx].stream);
    let result = (|| -> Result<bool> {
        let mut ticks = 0;
        loop {
            ex.tick(&mut ticks)?;
            let row = if !stream.started {
                non_recursive.next(ex)?
            } else {
                recursive.next(ex)?
            };
            if let Some(row) = row {
                if admit(ex, &mut stream, &columns, collations, union_all, &row)? {
                    if let Some(union) = &ex.rt.ctes[idx].union {
                        let table = if stream.started { &union.next } else { &union.working };
                        table.borrow_mut().add(ex.cx, &row);
                    }
                    stream.working.push(row.clone());
                    keep_row(ex, idx, row);
                    return Ok(false);
                }
                continue;
            }
            if stream.working.is_empty() { return Ok(true); }
            *ex.rt.ctes[idx].worktable.borrow_mut() = std::mem::take(&mut stream.working);
            // A new working table invalidates cached hash/materialize/sort inputs, just like
            // changing a nested-loop parameter. Reusing the old hash table can recurse forever.
            ex.rt.epoch = ex.new_epoch();
            if let Some(union) = ex.rt.ctes[idx].union.as_mut().filter(|_| stream.started) {
                union.working.borrow_mut().clear();
                std::mem::swap(&mut union.working, &mut union.next);
            }
            if let Some(union) = &ex.rt.ctes[idx].union {
                union.working.borrow_mut().rewind();
            }
            // WITH items written inside the recursive term are made anew from each working table.
            for dependent in 0..ex.rt.ctes.len() {
                if dependent != idx && ex.rt.ctes[dependent].reads.contains(&idx) {
                    restart_cte(ex, dependent);
                }
            }
            recursive.rescan(ex, &[])?;
            stream.started = true;
        }
    })();
    ex.rt.ctes[idx].stream = stream;
    result
}

/// Execute CTE `id` if still pending (module docs).
pub fn ensure_cte(ex: &mut Executor, id: u32) -> Result<()> {
    let idx = cte_index(ex, id)?;
    if matches!(ex.rt.ctes[idx].body, CteBodyRt::Recursive { .. }) && ex.rt.ctes[idx].state != CteState::Running {
        while ex.rt.ctes[idx].state != CteState::Done {
            advance_recursive(ex, idx)?;
        }
        return Ok(());
    }
    match ex.rt.ctes[idx].state {
        CteState::Done => return Ok(()),
        CteState::Running => {
            return Err(PgError::internal(format!(
                "CTE \"{}\" is referenced while it is being evaluated",
                ex.rt.ctes[idx].name
            )))
        }
        CteState::Pending | CteState::Streaming => {}
    }
    let mut ticks: u32 = 0;
    while ex.rt.ctes[idx].state != CteState::Done {
        advance_rows(ex, idx)?;
        ex.tick(&mut ticks)?;
    }
    Ok(())
}

/// Run the data-modifying CTEs nothing has read (module docs).
pub fn run_modify_ctes(ex: &mut Executor) -> Result<()> {
    let mut ids: Vec<u32> = ex
        .rt
        .ctes
        .iter()
        .filter(|c| matches!(c.body, CteBodyRt::Modify(_)))
        .map(|c| c.id)
        .collect();
    ids.sort_unstable_by(|a, b| b.cmp(a));
    for id in ids {
        let idx = cte_index(ex, id)?;
        let mut ticks = 0;
        while ex.rt.ctes[idx].state != CteState::Done {
            advance_rows(ex, idx)?;
            ex.tick(&mut ticks)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    use pgarbor_types::context::IoConfig;

    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;

    /// Source yielding fixed rows; counts `next` calls.
    struct Fixed {
        rows: Vec<Row>,
        pos: usize,
        calls: Rc<Cell<u32>>,
    }

    impl RowSource for Fixed {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            self.calls.set(self.calls.get() + 1);
            let r = self.rows.get(self.pos).cloned();
            self.pos += 1;
            Ok(r)
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            self.pos = 0;
            Ok(())
        }
    }

    /// Recursive term: for each working-table row `n < limit` yields `n + 1`.
    struct Succ {
        wt: Rc<RefCell<Vec<Row>>>,
        limit: i32,
        out: Vec<Row>,
        pos: usize,
    }

    impl RowSource for Succ {
        fn next(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
            let r = self.out.get(self.pos).cloned();
            self.pos += 1;
            Ok(r)
        }
        fn rescan(&mut self, _ex: &mut Executor, _params: &[Datum]) -> Result<()> {
            let limit = self.limit;
            let next: Vec<Row> = self
                .wt
                .borrow()
                .iter()
                .filter_map(|r| match r.first() {
                    Some(Datum::Int4(n)) if *n < limit => Some(vec![Datum::Int4(*n + 1)]),
                    _ => None,
                })
                .collect();
            self.out = next;
            self.pos = 0;
            Ok(())
        }
    }

    fn int_cte(id: u32, body: CteBodyRt, wt: Rc<RefCell<Vec<Row>>>) -> CteRt {
        CteRt {
            id,
            name: format!("c{id}"),
            columns: vec![OutCol { name: "n".into(), ty: TypeId::INT4 }],
            materialize: true,
            body,
            state: CteState::Pending,
            rows: Rc::new(Vec::new()),
            worktable: wt,
            stream: RecStream::default(),
            epoch: 0,
            reads: Vec::new(),
            params: None,
            restart: false,
            store: None,
            union: None,
        }
    }

    /// Build a session around `ctes`, run `steps`, and hand the CTE runtimes back.
    fn exec_ctes(ctes: Vec<CteRt>, steps: impl FnOnce(&mut Executor) -> Result<()>) -> Result<Vec<CteRt>> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let g = NoGuc;
        let s = NoServices;
        let cell = Cell::new(12345);
        let se = SessionEnv::new(env, IoConfig::default(), &g, &s, &cell, 0, 0);
        let mut txn = MemTxn::new();
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        rt.ctes = ctes;
        let mut ex = Executor::new(&mut rt, &mut cx);
        steps(&mut ex)?;
        drop(ex);
        Ok(rt.ctes)
    }

    fn drain_rows(ex: &mut Executor, op: &mut dyn RowSource) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        while let Some(row) = op.next(ex)? {
            out.push(row);
        }
        Ok(out)
    }

    fn int_rows(rows: &Rc<Vec<Row>>) -> Vec<i32> {
        rows.iter()
            .map(|r| match r.first() {
                Some(Datum::Int4(n)) => *n,
                _ => -1,
            })
            .collect()
    }

    #[test]
    fn recursive_union_all_yields_1_to_5() -> Result<()> {
        let wt = Rc::new(RefCell::new(Vec::new()));
        let calls = Rc::new(Cell::new(0));
        let nonrec = Fixed { rows: vec![vec![Datum::Int4(1)]], pos: 0, calls };
        let rec = Succ { wt: Rc::clone(&wt), limit: 5, out: Vec::new(), pos: 0 };
        let body = CteBodyRt::Recursive { non_recursive: Box::new(nonrec), recursive: Box::new(rec), union_all: true, collations: Vec::new() };
        let ctes = exec_ctes(vec![int_cte(0, body, wt)], |ex| ensure_cte(ex, 0))?;
        assert_eq!(ctes[0].state, CteState::Done);
        assert_eq!(int_rows(&ctes[0].rows), vec![1, 2, 3, 4, 5]);
        Ok(())
    }

    #[test]
    fn shared_cte_is_executed_once() -> Result<()> {
        let calls = Rc::new(Cell::new(0));
        let q = Fixed { rows: vec![vec![Datum::Int4(7)]], pos: 0, calls: Rc::clone(&calls) };
        let wt = Rc::new(RefCell::new(Vec::new()));
        let ctes = exec_ctes(vec![int_cte(0, CteBodyRt::Query(Box::new(q)), wt)], |ex| {
            ensure_cte(ex, 0)?;
            ensure_cte(ex, 0)
        })?;
        // One row plus the terminating `None`, drained exactly once.
        assert_eq!(calls.get(), 2);
        assert_eq!(int_rows(&ctes[0].rows), vec![7]);
        Ok(())
    }

    #[test]
    fn unreferenced_modify_cte_runs_eagerly() -> Result<()> {
        let calls = Rc::new(Cell::new(0));
        let m = Fixed { rows: Vec::new(), pos: 0, calls: Rc::clone(&calls) };
        let wt = Rc::new(RefCell::new(Vec::new()));
        let ctes = exec_ctes(vec![int_cte(0, CteBodyRt::Modify(Box::new(m)), wt)], run_modify_ctes)?;
        assert!(calls.get() >= 1);
        assert_eq!(ctes[0].state, CteState::Done);
        Ok(())
    }

    #[test]
    fn cte_scan_replays_after_rescan() -> Result<()> {
        let calls = Rc::new(Cell::new(0));
        let q = Fixed { rows: vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]], pos: 0, calls };
        let wt = Rc::new(RefCell::new(Vec::new()));
        exec_ctes(vec![int_cte(0, CteBodyRt::Query(Box::new(q)), wt)], |ex| {
            let mut op = CteScanOp { cte_id: 0, filter: None, walk: Walk::default(), skipped: 0, removed: 0 };
            let first = drain_rows(ex, &mut op)?;
            assert_eq!(first.len(), 2);
            op.rescan(ex, &[])?;
            let again = drain_rows(ex, &mut op)?;
            assert_eq!(again.len(), 2);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn union_recursion_deduplicates() -> Result<()> {
        let calls = Rc::new(Cell::new(0));
        let nonrec = Fixed {
            rows: vec![vec![Datum::Int4(1)], vec![Datum::Int4(1)], vec![Datum::Int4(2)]],
            pos: 0,
            calls,
        };
        let rec = Fixed { rows: Vec::new(), pos: 0, calls: Rc::new(Cell::new(0)) };
        let wt = Rc::new(RefCell::new(Vec::new()));
        let body = CteBodyRt::Recursive { non_recursive: Box::new(nonrec), recursive: Box::new(rec), union_all: false, collations: Vec::new() };
        let ctes = exec_ctes(vec![int_cte(0, body, wt)], |ex| ensure_cte(ex, 0))?;
        assert_eq!(int_rows(&ctes[0].rows), vec![1, 2]);
        Ok(())
    }
}
