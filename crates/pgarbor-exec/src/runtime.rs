//! Execution runtime: the operator trait, the per-plan [`Runtime`], the transient [`Executor`]
//! handle that operators receive, and [`PlanStream`] (an open, resumable execution usable by
//! portals). Fully implemented, frozen (v1).
//!
//! ## Execution model (volcano, pull based; plan.rs module docs are the data contract)
//! * A plan is turned into a tree of **owned** operators (`Box<dyn RowSource>`) by `build::open_plan`.
//!   Operators own COPIES of everything they need from the `Plan` (cloned expressions, `TableRef`s,
//!   `IndexRef`s): no operator borrows the `Plan`, so a [`PlanStream`] can be stored in a portal and
//!   resumed by a later Execute message with a fresh `&mut ExecContext`.
//! * `RowSource::next(&mut self, ex)` returns the next row of exactly `PlanNode::width()` values or
//!   `None` at the end. After `None` further calls keep returning `None`.
//! * `RowSource::rescan(&mut self, ex, params)` restarts the operator (and recursively its children)
//!   for another pass with a new parameter vector: used for the inner side of nested loops and for
//!   correlated sub-plans. `params` are the values the subtree sees as `OuterRef{levels_up: 0, i}`.
//!   `rescan(&[])` on a parameter-free subtree is a plain restart. Operators with expensive,
//!   parameter-independent state (hash build side, materialized buffer, sorted input) keep it across
//!   a rescan only when [`Executor::epoch`] is unchanged since it was built (see epoch below).
//! * **Operators never hold a KV iterator across calls** (`KvRead::scan` borrows the transaction
//!   view, which every `next` call needs mutably elsewhere). Scans fetch a bounded batch with
//!   `txn::kv_scan_vec`, remember the last key and re-seek from `Bound::Excluded(last_key)` for the
//!   next batch (see `rowstore`).
//! * **Parameters (`OuterRef`)**: a rescanning parent calls child operators inside
//!   [`Executor::with_outer`]`(params, |ex| child.next(ex))`; `ExprKind::OuterRef{levels_up, index}`
//!   reads `rt.outer[len - 1 - levels_up][index]`. `with_outer` gives the frame a new `epoch`, which
//!   tells buffering operators ("Materialize", hash build, sort) that their input may have changed. A parent that goes on
//!   with the same frame uses `with_frame` and the epoch it had.
//! * Errors abort the whole statement; operators need no cleanup (all state is owned and dropped).
//!
//! ## Writing signatures
//! Always spell the executor parameter as `ex: &mut Executor` (all three lifetimes elided). Evaluate
//! with `eval::eval(ex, &expr, &row)`; reach the environment with `ex.se()` (catalog env, IoConfig,
//! params), the transaction with `ex.txn()`, the function-handle cache with `ex.rt.funcs`. Borrowing
//! both `ex.rt` and `ex.cx` fields at once is fine (disjoint fields); borrowing `ex` as a whole via a
//! method while a field borrow is alive is not.
//!
//! ## Borrowing pattern for sub-plans and CTEs
//! `Runtime::subplans[i].op` / `Runtime::ctes[i]` hold operator trees that are driven FROM INSIDE
//! expression evaluation (which already has `&mut Executor`). Use the take/put-back pattern:
//! `let mut op = ex.rt.subplans[i].op.take().ok_or(..)?; let r = drive(&mut op, ex); ex.rt.subplans[i].op = Some(op); r?`.
use pgarbor_plan::explain_fmt::ScanCounters;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_catalog::CatalogSnapshot;
use pgarbor_plan::explain_fmt::{NodeActual, TriggerReport};
use pgarbor_plan::plan::{ColumnDesc, OutCol, Plan, PlanKind};
use pgarbor_sql::ir::SubLinkKind;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::func::FuncHandle;
use pgarbor_types::Datum;

use crate::context::{ExecContext, SessionEnv};
use crate::store_space::SharedStore;
use crate::trigger_stats::TriggerStats;
use crate::txn::ExecTxn;
use pgarbor_core::locks::LockMode;

/// One row of values (`PlanNode::width()` slots).
pub type Row = Vec<Datum>;

/// A physical operator (module docs).
// CONTRACT
pub trait RowSource {
    /// Next row, or `None` when exhausted.
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>>;
    /// Restart for a new pass with parameter vector `params` (module docs).
    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()>;
    /// Called once on the body of a data-modifying CTE, before its first row: a `ModifyTable` then
    /// changes one row per `next` (PG pulls it that way). Wrappers pass it on.
    fn stream_rows(&mut self) {}
    /// The parent reads at most `bound` rows of this pass, or all for `None` (PG `ExecSetTupleBound`). A sort then keeps
    /// no more; operators that return their input row by row pass it on.
    fn set_tuple_bound(&mut self, _ex: &mut Executor, _bound: Option<u64>) -> Result<()> {
        Ok(())
    }
    /// Rows affected, for `ModifyTable` operators only (command tag counts). `None` otherwise.
    fn affected_rows(&self) -> Option<u64> {
        None
    }
    /// The other work of a scan so far (EXPLAIN ANALYZE).
    fn scan_counters(&self) -> ScanCounters {
        ScanCounters::default()
    }
    /// Tuples the scan's own qual rejected so far (EXPLAIN ANALYZE `Rows Removed by Filter`). `None`
    /// for operators that do not report it, and for scans without a qual.
    fn removed_by_filter(&self) -> Option<u64> {
        None
    }
    /// The table rows the row returned last came from, as `WHERE CURRENT OF` can use them (PG
    /// `search_plan_tree`): scans under nodes that hand on one input row at a time, and locked rows.
    /// Before the first row it names the tables alone. An operator that says nothing hides its input.
    fn positions(&self, _out: &mut Vec<RowPosition>) {}
}

/// Where one table of a query stands (see [`RowSource::positions`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowPosition {
    pub table: pgarbor_common::Oid,
    /// `None` when the table gave no row to the query's current row.
    pub rowid: Option<u64>,
    /// Reported by a locking clause (`FOR UPDATE`, `FOR SHARE`, ...), not by a scan.
    pub locked: bool,
}

/// Cached result of an uncorrelated (`is_initplan`) sub-plan, or of a hashed ANY sub-plan.
#[derive(Clone, Debug)]
pub enum SubPlanCache {
    Exists(bool),
    /// Scalar / Array / Row result.
    Value(Datum),
    /// Rows of an ANY/ALL sub-plan (first column(s)), for NULL-aware three-valued evaluation.
    Rows(Rc<Vec<Row>>),
    /// The encoded sub-plan rows of a hashed ANY sub-plan (PG `hashtable` and `hashnulls`).
    Hashed(Rc<HashedRows>),
}

/// One encoded sub-plan row: `encode_key` bytes per column, `None` for NULL.
pub type EncodedRow = Vec<Option<Vec<u8>>>;

/// Distinct rows of a hashed ANY sub-plan, encoded column by column.
#[derive(Clone, Debug, Default)]
pub struct HashedRows {
    /// Rows without a NULL: the only ones that can make the test TRUE.
    pub full: std::collections::HashSet<EncodedRow>,
    /// Rows holding a NULL: they can only make the test NULL.
    pub partial: std::collections::HashSet<EncodedRow>,
}

/// Runtime form of one `SubPlanDef`.
pub struct SubPlanRt {
    pub id: u32,
    pub kind: SubLinkKind,
    pub n_params: u32,
    pub is_initplan: bool,
    pub volatility: Volatility,
    /// Output column types of the sub-plan root (ANY/ALL comparisons, array element type).
    pub out: Vec<OutCol>,
    /// The operator tree; `None` only while taken out for a probe (module docs).
    pub op: Option<Box<dyn RowSource>>,
    /// Result cache of an uncorrelated sub-plan.
    pub cache: Option<SubPlanCache>,
}

/// State of a CTE at run time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CteState {
    /// Not executed yet (lazily executed on first `CteScan`).
    Pending,
    /// Currently executing (a recursive reference sees only the work table).
    Running,
    /// A recursive CTE between iterations: `rows` holds a prefix of the result.
    Streaming,
    /// `rows` is complete.
    Done,
}

/// Operator trees of a CTE body.
pub enum CteBodyRt {
    Query(Box<dyn RowSource>),
    Recursive { non_recursive: Box<dyn RowSource>, recursive: Box<dyn RowSource>, union_all: bool, collations: Vec<Oid> },
    Modify(Box<dyn RowSource>),
    /// Taken out while executing.
    Taken,
}

/// A domain CHECK constraint bound for evaluation (see `eval_cast::eval_coerce_to_domain`).
#[derive(Clone, Debug)]
pub struct DomainCheckRt {
    pub name: String,
    /// Boolean expression over a ONE-slot row `[value]`: the domain value is `InputRef(0)`.
    pub expr: pgarbor_sql::ir::BoundExpr,
}

/// Bound constraints of one domain type, cached per execution in `Runtime::domains`.
#[derive(Clone, Debug, Default)]
pub struct DomainRt {
    pub not_null: bool,
    pub checks: Vec<DomainCheckRt>,
}

/// Runtime form of one `CteDef`.
pub struct CteRt {
    pub id: u32,
    pub name: String,
    pub columns: Vec<OutCol>,
    pub materialize: bool,
    pub body: CteBodyRt,
    pub state: CteState,
    /// The complete buffered result (shared with every `CteScan` reading it).
    pub rows: Rc<Vec<Row>>,
    /// The working table of a recursive CTE: rows produced by the previous iteration, read by
    /// `WorkTableScan { cte_id }`.
    pub worktable: Rc<RefCell<Vec<Row>>>,
    /// Progress of a recursive CTE that is evaluated one iteration at a time (so that a consumer
    /// such as `LIMIT` can stop an infinite recursion).
    pub stream: RecStream,
    /// [`Runtime::epoch`] as the operators of the body see it.
    pub epoch: u64,
    /// The outer columns the body reads, as its `OuterRef { levels_up: 0, .. }` (`BindCtes` sets them).
    pub params: Option<Rc<Vec<Datum>>>,
    /// The operators of the body are to be started again before the next row is read.
    pub restart: bool,
    /// With statistics: the store PostgreSQL's scans of it share.
    pub(crate) store: Option<SharedStore>,
    /// With statistics: the `Recursive Union` node.
    pub(crate) union: Option<UnionStats>,
    /// The recursive CTEs whose working tables the rows depend on: they are stale at the next iteration.
    pub reads: Vec<usize>,
}

/// What a `Recursive Union` counts for EXPLAIN ANALYZE.
pub(crate) struct UnionStats {
    pub node: usize,
    /// Its working table and the one it fills for the next iteration.
    pub working: SharedStore,
    pub next: SharedStore,
}

/// Iteration state of a recursive CTE (see `node_cte`).
#[derive(Default)]
pub struct RecStream {
    /// The non-recursive term has been run.
    pub started: bool,
    /// Rows produced by the previous iteration (the next work table).
    pub working: Vec<Row>,
    /// Keys of every row emitted so far (`UNION` de-duplication).
    pub seen: std::collections::HashSet<Vec<u8>>,
}

/// Mutable per-execution state that is not part of any single operator.
#[derive(Default)]
pub struct Runtime {
    /// Parameter frames for `OuterRef` (module docs), innermost last.
    pub outer: Vec<Rc<Vec<Datum>>>,
    /// Tells the parameter frames apart: every `with_outer` has a new one, and the one before is back after it. Buffering
    /// operators compare it to decide whether a cached input is still valid.
    pub epoch: u64,
    /// That of the frame around it.
    pub outside_epoch: u64,
    /// The last epoch given out.
    pub epochs: u64,
    /// Resolved function handles (filled lazily by the evaluator), keyed by the role that passed the
    /// EXECUTE check, then the `pg_proc` OID.
    pub funcs: HashMap<(Oid, Oid), FuncHandle>,
    /// The same for support functions of user aggregates, which are checked against the aggregate's owner.
    pub support_funcs: HashMap<Oid, FuncHandle>,
    pub subplans: Vec<SubPlanRt>,
    pub ctes: Vec<CteRt>,
    /// The CTEs whose bodies are running, by index into `ctes`, innermost last.
    pub running_ctes: Vec<usize>,
    /// EXPLAIN ANALYZE actuals by pre-order node index (see [`Instrumented`]).
    pub stats: Option<Rc<RefCell<Vec<NodeActual>>>>,
    /// Stores whose space the nodes report, by node index. Several nodes can share one.
    pub(crate) stores: crate::store_space::NodeStores,
    /// Bound domain constraints by domain OID (filled lazily by `eval_cast`).
    pub domains: HashMap<Oid, Rc<DomainRt>>,
    /// Values of the enclosing simple-form `CASE x WHEN ...` operands (innermost last), read by
    /// `ExprKind::CaseTestValue`.
    pub case_stack: Vec<Datum>,
    /// `(relation, rowid)` of every row the statement's UPDATE / DELETE operators have modified: a
    /// later operator of the same statement skips them (PG `TM_SelfModified`).
    pub modified_rows: std::collections::HashSet<(pgarbor_common::Oid, u64)>,
    /// The relations the statement writes or locks rows of, with the lock it has on them.
    pub(crate) target_locks: Vec<(Oid, LockMode)>,
    /// The tables its foreign key checks have locked.
    pub(crate) checked_tables: Vec<(Oid, LockMode)>,
    /// The partitions the statement has routed rows to or through, which it has locked.
    pub(crate) routed: std::collections::HashSet<Oid>,
    /// Command id and row versions of the statement ([`crate::rowver`]).
    pub(crate) versions: crate::rowver::StatementVersions,
}

/// The handle operators and the evaluator receive: runtime state plus the execution context.
/// Created transiently by [`PlanStream::fetch`] / `execute::*` (it only holds borrows).
pub struct Executor<'r, 'c, 'a> {
    pub rt: &'r mut Runtime,
    pub cx: &'c mut ExecContext<'a>,
}

impl<'r, 'c, 'a> Executor<'r, 'c, 'a> {
    pub fn new(rt: &'r mut Runtime, cx: &'c mut ExecContext<'a>) -> Executor<'r, 'c, 'a> {
        Executor { rt, cx }
    }

    /// The lock the statement has, or wants, on `relation` because it is a target or below one.
    pub(crate) fn target_lock(&self, relation: Oid) -> Option<LockMode> {
        if self.rt.target_locks.is_empty() {
            return None;
        }
        let snapshot = self.cx.se.env.snapshot();
        let mut line = vec![relation];
        let mut next = 0;
        while let Some(&oid) = line.get(next) {
            if let Some((_, mode)) = self.rt.target_locks.iter().find(|(target, _)| *target == oid) {
                return Some(*mode);
            }
            let parents = snapshot.relation(oid).into_iter().flat_map(|r| r.inherits.iter().copied());
            line.extend(parents);
            next += 1;
        }
        None
    }

    /// Run `f` with `params` pushed as the innermost `OuterRef` frame (module docs). The frame is
    /// popped even when `f` fails.
    pub fn with_outer<T>(
        &mut self,
        params: Rc<Vec<Datum>>,
        f: impl FnOnce(&mut Executor<'r, 'c, 'a>) -> Result<T>,
    ) -> Result<T> {
        let epoch = self.new_epoch();
        self.with_frame(params, epoch, f)
    }

    /// [`Executor::with_outer`] for more work with a frame that had this epoch before: what was buffered then is still good.
    pub fn with_frame<T>(
        &mut self,
        params: Rc<Vec<Datum>>,
        epoch: u64,
        f: impl FnOnce(&mut Executor<'r, 'c, 'a>) -> Result<T>,
    ) -> Result<T> {
        self.rt.outer.push(params);
        let outside = std::mem::replace(&mut self.rt.epoch, epoch);
        let further_out = std::mem::replace(&mut self.rt.outside_epoch, outside);
        let r = f(self);
        self.rt.epoch = outside;
        self.rt.outside_epoch = further_out;
        self.rt.outer.pop();
        r
    }

    /// An epoch no frame has had.
    pub fn new_epoch(&mut self) -> u64 {
        self.rt.epochs += 1;
        self.rt.epochs
    }

    /// Value of `OuterRef { levels_up, index }`. Missing frame/slot = XX000.
    pub fn outer_value(&self, levels_up: u32, index: u32) -> Result<Datum> {
        let n = self.rt.outer.len();
        let frame = (levels_up as usize)
            .checked_add(1)
            .and_then(|k| n.checked_sub(k))
            .and_then(|i| self.rt.outer.get(i))
            .ok_or_else(|| PgError::internal("OuterRef with no enclosing parameter frame"))?;
        frame
            .get(index as usize)
            .cloned()
            .ok_or_else(|| PgError::internal(format!("OuterRef index {index} out of range")))
    }

    /// Current epoch (module docs).
    pub fn epoch(&self) -> u64 {
        self.rt.epoch
    }

    /// The epoch of the frame around the innermost one.
    pub fn outside_epoch(&self) -> u64 {
        self.rt.outside_epoch
    }

    /// Poll cancel/timeout.
    pub fn check_interrupts(&self) -> Result<()> {
        self.cx.txn.check_interrupts()
    }

    /// Loop helper: increments `*counter` and polls interrupts every 1024th call.
    pub fn tick(&self, counter: &mut u32) -> Result<()> {
        *counter = counter.wrapping_add(1);
        if *counter % 1024 == 0 {
            self.check_interrupts()?;
        }
        Ok(())
    }

    /// The transaction (mutable).
    pub fn txn(&mut self) -> &mut dyn ExecTxn {
        &mut *self.cx.txn
    }

    /// The session environment (catalog env, GUCs, params, clocks).
    pub fn se(&self) -> &SessionEnv<'a> {
        &self.cx.se
    }
}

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
}

impl RowSource for Instrumented {
    fn stream_rows(&mut self) {
        self.inner.stream_rows();
    }

    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        let t0 = pgarbor_common::time::Instant::now();
        let r = self.inner.next(ex)?;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mut s = self.stats.borrow_mut();
        if let Some(a) = s.get_mut(self.index) {
            if !self.started {
                self.started = true;
                a.loops += 1;
                a.startup_ms += ms;
            }
            a.total_ms += ms;
            if r.is_some() {
                a.rows += 1.0;
            }
            a.removed_by_filter = self.inner.removed_by_filter().map(|n| n as f64);
            a.scan = self.inner.scan_counters();
            if let Some(n) = a.scan.bitmap_rows {
                a.rows = n as f64;
            }
        }
        Ok(r)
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
    /// The plan has a `LockRows` node: a cursor runs it as its rows are fetched.
    pub(crate) locks_rows: bool,
    /// Set for a cursor's query: the positions before the first row, then those of each row.
    pub(crate) positions: Option<Vec<Vec<RowPosition>>>,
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

/// Take the table locks the nodes under `node` take when they start.
fn lock_tables(ex: &mut Executor, node: &pgarbor_plan::plan::PlanNode) -> Result<()> {
    use pgarbor_plan::plan::NodeKind;
    let table = match &node.kind {
        NodeKind::SeqScan(n) => Some(&n.table),
        NodeKind::IndexScan(n) => Some(&n.table),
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
        PlanStream { root, rt, trigger_stats: None, kind, desc, done: false, returned: 0, affected: None, view: None, positions: None, after: Vec::new(), changes: Vec::new(), writes: false, locks_rows: false, ran: false, hold_after: false, after_view: None }
    }

    /// Fetch up to `max_rows` rows (`None` = all). Sets `is_done()` when the operator returned
    /// `None`. A DML plan without RETURNING returns no rows but performs all its writes on the
    /// first call, as does any plan that writes (RETURNING, data-modifying CTEs), whose row events
    /// fire before that call returns. A stream that is never fetched writes nothing.
    /// Safe to call again after completion (returns nothing).
    pub fn fetch(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Row>> {
        self.fetch_with(cx, max_rows, true)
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
        let mut out = self.fetch_from_view(cx, max_rows);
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
            self.view = cx.txn.open_pinned_view()?;
        }
        Ok(())
    }

    /// Get the query of a cursor ready to run later, as it is read: it keeps its snapshot,
    /// the command id its row locks carry and its table locks from now on. Returns the tables a `CURRENT OF` can name.
    pub(crate) fn suspend(&mut self, plan: &pgarbor_plan::plan::Plan, cx: &mut ExecContext) -> Result<Vec<RowPosition>> {
        self.pin_snapshot(cx)?;
        let mut ex = Executor::new(&mut self.rt, cx);
        // Only a query that locks rows marks them, which takes a command id.
        if self.locks_rows {
            ex.output_command()?;
        }
        let subplans = plan.subplans.iter().map(|s| &s.plan);
        for node in std::iter::once(&plan.root).chain(subplans) {
            lock_tables(&mut ex, node)?;
        }
        let mut tables = Vec::new();
        self.root.positions(&mut tables);
        self.positions = Some(vec![tables.clone()]);
        Ok(tables)
    }

    fn fetch_from_view(&mut self, cx: &mut ExecContext, max_rows: Option<usize>) -> Result<Vec<Row>> {
        // Without a view of its own a stream reads through the caller's, if any.
        let Some(view) = self.view.clone() else { return self.fetch_rows(cx, max_rows) };
        let saved = cx.stmt.view.replace(view);
        let out = self.fetch_rows(cx, max_rows);
        cx.stmt.view = saved;
        // A finished stream reads nothing more: stop collecting before-images for it.
        if self.done || self.ran {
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
        let PlanStream { root, rt, positions, .. } = self;
        let mut note = |root: &dyn RowSource, first: bool| {
            if let Some(noted) = positions.as_mut().filter(|n| !first || n.is_empty()) {
                let mut now = Vec::new();
                root.positions(&mut now);
                noted.push(now);
            }
        };
        if !self.ran {
            note(root.as_ref(), true);
        }
        let mut ex = Executor::new(rt, cx);
        loop {
            if let Some(m) = max_rows {
                if out.len() >= m {
                    break;
                }
            }
            match root.next(&mut ex)? {
                Some(r) => {
                    if !self.ran {
                        note(root.as_ref(), false);
                    }
                    out.push(r);
                }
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
