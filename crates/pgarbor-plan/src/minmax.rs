//! `MIN` and `MAX` without grouping as the first row of an index in the right order (PG `planagg.c`).
use pgarbor_common::{Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{Aggref, BoundExpr, ExprKind, NullTest, SubLinkKind, SubPlanRef};
use pgarbor_types::catalog_data::{AggKind, Volatility};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::{PlanOptions, PlannerState};
use crate::index;
use crate::logical::{LogicalAggregate, LogicalNode, LogicalPlan, LogicalScan, LogicalSetKind, ScanReads, ScanSource};
use crate::plan::{AppendNode, Estimate, FilterNode, LimitNode, NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, ShownProject, SortKeySpec, SubPlanDef};
use crate::scan_cost::{Cost, FUZZ};
use crate::sort_limit::columns_of;
use crate::subplan::Correlation;
use crate::wanted::{RowCount, Share};

/// One aggregate and the way to its row.
struct First<'a> {
    call: &'a Aggref,
    scan: PlanNode,
    /// Expression evaluated over `scan` (differs from `call.args[0]` for a `UNION ALL` subquery,
    /// where the leaf expression is in the first child's own terms).
    arg: BoundExpr,
    /// Whether `scan` already has its own child query levels (a `UNION ALL` `Merge Append`).
    own_levels: bool,
}

/// The aggregate `call` if the first row in some order answers it, and whether that order descends
/// (`can_minmax_aggs`).
fn as_first(e: &BoundExpr) -> Option<(&Aggref, bool)> {
    let ExprKind::Aggref(call) = &e.kind else { return None };
    let descending = match call.name.as_str() {
        "min" => false,
        "max" => true,
        _ => return None,
    };
    let [arg] = call.args.as_slice() else { return None };
    let plain = call.agg < FIRST_NORMAL_OID && call.kind == AggKind::Normal && call.levels_up == 0;
    let whole = call.order_by.is_empty() && call.filter.is_none();
    // `IS NOT NULL` looks into a composite value.
    let usable = arg.volatility() == Volatility::Immutable && arg.ty.oid != oids::RECORD && !arg.contains_sublink();
    (plain && whole && usable).then_some((call, descending))
}

/// The plan of `a`, whose input is `child` when it reads all rows, by one index lookup per aggregate. `None` when an
/// index is missing or dearer. `having` is the condition on the result.
pub(crate) fn by_index(
    st: &mut PlannerState,
    a: &LogicalAggregate,
    child: &PlanNode,
    transitions: f64,
    having: Option<&BoundExpr>,
) -> Result<Option<PlanNode>> {
    let single_empty_set = a.grouping_sets.as_ref().is_none_or(|sets| sets.len() == 1 && sets[0].is_empty());
    if !a.group_exprs.is_empty() || !single_empty_set || a.aggrefs.is_empty() {
        return Ok(None);
    }
    let LogicalNode::Scan(scan) = &a.input.node else { return Ok(None) };
    let has_sublink = scan.policies.iter().map(|p| &p.qual).chain(&scan.quals).any(BoundExpr::contains_sublink);
    if scan.with_rowid || !scan.system.is_empty() || has_sublink {
        return Ok(None);
    }
    let is_plain_table = matches!(&scan.source, ScanSource::Table { is_virtual: false, .. });
    let union_sub = match &scan.source {
        ScanSource::Subquery(sub) => union_all_leaves(sub),
        _ => None,
    };
    if !is_plain_table && union_sub.is_none() {
        return Ok(None);
    }
    let Some(calls) = a.aggrefs.iter().map(as_first).collect::<Option<Vec<_>>>() else { return Ok(None) };
    let mut found: Vec<First> = Vec::with_capacity(calls.len());
    for (call, descending) in calls {
        if found.iter().any(|f| f.call.agg == call.agg && f.call.args == call.args) {
            // `MIN(DISTINCT x)` next to `MIN(x)`.
            continue;
        }
        let Some(arg) = call.args.first() else { return Ok(None) };
        let (plan, out_arg, own_levels) = match &union_sub {
            None => {
                let Some(plan) = first_row(st, &a.input, scan, arg, descending)? else { return Ok(None) };
                (plan, arg.clone(), false)
            }
            Some(leaves) => {
                let Some((plan, leaf_arg)) = first_row_union(st, scan, leaves, arg, descending)? else { return Ok(None) };
                (plan, leaf_arg, true)
            }
        };
        found.push(First { call, scan: plan, arg: out_arg, own_levels });
    }
    let one = Share { limit: Some(RowCount::Known(1.0)), ..Share::default() };
    let cost_of = |n: &PlanNode| one.limited(Cost { startup: n.est.startup_cost, total: n.est.total_cost }, n.est.rows).0;
    let lookups: f64 = found.iter().map(|f| cost_of(&f.scan).total).sum();
    let per_row = crate::cost::cpu_operator_cost() * transitions;
    let whole = child.est.total_cost + per_row * child.est.rows;
    let (indexed, all) = (lookups + crate::cost::cpu_tuple_cost(), whole + crate::cost::cpu_tuple_cost());
    // Fewer disabled nodes win before any cost.
    let options = &st.ctx.options;
    let disabled: usize = found.iter().map(|f| disabled_nodes(&f.scan, options)).sum();
    let wins = match disabled_nodes(child, options).cmp(&disabled) {
        std::cmp::Ordering::Less => true,
        std::cmp::Ordering::Greater => false,
        std::cmp::Ordering::Equal => reading_all_wins(Cost { startup: whole, total: all }, Cost { startup: lookups, total: indexed }),
    };
    if wins {
        return Ok(None);
    }

    let mut results = Vec::with_capacity(found.len());
    for First { call, scan: plan, arg: plan_arg, own_levels } in &found {
        let names = st.range_names.get(a.input.level as usize).cloned().unwrap_or_default();
        let level = st.enter_level(names);
        let mut plan = plan.clone();
        // The members of a tree are read once for each aggregate, and each time under names of their own.
        if !*own_levels {
            at_level(&mut plan, a.input.level, level);
        }
        let Some(orig_arg) = call.args.first() else { return Ok(None) };
        let cost = cost_of(&plan);
        let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: 1.0, width: plan.est.width };
        let out = vec![OutCol { name: call.name.clone(), ty: orig_arg.ty }];
        let mut proj = ProjectNode::new(plan, vec![plan_arg.clone()]);
        if !*own_levels
            && matches!(&proj.input.kind, NodeKind::Append(a) if !a.merge.is_empty())
            && !matches!(plan_arg.kind, ExprKind::InputRef(_) | ExprKind::Column(_) | ExprKind::Const(_))
            && !proj.input.vars.contains(plan_arg)
        {
            proj.shown = Some(ShownProject::Result);
        }
        let mut value = PlanNode::new(NodeKind::Project(Box::new(proj)), out.clone());
        value.vars = vec![plan_arg.clone()];
        value.est = value_est(&value);
        value.level = if *own_levels { value.children().first().map_or(level, |c| c.level) } else { level };
        let count = Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
        let limit = LimitNode { input: value, count, offset: None, with_ties: false, ties_keys: Vec::new() };
        let mut limit = PlanNode::new(NodeKind::Limit(Box::new(limit)), out);
        limit.vars = vec![plan_arg.clone()];
        limit.est = est;
        limit.level = if *own_levels { limit.children().first().map_or(level, |c| c.level) } else { level };
        // Columns of enclosing queries become parameters. PostgreSQL still calls such a plan an InitPlan: it runs
        // once for every run of the query it belongs to.
        let mut corr = Correlation::default();
        let correlated = crate::subplan::correlate_body(st, &mut limit, &mut corr);
        st.leave_level();
        correlated?;
        let plan_id = st.subplans.len() as u32;
        let plan_num = st.next_plan_num;
        st.next_plan_num += 1;
        let n_params = corr.args.len() as u32;
        let volatility = corr.volatility.max(Volatility::Stable);
        st.subplans.push(SubPlanDef { id: plan_id, plan_num, kind: SubLinkKind::Scalar, plan: limit, n_params, is_initplan: true, volatility });
        results.push((*call, plan_id, corr.args));
    }
    let value_of = |call: &Aggref, ty: TypeId, collation| {
        let (_, plan_id, args) = results.iter().find(|(c, ..)| c.agg == call.agg && c.args == call.args)?;
        let sub = SubPlanRef { plan_id: *plan_id, kind: SubLinkKind::Scalar, test: None, ops: Vec::new(), eq_ops: Vec::new(), args: args.clone(), use_hash: false, unknown_eq_false: false };
        Some(BoundExpr { collation, ..BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty) })
    };
    let replaced = |e: BoundExpr| {
        e.transform(&mut |n: BoundExpr| {
            let value = match &n.kind {
                ExprKind::Aggref(call) => value_of(call, n.ty, n.collation),
                _ => None,
            };
            Ok(value.unwrap_or(n))
        })
    };
    let exprs = a.aggrefs.iter().cloned().map(&replaced).collect::<Result<Vec<_>>>()?;
    let one_time_filter = having.cloned().map(&replaced).transpose()?;
    let out = child_out(a);
    let mut node = st.new_node(NodeKind::Result(ResultNode { exprs, one_time_filter, unscanned: Vec::new() }), out);
    node.vars = a.aggrefs.clone();
    node.est = Estimate { startup_cost: lookups, total_cost: indexed, rows: 1.0, width: crate::cost::output_width(&node.out) };
    Ok(Some(node))
}

/// If `sub` is a simple `UNION ALL` (optionally wrapped in a pass-through `LogicalProject`), return
/// its flattened leaf plans (PG `optimize_minmax_aggregates` on a flattened `UNION ALL` appendrel).
fn union_all_leaves(sub: &LogicalPlan) -> Option<Vec<&LogicalPlan>> {
    let mut cur = sub;
    while let LogicalNode::Project(p) = &cur.node {
        if p.has_srf || p.n_visible != p.exprs.len() {
            return None;
        }
        let pass_through = p.exprs.iter().enumerate().all(|(i, e)| {
            match &e.kind {
                ExprKind::InputRef(slot) => *slot as usize == i,
                _ => p.input.vars.get(i).is_some_and(|v| v == e),
            }
        });
        if !pass_through {
            return None;
        }
        cur = &p.input;
    }
    let LogicalNode::SetOp(setop) = &cur.node else { return None };
    if setop.kind != LogicalSetKind::UnionAll {
        return None;
    }
    let mut leaves = Vec::new();
    crate::setop::union_leaves(setop, false, &mut leaves);
    (leaves.len() >= 2).then_some(leaves)
}

/// Extract `(scan_plan, scan, output_exprs)` from a simple `UNION ALL` leaf plan.
fn simple_union_leaf(leaf: &LogicalPlan) -> Option<(&LogicalPlan, &LogicalScan, Vec<BoundExpr>)> {
    match &leaf.node {
        LogicalNode::Scan(scan) => Some((leaf, scan, leaf.vars.clone())),
        LogicalNode::Project(p) if !p.has_srf && p.n_visible == p.exprs.len() => {
            let LogicalNode::Scan(scan) = &p.input.node else { return None };
            Some((&p.input, scan, p.exprs.clone()))
        }
        _ => None,
    }
}

/// Substitute references to subquery range entry `rt_index` in `expr` with the corresponding leaf
/// output expression. Returns `None` if a column is missing or out of range.
fn map_to_leaf(expr: &BoundExpr, rt_index: u32, leaf_outputs: &[BoundExpr]) -> Option<BoundExpr> {
    let mut ok = true;
    let mapped = expr.clone().transform(&mut |n: BoundExpr| {
        if let ExprKind::Column(c) = &n.kind && c.levels_up == 0 && c.rt_index == rt_index {
            let Some(rep) = usize::try_from(c.attnum - 1).ok().and_then(|i| leaf_outputs.get(i)) else {
                ok = false;
                return Ok(n);
            };
            return Ok(BoundExpr { collation: if n.collation != 0 { n.collation } else { rep.collation }, ..rep.clone() });
        }
        Ok(n)
    }).ok()?;
    ok.then_some(mapped)
}

/// Build a `Merge Append` returning rows from the first row in order of `arg` across all leaves of
/// a `UNION ALL` subquery (PG `optimize_minmax_aggregates` for flattened `UNION ALL` appendrels).
fn first_row_union(
    st: &mut PlannerState,
    outer_scan: &LogicalScan,
    leaves: &[&LogicalPlan],
    arg: &BoundExpr,
    descending: bool,
) -> Result<Option<(PlanNode, BoundExpr)>> {
    let mut children = Vec::with_capacity(leaves.len());
    let mut leaf_args = Vec::with_capacity(leaves.len());
    for leaf in leaves {
        let Some((scan_lp, leaf_scan, leaf_outputs)) = simple_union_leaf(leaf) else { return Ok(None) };
        let ScanSource::Table { is_virtual: false, .. } = &leaf_scan.source else { return Ok(None) };
        let has_sublink = leaf_scan.policies.iter().map(|p| &p.qual).chain(&leaf_scan.quals).any(BoundExpr::contains_sublink);
        if leaf_scan.with_rowid || !leaf_scan.system.is_empty() || has_sublink {
            return Ok(None);
        }
        let Some(leaf_arg) = map_to_leaf(arg, outer_scan.rt_index, &leaf_outputs) else { return Ok(None) };
        if leaf_arg.volatility() != Volatility::Immutable || leaf_arg.ty.oid == oids::RECORD || leaf_arg.contains_sublink() {
            return Ok(None);
        }
        let mut combined_scan = leaf_scan.clone();
        for q in &outer_scan.quals {
            let Some(mapped_q) = map_to_leaf(q, outer_scan.rt_index, &leaf_outputs) else { return Ok(None) };
            combined_scan.quals.push(mapped_q);
        }
        let Some(child) = crate::planner::at_level(st, scan_lp.level, |st| first_row(st, scan_lp, &combined_scan, &leaf_arg, descending))? else {
            return Ok(None);
        };
        children.push(child);
        leaf_args.push(leaf_arg);
    }
    let Some(first) = children.first() else { return Ok(None) };
    let same_shape = children.iter().skip(1).all(|c| crate::setop::check_same_row_shape(first, c).is_ok());
    if !same_shape {
        let first_arg = &leaf_args[0];
        let out = vec![OutCol { name: "?column?".to_string(), ty: first_arg.ty }];
        for (child, leaf_arg) in children.iter_mut().zip(&leaf_args) {
            let est = child.est;
            let level = child.level;
            let inner = std::mem::replace(child, PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
            let mut proj = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(inner, vec![leaf_arg.clone()]))), out.clone());
            proj.vars = vec![leaf_arg.clone()];
            proj.est = Estimate { width: crate::cost::output_width(&out), ..est };
            proj.level = level;
            *child = proj;
        }
    }
    let first = &children[0];
    let first_arg = leaf_args[0].clone();
    // Choose a merge key whose direction/nulls matches the first child's produced ordering when possible.
    let nulls_first = first
        .ordering
        .first()
        .filter(|k| k.expr == first_arg && k.descending == descending)
        .map_or(descending, |k| k.nulls_first);
    let key = SortKeySpec { expr: first_arg.clone(), descending, nulls_first, collation: 0, using_op: None };
    let n_streams = (children.len() as f64).max(2.0);
    let log_n = n_streams.log2();
    let cmp_cost = 2.0 * crate::cost::cpu_operator_cost();
    let input_startup: f64 = children.iter().map(|c| c.est.startup_cost).sum();
    let input_total: f64 = children.iter().map(|c| c.est.total_cost).sum();
    let rows: f64 = children.iter().map(|c| c.est.rows).sum();
    let startup_cost = cmp_cost * n_streams * log_n + input_startup;
    let total_cost = startup_cost + rows * (cmp_cost * log_n + crate::cost::cpu_tuple_cost() * 0.5) + (input_total - input_startup);
    let out = first.out.clone();
    let vars = first.vars.clone();
    let level = first.level;
    let width = first.est.width;
    let mut node = st.new_node(
        NodeKind::Append(AppendNode { children, merge: vec![key.clone()], rels: Vec::new(), prune: None, removed: 0, partitionwise: false }),
        out,
    );
    node.vars = vars;
    node.ordering = vec![key];
    node.level = level;
    node.est = Estimate { startup_cost, total_cost, rows, width };
    Ok(Some((node, first_arg)))
}

/// The scan that starts with the row of the least value of `arg`, or of the greatest one.
fn first_row(st: &mut PlannerState, input: &LogicalPlan, scan: &LogicalScan, arg: &BoundExpr, descending: bool) -> Result<Option<PlanNode>> {
    let test = NullTest { arg: arg.clone(), is_null: false, row_semantics: false };
    let mut quals = vec![BoundExpr::new(ExprKind::NullTest(Box::new(test)), TypeId::BOOL)];
    quals.extend(scan.policies.iter().map(|p| &p.qual).chain(&scan.quals).filter(|q| **q != quals[0]).cloned().collect::<Vec<_>>());
    crate::planner::drop_null_tests(st, scan, &mut quals);
    // The plan is a query level below this one: what is outside is one level further out.
    let quals = quals.into_iter().map(one_level_down).collect::<Result<Vec<_>>>()?;
    let reads = scan.reads.as_ref().map(|_| ScanReads { columns: columns_of(std::slice::from_ref(arg)), ..ScanReads::default() });
    let scan = LogicalScan { quals, reads, ..scan.clone() };
    let expr = arg.clone();
    // Every row is first in the order of a constant (or a column equated to an outer value/constant by a
    // qual), so any scan of them gives it. The test of non-nullness is made once above the scan for a
    // non-null constant, or pushed into the scan filter for a column (PG `build_minmax_path`).
    if matches!(expr.kind, ExprKind::Const(ref value) if !matches!(value, Datum::Null)) {
        let test = scan.quals.iter().position(|q| matches!(&q.kind, ExprKind::NullTest(t) if t.arg == expr && !t.is_null));
        let mut rest = scan.clone();
        let Some(test) = test.map(|at| rest.quals.remove(at)) else { return Ok(None) };
        let lp = LogicalPlan { node: LogicalNode::Scan(Box::new(rest)), ..input.clone() };
        let saved = st.wanted.replace(crate::wanted::Wanted { fraction: Some(1.0), ..Default::default() });
        let below = crate::planner::plan_rows(st, &lp, 1.0);
        st.wanted = saved;
        let below = below?;
        let (vars, out, est, level) = (below.vars.clone(), below.out.clone(), below.est, below.level);
        let mut gate = st.new_node(NodeKind::Filter(Box::new(FilterNode { input: below, predicate: test, gate: true })), out);
        (gate.vars, gate.est, gate.level) = (vars, est, level);
        return Ok(Some(gate));
    }
    let equated_to_const_or_outer = scan.quals.iter().any(|q| {
        let ExprKind::Op(op) = &q.kind else { return false };
        if op.op.name != "=" || op.args.len() != 2 {
            return false;
        }
        let is_fixed = |e: &BoundExpr| match &e.kind {
            ExprKind::Const(_) => true,
            ExprKind::Column(c) => c.levels_up > 0,
            ExprKind::OuterRef(_) => true,
            _ => false,
        };
        (op.args[0] == expr && is_fixed(&op.args[1])) || (op.args[1] == expr && is_fixed(&op.args[0]))
    });
    if equated_to_const_or_outer {
        let lp = LogicalPlan { node: LogicalNode::Scan(Box::new(scan.clone())), ..input.clone() };
        let below = crate::planner::plan_rows(st, &lp, 0.0)?;
        return Ok(Some(below));
    }
    for nulls_first in [descending, !descending] {
        let key = SortKeySpec { expr: expr.clone(), descending, nulls_first, collation: 0, using_op: None };
        let plan = match &scan.source {
            ScanSource::Table { table, .. } if st.is_inherit_scan(input.level, scan.rt_index) => {
                crate::inherit::first_in_order(st, input, &scan, table, key)?
            }
            _ => index::first_in_order(st, &scan, vec![key])?,
        };
        if plan.is_some() {
            return Ok(plan);
        }
    }
    Ok(None)
}

/// Whether the plan that reads all rows replaces the index lookups, which were found first (PG `add_path`,
/// `compare_path_costs_fuzzily`).
fn reading_all_wins(all: Cost, indexed: Cost) -> bool {
    if indexed.total > all.total * FUZZ {
        return true;
    }
    if all.total > indexed.total * FUZZ {
        return false;
    }
    if indexed.startup > all.startup * FUZZ {
        return true;
    }
    if all.startup > indexed.startup * FUZZ {
        return false;
    }
    // The same within the fuzz: only what is really cheaper replaces the older one.
    const EXACT: f64 = 1.0000000001;
    if indexed.total > all.total * EXACT {
        return true;
    }
    all.total <= indexed.total * EXACT && indexed.startup > all.startup * EXACT
}

fn disabled_nodes(node: &PlanNode, options: &PlanOptions) -> usize {
    let below: usize = node.children().into_iter().map(|c| disabled_nodes(c, options)).sum();
    below + usize::from(crate::explain_fmt::is_disabled(&node.kind, options))
}

fn one_level_down(e: BoundExpr) -> Result<BoundExpr> {
    e.transform(&mut |mut n: BoundExpr| {
        if let ExprKind::Column(c) = &mut n.kind {
            if c.levels_up > 0 {
                c.levels_up += 1;
            }
        }
        Ok(n)
    })
}

/// Move the nodes of the query level `from` in `node` to the level `to`.
fn at_level(node: &mut PlanNode, from: u32, to: u32) {
    if node.level == from {
        node.level = to;
    }
    for child in node.children_mut() {
        at_level(child, from, to);
    }
}

fn value_est(node: &PlanNode) -> Estimate {
    node.children().first().map_or_else(Estimate::default, |c| c.est)
}

fn child_out(a: &LogicalAggregate) -> Vec<OutCol> {
    let name = |e: &BoundExpr| if let ExprKind::Aggref(c) = &e.kind { c.name.clone() } else { "?column?".to_string() };
    a.aggrefs.iter().map(|e| OutCol { name: name(e), ty: e.ty }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::PlanContext;
    use crate::logical::{LogicalProject, LogicalSetOp};

    #[test]
    fn union_all_leaves_unwraps_passthrough_project_and_rejects_non_union() {
        let col_x = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let col_y = BoundExpr::column(0, 2, 1, TypeId::INT4);
        let make_scan = |rt: u32, col: BoundExpr| LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![col],
            out: vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            rels: vec![rt],
            level: rt,
        };
        let left = make_scan(1, col_x.clone());
        let right = make_scan(2, col_y);
        let setop = LogicalPlan {
            node: LogicalNode::SetOp(Box::new(LogicalSetOp {
                kind: LogicalSetKind::UnionAll,
                left,
                right,
                collations: vec![0],
            })),
            vars: vec![col_x.clone()],
            out: vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            rels: Vec::new(),
            level: 3,
        };
        let wrapped = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject {
                input: setop.clone(),
                exprs: vec![col_x.clone()],
                n_visible: 1,
                has_srf: false,
            })),
            vars: vec![col_x.clone()],
            out: vec![OutCol { name: "x".into(), ty: TypeId::INT4 }],
            rels: Vec::new(),
            level: 3,
        };
        assert_eq!(union_all_leaves(&wrapped).map(|l| l.len()), Some(2));
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let _ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mapped = map_to_leaf(&col_x, 1, &[BoundExpr::column(0, 5, 2, TypeId::INT4)]);
        assert_eq!(mapped, Some(BoundExpr::column(0, 5, 2, TypeId::INT4)));
        let non_union = LogicalPlan {
            node: LogicalNode::SetOp(Box::new(LogicalSetOp {
                kind: LogicalSetKind::Setop(crate::plan::SetOpCmd::Intersect),
                left: make_scan(1, col_x.clone()),
                right: make_scan(2, col_x),
                collations: vec![0],
            })),
            ..setop
        };
        assert!(union_all_leaves(&non_union).is_none());
    }
}
