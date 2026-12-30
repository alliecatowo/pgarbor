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
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(not(target_family = "wasm"))]
use pgarbor_common::iocounts;
use pgarbor_common::iocounts::IoCounts;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_core::overlay::ReadView;
use pgarbor_core::txn::Txn;
use pgarbor_plan::explain_fmt::NodeActual;
use pgarbor_plan::plan::{Plan, PlanNode};
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::ctas::RowSpool;
use crate::context::{ExecContext, ExecOptions, GucAccess, NoServices, SessionEnv};
use pgarbor_catalog::session::SettingRow;
use crate::node_agg::PartialGroups;
use crate::node_hashjoin::SharedHashTable;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Runtime, SubPlanCache, SubPlanRt};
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

#[path = "node_gather_op.rs"]
mod node_gather_op;
pub(crate) use node_gather_op::build_gather;
#[cfg(test)]
use node_gather_op::{add_actual, collect_parallel_appends, parallel_hash_joins};

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use pgarbor_plan::explain_fmt::ScanCounters;
    use pgarbor_plan::plan::{AggSplit, NodeKind};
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
