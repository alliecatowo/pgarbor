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
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pgarbor_common::iocounts::{self, IoCounts};
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::txn::Txn;
use pgarbor_plan::explain_fmt::{NodeActual, ScanCounters};
use pgarbor_plan::plan::{GatherNode, NodeKind, Plan, PlanNode};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::ctas::RowSpool;
use crate::context::{ExecContext, ExecOptions, GucAccess, NoServices, SessionEnv};
use pgarbor_catalog::session::SettingRow;
use crate::node_agg::PartialGroups;
use crate::node_hashjoin::SharedHashTable;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Row, RowSource, Runtime, SubPlanRt};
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

/// What a participant knows of the parallel plan it runs: the scans and hash tables it shares, by node, and where it is in them.
#[derive(Default)]
pub(crate) struct Participant {
    shares: HashMap<usize, Share>,
    hashes: HashMap<usize, Arc<SharedHashTable>>,
    pub(crate) place: Arc<AtomicU64>,
}

impl Participant {
    pub(crate) fn share(&self, node: &PlanNode) -> Option<Share> {
        self.shares.get(&(std::ptr::from_ref(node) as usize)).cloned()
    }

    pub(crate) fn hash_table(&self, node: &PlanNode) -> Option<Arc<SharedHashTable>> {
        self.hashes.get(&(std::ptr::from_ref(node) as usize)).cloned()
    }
}

/// A participant's copy of the leader's settings. Only a function's `SET` clause changes them, for as long as it runs.
struct WorkerGuc {
    values: RefCell<HashMap<String, String>>,
    saved: RefCell<Vec<HashMap<String, String>>>,
}

impl GucAccess for WorkerGuc {
    fn get(&self, name: &str) -> Option<String> {
        self.values.borrow().get(&name.to_ascii_lowercase()).cloned()
    }
    fn set(&self, name: &str, value: &str, _is_local: bool) -> Result<String> {
        self.values.borrow_mut().insert(name.to_ascii_lowercase(), value.to_string());
        Ok(value.to_string())
    }
    fn set_role(&self, name: &str, _role_oid: Oid, _is_superuser: bool, _is_local: bool) -> Result<()> {
        self.values.borrow_mut().insert("role".into(), name.to_string());
        Ok(())
    }
    fn push_nest(&self) -> Result<()> {
        self.saved.borrow_mut().push(self.values.borrow().clone());
        Ok(())
    }
    fn pop_nest(&self) -> Result<()> {
        if let Some(values) = self.saved.borrow_mut().pop() {
            *self.values.borrow_mut() = values;
        }
        Ok(())
    }
    fn release_nest(&self) -> Result<()> {
        self.saved.borrow_mut().pop();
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
        Err(PgError::unimplemented("EXE-41", "reading all settings in a parallel worker"))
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
    /// The participants hand on partial aggregation states, not rows.
    partial: bool,
    /// `work_mem`: the rows a participant holds in memory before they go to a temporary file.
    memory: usize,
    /// Set when a participant fails or is interrupted, so the others give up.
    stop: AtomicBool,
}

#[derive(Default)]
struct Output {
    /// The rows, each with its place in the scan order as a last column.
    rows: Option<RowSpool>,
    groups: Vec<PartialGroups>,
    actuals: Vec<NodeActual>,
    subplan_actuals: Vec<usize>,
    notices: Vec<PgError>,
    /// What a worker's thread counted; the leader's own is counted where it ran.
    io: IoCounts,
}

/// One participant's run, and whether it gave up because another had failed.
fn participate(leader: &Leader, worker: bool) -> (Result<Output>, bool) {
    let stopped = Cell::new(false);
    let output = run_plan(leader, &stopped, worker);
    if output.is_err() {
        leader.stop.store(true, Ordering::Relaxed);
        for (_, hash) in &leader.hashes {
            hash.abort();
        }
    }
    (output, stopped.get())
}

fn run_plan(leader: &Leader, stopped: &Cell<bool>, worker: bool) -> Result<Output> {
    let mut txn = Reader::new(leader.txn, &leader.stop, stopped, worker);
    let rng = Cell::new(1u128);
    let guc = WorkerGuc { values: RefCell::new(leader.settings.clone()), saved: RefCell::default() };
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
    let place = Arc::clone(&participant.place);

    let mut out = Output::default();
    let (mut root, mut rt) = {
        let mut b = BuildCtx::new(leader.plan, &cx);
        b.participant = Some(participant);
        let root = b.child(&leader.plan.root)?;
        let mut rt = Runtime { stats: b.stats.clone(), ..Runtime::default() };
        // A participant computes for itself the sub-plans its expressions call.
        for def in &leader.plan.subplans {
            rt.subplan_actuals.push(b.counter);
            b.keeps_rows = def.is_initplan && def.n_params == 0 && matches!(def.plan.kind, pgarbor_plan::plan::NodeKind::Materialize(_));
            let op = b.repeated(!def.is_initplan, |b| b.child(&def.plan))?;
            rt.subplans.push(SubPlanRt {
                id: def.id,
                kind: def.kind,
                n_params: def.n_params,
                is_initplan: def.is_initplan,
                volatility: def.volatility,
                out: def.plan.out.clone(),
                op: Some(op),
                cache: None,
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
        let mut threads = Vec::with_capacity(launched);
        for i in 0..launched {
            let thread = std::thread::Builder::new()
                .name(format!("parallel worker {i}"))
                .stack_size(pgarbor_common::stack::STACK_SIZE)
                .spawn_scoped(scope, || {
                    let before = iocounts::current();
                    let (mut output, stopped) = participate(leader, true);
                    if let Ok(output) = &mut output {
                        output.io = iocounts::current().minus(before);
                    }
                    (output, stopped)
                })
                .map_err(|e| PgError::internal(format!("could not start a parallel worker: {e}")))?;
            threads.push(thread);
        }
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
    merge: Vec<SortKeyRt>,
    /// The leader's own operators for the input, which run it when no worker starts.
    serial: Box<dyn RowSource>,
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
    let serial = b.child(&n.input)?;
    let _ = node;
    Ok(Box::new(GatherOp {
        plan,
        workers: n.workers,
        single_copy: n.single_copy,
        hidden: n.hidden,
        merge: n.merge.iter().map(SortKeyRt::from_spec).collect(),
        serial,
        first_actual,
        stats: b.stats.clone(),
        rows: None,
        alone: false,
        launched: None,
    }))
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
        | NodeKind::Aggregate(_) => {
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
        let mut names: Vec<String> = ex.cx.se.guc.settings()?.into_iter().map(|row| row.name).collect();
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
        let mut scans = Vec::new();
        let mut hashes = Vec::new();
        if !self.single_copy {
            let mut driving = Vec::new();
            self.plan.root.driving_scans(&mut driving);
            for (ordinal, node) in driving.into_iter().enumerate() {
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
        let se = &ex.cx.se;
        let leader = Leader {
            txn: ex.cx.txn.parallel_reader().ok_or_else(|| PgError::internal("the transaction cannot be shared"))?,
            plan: &self.plan,
            env: &se.env,
            stored_env: &se.stored_env,
            io: &se.io,
            settings,
            params: &se.params,
            param_types: &se.param_types,
            statement_ts: se.statement_ts,
            txn_ts: se.txn_ts,
            options: se.options.clone(),
            view: ex.cx.stmt.view.clone(),
            security: (ex.cx.stmt.security_definer_depth, ex.cx.stmt.security_restricted),
            scans,
            hashes,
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
                        add_actual(total, one);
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

fn add_actual(total: &mut NodeActual, one: &NodeActual) {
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
    *t = ScanCounters {
        index_searches: add(t.index_searches, o.index_searches),
        removed_by_recheck: add(t.removed_by_recheck, o.removed_by_recheck),
        removed_by_join_filter: add(t.removed_by_join_filter, o.removed_by_join_filter),
        ..*o
    };
}

impl RowSource for GatherOp {
    fn next(&mut self, ex: &mut Executor) -> Result<Option<Row>> {
        if self.alone {
            return self.serial.next(ex);
        }
        if self.rows.is_none() {
            let Some(outputs) = self.run(ex, false)? else {
                self.alone = true;
                return self.serial.next(ex);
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
            None => self.serial.take_partial(ex),
        }
    }

    fn rescan(&mut self, ex: &mut Executor, params: &[Datum]) -> Result<()> {
        self.rows = None;
        self.alone = false;
        self.serial.rescan(ex, params)
    }

    fn scan_counters(&self) -> ScanCounters {
        ScanCounters { workers_launched: self.launched, ..ScanCounters::default() }
    }
}
