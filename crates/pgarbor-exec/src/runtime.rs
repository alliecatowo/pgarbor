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
use pgarbor_plan::explain_fmt::NodeActual;
use pgarbor_plan::plan::OutCol;
use pgarbor_sql::ir::SubLinkKind;
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::func::FuncHandle;
use pgarbor_types::Datum;

use crate::context::{ExecContext, SessionEnv};
use crate::store_space::SharedStore;
use crate::txn::ExecTxn;
use pgarbor_core::locks::LockMode;

/// One row of values (`PlanNode::width()` slots).
pub type Row = Vec<Datum>;

/// A physical operator (module docs).
// CONTRACT
pub trait RowSource {
    /// Next row, or `None` when exhausted.
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>>;
    /// Optional fast path for ungrouped scalar aggregates over a plain sequential scan: folds
    /// remaining rows directly from storage batches without per-row `Row` materialization or
    /// vtable dispatch. `col == None` skips tuple decoding entirely (`count(*)`). Returns `Ok(None)`
    /// when the operator does not support this fast path (no rows consumed). Returns
    /// `Ok(Some((consumed, finished)))` otherwise; if `finished` is false, the caller finishes
    /// with [`RowSource::next_into`]. If `f` returns `Ok(false)`, the current row is NOT consumed
    /// and scanning stops cleanly with `finished == false`.
    fn fold_plain_scalar(
        &mut self,
        _ex: &mut Executor,
        _col: Option<usize>,
        _f: &mut dyn FnMut(u8, u64) -> Result<bool>,
    ) -> Result<Option<(u64, bool)>> {
        Ok(None)
    }
    /// Pull the next row into `out`, reusing its capacity when supported.
    fn next_into(&mut self, ex: &mut Executor, out: &mut Row) -> Result<bool> {
        match self.next(ex)? {
            Some(row) => {
                *out = row;
                Ok(true)
            }
            None => Ok(false),
        }
    }
    /// Restart for a new pass with parameter vector `params` (module docs).
    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()>;
    /// Called once, before the first row: the rows will also be read backwards, with [`RowSource::prev`]. False when
    /// the operator cannot do that (PG `ExecSupportsBackwardScan`).
    fn read_both_ways(&mut self) -> bool {
        false
    }
    /// Go back to the row before the one returned last, and compute it anew. After the end that is the last row;
    /// before the first there is none, and `next` then returns the first.
    fn prev(&mut self, _ex: &mut Executor) -> Result<Option<Row>> {
        Err(PgError::internal("an operator that only reads forward was asked to go back"))
    }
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
    /// Run a partial aggregation and hand on its states, one set per participant; `None` for other operators.
    fn take_partial(&mut self, _ex: &mut Executor) -> Result<Option<Vec<crate::node_agg::PartialGroups>>> {
        Ok(None)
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
    /// Active in-memory sort tuple buffer statistics `(total_bytes, total_nblocks, free_bytes)`
    /// modeled with PostgreSQL's Bump allocator sizing (for `pg_backend_memory_contexts`).
    fn sort_memory(&self, _out: &mut Vec<(u64, u64, u64)>) {}
}

/// The place of a reader among tuples that are kept: on one of them, counted from 1, before the first (0) or after
/// the last.
#[derive(Clone, Copy, Debug, Default)]
pub struct Walk(usize);

impl Walk {
    pub fn at(place: usize) -> Walk {
        Walk(place)
    }
    pub fn is_at_start(&self) -> bool {
        self.0 == 0
    }
    /// Go to the next of `kept` tuples and return its index. `None` when the reader has seen them all: it then either
    /// adds one and calls this again, or it has come to the [`Walk::end`].
    pub fn next(&mut self, kept: usize) -> Option<usize> {
        if self.0 >= kept {
            return None;
        }
        self.0 += 1;
        Some(self.0 - 1)
    }
    /// There is no tuple after the `kept` ones.
    pub fn end(&mut self, kept: usize) {
        self.0 = kept + 1;
    }
    /// Go to the tuple before and return its index.
    pub fn prev(&mut self) -> Option<usize> {
        self.0 = self.0.saturating_sub(1);
        self.0.checked_sub(1)
    }
}

/// The tuples a scan has read, kept for going back to them.
#[derive(Debug)]
pub(crate) struct Trail<T> {
    kept: Vec<T>,
    walk: Walk,
}

impl<T: Clone> Trail<T> {
    pub fn new() -> Trail<T> {
        Trail { kept: Vec::new(), walk: Walk::default() }
    }
    /// The next tuple, unless the scan has not read it yet.
    pub fn next(&mut self) -> Option<T> {
        self.walk.next(self.kept.len()).map(|i| self.kept[i].clone())
    }
    /// The scan has read `tuple`, and stands on it.
    pub fn add(&mut self, tuple: T) {
        self.kept.push(tuple);
        self.walk = Walk::at(self.kept.len());
    }
    pub fn end(&mut self) {
        self.walk.end(self.kept.len());
    }
    pub fn prev(&mut self) -> Option<T> {
        self.walk.prev().map(|i| self.kept[i].clone())
    }
    /// Before the first tuple, for a scan that would read the same ones again.
    pub fn rewind(&mut self) {
        self.walk = Walk::default();
    }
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
    /// The epochs of the parameter frames that the rows were read with.
    pub frames: Vec<u64>,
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
    /// Compression methods of values of the row being written.
    pub(crate) carried: Vec<crate::carried::Carried>,
    /// Parameter frames for `OuterRef` (module docs), innermost last.
    pub outer: Vec<Rc<Vec<Datum>>>,
    /// The epoch of each frame of `outer`.
    pub(crate) outer_epochs: Vec<u64>,
    /// Tells the parameter frames apart: every `with_outer` has a new one, and the one before is back after it. Buffering
    /// operators compare it to decide whether a cached input is still valid.
    pub epoch: u64,
    /// That of the frame around it.
    pub outside_epoch: u64,
    /// The last epoch given out.
    pub epochs: u64,
    /// The rows that row sub-plans (by plan id) have returned for the input row being evaluated; `None`
    /// outside such an evaluation, where every read runs its sub-plan ([`Executor::per_row`]).
    pub(crate) row_reads: Option<Vec<(usize, Datum)>>,
    /// Resolved function handles (filled lazily by the evaluator), keyed by the role that passed the
    /// EXECUTE check, then the `pg_proc` OID.
    pub funcs: HashMap<(Oid, Oid), FuncHandle>,
    /// The same for support functions of user aggregates, which are checked against the aggregate's owner.
    pub support_funcs: HashMap<Oid, FuncHandle>,
    pub subplans: Vec<SubPlanRt>,
    pub ctes: Vec<CteRt>,
    /// The CTEs whose bodies are running, by index into `ctes`, innermost last.
    pub running_ctes: Vec<usize>,
    /// Where each sub-plan's nodes start in the actuals.
    pub(crate) subplan_actuals: Vec<usize>,
    /// EXPLAIN ANALYZE actuals by pre-order node index (see [`Instrumented`]).
    pub stats: Option<Rc<RefCell<Vec<NodeActual>>>>,
    /// Stores whose space the nodes report, by node index. Several nodes can share one.
    pub(crate) stores: crate::store_space::NodeStores,
    /// Bound domain constraints by domain OID (filled lazily by `eval_cast`).
    pub domains: HashMap<Oid, Rc<DomainRt>>,
    /// Composite type layout first seen at each `json[b]_populate_record` call site (PG `fn_extra`).
    pub(crate) populate_layouts: HashMap<usize, crate::record_check::RowLayout>,
    /// Values of the enclosing simple-form `CASE x WHEN ...` operands (innermost last), read by
    /// `ExprKind::CaseTestValue`.
    pub case_stack: Vec<Datum>,
    /// A domain's CHECK expression raised an error of its own, which no `ON ERROR` handles.
    pub(crate) domain_check_raised: bool,
    /// True while evaluating a `COPY FROM ... WHERE` predicate (isolates lazy system-column `0A000`).
    pub(crate) in_copy_where: bool,
    /// `(relation, rowid)` of every row the statement's UPDATE / DELETE operators have modified: a
    /// later operator of the same statement skips them (PG `TM_SelfModified`).
    pub modified_rows: std::collections::HashMap<(pgarbor_common::Oid, u64), Option<Vec<u8>>>,
    /// The relations the statement writes or locks rows of, with the lock it has on them.
    pub(crate) target_locks: Vec<(Oid, LockMode)>,
    /// The tables its foreign key checks have locked.
    pub(crate) checked_tables: Vec<(Oid, LockMode)>,
    /// The partitions the statement has routed rows to or through, which it has locked.
    pub(crate) routed: std::collections::HashSet<Oid>,
    /// The leaf partitions an upsert has checked for their replica identity.
    pub(crate) upsert_leaves: std::collections::HashSet<Oid>,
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

    /// Evaluate with `f` what reads fields of one row of a sub-select: each row sub-plan runs once, at its
    /// first read (PG `ROWCOMPARE_SUBLINK` and `MULTIEXPR_SUBLINK`).
    pub(crate) fn per_row<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let outer = self.rt.row_reads.replace(Vec::new());
        let result = f(self);
        self.rt.row_reads = outer;
        result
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
        self.rt.outer_epochs.push(epoch);
        let outside = std::mem::replace(&mut self.rt.epoch, epoch);
        let further_out = std::mem::replace(&mut self.rt.outside_epoch, outside);
        let r = f(self);
        self.rt.epoch = outside;
        self.rt.outside_epoch = further_out;
        self.rt.outer.pop();
        self.rt.outer_epochs.pop();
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

    /// Run `f` without counting what it reads as read by a SERIALIZABLE transaction (`Txn::set_untracked_reads`).
    pub(crate) fn untracked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.with_untracked_reads(true, f)
    }

    /// Run `f`, a part of an [`Executor::untracked`] run, counting what it reads.
    pub(crate) fn tracked<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        self.with_untracked_reads(false, f)
    }

    fn with_untracked_reads<T>(&mut self, on: bool, f: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let before = self.cx.txn.set_untracked_reads(on);
        let out = f(self);
        self.cx.txn.set_untracked_reads(before);
        out
    }

    /// Loop helper: increments `*counter` and polls interrupts every 1024th call.
    pub fn tick(&self, counter: &mut u32) -> Result<()> {
        *counter = counter.wrapping_add(1);
        if (*counter).is_multiple_of(1024) {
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

#[path = "runtime_stream.rs"]
mod runtime_stream;

pub use runtime_stream::{Instrumented, PlanStream};
pub(crate) use runtime_stream::lock_plan_tables;
