//! Turning a `Plan` into owned operators: [`BuildCtx`], [`build_node`] (the dispatcher) and
//! [`open_plan`]. Fully implemented, frozen (v1).
//!
//! `open_plan(plan, cx)`:
//! 1. creates a `BuildCtx` (instrumentation on iff `cx.se.options.collect_stats`);
//! 2. builds the root operator tree with [`BuildCtx::child`] (pre-order numbering of nodes for EXPLAIN
//!    ANALYZE: parent before children, children in `PlanNode::children()` order; sub-plans are
//!    numbered after the main tree in `id` order, then CTEs in `id` order; `explain_exec` maps the
//!    resulting `PlanStream::actuals()` vector onto the plan in exactly that order);
//! 3. builds a `SubPlanRt` per `Plan::subplans` entry and a `CteRt` per `Plan::ctes` entry;
//! 4. returns the resumable [`PlanStream`]. Nothing has executed yet: a plan that writes runs as a
//!    whole on the first fetch; data-modifying CTEs run when first read, the unread ones last (PG
//!    runs them to completion even when unreferenced).
//! Per-node builders live in the `node_*` modules and have the signature
//! `fn(node: &PlanNode, spec: &<NodeStruct>, b: &mut BuildCtx) -> Result<Box<dyn RowSource>>`:
//! they COPY what they need out of the plan node (module `runtime` docs: operators own their data)
//! and build children with `b.child(&spec.input)`.
use std::cell::RefCell;
use std::rc::Rc;

use pgarbor_common::{Oid, Result};
use pgarbor_core::locks::LockMode;
use pgarbor_core::WaitPolicy;
use pgarbor_plan::explain_fmt::NodeActual;
use pgarbor_plan::plan::{CteBodyPlan, CteDef, ModifyOp, NodeKind, Plan, PlanKind, PlanNode};
use pgarbor_types::TypeId;

use crate::trigger_stats::TriggerStats;
use crate::context::ExecContext;
use crate::runtime::{Executor, Instrumented, PlanStream, RowSource, Runtime, SubPlanRt};
use crate::store_space::{NodeStores, SharedStore, StoreSpace};
use crate::tabledesc::{table_desc, TableDesc};
use crate::{
    modify, node_agg, node_basic, node_bitmap, node_cte, node_func, node_hashjoin, node_join, node_lock, node_memoize, node_mergejoin, node_scan,
    node_setops, node_sort, node_window,
};

/// Builder state (module docs).
pub struct BuildCtx<'p, 'c, 'a> {
    pub plan: &'p Plan,
    pub cx: &'c ExecContext<'a>,
    /// EXPLAIN ANALYZE actuals table shared with `Instrumented` wrappers.
    pub stats: Option<Rc<RefCell<Vec<NodeActual>>>>,
    /// Next pre-order node index.
    pub counter: usize,
    /// The row stores nodes keep, by the index of the node (see [`crate::store_space`]).
    pub(crate) stores: NodeStores,
    cte_stores: Vec<(u32, SharedStore)>,
    /// The relations of the nodes built so far.
    pub(crate) relations: Vec<pgarbor_common::Oid>,
    /// A `LockRows` node was built.
    pub locks_rows: bool,
    /// A recheck runs a side of a semijoin again to find the partner a row had.
    pub(crate) looks_again: bool,
    /// The parent reads the result of the next node more than once (PG `EXEC_FLAG_REWIND`, `EXEC_FLAG_MARK`).
    rewinds: bool,
    /// The node being built may run more than once: it is inside the inner side of a nested loop, a
    /// sub-plan run per row, or a recursive term.
    pub(crate) again: bool,
    /// Set in a participant of a parallel plan: which scans it shares.
    pub(crate) participant: Option<crate::node_gather::Participant>,
    /// Set while the root of an uncorrelated sub-plan is built: a `Materialize` there keeps its rows for
    /// every later read, as nothing it depends on changes (PG rescans it only for changed parameters).
    pub(crate) keeps_rows: bool,
    /// Operators built so far that change a table.
    pub(crate) changes: usize,
}

impl<'p, 'c, 'a> BuildCtx<'p, 'c, 'a> {
    pub fn new(plan: &'p Plan, cx: &'c ExecContext<'a>) -> BuildCtx<'p, 'c, 'a> {
        let stats = if cx.se.options.collect_stats { Some(Rc::new(RefCell::new(Vec::new()))) } else { None };
        BuildCtx { plan, cx, stats, counter: 0, stores: Vec::new(), cte_stores: Vec::new(), relations: Vec::new(), locks_rows: false, looks_again: false, rewinds: false, again: false, participant: None, changes: 0, keeps_rows: false }
    }

    /// Cached table description (`tabledesc::table_desc`).
    pub fn table_desc(&self, oid: pgarbor_common::Oid) -> Result<Rc<TableDesc>> {
        table_desc(self.cx, oid)
    }

    /// [`BuildCtx::child`] for a node whose rows are read again and again.
    pub fn rewound_child(&mut self, node: &PlanNode) -> Result<Box<dyn RowSource>> {
        self.rewinds = true;
        self.child(node)
    }

    /// [`BuildCtx::child`] for a part of the plan that may run more than once if `again`.
    pub(crate) fn repeated<T>(&mut self, again: bool, build: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let outer = self.again;
        self.again |= again;
        let built = build(self);
        self.again = outer;
        built
    }

    pub fn take_rewinds(&mut self) -> bool {
        std::mem::take(&mut self.rewinds)
    }

    /// Index in the actuals of the node being built, before its children are.
    pub(crate) fn node(&self) -> usize {
        self.counter.saturating_sub(1)
    }

    /// Give a node of the plan that has no operator of its own its place in the actuals.
    pub(crate) fn add_node(&mut self) -> usize {
        if let Some(s) = &self.stats {
            s.borrow_mut().push(NodeActual::default());
        }
        self.counter += 1;
        self.node()
    }

    /// A store for rows of these types that the node being built reports, if statistics are collected.
    pub(crate) fn store(&mut self, types: Vec<TypeId>) -> Option<SharedStore> {
        self.stats.as_ref()?;
        let store = Rc::new(RefCell::new(StoreSpace::new(self.cx, types)));
        self.stores.push((self.node(), vec![Rc::clone(&store)]));
        Some(store)
    }

    /// A store that is there before the node runs. The caller registers it.
    pub(crate) fn open_store(&self, types: Vec<TypeId>) -> Option<SharedStore> {
        self.stats.as_ref()?;
        let mut store = StoreSpace::new(self.cx, types);
        store.open();
        Some(Rc::new(RefCell::new(store)))
    }

    /// The store of a CTE, which all its scans share.
    pub(crate) fn cte_store(&mut self, cte: &CteDef) -> Option<SharedStore> {
        self.stats.as_ref()?;
        if let Some((_, store)) = self.cte_stores.iter().find(|(id, _)| *id == cte.id) {
            return Some(Rc::clone(store));
        }
        let store = self.open_store(cte.columns.iter().map(|c| c.ty).collect())?;
        self.cte_stores.push((cte.id, Rc::clone(&store)));
        Some(store)
    }

    /// The number of the next node in plan order, whose measurements it is.
    pub(crate) fn number(&mut self) -> usize {
        let idx = self.counter;
        self.counter += 1;
        if let Some(s) = &self.stats {
            s.borrow_mut().push(NodeActual::default());
        }
        idx
    }

    /// Build the operator for `node`, numbering it and wrapping it in `Instrumented` when
    /// collecting statistics.
    pub fn child(&mut self, node: &PlanNode) -> Result<Box<dyn RowSource>> {
        let idx = self.number();
        if !matches!(node.kind, NodeKind::Project(_) | NodeKind::Filter(_) | NodeKind::Limit(_) | NodeKind::Sort(_)) {
            self.rewinds = false;
        }
        let op = build_node(self, node)?;
        self.rewinds = false;
        Ok(match &self.stats {
            Some(s) => Box::new(Instrumented::new(op, idx, Rc::clone(s))),
            None => op,
        })
    }
}

/// Dispatch on the node kind (module docs).
pub fn build_node(b: &mut BuildCtx, node: &PlanNode) -> Result<Box<dyn RowSource>> {
    pgarbor_common::stack::check()?;
    match &node.kind {
        NodeKind::SeqScan(n) => b.relations.push(n.table.oid),
        NodeKind::ForeignScan(n) => b.relations.push(n.table.oid),
        NodeKind::IndexScan(n) => b.relations.extend([n.table.oid, n.index.oid]),
        NodeKind::BitmapHeapScan(n) => b.relations.push(n.table.oid),
        NodeKind::BitmapIndexScan(n) => b.relations.push(n.index.oid),
        // A sequence read in FROM is open like a table (the other virtual relations are never dropped).
        NodeKind::VirtualScan(n) => b.relations.push(n.table.oid),
        NodeKind::ModifyTable(n) => b.relations.push(n.target.table.oid),
        _ => {}
    }
    match &node.kind {
        NodeKind::Result(n) => node_scan::build_result(node, n, b),
        NodeKind::SeqScan(n) => node_scan::build_seq_scan(node, n, b),
        NodeKind::IndexScan(n) => node_scan::build_index_scan(node, n, b),
        NodeKind::BitmapHeapScan(n) if pgarbor_plan::system_index::is_indexed_catalog(n.table.oid) => node_scan::build_catalog_bitmap_scan(node, n, b),
        NodeKind::BitmapHeapScan(n) => node_bitmap::build_bitmap_heap_scan(node, n, b),
        NodeKind::BitmapIndexScan(n) => node_bitmap::build_bitmap_index_scan(n, b),
        NodeKind::BitmapAnd(inputs) => node_bitmap::build_bitmap_and(inputs, b),
        NodeKind::BitmapOr(inputs) => node_bitmap::build_bitmap_or(inputs, b),
        NodeKind::VirtualScan(n) => node_scan::build_virtual_scan(node, n, b),
        NodeKind::ForeignScan(n) => crate::fdw::build_scan(n, b),
        NodeKind::ValuesScan(n) => node_scan::build_values_scan(node, n, b),
        NodeKind::FunctionScan(n) => node_func::build_function_scan(node, n, b),
        NodeKind::CteScan(n) => node_cte::build_cte_scan(node, n, b),
        NodeKind::WorkTableScan(n) => node_cte::build_worktable_scan(node, n, b),
        NodeKind::BindCtes(n) => node_cte::build_bind_ctes(n, b),
        NodeKind::TransitionScan(n) => node_scan::build_transition_scan(n),
        NodeKind::Filter(n) => node_basic::build_filter(node, n, b),
        NodeKind::Project(n) => node_basic::build_project(node, n, b),
        NodeKind::ProjectSet(n) => node_func::build_project_set(node, n, b),
        NodeKind::NestedLoop(n) => node_join::build_nested_loop(node, n, b),
        NodeKind::HashJoin(n) => node_hashjoin::build_hash_join(node, n, b),
        NodeKind::MergeJoin(n) => node_mergejoin::build_merge_join(node, n, b),
        NodeKind::Aggregate(n) => node_agg::build_aggregate(node, n, b),
        NodeKind::WindowAgg(n) => node_window::build_window_agg(node, n, b),
        NodeKind::Sort(n) if n.presorted > 0 => crate::node_incremental_sort::build_incremental_sort(node, n, b),
        NodeKind::Sort(n) => node_sort::build_sort(node, n, b),
        NodeKind::Limit(n) => node_sort::build_limit(node, n, b),
        NodeKind::Distinct(n) => node_setops::build_distinct(node, n, b),
        NodeKind::SetOp(n) => node_setops::build_setop(node, n, b),
        NodeKind::Append(n) if !n.merge.is_empty() => crate::node_merge_append::build_merge_append(n, b),
        NodeKind::Append(n) => node_basic::build_append(node, n, b),
        NodeKind::Materialize(n) => node_basic::build_materialize(node, n, b),
        NodeKind::Gather(n) => crate::node_gather::build_gather(node, n, b),
        NodeKind::Memoize(n) => node_memoize::build_memoize(node, n, b),
        NodeKind::LockRows(n) => {
            b.locks_rows = true;
            node_lock::build_lock_rows(node, n, b)
        }
        NodeKind::ModifyTable(n) => modify::build_modify_table(node, n, b),
    }
}

/// Whether running `plan` may run other commands before it is done writing: BEFORE triggers of its
/// target, or user functions. The query must not see what those write, and must notice when they write
/// a row it is about to write itself (`rowstore::written_since_query_start`).
fn nested_writes_possible(plan: &Plan, cx: &ExecContext) -> bool {
    let NodeKind::ModifyTable(modify) = &plan.root.kind else { return false };
    let snapshot = cx.se.env.snapshot();
    let volatile = |oid: &pgarbor_common::Oid| {
        snapshot
            .function(*oid)
            .is_some_and(|f| f.volatility == pgarbor_catalog::model::FuncVolatility::Volatile)
    };
    plan.deps.functions.iter().any(volatile)
        || snapshot.inheritance_tree(modify.target.table.oid).into_iter().any(|table| {
            snapshot.triggers_of(table).any(|t| t.timing == pgarbor_catalog::model::TriggerTiming::Before)
        })
}

/// Lock the partitioned tables whose partitions `plan` reads, in the mode in which their partitions are
/// locked when they are scanned. The partitions alone would not hold up a change to the list of them.
fn lock_partitioned(plan: &Plan, cx: &mut ExecContext) -> Result<()> {
    if plan.partitioned.is_empty() {
        return Ok(());
    }
    let snapshot = cx.se.env.snapshot().clone();
    let written = match &plan.root.kind {
        NodeKind::ModifyTable(n) if n.op != ModifyOp::Insert => Some(n.target.table.oid),
        _ => None,
    };
    let mut marked = Vec::new();
    let mut nodes = vec![&plan.root];
    while let Some(node) = nodes.pop() {
        if let NodeKind::LockRows(n) = &node.kind {
            marked.extend(n.targets.iter().map(|t| t.table_oid));
        }
        nodes.extend(node.children());
    }
    for &table in &plan.partitioned {
        let below = |targets: &[Oid]| {
            targets.contains(&table) || snapshot.partition_ancestors(table).iter().any(|t| targets.contains(t))
        };
        let mode = match () {
            () if below(written.as_slice()) => LockMode::RowExclusive,
            () if below(&marked) => LockMode::RowShare,
            () => LockMode::AccessShare,
        };
        if !cx.txn.lock_relation(table, mode, WaitPolicy::Block)? {
            let name = snapshot.relation(table).map(|r| r.name.clone()).unwrap_or_default();
            return Err(crate::error::relation_lock_not_available(&name));
        }
    }
    Ok(())
}

/// Open `plan` for execution (module docs).
pub fn open_plan(plan: &Plan, cx: &mut ExecContext) -> Result<PlanStream> {
    // PG checks the target before the relations in FROM.
    if let NodeKind::ModifyTable(n) = &plan.root.kind {
        modify::require_target(&cx.se, n)?;
    }
    for v in &plan.view_access {
        crate::perm::require_select(&cx.se, v.view, &v.select_cols, v.check_as)?;
    }
    for need in &plan.unscanned {
        crate::perm::require(&cx.se, need)?;
    }
    lock_partitioned(plan, cx)?;
    let pruned = match crate::part_prune::at_start(cx, plan) {
        // A generic plan that is only explained has no values to prune by.
        Err(_) if cx.se.options.explain_only && cx.se.params.is_empty() => std::borrow::Cow::Borrowed(plan),
        pruned => pruned?,
    };
    let plan: &Plan = &pruned;
    let (root, mut rt, relations, locks_rows, looks_again) = {
        let mut b = BuildCtx::new(plan, cx);
        let root = b.child(&plan.root)?;
        let mut rt = Runtime::default();
        for def in &plan.subplans {
            rt.subplan_actuals.push(b.counter);
            b.keeps_rows = def.is_initplan && def.n_params == 0 && matches!(def.plan.kind, NodeKind::Materialize(_));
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
        for def in &plan.ctes {
            rt.ctes.push(node_cte::build_cte_rt(def, &mut b)?);
        }
        rt.stats = b.stats.clone();
        rt.stores = std::mem::take(&mut b.stores);
        (root, rt, b.relations, b.locks_rows, b.looks_again)
    };
    crate::perm::require_plan_functions(&cx.se, plan)?;
    let modify_ctes = plan.ctes.iter().any(|c| matches!(c.body, CteBodyPlan::Modify(_)));
    // A statement that writes reads the data as it was when it started. Plain DML without
    // sub-queries reads its whole input before writing, so it needs no view, unless it may call a
    // STABLE function, which runs its own queries with the statement's view between the writes.
    let dml = matches!(plan.kind, PlanKind::Insert | PlanKind::Update | PlanKind::Delete | PlanKind::Merge);
    // The recheck of a concurrently updated row may run a side of a semijoin again, between the writes.
    let reads_after_writes = modify_ctes
        || (dml && looks_again)
        || (dml
            && (!(plan.subplans.is_empty() && plan.ctes.is_empty())
                || cx.se.env.snapshot().has_non_volatile_functions()))
        || nested_writes_possible(plan, cx)
        || plan.deps.functions.iter().any(|f| crate::large_object::writes(*f));
    // A STABLE or IMMUTABLE trigger function reads the data as it was before the statement. The
    // writes can reach other tables (partitions, referential actions), so any such trigger counts.
    let stable_triggers = matches!(plan.kind, PlanKind::Insert | PlanKind::Update | PlanKind::Delete | PlanKind::Merge) && {
        let snapshot = cx.se.env.snapshot();
        snapshot.all_triggers().any(|t| {
            snapshot.function(t.function).is_some_and(|f| f.volatility != pgarbor_catalog::model::FuncVolatility::Volatile)
        })
    };
    let view = if reads_after_writes || stable_triggers { cx.txn.open_read_view() } else { None };
    let mut stream = PlanStream::from_parts(root, rt, plan.kind, plan.output.clone());
    stream.trigger_stats = stream.rt.stats.is_some().then(|| TriggerStats::new(cx.se.env.snapshot(), plan));
    stream.view = view;
    stream.locks_rows = locks_rows;
    stream.functions = plan.deps.functions.as_slice().into();
    stream.in_use = Some(crate::in_use::InUse::new(cx.se.services.session_key(), relations));
    stream.writes = plan_writes(plan);
    Ok(stream)
}

/// Whether running `plan` changes data: DML, or a data-modifying CTE.
pub(crate) fn plan_writes(plan: &Plan) -> bool {
    matches!(plan.kind, PlanKind::Insert | PlanKind::Update | PlanKind::Delete | PlanKind::Merge)
        || plan.ctes.iter().any(|c| matches!(c.body, CteBodyPlan::Modify(_)))
}
