use super::*;

/// Whether the rows of the subtree can be shared out: each row of the result comes from one row of a driving scan.
pub(crate) fn splits(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::SeqScan(s) => s.tid.is_none() && s.sample.is_none(),
        NodeKind::IndexScan(s) => s.method.is_none(),
        NodeKind::BitmapHeapScan(_) => true,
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
pub(crate) struct Partial {
    pub(crate) workers: u32,
    pub(crate) divisor: f64,
    fixed_cost: f64,
}

impl Partial {
    pub(crate) fn cost(&self, serial: f64) -> f64 {
        self.fixed_cost + (serial - self.fixed_cost).max(0.0) / self.divisor
    }
}

/// `compute_parallel_worker` and `get_parallel_divisor` for the driving scans; `None` when the tables are too small.
pub(crate) fn partial(st: &PlannerState<'_>, subplans: &[SubPlanDef], node: &PlanNode) -> Result<Option<Partial>> {
    let cx = Cx { st, subplans };
    let p = &cx.st.ctx.options.parallel;
    if !splits(node) || !runs_in_worker_with(cx.st, cx.subplans, node) {
        return Ok(None);
    }
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    let (mut workers, mut io) = (0u32, 0.0);
    for scan in &scans {
        let (table, index_oid) = match &scan.kind {
            NodeKind::SeqScan(s) => (&s.table, None),
            NodeKind::IndexScan(s) => (&s.table, Some(s.index.oid)),
            NodeKind::BitmapHeapScan(s) => (&s.table, None),
            _ => continue,
        };
        let Some(rel) = RelEstimate::of(cx.st, table.oid)? else { return Ok(None) };
        let index = index_oid.is_some();
        // An index scan reads the part of the table its rows are on; its own size gates parallelism
        // against `min_parallel_index_scan_size` (PG `compute_parallel_worker`).
        let idx_pages = index_oid.and_then(|oid| {
            let snap = cx.st.ctx.env.snapshot();
            let stats = snap.relation_stats(table.oid)?;
            stats.index(oid).map(|i| f64::from(i.pages.max(0)))
        });
        let pages = if index { (rel.pages * (scan.est.rows / rel.tuples.max(1.0)).min(1.0)).ceil() } else { rel.pages };
        let gate_pages = if let Some(ip) = idx_pages { ip } else { pages };
        let min_pages = if index { p.min_index_scan_pages } else { p.min_table_scan_pages };
        // What reading costs, the part that is not shared out, is no more than the scan's cost without its rows.
        io += pages.min((scan.est.total_cost - scan.est.rows * 0.01).max(0.0));
        let option = workers_option(cx, table.oid);
        // A member of an Append is worth a worker however small it is (PG `compute_parallel_worker`).
        let member = matches!(node.kind, NodeKind::Append(_));
        workers = workers.max(match option {
            Some(n) => n,
            None if gate_pages < min_pages && !member => 0,
            None => {
                let (mut n, mut threshold) = (1, min_pages.max(1.0));
                while gate_pages >= threshold * 3.0 && n < p.workers_per_gather {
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
    let divisor = parallel_divisor(workers, p.leader_participation);
    Ok(Some(Partial { workers, divisor, fixed_cost: io + inner_cost(node) }))
}

pub(crate) fn workers_option_for(st: &PlannerState<'_>, table: Oid) -> Option<u32> {
    let relation = st.ctx.env.snapshot().relation(table)?;
    relation.options.iter().find_map(|o| o.strip_prefix("parallel_workers=")?.parse::<u32>().ok())
}

fn workers_option(cx: Cx<'_, '_>, table: Oid) -> Option<u32> {
    workers_option_for(cx.st, table)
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

pub(crate) fn take(node: &mut PlanNode) -> PlanNode {
    let empty = NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None));
    let mut placeholder = node.clone_without_children(empty);
    std::mem::swap(node, &mut placeholder);
    placeholder
}

/// Align `Gather`'s `Output:` with PostgreSQL `show_plan_tlist` and push projected expressions
/// from a hidden `Project` onto the underlying plain scan (PG `apply_scanjoin_target_to_paths`).
pub(super) fn apply_gather_input_props(props: &mut [Prop], input: &mut PlanNode) {
    // Push the unparenthesized projected `Output:` onto the underlying plain scan first, only when
    // the projected expressions compute non-trivial values (not a narrow pass-through Project that
    // could inherit a Gather Output computed above Gather) and contain no function calls or subplans
    // (so parallel-restricted calls stay above the scan while plain ROW casts push down).
    if let NodeKind::Project(p) = &mut input.kind
        && p.shown.is_none()
        && p.exprs.iter().any(|e| !matches!(e.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_)))
        && !p.exprs.iter().any(|e| e.any(&mut |x| matches!(&x.kind, ExprKind::FuncCall(_) | ExprKind::SubPlan(_) | ExprKind::SubLink(_))))
        && let Some(out_prop) = props.iter().find(|prop| prop.key == "Output").cloned()
    {
        let mut target = &mut p.input;
        loop {
            match target.kind {
                NodeKind::Filter(ref f) if !f.gate => {
                    let NodeKind::Filter(f) = &mut target.kind else { unreachable!() };
                    target = &mut f.input;
                }
                _ => break,
            }
        }
        if matches!(target.kind, NodeKind::SeqScan(_) | NodeKind::IndexScan(_) | NodeKind::BitmapHeapScan(_))
            && let Some(existing) = target.props.iter_mut().find(|prop| prop.key == "Output") {
                existing.value = out_prop.value;
            }
    }
    // The entries of the Gather are PG Vars over those of its input, and a Var of what is no Var itself prints in
    // parentheses. A `Result` or hidden `Project` has its expressions at hand, one for each entry.
    let (projected_exprs, is_project) = match &input.kind {
        NodeKind::Result(r) => (Some(r.exprs.as_slice()), false),
        NodeKind::Project(p) if p.shown.is_none() => (Some(p.exprs.as_slice()), true),
        _ => (None, false),
    };
    if let Some(exprs) = projected_exprs {
        for prop in props {
            if prop.key != "Output" {
                continue;
            }
            if let PropValue::List(items) = &mut prop.value
                && items.len() == exprs.len()
            {
                for (item, expr) in items.iter_mut().zip(exprs) {
                    if !matches!(expr.kind, ExprKind::Column(_) | ExprKind::InputRef(_) | ExprKind::Const(_))
                        && !(is_project && item.starts_with('(') && item.ends_with(')'))
                    {
                        *item = format!("({item})");
                    }
                }
            }
        }
    }
}

pub(crate) fn gather(mut input: PlanNode, workers: u32, single_copy: bool, merge: Vec<SortKeySpec>, hidden: bool, append: bool) -> PlanNode {
    // Only a parallel Append takes its members in another order than a serial one.
    if !single_copy && append {
        dearest_first(&mut input);
    }
    let mut node = input.clone_without_children(NodeKind::ValuesScan(crate::plan::ValuesScan::new(Vec::new(), None)));
    node.hints = PlanHints::default();
    node.props = input.props.iter().filter(|p| p.key == "Output").cloned().collect();
    apply_gather_input_props(&mut node.props, &mut input);
    node.props.push(Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(workers)) });
    if single_copy {
        node.props.push(Prop { key: "Single Copy".to_string(), value: PropValue::Bool(true) });
    }
    node.kind = NodeKind::Gather(Box::new(GatherNode { input, workers, single_copy, merge, hidden, serial: Vec::new(), append_aware: append }));
    node
}

/// The participants of a parallel Append take its dearest members first (PG `create_append_path`).
pub(crate) fn dearest_first(node: &mut PlanNode) {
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
pub(crate) fn has_order(node: &PlanNode) -> bool {
    let mut scans = Vec::new();
    node.driving_scans(&mut scans);
    !node.ordering.is_empty() || scans.iter().any(|scan| matches!(scan.kind, NodeKind::IndexScan(_)))
}

pub(super) fn strip_full_part_agg_props(node: &mut PlanNode) {
    node.hints.full_part_agg = false;
    crate::optimizer::parallel_append_agg::clear_append_rotation(node);
    for child in node.children_mut() {
        strip_full_part_agg_props(child);
    }
}

pub(crate) fn collect_subtree_exprs<'a>(node: &'a PlanNode, out: &mut Vec<&'a BoundExpr>) {
    crate::setrefs::collect_exprs(&node.kind, out);
    for child in node.children() {
        collect_subtree_exprs(child, out);
    }
}

pub(crate) fn per_worker(node: &mut PlanNode, divisor: f64) {
    node.est.rows = (node.est.rows / divisor).round().max(1.0);
}

/// Whether `agg` supports two-phase partial/final aggregation via its built-in combine method
/// or a user-defined `COMBINEFUNC` (PG `finalize_aggregate` / `can_partial_agg`).
pub(crate) fn agg_combinable(st: &PlannerState<'_>, agg: Oid, name: &str) -> bool {
    if agg < 16384 {
        return pgarbor_types::agg::combinable(name);
    }
    st.ctx.env.snapshot().aggregate_def(agg).is_some_and(|d| {
        d.kind == b'n' && d.combinefn != 0 && d.serialfn == 0 && d.deserialfn == 0
    })
}
