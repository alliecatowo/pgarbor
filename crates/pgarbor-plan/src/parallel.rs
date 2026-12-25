//! Parallel plans (PG `standard_planner` and the partial paths of `allpaths.c` / `planner.c`), as one pass over the
//! finished plan: the serial plan's shape and join order stay, and `Gather` or `Gather Merge` goes above the part
//! that several threads can run when PostgreSQL's cost parameters make that the cheaper way.
//!
//! A `Gather` mixes up the rows of its participants. Where a step above reads the order of its input, or the statement
//! has an `ORDER BY`, only `Gather Merge` over a sort goes in.
//!
//! What runs in the participants: the driving scan ([`PlanNode::driving_scans`]) hands each row to one of them,
//! the other inputs of joins are read by each. Aggregates are split into a partial and a final step.

use pgarbor_catalog::model::relation::Persistence;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data::proc_costs::builtin_parallel;
use pgarbor_types::catalog_data::Volatility;

use crate::context::PlannerState;
use crate::plan::{AggregateNode,
    AggSplit, AggStrategy, DistinctStrategy, Estimate, GatherNode, JoinType, NodeKind, Plan, PlanKind, PlanNode, Prop, PropValue, SortKeySpec, SubPlanDef,
};
use crate::relstats::RelEstimate;

mod distinct;

/// The settings that rule parallel plans.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct ParallelOptions {
    /// `max_parallel_workers_per_gather`; 0 plans no parallel query.
    pub workers_per_gather: u32,
    pub setup_cost: f64,
    pub tuple_cost: f64,
    /// `min_parallel_table_scan_size`, in pages.
    pub min_table_scan_pages: f64,
    /// `min_parallel_index_scan_size`, in pages.
    pub min_index_scan_pages: f64,
    /// `enable_parallel_hash` and `enable_gathermerge`.
    pub hash: bool,
    pub gathermerge: bool,
    pub leader_participation: bool,
    /// `enable_parallel_append`.
    pub append: bool,
    pub debug: DebugParallel,
}

impl ParallelOptions {
    /// From the session's parameters as `SHOW` gives them.
    pub fn from_settings(get: impl Fn(&str) -> Option<String>) -> ParallelOptions {
        let standard = ParallelOptions::default();
        let number = |name: &str| get(name).and_then(|v| v.parse::<f64>().ok());
        let pages = |name: &str| get(name).and_then(|v| {
            let digits = v.find(|c: char| !c.is_ascii_digit()).unwrap_or(v.len());
            let n = v[..digits].parse::<f64>().ok()?;
            Some(match &v[digits..] {
                "kB" => n / 8.0,
                "MB" => n * 128.0,
                "GB" => n * 131_072.0,
                "TB" => n * 134_217_728.0,
                _ => n,
            })
        });
        let debug = match get("debug_parallel_query").map(|v| v.to_ascii_lowercase()).as_deref() {
            Some("on" | "true" | "yes" | "1") => DebugParallel::On,
            Some("regress") => DebugParallel::Regress,
            _ => DebugParallel::Off,
        };
        ParallelOptions {
            workers_per_gather: number("max_parallel_workers_per_gather").map_or(2, |n| n as u32),
            setup_cost: number("parallel_setup_cost").unwrap_or(standard.setup_cost),
            tuple_cost: number("parallel_tuple_cost").unwrap_or(standard.tuple_cost),
            min_table_scan_pages: pages("min_parallel_table_scan_size").unwrap_or(standard.min_table_scan_pages),
            min_index_scan_pages: pages("min_parallel_index_scan_size").unwrap_or(standard.min_index_scan_pages),
            hash: get("enable_parallel_hash").is_none_or(|v| v == "on"),
            gathermerge: get("enable_gathermerge").is_none_or(|v| v == "on"),
            leader_participation: get("parallel_leader_participation").is_none_or(|v| v == "on"),
            append: get("enable_parallel_append").is_none_or(|v| v == "on"),
            debug,
        }
    }
}

/// `debug_parallel_query`.
// CONTRACT
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DebugParallel {
    #[default]
    Off,
    On,
    Regress,
}

impl Default for ParallelOptions {
    /// No parallel plans: who plans without the session's settings runs serially.
    fn default() -> Self {
        ParallelOptions {
            workers_per_gather: 0,
            setup_cost: 1000.0,
            tuple_cost: 0.1,
            min_table_scan_pages: 1024.0,
            min_index_scan_pages: 64.0,
            hash: true,
            gathermerge: true,
            leader_participation: true,
            append: true,
            debug: DebugParallel::Off,
        }
    }
}

/// Add the `Gather` nodes to a finished plan.
pub(crate) fn parallelize(st: &PlannerState<'_>, plan: &mut Plan) -> Result<()> {
    let options = &st.ctx.options;
    let p = &options.parallel;
    if p.workers_per_gather == 0
        || !matches!(plan.kind, PlanKind::Select | PlanKind::Populate)
        || options.cursor_scroll
        || writes_or_locks(&plan.root)
        || !plan.ctes.is_empty()
        || plan.deps.functions.iter().any(|f| parallel_class(st, *f) == b'u')
        || unsafe_anywhere(st, plan)
    {
        return Ok(());
    }
    // Init plans run by themselves, so each may have workers of its own.
    let subplans = plan.subplans.clone();
    let cx = Cx { st, subplans: &subplans };
    let mut gathered = false;
    for def in plan.subplans.iter_mut().filter(|def| def.is_initplan && def.n_params == 0) {
        gathered |= descend(cx, &mut def.plan, st.orders_rows)?;
    }
    let subplans = plan.subplans.clone();
    let cx = Cx { st, subplans: &subplans };
    gathered |= descend(cx, &mut plan.root, st.orders_rows)?;
    mark_serial(cx, &mut plan.root);
    if !gathered && p.debug != DebugParallel::Off && plan.subplans.is_empty() && runs_in_worker(cx, &plan.root) {
        let hidden = p.debug == DebugParallel::Regress;
        let child = take(&mut plan.root);
        let est = child.est;
        plan.root = gather(child, 1, true, Vec::new(), hidden, p.append);
        plan.root.est = Estimate { startup_cost: est.startup_cost + p.setup_cost, total_cost: est.total_cost + p.setup_cost + p.tuple_cost * est.rows, ..est };
    }
    Ok(())
}

/// What the pass knows of the statement.
#[derive(Clone, Copy)]
struct Cx<'s, 'a> {
    st: &'s PlannerState<'a>,
    subplans: &'s [SubPlanDef],
}

fn writes_or_locks(node: &PlanNode) -> bool {
    matches!(node.kind, NodeKind::ModifyTable(_) | NodeKind::LockRows(_) | NodeKind::BindCtes(_))
        || node.children().into_iter().any(writes_or_locks)
}

fn parallel_class(st: &PlannerState<'_>, function: Oid) -> u8 {
    match st.ctx.env.snapshot().function(function) {
        Some(f) if function >= 16384 => f.parallel,
        _ => builtin_parallel(function),
    }
}

/// `proparallel` as `max_parallel_hazard` ranks it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hazard {
    Safe,
    Restricted,
    Unsafe,
}

fn function_hazard(st: &PlannerState<'_>, function: Oid) -> Hazard {
    match parallel_class(st, function) {
        b's' => Hazard::Safe,
        b'r' => Hazard::Restricted,
        _ => Hazard::Unsafe,
    }
}

fn cast_hazard(st: &PlannerState<'_>, steps: &[CastStep]) -> Hazard {
    let step = |step: &CastStep| match step {
        CastStep::Func { proc, .. } => function_hazard(st, *proc),
        CastStep::ArrayCoerce { elem_plan } => cast_hazard(st, &elem_plan.steps),
        CastStep::DomainCheck { .. } => Hazard::Restricted,
        _ => Hazard::Safe,
    };
    steps.iter().map(step).max().unwrap_or(Hazard::Safe)
}

/// The hazard of what this node of an expression calls itself (`check_functions_in_node`), without its arguments.
fn node_hazard(st: &PlannerState<'_>, x: &BoundExpr) -> Hazard {
    let op = |proc: Oid| function_hazard(st, proc);
    match &x.kind {
        ExprKind::FuncCall(f) => op(f.func),
        ExprKind::Op(o) => op(o.op.proc),
        ExprKind::DistinctFrom(d) => op(d.eq.proc),
        ExprKind::NullIf(n) => op(n.eq.proc),
        ExprKind::ScalarArrayOp(a) => op(a.op.proc),
        ExprKind::RowCompare(r) => r.ops.iter().map(|o| op(o.proc)).max().unwrap_or(Hazard::Safe),
        ExprKind::Cast(c) => cast_hazard(st, &c.plan.steps),
        // The domain's constraints are not looked into (clauses.c).
        ExprKind::CoerceToDomain(_) => Hazard::Restricted,
        _ => Hazard::Safe,
    }
}

/// Whether some expression of the plan calls a parallel unsafe function, which rules out any `Gather`.
fn unsafe_anywhere(st: &PlannerState<'_>, plan: &Plan) -> bool {
    let mut nodes: Vec<&PlanNode> = vec![&plan.root];
    nodes.extend(plan.subplans.iter().map(|def| &def.plan));
    let mut found = false;
    while let Some(node) = nodes.pop() {
        let mut exprs = Vec::new();
        crate::setrefs::collect_exprs(&node.kind, &mut exprs);
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                found |= node_hazard(st, x) == Hazard::Unsafe;
                !found
            });
        }
        nodes.extend(node.children());
    }
    found
}

/// PG `is_parallel_safe`: `e` can be computed in a worker. A value of a row of another query level is only in the leader.
pub(crate) fn is_parallel_safe(st: &PlannerState<'_>, e: &BoundExpr) -> bool {
    let outer = |x: &BoundExpr| match &x.kind {
        ExprKind::Column(c) => c.levels_up > 0,
        ExprKind::OuterRef(_) => true,
        _ => false,
    };
    !e.any(&mut |x| outer(x)) && safe_expr(Cx { st, subplans: &st.subplans }, e)
}

/// Whether a worker can run `node` as a whole.
pub(crate) fn is_node_safe(st: &PlannerState<'_>, node: &PlanNode) -> bool {
    runs_in_worker(Cx { st, subplans: &st.subplans }, node)
}

/// Whether a worker can read `table`, and the storage parameter `parallel_workers` of it.
pub(crate) fn table_in_worker(st: &PlannerState<'_>, table: Oid) -> (bool, Option<u32>) {
    let stored = st.ctx.env.snapshot().relation(table).is_some_and(|r| r.kind.has_storage() && r.persistence != Persistence::Temp);
    (stored, workers_option(Cx { st, subplans: &[] }, table))
}

/// Whether `e` can be computed by any participant: no sub-plan, and only parallel safe functions.
fn safe_expr(cx: Cx<'_, '_>, e: &BoundExpr) -> bool {
    let mut safe = true;
    e.walk(&mut |x: &BoundExpr| {
        safe &= match &x.kind {
            ExprKind::SubLink(_) => false,
            ExprKind::SubPlan(call) => cx.subplans.iter().find(|def| def.id == call.plan_id).is_some_and(|def| {
                def.volatility != Volatility::Volatile && runs_in_worker(cx, &def.plan)
            }),
            _ => node_hazard(cx.st, x) == Hazard::Safe,
        };
        safe
    });
    safe
}

fn correlated(e: &BoundExpr) -> bool {
    let mut found = false;
    e.walk(&mut |x: &BoundExpr| {
        found |= matches!(&x.kind, ExprKind::SubPlan(call) if !call.args.is_empty());
        !found
    });
    found
}

/// Whether a participant can run the whole subtree.
fn runs_in_worker(cx: Cx<'_, '_>, node: &PlanNode) -> bool {
    let stored = |oid: Oid| {
        cx.st.ctx.env.snapshot().relation(oid).is_some_and(|r| r.kind.has_storage() && r.persistence != Persistence::Temp)
    };
    let kind_runs = match &node.kind {
        NodeKind::SeqScan(s) => stored(s.table.oid),
        NodeKind::IndexScan(s) => stored(s.table.oid),
        NodeKind::BitmapHeapScan(s) => stored(s.table.oid),
        NodeKind::Aggregate(a) => a.aggs.iter().all(|c| parallel_class(cx.st, c.agg) == b's'),
        NodeKind::Result(_)
        | NodeKind::BitmapIndexScan(_)
        | NodeKind::BitmapOr(_)
        | NodeKind::BitmapAnd(_)
        | NodeKind::ValuesScan(_)
        | NodeKind::Filter(_)
        | NodeKind::Project(_)
        | NodeKind::ProjectSet(_)
        | NodeKind::NestedLoop(_)
        | NodeKind::HashJoin(_)
        | NodeKind::MergeJoin(_)
        | NodeKind::WindowAgg(_)
        | NodeKind::Sort(_)
        | NodeKind::Limit(_)
        | NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Append(_)
        | NodeKind::Materialize(_)
        | NodeKind::Memoize(_) => true,
        _ => false,
    };
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    kind_runs && exprs.into_iter().all(|e| safe_expr(cx, e)) && node.children().into_iter().all(|c| runs_in_worker(cx, c))
}

/// Whether the rows of the subtree can be shared out: each row of the result comes from one row of a driving scan.
fn splits(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::SeqScan(s) => s.tid.is_none() && s.sample.is_none(),
        NodeKind::IndexScan(s) => s.method.is_none(),
        NodeKind::Filter(n) => splits(&n.input),
        NodeKind::Project(n) => splits(&n.input),
        NodeKind::HashJoin(n) => {
            matches!(n.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&n.outer)
        }
        NodeKind::NestedLoop(n) => {
            matches!(n.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&n.outer)
        }
        NodeKind::MergeJoin(n) => {
            matches!(n.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) && splits(&n.left)
        }
        // A Merge Append reads its members in turn by their keys, which shared out rows would not allow.
        NodeKind::Append(n) => n.prune.is_none() && n.merge.is_empty() && !n.children.is_empty() && n.children.iter().all(splits),
        _ => false,
    }
}

/// How the work on a subtree that splits comes out: the workers to plan, and the cost that is not shared out.
struct Partial {
    workers: u32,
    divisor: f64,
    fixed_cost: f64,
}

impl Partial {
    fn cost(&self, serial: f64) -> f64 {
        self.fixed_cost + (serial - self.fixed_cost).max(0.0) / self.divisor
    }
}

/// `compute_parallel_worker` and `get_parallel_divisor` for the driving scans; `None` when the tables are too small.
fn partial(cx: Cx<'_, '_>, node: &PlanNode) -> Result<Option<Partial>> {
    let p = &cx.st.ctx.options.parallel;
    if !splits(node) || !runs_in_worker(cx, node) {
        return Ok(None);
    }
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    let (mut workers, mut io) = (0u32, 0.0);
    for scan in &scans {
        let (table, index) = match &scan.kind {
            NodeKind::SeqScan(s) => (&s.table, false),
            NodeKind::IndexScan(s) => (&s.table, true),
            _ => continue,
        };
        let Some(rel) = RelEstimate::of(cx.st, table.oid)? else { return Ok(None) };
        // An index scan reads the part of the table its rows are on.
        let pages = if index { (rel.pages * (scan.est.rows / rel.tuples.max(1.0)).min(1.0)).ceil() } else { rel.pages };
        // What reading costs, the part that is not shared out, is no more than the scan's cost without its rows.
        io += pages.min((scan.est.total_cost - scan.est.rows * 0.01).max(0.0));
        let option = workers_option(cx, table.oid);
        // A member of an Append is worth a worker however small it is (PG `compute_parallel_worker`).
        let member = matches!(node.kind, NodeKind::Append(_));
        workers = workers.max(match option {
            Some(n) => n,
            None if pages < p.min_table_scan_pages && !member => 0,
            None => {
                let (mut n, mut threshold) = (1, p.min_table_scan_pages.max(1.0));
                while pages >= threshold * 3.0 && n < p.workers_per_gather {
                    n += 1;
                    threshold *= 3.0;
                }
                n
            }
        });
    }
    // PG gives a parallel Append more workers the more members it has.
    if matches!(node.kind, NodeKind::Append(_)) && !p.append {
        // Without a parallel Append every member needs a partial path of its own.
        let off = |scan: &&PlanNode| match &scan.kind {
            NodeKind::SeqScan(s) => workers_option(cx, s.table.oid) == Some(0),
            NodeKind::IndexScan(s) => workers_option(cx, s.table.oid) == Some(0),
            _ => false,
        };
        if scans.iter().any(off) {
            return Ok(None);
        }
    } else if matches!(node.kind, NodeKind::Append(_)) && !scans.is_empty() {
        workers = workers.max((scans.len() as u32).max(1).ilog2() + 1);
    }
    let workers = workers.min(p.workers_per_gather);
    if workers == 0 {
        return Ok(None);
    }
    let mut divisor = f64::from(workers);
    if p.leader_participation {
        divisor += (1.0 - 0.3 * f64::from(workers)).max(0.0);
    }
    Ok(Some(Partial { workers, divisor, fixed_cost: io + inner_cost(node) }))
}

fn workers_option(cx: Cx<'_, '_>, table: Oid) -> Option<u32> {
    let relation = cx.st.ctx.env.snapshot().relation(table)?;
    relation.options.iter().find_map(|o| o.strip_prefix("parallel_workers=")?.parse::<u32>().ok())
}

/// Note for each `Gather` which members of its parallel Append have no partial path, and put those first
/// (PG `create_append_path`).
fn mark_serial(cx: Cx<'_, '_>, node: &mut PlanNode) {
    if let NodeKind::Gather(g) = &mut node.kind {
        let serial = |scan: &PlanNode| match &scan.kind {
            NodeKind::SeqScan(s) => workers_option(cx, s.table.oid) == Some(0),
            NodeKind::IndexScan(s) => workers_option(cx, s.table.oid) == Some(0),
            _ => false,
        };
        if g.append_aware && !g.single_copy {
            serial_first(&mut g.input, &serial);
        }
        let mut scans = Vec::new();
        g.input.driving_scans(&mut scans);
        g.serial = scans.iter().enumerate().filter(|(_, scan)| serial(scan)).map(|(at, _)| at).collect();
    }
    node.children_mut().into_iter().for_each(|child| mark_serial(cx, child));
}

fn serial_first(node: &mut PlanNode, serial: &dyn Fn(&PlanNode) -> bool) {
    if let NodeKind::Append(n) = &mut node.kind {
        if n.prune.is_none() && n.merge.is_empty() {
            n.children.sort_by_key(|child| {
                let mut scans = Vec::new();
                child.driving_scans(&mut scans);
                !scans.iter().all(|&scan| serial(scan))
            });
        }
    } else {
        node.children_mut().into_iter().for_each(|child| serial_first(child, serial));
    }
}

/// The cost of the join inputs that every participant reads for itself.
fn inner_cost(node: &PlanNode) -> f64 {
    match &node.kind {
        NodeKind::HashJoin(n) => n.inner.est.total_cost + inner_cost(&n.outer),
        NodeKind::NestedLoop(n) => inner_cost(&n.outer),
        NodeKind::MergeJoin(n) => n.right.est.total_cost + inner_cost(&n.left),
        _ => node.children().into_iter().map(inner_cost).sum(),
    }
}

fn take(node: &mut PlanNode) -> PlanNode {
    let empty = NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None));
    let mut placeholder = node.clone_without_children(empty);
    std::mem::swap(node, &mut placeholder);
    placeholder
}

fn gather(mut input: PlanNode, workers: u32, single_copy: bool, merge: Vec<SortKeySpec>, hidden: bool, append: bool) -> PlanNode {
    // Only a parallel Append takes its members in another order than a serial one.
    if !single_copy && append {
        dearest_first(&mut input);
    }
    let mut node = input.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    node.props = input.props.iter().filter(|p| p.key == "Output").cloned().collect();
    // The entries of the Gather are PG Vars over those of its input, and a Var of what is no Var itself prints in
    // parentheses. Only a `Result` has its expressions at hand, one for each entry.
    if let NodeKind::Result(r) = &input.kind {
        for prop in &mut node.props {
            if let PropValue::List(items) = &mut prop.value
                && items.len() == r.exprs.len()
            {
                for (item, expr) in items.iter_mut().zip(&r.exprs) {
                    if !matches!(expr.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_)) {
                        *item = format!("({item})");
                    }
                }
            }
        }
    }
    node.props.push(Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(workers)) });
    if single_copy {
        node.props.push(Prop { key: "Single Copy".to_string(), value: PropValue::Bool(true) });
    }
    node.kind = NodeKind::Gather(Box::new(GatherNode { input, workers, single_copy, merge, hidden, serial: Vec::new(), append_aware: append }));
    node
}

/// The participants of a parallel Append take its dearest members first (PG `create_append_path`).
fn dearest_first(node: &mut PlanNode) {
    match &mut node.kind {
        NodeKind::Append(n) if n.prune.is_none() && n.merge.is_empty() => {
            n.children.sort_by(|a, b| b.est.startup_cost.total_cmp(&a.est.startup_cost).then(b.est.total_cost.total_cmp(&a.est.total_cost)));
        }
        NodeKind::HashJoin(n) => dearest_first(&mut n.outer),
        NodeKind::NestedLoop(n) => dearest_first(&mut n.outer),
        NodeKind::MergeJoin(n) => dearest_first(&mut n.left),
        NodeKind::Project(n) => dearest_first(&mut n.input),
        NodeKind::Filter(n) => dearest_first(&mut n.input),
        NodeKind::Sort(n) => dearest_first(&mut n.input),
        NodeKind::Aggregate(n) => dearest_first(&mut n.input),
        _ => {}
    }
}

/// Whether the rows of the subtree come in an order that a plain `Gather` would lose.
fn has_order(node: &PlanNode) -> bool {
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    !node.ordering.is_empty() || scans.iter().any(|scan| matches!(scan.kind, NodeKind::IndexScan(_)))
}

/// Look for the highest node from which work can be shared out. True if a `Gather` went in. `ordered`: a step above may
/// read the order of these rows.
fn descend(cx: Cx<'_, '_>, node: &mut PlanNode, ordered: bool) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    // What cannot run in a worker may still have an input that can.
    if let Some(shared) = if splits(node) && !(ordered && has_order(node)) { partial(cx, node)? } else { None } {
        let est = node.est;
        let total = shared.cost(est.total_cost) + p.setup_cost + p.tuple_cost * est.rows;
        if total >= est.total_cost {
            return Ok(false);
        }
        let mut child = take(node);
        per_worker(&mut child, shared.divisor);
        child.est.total_cost = shared.cost(est.total_cost);
        *node = gather(child, shared.workers, false, Vec::new(), false, p.append);
        node.est = Estimate { startup_cost: est.startup_cost + p.setup_cost, total_cost: total, ..est };
        return Ok(true);
    }
    if let NodeKind::Aggregate(_) = node.kind {
        if split_aggregate(cx, node)? {
            return Ok(true);
        }
    }
    if let NodeKind::Distinct(_) = node.kind {
        if distinct::split_distinct(cx, node)? {
            return Ok(true);
        }
    }
    if let NodeKind::Sort(_) = node.kind {
        if merge_sorted(cx, node)? {
            return Ok(true);
        }
    }
    // What the inputs of this step are read for.
    let ordered = match &node.kind {
        NodeKind::Sort(s) => s.presorted > 0,
        NodeKind::Aggregate(a) => {
            matches!(a.strategy, AggStrategy::Sorted)
                // What such an aggregate gives depends on the order it reads its rows in.
                || a.aggs.iter().any(|c| !pgarbor_types::agg::combinable(&c.name))
        }
        NodeKind::Distinct(d) => matches!(d.strategy, DistinctStrategy::Sorted),
        NodeKind::SetOp(s) => s.sorted,
        // Without keys a window takes its rows as they come.
        NodeKind::WindowAgg(w) => !w.partition_by.is_empty() || !w.order_by.is_empty(),
        NodeKind::Append(n) => !n.merge.is_empty(),
        _ => ordered,
    };
    Ok(match &mut node.kind {
        // A limit stops early, which a gathered input would not.
        NodeKind::Limit(n) if matches!(n.input.kind, NodeKind::Sort(_) | NodeKind::Aggregate(_)) => descend(cx, &mut n.input, ordered)?,
        NodeKind::Limit(_) => false,
        // The inner side of a nested loop starts over for each outer row.
        NodeKind::NestedLoop(n) => descend(cx, &mut n.outer, ordered)?,
        // Its input is read only as far as the first row each needs.
        NodeKind::MergeJoin(_) | NodeKind::Memoize(_) => false,
        _ => {
            // PG gathers nothing for a member of an appendrel (`set_rel_pathlist`), so an aggregate of one that
            // cannot be split into partial and final steps reads its rows without workers.
            let members = matches!(&node.kind, NodeKind::Append(n) if n.partitionwise);
            let mut any = false;
            for child in node.children_mut() {
                if members && whole_aggregate(child) {
                    continue;
                }
                any |= descend(cx, child, ordered)?;
            }
            if let NodeKind::Distinct(d) = &node.kind {
                if matches!(d.input.kind, NodeKind::Gather(_)) {
                    for prop in node.props.iter_mut().filter(|prop| prop.key == "Group Key") {
                        passed_up(&mut prop.value);
                    }
                }
            }
            any
        }
    })
}

fn per_worker(node: &mut PlanNode, divisor: f64) {
    node.est.rows = (node.est.rows / divisor).round().max(1.0);
}

/// Whether `node` computes, perhaps under a projection, an aggregate that cannot be split.
fn whole_aggregate(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Aggregate(a) => !splittable(a),
        NodeKind::Project(p) => whole_aggregate(&p.input),
        _ => false,
    }
}

/// Whether each call of `a` can be computed in partial and final steps.
fn splittable(a: &AggregateNode) -> bool {
    a.aggs.iter().all(|c| {
        c.agg < 16384 && !c.distinct && c.order_by.is_empty() && c.direct_args.is_empty() && pgarbor_types::agg::combinable(&c.name)
    })
}

fn split_aggregate(cx: Cx<'_, '_>, node: &mut PlanNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let NodeKind::Aggregate(a) = &node.kind else { return Ok(false) };
    // PG computes a correlated sub-select of an aggregate or a group key above the Gather.
    let correlated = a.group_keys.iter().chain(a.aggs.iter().flat_map(|c| c.args.iter().chain(c.filter.iter()))).any(correlated);
    if correlated || a.split != AggSplit::Simple || a.grouping_sets.is_some() || !splittable(a) || !runs_in_worker(cx, node) {
        return Ok(false);
    }
    // A sorted aggregate reads a sort, which each participant does for its own rows.
    let sorted = matches!(a.strategy, AggStrategy::Sorted) && !a.group_keys.is_empty();
    let (below, merge) = match (&a.input.kind, sorted) {
        (NodeKind::Sort(s), true) if s.limit.is_none() => (&s.input, s.keys.clone()),
        (_, true) => return Ok(false),
        _ => (&a.input, Vec::new()),
    };
    let Some(shared) = partial(cx, below)? else { return Ok(false) };
    let est = node.est;
    let input = a.input.est;
    let partial_cost = shared.cost(input.total_cost) + (est.total_cost - input.total_cost).max(0.0) / shared.divisor;
    let groups = (est.rows * shared.divisor).min(input.rows).max(1.0);
    let final_cost = groups * 0.0025 * (a.group_keys.len() + a.aggs.len()) as f64 + est.rows * 0.01;
    let gather_cost = partial_cost + p.setup_cost + p.tuple_cost * groups;
    if gather_cost + final_cost >= est.total_cost {
        return Ok(false);
    }
    let mut partial_node = take(node);
    let mut final_node = partial_node.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    let NodeKind::Aggregate(a) = &mut partial_node.kind else { return Ok(false) };
    let mut combine = a.clone();
    combine.split = AggSplit::Final;
    a.split = AggSplit::Partial;
    a.having = None;
    per_worker(&mut a.input, shared.divisor);
    if let NodeKind::Sort(s) = &mut a.input.kind {
        per_worker(&mut s.input, shared.divisor);
    }
    partial_node.props.retain(|prop| prop.key != "Filter");
    // Groups come out of a sorted input as it is read; a plain or hashed step reads all of it first.
    let startup_cost = if sorted { est.startup_cost.min(partial_cost) } else { partial_cost };
    partial_node.est = Estimate { startup_cost, total_cost: partial_cost, rows: (groups / shared.divisor).round().max(1.0), ..est };
    // The final step names the group keys as columns of what it reads.
    for prop in &mut final_node.props {
        if prop.key == "Group Key" {
            if let PropValue::List(items) = &mut prop.value {
                for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('(')) {
                    *item = format!("({item})");
                }
            }
        }
    }
    let mut gathered = gather(partial_node, shared.workers, false, merge, false, p.append);
    gathered.est = Estimate { startup_cost: p.setup_cost, total_cost: gather_cost, rows: groups.round(), ..est };
    combine.input = gathered;
    final_node.kind = NodeKind::Aggregate(combine);
    final_node.est = Estimate { startup_cost: gather_cost, total_cost: gather_cost + final_cost, ..est };
    *node = final_node;
    Ok(true)
}

/// The names of keys as a step shows them that gets them passed up from below: what is computed has a pair of
/// parentheses around its own, which a column does not.
fn passed_up(value: &mut PropValue) {
    if let PropValue::List(items) = value {
        for item in items.iter_mut().filter(|i| i.contains('(') && !i.starts_with('"')) {
            *item = format!("({item})");
        }
    }
}

/// `Sort` over a subtree that splits: each participant sorts its rows and `Gather Merge` merges them.
fn merge_sorted(cx: Cx<'_, '_>, node: &mut PlanNode) -> Result<bool> {
    let p = cx.st.ctx.options.parallel.clone();
    let NodeKind::Sort(s) = &node.kind else { return Ok(false) };
    if !runs_in_worker(cx, node) {
        return Ok(false);
    }
    let Some(shared) = partial(cx, &s.input)? else { return Ok(false) };
    let (est, input) = (node.est, s.input.est);
    let worker_cost = shared.cost(input.total_cost) + (est.total_cost - input.total_cost).max(0.0) / shared.divisor;
    let merge_cost = est.rows * 0.005 * f64::from(shared.workers + 1).log2();
    let total = worker_cost + merge_cost + p.setup_cost + p.tuple_cost * 1.05 * est.rows;
    if total >= est.total_cost {
        return Ok(false);
    }
    let keys = s.keys.clone();
    let mut child = take(node);
    per_worker(&mut child, shared.divisor);
    child.est.total_cost = worker_cost;
    if let NodeKind::Sort(s) = &mut child.kind {
        per_worker(&mut s.input, shared.divisor);
    }
    *node = gather(child, shared.workers, false, keys, false, p.append);
    node.est = Estimate { startup_cost: worker_cost + p.setup_cost, total_cost: total, ..est };
    Ok(true)
}
