//! `GatherOp` operator, parallel append/hash-join discovery, and result merging for [`super`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex};

use pgarbor_common::iocounts;
use pgarbor_common::{Oid, PgError, Result};
use pgarbor_plan::explain_fmt::{NodeActual, ScanCounters};
use pgarbor_plan::plan::{AggSplit, GatherNode, NodeKind, Plan, PlanNode};
use pgarbor_sql::ir::{ExprKind, SubLinkKind};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::Datum;

use crate::build::BuildCtx;
use crate::ctas::RowSpool;
use crate::node_agg::PartialGroups;
use crate::node_hashjoin::SharedHashTable;
use crate::rowstore::HeapCursor;
use crate::runtime::{Executor, Row, RowSource, SubPlanCache};
use crate::sortutil::{compare_keys, eval_keys, SortKeyRt};

use super::{
    run_participants, BroadcastInitPlan, Leader, Output, ParallelAppendCursor, SharedScan, Workers, BATCH,
};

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
pub(super) fn collect_parallel_appends(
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
pub(super) fn parallel_hash_joins<'a>(node: &'a PlanNode, found: &mut Vec<&'a PlanNode>) {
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

pub(super) fn add_actual(total: &mut NodeActual, one: &NodeActual, worker: Option<usize>) {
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
