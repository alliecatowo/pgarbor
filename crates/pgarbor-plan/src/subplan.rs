//! Sub-links -> sub-plans (PLN-04). PG references: `optimizer/plan/subselect.c`
//! (`SS_process_sublinks`, `make_subplan`, `build_subplan`, `convert_ANY_sublink_to_join`,
//! `convert_EXISTS_sublink_to_join`, `SS_replace_correlation_vars`, `replace_correlation_vars_mutator`,
//! `SS_make_initplan_output_param`, `hash_ok_operator`).
//!
//! ## `process_sublinks(st, e, parent_ranges)`
//! Walks `e` (bind-time expression of the current query level) and replaces every `SubLink`
//! with an `ExprKind::SubPlan(SubPlanRef)`:
//! 1. Plan the sub-query: `build::build_query(st, &sublink.subquery)` -> `planner::plan_logical` ->
//!    `PlanNode` (nested planning; the nested level pushes its range names on `st.range_names`).
//! 2. **Correlation**: inside the sub-query, `Column{levels_up >= 1}` refer to enclosing levels. For
//!    references with `levels_up == 1` (the level that owns the SubPlan expression): allocate a parameter
//!    `i` per distinct column, rewrite the reference inside the sub-plan to `OuterRef{levels_up: 0,
//!    index: i}` and add the column (as `Column{levels_up: 0, ..}` of the owning level) to
//!    `SubPlanRef::args`. References with `levels_up >= 2` become `Column{levels_up - 1}` in the
//!    sub-plan, to be resolved when the enclosing sub-plan is itself processed (nested sub-plans pass
//!    values down through successive `args`). A sub-plan with no `OuterRef` is uncorrelated
//!    (`is_initplan = true`, executed once).
//! 3. Kind specifics (`SubLinkKind`): `Exists` (`SubPlanDef.plan` may be wrapped in `Limit 1`), `Scalar`
//!    (`Limit 2`? no: executor raises 21000; leave unwrapped), `Array`, `Row`, `Any`/`All`: the `test`
//!    expression (also processed recursively) goes into `SubPlanRef::test`, `ops` copied. `Any` over an
//!    uncorrelated sub-query with hashable `=` operator(s) (all ops are `=` and every tested type is hashable: orderable types per
//!    `compare::is_orderable`; `json`, `xml`-like and other unorderable types are not) sets `use_hash = true`.
//! 4. Each created `SubPlanDef` gets `id = st.subplans.len()`; the numbering is the order of creation
//!    (EXPLAIN prints `SubPlan {id+1}` / `InitPlan {id+1}`; PG creates inner plans first).
//!
//! ### Implementation notes (deviations from the sketch above, all semantics-preserving)
//! * Step 1 uses `planner::plan_query_node` alone: it already runs `build::build_query` and
//!   `planner::plan_logical` (the documented contract of that function), so calling `build_query` first
//!   would build the level twice.
//! * Step 2 is applied uniformly to every `Column{levels_up = k >= 1}` found in the sub-plan's node tree
//!   (including the `args` of nested sub-plans that already sit in that tree): the reference becomes
//!   `OuterRef{0, i}` and the argument is `Column{levels_up = k - 1}` in the owner's terms, deduplicated on
//!   `(k, rt_index, attnum)`. A nested sub-plan's body is never walked again after it was created, so a
//!   reference to two levels out must become a parameter of the nested sub-plan (its `args`), which the
//!   enclosing walk then resolves in turn.
//! * `EXISTS` / `IN` pull-up into semi/anti joins is handled in `semijoin.rs`.
use pgarbor_common::{PgError, Result};
use crate::semijoin::keeps_a_row;
use pgarbor_sql::ir::{
    BoolOp, BoundExpr, BoundQuery, DistinctSpec, ExprKind, OpExpr, QueryBody, SubLink, SubLinkKind, SubPlanRef,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::{oids, TypeId};

use crate::context::{PlannerState, OUTER_AGG_RT};
use crate::plan::{NodeKind, OutCol, PlanNode, ProjectNode, SubPlanDef};
use crate::planner;

/// Replace every `SubLink` inside `e` by a `SubPlan` (module docs, steps 1-4).
///
/// The inside of an aggregate or window function call is left alone: the call is a result of its own
/// plan node, which finds it by equality and plans the sub-links of its arguments itself.
pub fn process_sublinks(st: &mut PlannerState, e: BoundExpr) -> Result<BoundExpr> {
    process_sublinks_with_top(st, e, false, &[])
}

fn process_sublinks_with_top(
    st: &mut PlannerState,
    e: BoundExpr,
    top_qual: bool,
    sibling_quals: &[BoundExpr],
) -> Result<BoundExpr> {
    if matches!(e.kind, ExprKind::Const(_) | ExprKind::Aggref(_) | ExprKind::WindowFunc(_)) {
        return Ok(e);
    }
    if let ExprKind::Grouping(g) = e.kind {
        return process_grouping_exprs(st, *g, e.ty, true);
    }
    let child_top = top_qual && matches!(&e.kind, ExprKind::Bool(b) if matches!(b.op, BoolOp::And | BoolOp::Or));
    // Bottom-up: the `test` expression of a sub-link is already processed when the sub-link itself
    // is turned into a sub-plan (`map_children` visits `SubLink::test`).
    let collation = e.collation;
    sharing_row(st, row_comparison(&e), |st| {
        let BoundExpr { kind, ty, collation: own } = e.map_children(&mut |c| process_sublinks_with_top(&mut *st, c, child_top, sibling_quals))?;
        let done = match kind {
            ExprKind::SubLink(sl) => make_subplan_with_top(st, *sl, ty, top_qual, sibling_quals)?,
            other => BoundExpr { kind: other, ty, collation: own },
        };
        Ok(done.keep_collation(collation))
    })
}

/// Does `e` hold a sub-select that is not a sub-plan yet (including inside `GroupingExpr::exprs`,
/// which `expr_walk.rs` does not traverse)?
pub(crate) fn has_sublink(e: &BoundExpr) -> bool {
    e.any(&mut |x| match &x.kind {
        ExprKind::SubLink(_) => true,
        ExprKind::Grouping(g) => g.exprs.iter().any(has_sublink),
        _ => false,
    })
}

/// [`process_sublinks`] for an expression over rows with the columns `vars`. Those are known by the expressions they are
/// the values of, so what is one of them stays as it is: `max((select x.a)) + 1` reads the result of the aggregate.
pub fn process_sublinks_over(st: &mut PlannerState, vars: &[BoundExpr], e: BoundExpr) -> Result<BoundExpr> {
    process_sublinks_over_at(st, vars, e, false)
}

fn process_sublinks_over_at(st: &mut PlannerState, vars: &[BoundExpr], e: BoundExpr, nested: bool) -> Result<BoundExpr> {
    pgarbor_common::stack::check()?;
    if let ExprKind::Grouping(g) = e.kind {
        if g.exprs.iter().any(has_sublink) {
            return process_grouping_exprs(st, *g, e.ty, nested);
        }
        return Ok(BoundExpr { kind: ExprKind::Grouping(g), ..e });
    }
    if !has_sublink(&e) || vars.contains(&e) {
        return Ok(e);
    }
    sharing_row(st, row_comparison(&e), |st| {
        let BoundExpr { kind, ty, collation } = e.map_children(&mut |part| process_sublinks_over_at(st, vars, part, true))?;
        match kind {
            ExprKind::SubLink(sl) => Ok(make_subplan(st, *sl, ty)?.keep_collation(collation)),
            kind => Ok(BoundExpr { kind, ty, collation }),
        }
    })
}

/// [`process_sublinks_over`] for the operands of `e`, a call that is evaluated here whatever its input has.
pub fn process_parts_over(st: &mut PlannerState, vars: &[BoundExpr], e: BoundExpr) -> Result<BoundExpr> {
    e.map_children(&mut |part| process_sublinks_over(st, vars, part))
}

/// `child` with a column more for each of `keys` that holds a sub-select: rows are sorted, grouped and partitioned by
/// values their input has computed.
pub fn compute_keys<'k>(st: &mut PlannerState, child: PlanNode, keys: impl Iterator<Item = &'k BoundExpr>) -> Result<PlanNode> {
    let mut vars = child.vars.clone();
    for key in keys {
        // A volatile key must be computed once per row: what sorts on it and what groups by it read the same value.
        let once = has_sublink(key) || key.volatility() == Volatility::Volatile;
        if once && !vars.contains(key) {
            vars.push(key.clone());
        }
    }
    if vars.len() == child.vars.len() {
        return Ok(child);
    }
    let mut exprs = Vec::with_capacity(vars.len());
    for var in &vars {
        exprs.push(process_sublinks_over(st, &child.vars, var.clone())?);
    }
    let mut out = child.out.clone();
    out.extend(vars[child.vars.len()..].iter().map(|v| OutCol { name: "?column?".to_string(), ty: v.ty }));
    let (mut est, ordering, level) = (child.est, child.ordering.clone(), child.vars_level());
    est.total_cost += crate::cost::projection_cost(st, &exprs, est.rows);
    let mut node = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(child, exprs))), out);
    (node.vars, node.est, node.ordering, node.level) = (vars, est, ordering, level);
    Ok(node)
}

/// Process all sub-links of a list of expressions (target list, quals, join conditions...).
pub fn process_sublinks_in(st: &mut PlannerState, exprs: Vec<BoundExpr>) -> Result<Vec<BoundExpr>> {
    let mut out = Vec::with_capacity(exprs.len());
    for i in 0..exprs.len() {
        let mut siblings = Vec::with_capacity(exprs.len().saturating_sub(1));
        for (j, other) in exprs.iter().enumerate() {
            if j != i {
                siblings.push(other.clone());
            }
        }
        out.push(process_sublinks_with_top(&mut *st, exprs[i].clone(), true, &siblings)?);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Sub-plan construction
// ---------------------------------------------------------------------------------------------

/// Plan one sub-link (`sl`, already processed for its `test`) into a `SubPlan` expression of type `ty`.
fn make_subplan(st: &mut PlannerState, sl: SubLink, ty: TypeId) -> Result<BoundExpr> {
    make_subplan_with_top(st, sl, ty, false, &[])
}

/// Process sub-links inside `GroupingExpr::exprs`, reusing any preplanned entry created before
/// `compute_keys` or planning them fresh with `in_grouping = true` so they never collide with `preplanned`.
pub(crate) fn process_grouping_exprs(
    st: &mut PlannerState,
    mut g: pgarbor_sql::ir::GroupingExpr,
    ty: TypeId,
    nested: bool,
) -> Result<BoundExpr> {
    let saved = std::mem::replace(&mut st.in_grouping, true);
    let res = (|| -> Result<()> {
        for arg in &mut g.exprs {
            if !has_sublink(arg) {
                continue;
            }
            let matches: Vec<usize> = st
                .grouping_subplans
                .iter()
                .enumerate()
                .filter(|(_, (l, n, w, _))| *l == st.cur_level && *n == nested && w == arg)
                .map(|(i, _)| i)
                .collect();
            if let Some(&pos) = matches.first() {
                // Keep a unique entry so an upper projection revisiting the same target entry reuses it
                // instead of allocating an orphan SubPlan (`groupingsets:599,2396,2446`).
                *arg = if matches.len() == 1 {
                    st.grouping_subplans[pos].3.clone()
                } else {
                    st.grouping_subplans.remove(pos).3
                };
                continue;
            }
            let taken = std::mem::replace(arg, BoundExpr::bool_const(false));
            *arg = process_sublinks_with_top(st, taken, false, &[])?;
        }
        Ok(())
    })();
    st.in_grouping = saved;
    res?;
    Ok(BoundExpr::new(ExprKind::Grouping(Box::new(g)), ty))
}

/// Scratch flag set while planning the body of a `SubLink` inside `make_subplan_with_top` so
/// `planner.rs` gates outer-parameter pseudoconstants (e.g. `t2.a = t1.a` in `join:8262`) without
/// changing `FROM`-subquery `Filter:` placement (`join:4744, 4768, 6512, 8926, 8985`).
pub(crate) const IN_SUBPLAN: &str = "in_subplan";

fn make_subplan_with_top(
    st: &mut PlannerState,
    sl: SubLink,
    ty: TypeId,
    top_qual: bool,
    sibling_quals: &[BoundExpr],
) -> Result<BoundExpr> {
    if st.in_grouping {
        return plan_sublink_with_top(st, sl, ty, top_qual, sibling_quals);
    }
    let ahead = std::mem::take(&mut st.planning_ahead);
    if !ahead && st.preplanned.is_empty() && !st.ctx.options.for_explain {
        return plan_sublink_with_top(st, sl, ty, top_qual, sibling_quals);
    }
    let written = BoundExpr::new(ExprKind::SubLink(Box::new(sl.clone())), ty);
    if !ahead {
        let level = st.cur_level;
        if let Some(found) = st.preplanned.iter().position(|(l, w, _)| *l == level && *w == written) {
            return Ok(st.preplanned.remove(found).2);
        }
    }
    let planned = plan_sublink_with_top(st, sl, ty, top_qual, sibling_quals);
    st.planning_ahead = ahead;
    let planned = planned?;
    if st.ctx.options.for_explain {
        st.converted.push((st.cur_level, written.clone(), planned.clone()));
    }
    if ahead {
        st.preplanned.push((st.cur_level, written, planned.clone()));
    }
    Ok(planned)
}

/// `e` with its sub-links planned now, as [`process_sublinks_over`] would when the node is made: the node gets these
/// same sub-plans, and until then their costs are known.
pub(crate) fn plan_ahead(st: &mut PlannerState, vars: &[BoundExpr], e: BoundExpr) -> Result<BoundExpr> {
    let saved = std::mem::replace(&mut st.planning_ahead, true);
    let planned = process_sublinks_over(st, vars, e);
    st.planning_ahead = saved;
    planned
}

/// What the input of a node has computed keeps its sub-links as written, which is how it is found
/// ([`process_sublinks_over`]). EXPLAIN shows the sub-plans that they became: put those in all expressions of `node`.
pub(crate) fn name_subplans(converted: &[(u32, BoundExpr, BoundExpr)], node: &mut PlanNode) -> Result<()> {
    let level = node.level;
    let own = &mut |e: &mut BoundExpr| -> Result<()> {
        if !has_sublink(e) {
            return Ok(());
        }
        let taken = std::mem::replace(e, BoundExpr::bool_const(false));
        *e = taken.transform(&mut |x| {
            let known = converted.iter().find(|(l, written, _)| *l == level && *written == x);
            Ok(known.map(|(_, _, planned)| planned.clone()).unwrap_or(x))
        })?;
        Ok(())
    };
    visit_kind_exprs_mut(&mut node.kind, own)?;
    visit_vec(&mut node.vars, own)?;
    node.ordering.iter_mut().try_for_each(|k| own(&mut k.expr))
}

/// Is `e` a row comparison with a sub-select, as the binder builds it?
fn row_comparison(e: &BoundExpr) -> bool {
    matches!(&e.kind, ExprKind::SubLink(sl) if sl.kind == SubLinkKind::Row && sl.test.is_some())
}

/// Run `plan` over an expression. When it is a row comparison with a sub-select, the fields it reads are planned as
/// reads of one sub-plan.
fn sharing_row<T>(st: &mut PlannerState, comparison: bool, plan: impl FnOnce(&mut PlannerState) -> Result<T>) -> Result<T> {
    if !comparison {
        return plan(st);
    }
    let outer = st.row_shared.replace(None);
    let planned = plan(st);
    st.row_shared = outer;
    planned
}

/// Plan a sub-link. A `SubLink{Row}` with a `test` is a row comparison: the sub-plan runs there for each input
/// row, and the fields in the test read its row.
fn plan_sublink_with_top(
    st: &mut PlannerState,
    mut sl: SubLink,
    ty: TypeId,
    top_qual: bool,
    sibling_quals: &[BoundExpr],
) -> Result<BoundExpr> {
    if sl.kind != SubLinkKind::Row {
        return plan_one_sublink_with_top(st, sl, ty, top_qual, sibling_quals);
    }
    let compared = sl.test.take();
    let query = std::sync::Arc::clone(&sl.subquery);
    let shared = st.row_shared.take();
    let mut sub = match &shared {
        Some(Some((planned, sub))) if *planned == query => sub.clone(),
        _ => {
            let BoundExpr { kind, .. } = plan_one_sublink_with_top(st, sl, TypeId::of(oids::RECORD), false, &[])?;
            let ExprKind::SubPlan(sub) = kind else {
                return Err(PgError::internal("row sub-link without a sub-plan"));
            };
            *sub
        }
    };
    let Some(compared) = compared else {
        st.row_shared = shared.map(|_| Some((query, sub.clone())));
        return Ok(BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty));
    };
    // An InitPlan runs once by itself: the comparison is an ordinary expression over its row.
    if sub.args.is_empty() {
        return Ok(*compared);
    }
    sub.test = Some(compared);
    Ok(BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty))
}

/// The query of an `EXISTS` without what only says which rows it returns, when that does not change whether there
/// is one (PG `simplify_EXISTS_query`): its target list is never computed, volatile functions in it included.
fn without_output(query: &BoundQuery) -> Option<BoundQuery> {
    let QueryBody::Select(select) = &query.body else { return None };
    if select.has_aggs || select.has_windows || select.has_target_srfs || select.having.is_some() || select.group_by.sets.is_some() {
        return None;
    }
    if query.offset.is_some() || !query.locking.is_empty() || query.limit.as_ref().is_some_and(|limit| !keeps_a_row(limit)) {
        return None;
    }
    let mut query = query.clone();
    query.output.clear();
    query.order_by.clear();
    query.limit = None;
    query.limit_with_ties = false;
    if let QueryBody::Select(select) = &mut query.body {
        select.target_list.clear();
        select.group_by.exprs.clear();
        select.distinct = DistinctSpec::None;
        select.windows.clear();
    }
    Some(query)
}

fn plan_one_sublink_with_top(
    st: &mut PlannerState,
    sl: SubLink,
    ty: TypeId,
    top_qual: bool,
    sibling_quals: &[BoundExpr],
) -> Result<BoundExpr> {
    let SubLink { kind, test, ops, eq_ops, subquery } = sl;
    // Nested planning: registers the sub-query's own level and plans its body (no setrefs).
    // One row answers EXISTS; ANY and ALL are expected to read half of them.
    let fraction = match kind {
        SubLinkKind::Exists => 1.0,
        SubLinkKind::Any | SubLinkKind::All => 0.5,
        _ => 0.0,
    };
    // The levels entered for the sub-query are below the one whose expression holds it: what tells how far out of
    // a sub-plan a column is (`PlannerState::levels_out`).
    let around = st.level_stack.clone();
    if around.last() != Some(&st.cur_level) {
        st.level_stack.push(st.cur_level);
    }
    let tested = (kind == SubLinkKind::Exists).then(|| without_output(&subquery)).flatten();
    let saved_in_subplan = st.scratch.insert(IN_SUBPLAN, 1);
    let planned = planner::plan_query_share(&mut *st, tested.as_ref().unwrap_or(&*subquery), fraction);
    match saved_in_subplan {
        Some(v) => {
            st.scratch.insert(IN_SUBPLAN, v);
        }
        None => {
            st.scratch.remove(IN_SUBPLAN);
        }
    }
    st.level_stack = around;
    let mut root = planned?;
    let mut corr = Correlation::default();
    correlate_body(st, &mut root, &mut corr)?;
    // An aggregate this level evaluates for the sub-query is a result of its Aggregate node.
    for arg in &mut corr.args {
        let ExprKind::Column(c) = &arg.kind else { continue };
        let Some(index) = c.rt_index.checked_sub(OUTER_AGG_RT).filter(|_| c.levels_up == 0) else { continue };
        let mut outer = st
            .outer_aggs
            .get(index as usize)
            .cloned()
            .ok_or_else(|| PgError::internal("aggregate of an enclosing query was not collected"))?;
        // PG `build_subplan` (`subselect.c:371`): process SubLinks inside an outer GroupingFunc's args now.
        if let ExprKind::Grouping(g) = outer.kind {
            outer = process_grouping_exprs(st, *g, outer.ty, false)?;
        }
        *arg = outer;
    }
    let n_params = corr.args.len() as u32;
    // PG `build_subplan`: `splan->parParam` contains only parameters from the level that owns the sub-plan.
    // A sub-plan whose parameters all come from enclosing levels is still an InitPlan (indirectly correlated).
    // Exception: branches of a flattened `LATERAL UNION ALL` subquery belong to the enclosing level in PG
    // (`flatten_simple_union_all`), so `levels_up == 1` references are local `SubPlan` params (`join:7239`).
    let in_lateral_union = st.lateral_setop_branches.contains(&st.cur_level);
    let unrelated = corr.args.iter().all(|a| {
        matches!(&a.kind, ExprKind::Column(c) if c.levels_up > 0 && !(in_lateral_union && c.levels_up == 1))
    });
    let is_initplan = unrelated;
    // PG `make_subplan` + `convert_EXISTS_to_ANY`: for a simple correlated EXISTS, also evaluate
    // converting it to an uncorrelated hashed ANY subplan with `unknown_eq_false = true` (NULL
    // behaves as FALSE, matching EXISTS even outside top-level quals) and pick the cheaper one
    // (preserving PG's SubPlan numbering when ANY wins).
    if kind == SubLinkKind::Exists && !is_initplan
        && let Some(simple_exists) = &tested
            && let Some(hashed_any) = try_exists_to_any(
                st,
                simple_exists,
                &root,
                &corr.args,
                corr.volatility,
                ty,
                sibling_quals,
            )? {
                return Ok(hashed_any);
            }
    let (mut test, mut ops) = (test, ops);
    let mut inlined_test: Option<BoundExpr> = None;
    if matches!(kind, SubLinkKind::Any | SubLinkKind::All) {
        let (simplified, inlined) = simplify_quantified_test(st, test.as_deref(), &ops, &root)?;
        inlined_test = inlined;
        if let Some((new_test, new_op)) = simplified {
            test = Some(Box::new(new_test));
            ops = vec![new_op];
        }
        // PG `build_subplan` runs `eval_const_expressions` on `testexpr`: a strict single-column
        // `NULL::T op PARAM_SUBLINK` folds to `NULL::boolean`, which is not hashable so an
        // uncorrelated subplan materializes and EXPLAIN prints `(ANY NULL::boolean)`.
        if inlined_test.is_none()
            && let (Some(test_expr), [op]) = (test.as_deref(), ops.as_slice())
            && root.out.len() == 1
            && op.strict
            && is_const_null_quantified_lhs(st, test_expr)?
        {
            inlined_test = Some(BoundExpr::null(TypeId::BOOL));
        }
    }
    let test_is_const_null = inlined_test.as_ref().is_some_and(BoundExpr::is_null_const);
    // PG `convert_ANY_sublink_to_join` + `eval_const_expressions`: a constant `x IN (SELECT const)`
    // in a top-level qual over a FROM-less constant `Result` folds to a constant boolean at plan
    // time (`join:5143`), without folding `RECORD` or `VALUES` subqueries (`subselect:976, 3390`).
    if top_qual
        && n_params == 0
        && inlined_test.is_none()
        && matches!(kind, SubLinkKind::Any)
        && let (Some(test_expr), [op]) = (test.as_deref(), ops.as_slice())
        && test_expr.ty.oid != pgarbor_types::oids::RECORD
        && op.strict
        && op.volatility == Volatility::Immutable
        && let Some(lhs) = test_expr.as_const()
        && !lhs.is_null()
        && let NodeKind::Result(r) = &root.kind
        && r.one_time_filter.is_none()
        && let [rhs_expr] = r.exprs.as_slice()
        && let Some(rhs) = rhs_expr.as_const()
        && !rhs.is_null()
    {
        let cmp = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: op.clone(), args: vec![test_expr.clone(), rhs_expr.clone()] })),
            ty,
        )
        .collated(op.collation);
        if let Ok(folded) = crate::simplify::simplify_node(st.ctx, cmp)
            && matches!(folded.kind, ExprKind::Const(_))
        {
            return Ok(folded);
        }
    }
    let use_hash = kind == SubLinkKind::Any && unrelated && !test_is_const_null && hash_ok(st, test.as_deref(), &ops, &root)?;
    // PG `build_subplan`: rows read again for every outer row are kept, unless the plan's top keeps them itself.
    // A scan computes its target list itself in PostgreSQL: a projection over one computes anew over the kept rows.
    let top = match &root.kind {
        NodeKind::Project(p) if matches!(p.input.kind, NodeKind::FunctionScan(_) | NodeKind::CteScan(_) | NodeKind::WorkTableScan(_)) => &p.input.kind,
        kind => kind,
    };
    let kept = matches!(
        top,
        NodeKind::Materialize(_) | NodeKind::FunctionScan(_) | NodeKind::CteScan(_) | NodeKind::WorkTableScan(_) | NodeKind::Sort(_)
    );
    if n_params == 0 && !use_hash && !kept && matches!(kind, SubLinkKind::Any | SubLinkKind::All) {
        // EXPLAIN prints above a Result what it computes, not the sub-query as it was written.
        let computed = match &root.kind {
            NodeKind::Result(r) => Some(r.exprs.clone()),
            _ => None,
        };
        root = crate::join::materialized(st, root)?;
        if let Some(computed) = computed {
            root.vars = computed;
        }
    }
    // Reserve the id after the body is planned: sub-plans created while planning the body come first.
    if n_params == 0 {
        crate::initplans::note_subplan(st, kind, use_hash, &root.est);
    }
    let id = st.subplans.len() as u32;
    let plan_num = st.next_plan_num;
    st.next_plan_num += 1;
    if let Some(inlined) = inlined_test {
        st.subplan_tests.insert(id, inlined);
    }
    st.subplans.push(SubPlanDef {
        id,
        plan_num,
        kind,
        plan: root,
        n_params,
        is_initplan,
        volatility: corr.volatility,
    });
    let sub = SubPlanRef { plan_id: id, kind, test, ops, eq_ops, args: corr.args, use_hash, unknown_eq_false: false };
    Ok(BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty))
}

/// Return `true` when `test_expr` is (or immutably folds to) a SQL `NULL` constant.
fn is_const_null_quantified_lhs(st: &PlannerState, test_expr: &BoundExpr) -> Result<bool> {
    if test_expr.as_const().is_some_and(pgarbor_types::Datum::is_null) {
        return Ok(true);
    }
    if test_expr.contains_sublink() || test_expr.volatility() != Volatility::Immutable {
        return Ok(false);
    }
    Ok(crate::simplify::simplify_node(st.ctx, test_expr.clone())?
        .as_const()
        .is_some_and(pgarbor_types::Datum::is_null))
}

#[path = "subplan_pull.rs"]
mod subplan_pull;
#[path = "subplan_rewrite.rs"]
mod subplan_rewrite;

use self::subplan_pull::{hash_ok, simplify_quantified_test, try_exists_to_any};
pub(crate) use self::subplan_rewrite::{correlate_body, hashes, Correlation};
use self::subplan_rewrite::{visit_kind_exprs_mut, visit_vec};
#[cfg(test)]
use self::subplan_rewrite::correlate_tree;

#[cfg(test)]
#[path = "subplan_tests.rs"]
mod tests;
