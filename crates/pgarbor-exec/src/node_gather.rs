//! `Gather` and `Gather Merge`: the input runs in several threads at once.
//!
//! Each participant builds its own operators over the same plan, with an execution context of its own that reads
//! the leader's transaction through a shared borrow. The driving scans ([`PlanNode::driving_scans`]) take their
//! rows in batches from a cursor the participants share ([`SharedScan`]), so each row is processed by exactly one
//! of them; everything else in the input runs in every participant.
//!
//! Every batch has a place in the order a serial scan would read it in. Rows (and the first row of each group of a
//! partial aggregation) carry that place, and the leader puts them back in that order, so that the result does not
//! depend on which thread was faster.
//!
//! The leader waits until all participants are done; each keeps up to `work_mem` of its rows in memory and the
//! rest in a temporary file. The first failure or interrupt stops all of them. Without workers to start (`max_parallel_workers`, a
//! transaction that cannot be shared, a platform without threads) the leader runs the input as a serial plan does.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pgarbor_common::iocounts::{self, IoCounts};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::txn::Txn;
use pgarbor_plan::explain_fmt::{NodeActual, ScanCounters};
use pgarbor_plan::plan::{AggSplit, GatherNode, NodeKind, Plan, PlanNode};
use pgarbor_sql::ir::{ExprKind, SubLinkKind};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::ctas::RowSpool;
use crate::context::{ExecContext, ExecOptions, GucAccess, NoServices, SessionEnv};
use pgarbor_catalog::session::SettingRow;
use crate::node_agg::PartialGroups;
use crate::node_hashjoin::SharedHashTable;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Row, RowSource, Runtime, SubPlanCache, SubPlanRt};
use crate::sortutil::{compare_keys, eval_keys, SortKeyRt};
use crate::txn::Reader;

/// Parallel workers that are running in this process.
static ACTIVE_WORKERS: AtomicUsize = AtomicUsize::new(0);

/// Rows a participant takes from a shared scan at a time.
const BATCH: usize = 128;

/// One scan that several participants read.
#[derive(Debug)]
pub(crate) struct SharedScan {
    /// The cursor and the number of batches handed out.
    state: Mutex<(HeapCursor, u64)>,
    /// The next batch of index entries nobody has claimed.
    claims: AtomicU64,
    /// Place of this scan among the driving scans, which a serial plan reads one after the other.
    ordinal: u64,
}

/// A participant's end of a [`SharedScan`].
#[derive(Clone, Debug)]
pub(crate) struct Share {
    scan: Arc<SharedScan>,
    /// The place of the batch the participant works on.
    pub(crate) place: Arc<AtomicU64>,
}

impl Share {
    /// Move the next batch of the scan into `buf`. False at the end of the scan.
    pub(crate) fn take(&self, ex: &Executor, buf: &mut HeapCursor) -> Result<bool> {
        let mut state = self.scan.state.lock().map_err(|_| PgError::internal("a parallel worker failed during a scan"))?;
        let (cursor, batches) = &mut *state;
        let taken = cursor.hand_over(ex, buf, BATCH)?;
        if taken {
            self.place.store(self.scan.ordinal << 48 | *batches, Ordering::Relaxed);
            *batches += 1;
        }
        Ok(taken)
    }
}

/// An index scan all participants walk, dividing its entries among them in batches.
#[derive(Debug)]
pub(crate) struct Claim {
    share: Share,
    claimed: Option<u64>,
    seen: u64,
}

impl Claim {
    pub(crate) fn new(share: Share) -> Claim {
        Claim { share, claimed: None, seen: 0 }
    }

    /// Whether the next entry of the walk is this participant's to fetch and test.
    pub(crate) fn mine(&mut self) -> bool {
        let batch = self.seen / BATCH as u64;
        self.seen += 1;
        while self.claimed.is_none_or(|claimed| claimed < batch) {
            self.claimed = Some(self.share.scan.claims.fetch_add(1, Ordering::Relaxed));
        }
        let mine = self.claimed == Some(batch);
        if mine {
            self.share.place.store(self.share.scan.ordinal << 48 | batch, Ordering::Relaxed);
        }
        mine
    }
}

/// Shared cursor for a `Parallel Append` assigning each nonpartial child exclusively to one worker.
#[derive(Debug)]
pub(crate) struct ParallelAppendCursor {
    next: AtomicUsize,
    nonpartial: Vec<usize>,
    partial: Vec<usize>,
}

impl ParallelAppendCursor {
    #[cfg(test)]
    pub(crate) fn new(nonpartial: Vec<usize>, partial: Vec<usize>) -> Self {
        Self { next: AtomicUsize::new(0), nonpartial, partial }
    }

    /// Claim the next exclusive nonpartial child index, or `None` once all have been claimed.
    pub(crate) fn next_nonpartial(&self) -> Option<usize> {
        let slot = self.next.fetch_add(1, Ordering::Relaxed);
        self.nonpartial.get(slot).copied()
    }

    /// Child indices that multiple workers may execute concurrently using shared scans.
    pub(crate) fn partial_children(&self) -> &[usize] {
        &self.partial
    }
}

/// Leader-computed result of an uncorrelated non-volatile `InitPlan` broadcast to workers.
#[derive(Clone, Debug)]
enum BroadcastInitPlan {
    Exists(bool),
    Value(Datum),
}

/// What a participant knows of the parallel plan it runs: the scans, hash tables, and append cursors
/// it shares, by node, and where it is in them.
#[derive(Default)]
pub(crate) struct Participant {
    shares: HashMap<usize, Share>,
    hashes: HashMap<usize, Arc<SharedHashTable>>,
    appends: HashMap<usize, Arc<ParallelAppendCursor>>,
    pub(crate) place: Arc<AtomicU64>,
}

impl Participant {
    pub(crate) fn share(&self, node: &PlanNode) -> Option<Share> {
        self.shares.get(&(std::ptr::from_ref(node) as usize)).cloned()
    }

    pub(crate) fn hash_table(&self, node: &PlanNode) -> Option<Arc<SharedHashTable>> {
        self.hashes.get(&(std::ptr::from_ref(node) as usize)).cloned()
    }

    pub(crate) fn append_cursor(&self, node: &PlanNode) -> Option<Arc<ParallelAppendCursor>> {
        self.appends.get(&(std::ptr::from_ref(node) as usize)).cloned()
    }
}

/// A participant's copy of the leader's settings. Only a function's `SET` clause changes them, for as long as it runs.
struct WorkerGuc<'a> {
    values: RefCell<HashMap<String, String>>,
    saved: RefCell<Vec<HashMap<String, String>>>,
    mutated: RefCell<HashMap<String, String>>,
    saved_mutated: RefCell<Vec<HashMap<String, String>>>,
    setting_rows: &'a [SettingRow],
}

impl GucAccess for WorkerGuc<'_> {
    fn get(&self, name: &str) -> Option<String> {
        self.values.borrow().get(&name.to_ascii_lowercase()).cloned()
    }
    fn set(&self, name: &str, value: &str, _is_local: bool) -> Result<String> {
        let lower = name.to_ascii_lowercase();
        self.values.borrow_mut().insert(lower.clone(), value.to_string());
        self.mutated.borrow_mut().insert(lower, value.to_string());
        Ok(value.to_string())
    }
    fn set_role(&self, name: &str, _role_oid: Oid, _is_superuser: bool, _is_local: bool) -> Result<()> {
        self.values.borrow_mut().insert("role".into(), name.to_string());
        self.mutated.borrow_mut().insert("role".into(), name.to_string());
        Ok(())
    }
    fn push_nest(&self) -> Result<()> {
        self.saved.borrow_mut().push(self.values.borrow().clone());
        self.saved_mutated.borrow_mut().push(self.mutated.borrow().clone());
        Ok(())
    }
    fn pop_nest(&self) -> Result<()> {
        if let Some(values) = self.saved.borrow_mut().pop() {
            *self.values.borrow_mut() = values;
        }
        if let Some(mutated) = self.saved_mutated.borrow_mut().pop() {
            *self.mutated.borrow_mut() = mutated;
        }
        Ok(())
    }
    fn release_nest(&self) -> Result<()> {
        self.saved.borrow_mut().pop();
        self.saved_mutated.borrow_mut().pop();
        Ok(())
    }
    fn check_setting(&self, _name: &str, _value: &str) -> Result<()> {
        Ok(())
    }
    fn check_reset(&self, _name: &str) -> Result<()> {
        Ok(())
    }
    fn check_parameter_name(&self, _name: &str) -> Result<()> {
        Ok(())
    }
    fn settings(&self) -> Result<Vec<SettingRow>> {
        let mutated = self.mutated.borrow();
        Ok(self
            .setting_rows
            .iter()
            .cloned()
            .map(|mut row| {
                if let Some(value) = mutated.get(&row.name.to_ascii_lowercase()) {
                    row.setting = Some(value.clone());
                }
                row
            })
            .collect())
    }
}

/// What all participants of one run are given.
struct Leader<'a> {
    txn: &'a Txn,
    plan: &'a Plan,
    env: &'a pgarbor_catalog::CatalogEnv,
    stored_env: &'a Option<pgarbor_catalog::CatalogEnv>,
    io: &'a pgarbor_types::IoConfig,
    settings: HashMap<String, String>,
    setting_rows: Vec<SettingRow>,
    params: &'a [Datum],
    param_types: &'a [pgarbor_types::TypeId],
    statement_ts: i64,
    txn_ts: i64,
    options: ExecOptions,
    view: Option<ReadView>,
    /// The leader's security context, which holds in its workers too.
    security: (u32, bool),
    scans: Vec<(usize, Arc<SharedScan>)>,
    /// Shared hash tables for parallel `HashJoin` nodes below the `Gather`.
    hashes: Vec<(usize, Arc<SharedHashTable>)>,
    /// Shared cursors for `Parallel Append` nodes with exclusive nonpartial children.
    appends: Vec<(usize, Arc<ParallelAppendCursor>)>,
    /// Leader-computed results of uncorrelated non-volatile `InitPlan`s referenced below `Gather`.
    initplans: Vec<(u32, BroadcastInitPlan)>,
    /// The participants hand on partial aggregation states, not rows.
    partial: bool,
    /// `work_mem`: the rows a participant holds in memory before they go to a temporary file.
    memory: usize,
    /// Set when a participant fails or is interrupted, so the others give up.
    stop: AtomicBool,
}

#[derive(Default)]
struct Output {
    /// Worker index `0..launched`, or `None` for the leader.
    worker: Option<usize>,
    /// The rows, each with its place in the scan order as a last column.
    rows: Option<RowSpool>,
    groups: Vec<PartialGroups>,
    actuals: Vec<NodeActual>,
    subplan_actuals: Vec<usize>,
    notices: Vec<PgError>,
    /// What a worker's thread counted; the leader's own is counted where it ran.
    io: IoCounts,
}

/// RAII guard that signals all parallel participants and shared hash tables to abort
/// unless disarmed after normal completion or successful worker spawn.
struct AbortGuard<'a, 'b> {
    leader: &'a Leader<'b>,
    armed: bool,
}

impl Drop for AbortGuard<'_, '_> {
    fn drop(&mut self) {
        if self.armed {
            self.leader.stop.store(true, Ordering::Release);
            for (_, hash) in &self.leader.hashes {
                hash.abort();
            }
        }
    }
}

/// One participant's run, and whether it gave up because another had failed.
fn participate(leader: &Leader, worker: bool) -> (Result<Output>, bool) {
    let stopped = Cell::new(false);
    let mut guard = AbortGuard { leader, armed: true };
    let output = run_plan(leader, &stopped, worker);
    if output.is_ok() {
        guard.armed = false;
    }
    (output, stopped.get())
}

fn run_plan(leader: &Leader, stopped: &Cell<bool>, worker: bool) -> Result<Output> {
    let mut txn = Reader::new(leader.txn, &leader.stop, stopped, worker);
    let rng = Cell::new(1u128);
    let guc = WorkerGuc {
        values: RefCell::new(leader.settings.clone()),
        saved: RefCell::default(),
        mutated: RefCell::default(),
        saved_mutated: RefCell::default(),
        setting_rows: &leader.setting_rows,
    };
    let services = NoServices;
    let mut se = SessionEnv::new(leader.env.clone(), leader.io.clone(), &guc, &services, &rng, leader.statement_ts, leader.txn_ts);
    se.stored_env = leader.stored_env.clone();
    se.params = leader.params.to_vec();
    se.param_types = leader.param_types.to_vec();
    se.options = leader.options.clone();
    let mut cx = ExecContext::new(&mut txn, se);
    cx.stmt.view = leader.view.clone();
    (cx.stmt.security_definer_depth, cx.stmt.security_restricted) = leader.security;

    let mut participant = Participant::default();
    for (node, scan) in &leader.scans {
        participant.shares.insert(*node, Share { scan: Arc::clone(scan), place: Arc::clone(&participant.place) });
    }
    for (node, hash) in &leader.hashes {
        participant.hashes.insert(*node, Arc::clone(hash));
    }
    for (node, cursor) in &leader.appends {
        participant.appends.insert(*node, Arc::clone(cursor));
    }
    let place = Arc::clone(&participant.place);

    let mut out = Output::default();
    let (mut root, mut rt) = {
        let mut b = BuildCtx::new(leader.plan, &cx);
        b.participant = Some(participant);
        let root = b.child(&leader.plan.root)?;
        let mut rt = Runtime { stats: b.stats.clone(), ..Runtime::default() };
        // A participant computes for itself the sub-plans its expressions call, except those
        // pre-evaluated and broadcast by the leader.
        for def in &leader.plan.subplans {
            rt.subplan_actuals.push(b.counter);
            b.keeps_rows = def.is_initplan && def.n_params == 0 && matches!(def.plan.kind, pgarbor_plan::plan::NodeKind::Materialize(_));
            let op = b.repeated(!def.is_initplan, |b| b.child(&def.plan))?;
            let cache = leader.initplans.iter().find(|(id, _)| *id == def.id).map(|(_, cached)| match cached {
                BroadcastInitPlan::Exists(v) => SubPlanCache::Exists(*v),
                BroadcastInitPlan::Value(d) => SubPlanCache::Value(d.clone()),
            });
            rt.subplans.push(SubPlanRt {
                id: def.id,
                kind: def.kind,
                n_params: def.n_params,
                is_initplan: def.is_initplan,
                volatility: def.volatility,
                out: def.plan.out.clone(),
                op: Some(op),
                cache,
            });
        }
        (root, rt)
    };
    let mut ex = Executor { rt: &mut rt, cx: &mut cx };
    if leader.partial {
        out.groups = root.take_partial(&mut ex)?.ok_or_else(|| PgError::internal("no partial aggregation to gather"))?;
    } else {
        let mut rows = RowSpool::new(leader.memory);
        while let Some(mut row) = root.next(&mut ex)? {
            row.push(Datum::Int8(place.load(Ordering::Relaxed) as i64));
            rows.push(&row)?;
        }
        rows.rewind()?;
        out.rows = Some(rows);
    }
    drop(root);
    if let Some(stats) = &rt.stats {
        out.actuals = stats.borrow().clone();
        out.subplan_actuals = std::mem::take(&mut rt.subplan_actuals);
    }
    out.notices = cx.se.notices.borrow_mut().drain(..).collect();
    Ok(out)
}

/// Workers taken from the process-wide limit, given back on drop.
struct Workers(usize);

impl Workers {
    fn reserve(wanted: usize, limit: usize) -> Workers {
        let mut granted = 0;
        let _ = ACTIVE_WORKERS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |active| {
            granted = wanted.min(limit.saturating_sub(active));
            Some(active + granted)
        });
        Workers(granted)
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        ACTIVE_WORKERS.fetch_sub(self.0, Ordering::SeqCst);
    }
}

/// Run `launched` workers, and the leader's own share if `lead`; their outputs.
#[cfg(not(target_family = "wasm"))]
fn run_participants(leader: &Leader, launched: usize, lead: bool) -> Result<Vec<Output>> {
    std::thread::scope(|scope| {
        let mut spawn_guard = AbortGuard { leader, armed: true };
        let mut threads = Vec::with_capacity(launched);
        for i in 0..launched {
            let thread = std::thread::Builder::new()
                .name(format!("parallel worker {i}"))
                .stack_size(pgarbor_common::stack::STACK_SIZE)
                .spawn_scoped(scope, move || {
                    let before = iocounts::current();
                    let (mut output, stopped) = participate(leader, true);
                    if let Ok(output) = &mut output {
                        output.io = iocounts::current().minus(before);
                        output.worker = Some(i);
                    }
                    (output, stopped)
                })
                .map_err(|e| PgError::internal(format!("could not start a parallel worker: {e}")))?;
            threads.push(thread);
        }
        // All workers spawned; individual failures or panics are handled by `participate`.
        spawn_guard.armed = false;
        let mut outputs = Vec::with_capacity(launched + 1);
        if lead {
            outputs.push(participate(leader, false));
        }
        for thread in threads {
            outputs.push(thread.join().unwrap_or_else(|_| (Err(PgError::internal("a parallel worker failed")), false)));
        }
        gathered(outputs)
    })
}

/// Every participant's output, or the error of the first one that failed on its own.
fn gathered(mut outputs: Vec<(Result<Output>, bool)>) -> Result<Vec<Output>> {
    outputs.sort_by_key(|(output, stopped)| output.is_ok() || *stopped);
    outputs.into_iter().map(|(output, _)| output).collect()
}

#[cfg(target_family = "wasm")]
fn run_participants(leader: &Leader, _launched: usize, _lead: bool) -> Result<Vec<Output>> {
    gathered(vec![participate(leader, false)])
}

struct GatherOp {
    /// The statement's plan with the input of this node as its root: what the participants build from.
    plan: Arc<Plan>,
    workers: u32,
    single_copy: bool,
    hidden: bool,
    append_aware: bool,
    serial: Vec<usize>,
    merge: Vec<SortKeyRt>,
    /// The leader's own operators for the input, which run it when no worker starts.
    serial_op: Box<dyn RowSource>,
    /// Index of the input's first node in the actuals.
    first_actual: usize,
    stats: Option<std::rc::Rc<std::cell::RefCell<Vec<NodeActual>>>>,
    /// The participants' rows still to be returned; `None` before the run.
    rows: Option<Vec<Source>>,
    /// The input runs in the leader, as a serial plan.
    alone: bool,
    launched: Option<u64>,
}

pub(crate) fn build_gather(node: &PlanNode, n: &GatherNode, b: &mut BuildCtx) -> Result<Box<dyn RowSource>> {
    let plan = Arc::new(Plan { root: n.input.clone(), ctes: Vec::new(), ..b.plan.clone() });
    let first_actual = b.counter;
    let serial_op = b.child(&n.input)?;
    let _ = node;
    Ok(Box::new(GatherOp {
        plan,
        workers: n.workers,
        single_copy: n.single_copy,
        hidden: n.hidden,
        append_aware: n.append_aware,
        serial: n.serial.clone(),
        merge: n.merge.iter().map(SortKeyRt::from_spec).collect(),
        serial_op,
        first_actual,
        stats: b.stats.clone(),
        rows: None,
        alone: false,
        launched: None,
    }))
}

fn contains_nonpartial_op(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Aggregate(a) if a.split != AggSplit::Partial => true,
        NodeKind::Distinct(_)
        | NodeKind::Limit(_)
        | NodeKind::WindowAgg(_)
        | NodeKind::SetOp(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::FunctionScan(_) => true,
        _ => node.children().into_iter().any(contains_nonpartial_op),
    }
}

fn is_nonpartial_append_child(child: &PlanNode, serial_ptrs: &HashSet<usize>) -> bool {
    if contains_nonpartial_op(child) {
        return true;
    }
    let mut scans = Vec::new();
    child.driving_scans(&mut scans);
    !scans.is_empty() && scans.iter().all(|s| serial_ptrs.contains(&(std::ptr::from_ref(*s) as usize)))
}

/// Find `Parallel Append` nodes whose children include exclusive nonpartial subplans, recording
/// their cursors and all scans inside those nonpartial subplans so no `SharedScan` is created there.
fn collect_parallel_appends(
    node: &PlanNode,
    serial_ptrs: &HashSet<usize>,
    appends: &mut Vec<(usize, Arc<ParallelAppendCursor>)>,
    excluded_scans: &mut HashSet<usize>,
) {
    match &node.kind {
        NodeKind::Append(n) if n.prune.is_none() && n.merge.is_empty() => {
            let mut nonpartial = Vec::new();
            let mut partial = Vec::new();
            for (i, child) in n.children.iter().enumerate() {
                if is_nonpartial_append_child(child, serial_ptrs) {
                    let mut child_scans = Vec::new();
                    child.driving_scans(&mut child_scans);
                    for s in child_scans {
                        excluded_scans.insert(std::ptr::from_ref(s) as usize);
                    }
                    nonpartial.push(i);
                } else {
                    partial.push(i);
                }
            }
            if !nonpartial.is_empty() {
                appends.push((
                    std::ptr::from_ref(node) as usize,
                    Arc::new(ParallelAppendCursor { next: AtomicUsize::new(0), nonpartial, partial }),
                ));
            }
        }
        NodeKind::HashJoin(n) => collect_parallel_appends(&n.outer, serial_ptrs, appends, excluded_scans),
        NodeKind::NestedLoop(n) => collect_parallel_appends(&n.outer, serial_ptrs, appends, excluded_scans),
        NodeKind::MergeJoin(n) => collect_parallel_appends(&n.left, serial_ptrs, appends, excluded_scans),
        NodeKind::Project(n) => collect_parallel_appends(&n.input, serial_ptrs, appends, excluded_scans),
        NodeKind::Filter(n) => collect_parallel_appends(&n.input, serial_ptrs, appends, excluded_scans),
        NodeKind::Sort(n) => collect_parallel_appends(&n.input, serial_ptrs, appends, excluded_scans),
        NodeKind::Aggregate(n) => collect_parallel_appends(&n.input, serial_ptrs, appends, excluded_scans),
        _ => {}
    }
}

fn node_contains_limit(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Limit(_)) || node.children().into_iter().any(node_contains_limit)
}

fn node_contains_gather(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::Gather(_)) || node.children().into_iter().any(node_contains_gather)
}

/// Walk expressions in `kind` (for read-only nodes that may run under `Gather`) to collect
/// referenced `SubPlan` IDs.
fn collect_exprs_subplans(kind: &NodeKind, out: &mut Vec<u32>) {
    fn visit(e: &pgarbor_sql::ir::BoundExpr, out: &mut Vec<u32>) {
        e.walk(&mut |x| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                out.push(sp.plan_id);
            }
            true
        });
    }
    fn visit_opt(e: &Option<pgarbor_sql::ir::BoundExpr>, out: &mut Vec<u32>) {
        if let Some(e) = e {
            visit(e, out);
        }
    }
    match kind {
        NodeKind::Gather(n) => n.merge.iter().for_each(|k| visit(&k.expr, out)),
        NodeKind::Result(n) => {
            n.exprs.iter().for_each(|e| visit(e, out));
            visit_opt(&n.one_time_filter, out);
        }
        NodeKind::SeqScan(n) => {
            n.sample.iter().flat_map(|s| s.exprs()).for_each(|e| visit(e, out));
            n.tid.iter().flat_map(|t| t.values().chain(&t.conds)).for_each(|e| visit(e, out));
            visit_opt(&n.filter, out);
        }
        NodeKind::IndexScan(n) => {
            for k in &n.bounds.eq {
                if let pgarbor_plan::plan::KeyEq::Value(e) | pgarbor_plan::plan::KeyEq::AnyOf(e) = k {
                    visit(e, out);
                }
            }
            if let Some(r) = &n.bounds.lower {
                visit(&r.value, out);
            }
            if let Some(r) = &n.bounds.upper {
                visit(&r.value, out);
            }
            n.method.iter().flat_map(|m| m.values().chain(&m.order_by)).for_each(|e| visit(e, out));
            n.index_cond.iter().for_each(|e| visit(e, out));
            visit_opt(&n.filter, out);
        }
        NodeKind::BitmapHeapScan(n) => {
            n.recheck.iter().for_each(|e| visit(e, out));
            visit_opt(&n.filter, out);
        }
        NodeKind::BitmapIndexScan(n) => {
            n.probes.iter().filter_map(|p| p.test.value()).for_each(|e| visit(e, out));
            n.bounds.iter().flat_map(|b| b.values()).for_each(|e| visit(e, out));
            n.index_cond.iter().for_each(|e| visit(e, out));
        }
        NodeKind::ForeignScan(n) => visit_opt(&n.filter, out),
        NodeKind::VirtualScan(n) => {
            n.sample.iter().flat_map(|s| s.exprs()).for_each(|e| visit(e, out));
            n.eq_filters.iter().for_each(|(_, e)| visit(e, out));
            visit_opt(&n.filter, out);
        }
        NodeKind::ValuesScan(n) => {
            n.rows.iter().flat_map(|r| r.iter()).for_each(|e| visit(e, out));
            visit_opt(&n.filter, out);
        }
        NodeKind::FunctionScan(n) => {
            n.funcs.iter().for_each(|item| visit(&item.expr, out));
            visit_opt(&n.filter, out);
        }
        NodeKind::CteScan(n) => visit_opt(&n.filter, out),
        NodeKind::WorkTableScan(n) => visit_opt(&n.filter, out),
        NodeKind::TransitionScan(n) => visit_opt(&n.filter, out),
        NodeKind::Filter(n) => visit(&n.predicate, out),
        NodeKind::Project(n) => n.exprs.iter().for_each(|e| visit(e, out)),
        NodeKind::ProjectSet(n) => n.exprs.iter().for_each(|e| visit(e, out)),
        NodeKind::BindCtes(n) => n.binds.iter().flat_map(|b| &b.params).for_each(|e| visit(e, out)),
        NodeKind::NestedLoop(n) => {
            visit_opt(&n.qual, out);
            n.inner_params.iter().for_each(|e| visit(e, out));
        }
        NodeKind::HashJoin(n) => {
            n.outer_keys.iter().for_each(|e| visit(e, out));
            n.inner_keys.iter().for_each(|e| visit(e, out));
            visit_opt(&n.qual, out);
        }
        NodeKind::MergeJoin(n) => {
            n.left_keys.iter().for_each(|k| visit(&k.expr, out));
            n.right_keys.iter().for_each(|k| visit(&k.expr, out));
            visit_opt(&n.qual, out);
        }
        NodeKind::Aggregate(n) => {
            n.group_keys.iter().for_each(|e| visit(e, out));
            for a in &n.aggs {
                a.args.iter().for_each(|e| visit(e, out));
                a.direct_args.iter().for_each(|e| visit(e, out));
                visit_opt(&a.filter, out);
                a.order_by.iter().for_each(|k| visit(&k.expr, out));
            }
            visit_opt(&n.having, out);
        }
        NodeKind::WindowAgg(n) => {
            n.partition_by.iter().for_each(|e| visit(e, out));
            n.order_by.iter().for_each(|k| visit(&k.expr, out));
            for b in [&n.frame.start, &n.frame.end] {
                if let pgarbor_sql::ir::FrameBound::Preceding(e) | pgarbor_sql::ir::FrameBound::Following(e) = b {
                    visit(e, out);
                }
            }
            for w in &n.funcs {
                w.args.iter().for_each(|e| visit(e, out));
                visit_opt(&w.filter, out);
            }
            visit_opt(&n.run_condition, out);
            visit_opt(&n.filter, out);
        }
        NodeKind::Sort(n) => n.keys.iter().for_each(|k| visit(&k.expr, out)),
        NodeKind::Limit(n) => {
            visit_opt(&n.count, out);
            visit_opt(&n.offset, out);
            n.ties_keys.iter().for_each(|k| visit(&k.expr, out));
        }
        NodeKind::Memoize(n) => n.keys.iter().for_each(|e| visit(e, out)),
        NodeKind::Append(n) => {
            n.merge.iter().for_each(|k| visit(&k.expr, out));
            if let Some(prune) = &n.prune {
                let mut exprs = Vec::new();
                prune.exprs(&mut exprs);
                exprs.into_iter().for_each(|e| visit(e, out));
            }
        }
        NodeKind::BitmapAnd(_)
        | NodeKind::BitmapOr(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_)
        | NodeKind::ModifyTable(_) => {}
    }
}

/// Collect IDs of subplans transitively referenced by expressions inside `node`.
fn collect_referenced_subplans(plan: &Plan, root: &PlanNode) -> HashSet<u32> {
    let mut found = HashSet::new();
    let mut stack = vec![root];
    let mut ids = Vec::new();
    while let Some(node) = stack.pop() {
        ids.clear();
        collect_exprs_subplans(&node.kind, &mut ids);
        for &id in &ids {
            if found.insert(id)
                && let Some(def) = plan.subplans.iter().find(|d| d.id == id) {
                    stack.push(&def.plan);
                }
        }
        stack.extend(node.children());
    }
    found
}

/// Parallel `HashJoin` nodes whose participants cooperatively fill one shared hash table.
fn parallel_hash_joins<'a>(node: &'a PlanNode, found: &mut Vec<&'a PlanNode>) {
    match &node.kind {
        NodeKind::HashJoin(n) => {
            parallel_hash_joins(&n.outer, found);
            if n.parallel {
                found.push(node);
                parallel_hash_joins(&n.inner, found);
            }
        }
        NodeKind::NestedLoop(n) => parallel_hash_joins(&n.outer, found),
        NodeKind::MergeJoin(n) => parallel_hash_joins(&n.left, found),
        NodeKind::Append(_)
        | NodeKind::Project(_)
        | NodeKind::Filter(_)
        | NodeKind::Sort(_)
        | NodeKind::Aggregate(_)
        | NodeKind::Distinct(_)
        | NodeKind::Limit(_) => {
            node.children().into_iter().for_each(|c| parallel_hash_joins(c, found));
        }
        _ => {}
    }
}

/// The relations the input reads.
fn relations(node: &PlanNode, found: &mut Vec<(Oid, String)>) {
    match &node.kind {
        NodeKind::SeqScan(s) => found.push((s.table.oid, s.table.name.clone())),
        NodeKind::IndexScan(s) => found.push((s.table.oid, s.table.name.clone())),
        NodeKind::BitmapHeapScan(s) => found.push((s.table.oid, s.table.name.clone())),
        _ => {}
    }
    node.children().into_iter().for_each(|c| relations(c, found));
}

fn setting(ex: &Executor, name: &str) -> Option<String> {
    ex.cx.se.guc.get(name)
}

impl GatherOp {
    /// Run the input in participants; `None` when no worker could be started, so that the leader runs it alone.
    fn run(&mut self, ex: &mut Executor, partial: bool) -> Result<Option<Vec<Output>>> {
        let limit = ["max_parallel_workers", "max_worker_processes"]
            .iter()
            .filter_map(|name| setting(ex, name)?.parse::<usize>().ok())
            .min()
            .unwrap_or(0);
        // PG runs no cursor in parallel.
        let shareable = cfg!(not(target_family = "wasm")) && !ex.cx.stmt.for_cursor && ex.cx.txn.parallel_reader().is_some();
        let planned = if shareable { self.workers as usize } else { 0 };
        let workers = Workers::reserve(planned, limit);
        if planned > 0 {
            iocounts::note(|c| {
                c.parallel_workers_to_launch += planned as u64;
                c.parallel_workers_launched += workers.0 as u64;
            });
        }
        self.launched = Some(workers.0 as u64);
        if workers.0 == 0 {
            return Ok(None);
        }
        let lead = !self.single_copy && setting(ex, "parallel_leader_participation").is_none_or(|v| v == "on");
        // The workers read under the leader's locks.
        let mut read = Vec::new();
        relations(&self.plan.root, &mut read);
        for (oid, name) in read {
            crate::node_scan::lock_scan_relation(ex, oid, &name)?;
        }
        let mut setting_rows = ex.cx.se.guc.settings()?;
        let mut names: Vec<String> = setting_rows.iter().map(|row| row.name.clone()).collect();
        names.extend(ex.cx.se.guc.session_overrides().into_iter().map(|(name, _)| name));
        // `pg_settings` does not list these.
        names.extend(["role", "session_authorization", "is_superuser"].map(String::from));
        let mut settings: HashMap<String, String> = names
            .into_iter()
            .filter_map(|name| Some((name.to_ascii_lowercase(), ex.cx.se.guc.get(&name)?)))
            .collect();
        // A query a participant runs for a function is not parallel again.
        settings.insert("max_parallel_workers_per_gather".into(), "0".into());
        settings.insert("debug_parallel_query".into(), "off".into());
        for row in &mut setting_rows {
            match row.name.to_ascii_lowercase().as_str() {
                "max_parallel_workers_per_gather" => row.setting = Some("0".into()),
                "debug_parallel_query" => row.setting = Some("off".into()),
                _ => {}
            }
        }
        let mut scans = Vec::new();
        let mut hashes = Vec::new();
        let mut appends = Vec::new();
        if !self.single_copy {
            let mut driving = Vec::new();
            self.plan.root.driving_scans(&mut driving);
            let serial_ptrs: HashSet<usize> = self
                .serial
                .iter()
                .filter_map(|&idx| driving.get(idx).map(|n| std::ptr::from_ref(*n) as usize))
                .collect();
            let mut excluded_scans = HashSet::new();
            if self.append_aware {
                collect_parallel_appends(&self.plan.root, &serial_ptrs, &mut appends, &mut excluded_scans);
            }
            for (ordinal, node) in driving.into_iter().enumerate() {
                if excluded_scans.contains(&(std::ptr::from_ref(node) as usize)) {
                    continue;
                }
                let table = match &node.kind {
                    NodeKind::SeqScan(s) => s.table.oid,
                    NodeKind::IndexScan(s) => s.table.oid,
                    NodeKind::BitmapHeapScan(s) => s.table.oid,
                    _ => continue,
                };
                let scan = SharedScan { state: Mutex::new((HeapCursor::for_query(table), 0)), claims: AtomicU64::new(0), ordinal: ordinal as u64 };
                scans.push((std::ptr::from_ref(node) as usize, Arc::new(scan)));
            }
            let participants = workers.0 + usize::from(lead);
            let mut parallel_hashes = Vec::new();
            parallel_hash_joins(&self.plan.root, &mut parallel_hashes);
            for node in parallel_hashes {
                hashes.push((std::ptr::from_ref(node) as usize, Arc::new(SharedHashTable::new(participants))));
            }
        }
        // Pre-evaluate deterministic, uncorrelated InitPlans containing Limit or Gather on the
        // leader and broadcast their cached result to all participants so every worker sees the
        // exact same value.
        let mut initplans = Vec::new();
        if !self.single_copy && !self.plan.subplans.is_empty() {
            let referenced = collect_referenced_subplans(&self.plan, &self.plan.root);
            let to_eval: Vec<(u32, SubLinkKind)> = self
                .plan
                .subplans
                .iter()
                .filter(|def| {
                    referenced.contains(&def.id)
                        && def.is_initplan
                        && def.n_params == 0
                        && def.volatility != Volatility::Volatile
                        && matches!(def.kind, SubLinkKind::Exists | SubLinkKind::Scalar | SubLinkKind::Row | SubLinkKind::Array)
                        && (node_contains_limit(&def.plan) || node_contains_gather(&def.plan))
                })
                .map(|def| (def.id, def.kind))
                .collect();
            for (id, kind) in to_eval {
                let sp = pgarbor_sql::ir::SubPlanRef {
                    plan_id: id,
                    kind,
                    test: None,
                    ops: Vec::new(),
                    eq_ops: Vec::new(),
                    args: Vec::new(),
                    use_hash: false,
                    unknown_eq_false: false,
                };
                let _ = crate::subplan::eval_subplan(ex, &sp, &[])?;
                if let Some(cache) = ex.rt.subplans.iter().find(|s| s.id == id).and_then(|s| s.cache.as_ref()) {
                    match cache {
                        SubPlanCache::Exists(b) => initplans.push((id, BroadcastInitPlan::Exists(*b))),
                        SubPlanCache::Value(d) => initplans.push((id, BroadcastInitPlan::Value(d.clone()))),
                        SubPlanCache::Rows(_) | SubPlanCache::Hashed(_) => {}
                    }
                }
            }
        }
        let se = &ex.cx.se;
        let leader = Leader {
            txn: ex.cx.txn.parallel_reader().ok_or_else(|| PgError::internal("the transaction cannot be shared"))?,
            plan: &self.plan,
            env: &se.env,
            stored_env: &se.stored_env,
            io: &se.io,
            settings,
            setting_rows,
            params: &se.params,
            param_types: &se.param_types,
            statement_ts: se.statement_ts,
            txn_ts: se.txn_ts,
            options: se.options.clone(),
            view: ex.cx.stmt.view.clone(),
            security: (ex.cx.stmt.security_definer_depth, ex.cx.stmt.security_restricted),
            scans,
            hashes,
            appends,
            initplans,
            partial,
            memory: crate::memory_model::work_mem(ex.cx),
            stop: AtomicBool::new(false),
        };
        let mut outputs = run_participants(&leader, workers.0, lead).map_err(|error| {
            // PG says which errors came from a worker, except under `debug_parallel_query = regress`.
            if self.single_copy && !self.hidden { error.with_context_line("parallel worker") } else { error }
        })?;
        for output in &mut outputs {
            // The pages a worker asked for belong to this node and those above it, as the leader's do.
            let used = output.io;
            iocounts::note(|counts| *counts = counts.plus(used));
            for notice in output.notices.drain(..) {
                ex.cx.se.notice(notice);
            }
            if let Some(stats) = &self.stats {
                let mut stats = stats.borrow_mut();
                // The input's nodes, then those of each sub-plan.
                let own = output.subplan_actuals.first().copied().unwrap_or(output.actuals.len());
                let mut parts = vec![(self.first_actual, 0, own)];
                for (i, &start) in output.subplan_actuals.iter().enumerate() {
                    let end = output.subplan_actuals.get(i + 1).copied().unwrap_or(output.actuals.len());
                    if let Some(&at) = ex.rt.subplan_actuals.get(i) {
                        parts.push((at, start, end));
                    }
                }
                for (at, start, end) in parts {
                    for (total, one) in stats.iter_mut().skip(at).zip(output.actuals.get(start..end).unwrap_or_default()) {
                        add_actual(total, one, output.worker);
                    }
                }
            }
        }
        Ok(Some(outputs))
    }

    /// The rows of all participants in one, in the order of the serial plan or of the merge keys.
    /// The next row of all participants: the least by the merge keys, or else by place in the scan.
    fn pop(&self, ex: &mut Executor, sources: &mut [Source]) -> Result<Option<Row>> {
        ex.check_interrupts()?;
        let mut first: Option<usize> = None;
        for (i, source) in sources.iter().enumerate() {
            let Some(head) = &source.head else { continue };
            let before = match first.and_then(|f| sources[f].head.as_ref()) {
                Some(best) if self.merge.is_empty() => head.place < best.place,
                Some(best) => compare_keys(ex, &self.merge, &head.keys, &best.keys)? == std::cmp::Ordering::Less,
                None => true,
            };
            if before {
                first = Some(i);
            }
        }
        let Some(source) = first.map(|i| &mut sources[i]) else { return Ok(None) };
        let head = source.head.take();
        source.advance(ex, &self.merge)?;
        Ok(head.map(|head| head.row))
    }
}

/// The rows of one participant still to be returned.
struct Source {
    spool: RowSpool,
    batch: VecDeque<Row>,
    head: Option<Head>,
}

struct Head {
    keys: Vec<Datum>,
    place: i64,
    row: Row,
}

impl Source {
    fn advance(&mut self, ex: &mut Executor, merge: &[SortKeyRt]) -> Result<()> {
        if self.batch.is_empty() {
            self.batch = self.spool.next_batch(BATCH)?.into();
        }
        self.head = match self.batch.pop_front() {
            Some(mut row) => {
                let Some(Datum::Int8(place)) = row.pop() else { return Err(PgError::internal("a gathered row has no place")) };
                Some(Head { keys: eval_keys(ex, merge, &row)?, place, row })
            }
            None => None,
        };
        Ok(())
    }
}

fn add_actual(total: &mut NodeActual, one: &NodeActual, worker: Option<usize>) {
    let add = |a: Option<u64>, b: Option<u64>| match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0) + b.unwrap_or(0)),
    };
    total.rows += one.rows;
    total.loops += one.loops;
    total.startup_ms += one.startup_ms;
    total.total_ms += one.total_ms;
    total.buffers = total.buffers.plus(one.buffers);
    if let Some(removed) = one.removed_by_filter {
        *total.removed_by_filter.get_or_insert(0.0) += removed;
    }
    let (t, o) = (&mut total.scan, &one.scan);
    let mut sort = t.sort;
    let mut worker_sorts = std::mem::take(&mut t.worker_sorts);
    match worker {
        None => {
            if o.sort.is_some() {
                sort = o.sort;
            }
        }
        Some(idx) => {
            if let Some(report) = o.sort
                && report.method != pgarbor_plan::explain_fmt::SortMethod::InProgress {
                    if let Some(entry) = worker_sorts.iter_mut().find(|(w, _)| *w == idx) {
                        entry.1 = report;
                    } else {
                        worker_sorts.push((idx, report));
                    }
                }
        }
    }
    worker_sorts.sort_by_key(|(w, _)| *w);
    *t = ScanCounters {
        index_searches: add(t.index_searches, o.index_searches),
        removed_by_recheck: add(t.removed_by_recheck, o.removed_by_recheck),
        removed_by_join_filter: add(t.removed_by_join_filter, o.removed_by_join_filter),
        sort,
        worker_sorts,
        ..o.clone()
    };
}

impl RowSource for GatherOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.alone {
            return self.serial_op.next(ex);
        }
        if self.rows.is_none() {
            let Some(outputs) = self.run(ex, false)? else {
                self.alone = true;
                return self.serial_op.next(ex);
            };
            let mut sources = Vec::with_capacity(outputs.len());
            for spool in outputs.into_iter().filter_map(|o| o.rows) {
                let mut source = Source { spool, batch: VecDeque::new(), head: None };
                source.advance(ex, &self.merge)?;
                sources.push(source);
            }
            self.rows = Some(sources);
        }
        let Some(mut sources) = self.rows.take() else { return Ok(None) };
        let row = self.pop(ex, &mut sources);
        self.rows = Some(sources);
        row
    }

    fn take_partial(&mut self, ex: &mut Executor) -> Result<Option<Vec<PartialGroups>>> {
        match self.run(ex, true)? {
            Some(outputs) => Ok(Some(outputs.into_iter().flat_map(|o| o.groups).collect())),
            None => self.serial_op.take_partial(ex),
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.rows = None;
        self.alone = false;
        self.serial_op.rescan(ex, params)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { workers_launched: self.launched, ..ScanCounters::default() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_plan::plan::{AggStrategy, AggregateNode, AppendNode, SeqScan, TableRef};

    fn seq_scan_node(oid: Oid, name: &str) -> PlanNode {
        PlanNode::new(
            NodeKind::SeqScan(SeqScan {
                table: TableRef {
                    oid,
                    schema: "public".into(),
                    name: name.into(),
                    alias: name.into(),
                    ncols: 0,
                    col_types: Vec::new(),
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                filter: None,
                with_rowid: false,
                needed: Vec::new(),
                sample: None,
                tid: None,
                system: Vec::new(),
            }),
            Vec::new(),
        )
    }

    #[test]
    fn collect_parallel_appends_excludes_nonpartial_and_serial_scans() {
        let s_whole = seq_scan_node(1, "p1");
        let whole_agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Simple,
                strategy: AggStrategy::Sorted,
                input: s_whole,
                group_keys: Vec::new(),
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: Vec::new(),
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                having: None,
            })),
            Vec::new(),
        );
        let s_serial = seq_scan_node(2, "p2");
        let s_partial = seq_scan_node(3, "p3");
        let partial_agg = PlanNode::new(
            NodeKind::Aggregate(Box::new(AggregateNode {
                split: AggSplit::Partial,
                strategy: AggStrategy::Hashed,
                input: s_partial,
                group_keys: Vec::new(),
                aggs: Vec::new(),
                grouping_sets: None,
                expected_groups: Vec::new(),
                rollups: Vec::new(),
                dependent: Vec::new(),
                key_order: Vec::new(),
                having: None,
            })),
            Vec::new(),
        );
        let append = PlanNode::new(
            NodeKind::Append(AppendNode {
                children: vec![whole_agg, s_serial, partial_agg],
                ..AppendNode::default()
            }),
            Vec::new(),
        );
        let mut driving = Vec::new();
        append.driving_scans(&mut driving);
        assert_eq!(driving.len(), 3);
        let mut serial_ptrs = HashSet::new();
        serial_ptrs.insert(std::ptr::from_ref(driving[1]) as usize);
        let mut appends = Vec::new();
        let mut excluded = HashSet::new();
        collect_parallel_appends(&append, &serial_ptrs, &mut appends, &mut excluded);
        assert_eq!(appends.len(), 1);
        assert_eq!(appends[0].1.nonpartial, vec![0, 1]);
        assert_eq!(appends[0].1.partial, vec![2]);
        assert!(excluded.contains(&(std::ptr::from_ref(driving[0]) as usize)));
        assert!(excluded.contains(&(std::ptr::from_ref(driving[1]) as usize)));
        assert!(!excluded.contains(&(std::ptr::from_ref(driving[2]) as usize)));
    }

    #[test]
    fn add_actual_preserves_leader_and_per_worker_sort_reports() {
        use pgarbor_plan::explain_fmt::{SortMethod, SortReport, Space};

        let report = |method, kilobytes| SortReport { method, space: Space { disk: false, kilobytes } };
        let node = |sort| NodeActual {
            rows: 100.0,
            loops: 1,
            scan: ScanCounters { sort: Some(sort), ..ScanCounters::default() },
            ..NodeActual::default()
        };
        let mut total = NodeActual::default();
        add_actual(&mut total, &node(report(SortMethod::Quicksort, 50)), Some(2));
        add_actual(&mut total, &node(report(SortMethod::Quicksort, 60)), None);
        add_actual(&mut total, &node(report(SortMethod::Quicksort, 45)), Some(0));
        add_actual(&mut total, &node(report(SortMethod::InProgress, 0)), Some(1));
        add_actual(&mut total, &node(report(SortMethod::Quicksort, 55)), Some(1));
        // Second loop updates worker 0 without duplicating or dropping worker 1/2 or leader.
        add_actual(&mut total, &node(report(SortMethod::Quicksort, 48)), Some(0));
        add_actual(&mut total, &node(report(SortMethod::InProgress, 0)), Some(2));

        assert_eq!(total.scan.sort, Some(report(SortMethod::Quicksort, 60)));
        assert_eq!(
            total.scan.worker_sorts,
            vec![
                (0, report(SortMethod::Quicksort, 48)),
                (1, report(SortMethod::Quicksort, 55)),
                (2, report(SortMethod::Quicksort, 50)),
            ]
        );
    }

    #[test]
    fn driving_scans_and_parallel_hash_joins_traverse_distinct() {
        use pgarbor_plan::plan::{DistinctNode, DistinctStrategy, HashJoinNode, JoinType};

        let outer = seq_scan_node(1, "t1");
        let inner = seq_scan_node(2, "t2");
        let hj = PlanNode::new(
            NodeKind::HashJoin(Box::new(HashJoinNode {
                inner_unique: false,
                join_type: JoinType::Inner,
                outer,
                inner,
                outer_keys: Vec::new(),
                inner_keys: Vec::new(),
                eq_ops: Vec::new(),
                qual: None,
                parallel: true,
            })),
            Vec::new(),
        );
        let distinct = PlanNode::new(
            NodeKind::Distinct(Box::new(DistinctNode {
                strategy: DistinctStrategy::Hashed,
                input: hj,
                key_slots: vec![0],
                collations: vec![0],
            })),
            Vec::new(),
        );

        let mut driving = Vec::new();
        distinct.driving_scans(&mut driving);
        assert_eq!(driving.len(), 2);

        let mut hashes = Vec::new();
        parallel_hash_joins(&distinct, &mut hashes);
        assert_eq!(hashes.len(), 1);
    }

    #[test]
    fn worker_guc_settings_applies_overrides_and_reflects_mutations() -> Result<()> {
        let rows = vec![
            SettingRow {
                name: "max_parallel_workers_per_gather".into(),
                setting: Some("0".into()),
                ..SettingRow::default()
            },
            SettingRow {
                name: "debug_parallel_query".into(),
                setting: Some("off".into()),
                ..SettingRow::default()
            },
            SettingRow {
                name: "work_mem".into(),
                setting: Some("4096".into()),
                ..SettingRow::default()
            },
            SettingRow {
                name: "archive_command".into(),
                setting: Some("(disabled)".into()),
                ..SettingRow::default()
            },
        ];
        let mut values = HashMap::new();
        values.insert("max_parallel_workers_per_gather".into(), "0".into());
        values.insert("debug_parallel_query".into(), "off".into());
        values.insert("work_mem".into(), "4MB".into());
        values.insert("archive_command".into(), String::new());
        let guc = WorkerGuc {
            values: RefCell::new(values),
            saved: RefCell::default(),
            mutated: RefCell::default(),
            saved_mutated: RefCell::default(),
            setting_rows: &rows,
        };

        let lookup = |rows: &[SettingRow], name: &str| {
            rows.iter().find(|r| r.name == name).and_then(|r| r.setting.as_deref()).map(str::to_string)
        };
        let initial = guc.settings()?;
        assert_eq!(lookup(&initial, "max_parallel_workers_per_gather").as_deref(), Some("0"));
        assert_eq!(lookup(&initial, "debug_parallel_query").as_deref(), Some("off"));
        assert_eq!(lookup(&initial, "work_mem").as_deref(), Some("4096"));
        assert_eq!(lookup(&initial, "archive_command").as_deref(), Some("(disabled)"));

        guc.push_nest()?;
        guc.set("WORK_MEM", "16MB", true)?;
        let updated = guc.settings()?;
        assert_eq!(lookup(&updated, "work_mem").as_deref(), Some("16MB"));
        assert_eq!(lookup(&updated, "archive_command").as_deref(), Some("(disabled)"));
        assert_eq!(lookup(&updated, "max_parallel_workers_per_gather").as_deref(), Some("0"));
        assert_eq!(lookup(&updated, "debug_parallel_query").as_deref(), Some("off"));

        guc.pop_nest()?;
        let reverted = guc.settings()?;
        assert_eq!(lookup(&reverted, "work_mem").as_deref(), Some("4096"));
        Ok(())
    }
}
