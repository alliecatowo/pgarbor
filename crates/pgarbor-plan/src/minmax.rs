//! `MIN` and `MAX` without grouping as the first row of an index in the right order (PG `planagg.c`).
use pgarbor_common::{Result, FIRST_NORMAL_OID};
use pgarbor_sql::ir::{Aggref, BoundExpr, ExprKind, NullTest, SubLinkKind, SubPlanRef};
use pgarbor_types::catalog_data::{AggKind, Volatility};
use pgarbor_types::{oids, Datum, TypeId};

use crate::context::{PlanOptions, PlannerState};
use crate::index;
use crate::logical::{LogicalAggregate, LogicalNode, LogicalPlan, LogicalScan, ScanReads, ScanSource};
use crate::plan::{Estimate, FilterNode, LimitNode, NodeKind, OutCol, PlanNode, ProjectNode, ResultNode, SortKeySpec, SubPlanDef};
use crate::scan_cost::{Cost, FUZZ};
use crate::sort_limit::columns_of;
use crate::subplan::Correlation;
use crate::wanted::{RowCount, Share};

/// One aggregate and the way to its row.
struct First<'a> {
    call: &'a Aggref,
    scan: PlanNode,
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
    let ScanSource::Table { is_virtual: false, .. } = &scan.source else { return Ok(None) };
    let has_sublink = scan.policies.iter().map(|p| &p.qual).chain(&scan.quals).any(BoundExpr::contains_sublink);
    if scan.with_rowid || !scan.system.is_empty() || has_sublink {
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
        let Some(plan) = first_row(st, &a.input, scan, arg, descending)? else { return Ok(None) };
        found.push(First { call, scan: plan });
    }
    let one = Share { limit: Some(RowCount::Known(1.0)), ..Share::default() };
    let cost_of = |n: &PlanNode| one.limited(Cost { startup: n.est.startup_cost, total: n.est.total_cost }, n.est.rows).0;
    let lookups: f64 = found.iter().map(|f| cost_of(&f.scan).total).sum();
    let per_row = crate::cost::CPU_OPERATOR_COST * transitions;
    let whole = child.est.total_cost + per_row * child.est.rows;
    let (indexed, all) = (lookups + crate::cost::CPU_TUPLE_COST, whole + crate::cost::CPU_TUPLE_COST);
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
    for First { call, scan: plan } in &found {
        let names = st.range_names.get(a.input.level as usize).cloned().unwrap_or_default();
        let level = st.enter_level(names);
        let mut plan = plan.clone();
        // The members of a tree are read once for each aggregate, and each time under names of their own.
        at_level(&mut plan, a.input.level, level);
        let Some(arg) = call.args.first() else { return Ok(None) };
        let cost = cost_of(&plan);
        let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows: 1.0, width: plan.est.width };
        let out = vec![OutCol { name: call.name.clone(), ty: arg.ty }];
        let mut value = PlanNode::new(NodeKind::Project(Box::new(ProjectNode::new(plan, vec![arg.clone()]))), out.clone());
        value.vars = vec![arg.clone()];
        value.est = value_est(&value);
        value.level = level;
        let count = Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
        let limit = LimitNode { input: value, count, offset: None, with_ties: false, ties_keys: Vec::new() };
        let mut limit = PlanNode::new(NodeKind::Limit(Box::new(limit)), out);
        limit.vars = vec![arg.clone()];
        limit.est = est;
        limit.level = level;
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
        let sub = SubPlanRef { plan_id: *plan_id, kind: SubLinkKind::Scalar, test: None, ops: Vec::new(), eq_ops: Vec::new(), args: args.clone(), use_hash: false };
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
