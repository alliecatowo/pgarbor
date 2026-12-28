//! Sub-links -> sub-plans (PLN-04). PG references: `optimizer/plan/subselect.c`
//! (`SS_process_sublinks`, `make_subplan`, `build_subplan`, `convert_ANY_sublink_to_join`,
//! `convert_EXISTS_sublink_to_join`, `SS_replace_correlation_vars`, `replace_correlation_vars_mutator`,
//! `SS_make_initplan_output_param`, `hash_ok_operator`), `prepjointree.c` (`pull_up_sublinks`).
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
//! ## Pull-up of EXISTS / IN into semi-joins (`pull_up_sublinks`) - optional optimization
//! For AND-ed WHERE conjuncts at the top level of a query block: `EXISTS (correlated simple SELECT ...)` ->
//! `Semi` join, `NOT EXISTS` -> `Anti` join, `x IN (SELECT y ...)` (uncorrelated or correlated, no
//! aggregates/limit) -> `Semi` join with qual `x = y`. NOT IN is never converted (NULL semantics).
//! The function may return the plan unchanged; correctness never depends on it.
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
//! * `pull_up_sublinks` does not convert anything (the contract allows it); see the function docs.
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{PgError, Result};
use crate::semijoin::keeps_a_row;
use pgarbor_types::keycodec::common_hash_type;
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range};
use pgarbor_sql::ir::{
    BoolOp, BoundExpr, BoundQuery, DistinctSpec, ExprKind, FrameBound, OpExpr, OpRef, OuterRef, OutputColumn, QueryBody, RowExpr, SubLink, SubLinkKind,
    SubPlanRef, TargetEntry,
};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::compare::{is_hashable, is_orderable};
use pgarbor_types::{oids, TypeId};

use crate::context::{PlannerState, OUTER_AGG_RT};
use crate::logical::LogicalPlan;
use crate::plan::{ConflictPlanAction, KeyEq, NodeKind, OutCol, PlanNode, ProjectNode, SubPlanDef};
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
    if matches!(e.kind, ExprKind::Aggref(_) | ExprKind::WindowFunc(_)) {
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

/// Pull up top-level EXISTS/IN sub-links of `quals` into semi/anti joins on `plan` (module docs).
/// Returns the new plan and the quals that remain (including converted-away ones removed).
///
/// Not implemented as a rewrite: the contract marks the pull-up as optional and says the plan may be
/// returned unchanged. The conversion would need the sub-query's range table to be merged into the
/// outer level (rt indexes are per level and must not be mixed in one `LogicalPlan`), which is not
/// done in this version. The quals are returned as given, so the sub-links are planned as sub-plans.
pub fn pull_up_sublinks(st: &mut PlannerState, plan: LogicalPlan, quals: Vec<BoundExpr>) -> Result<(LogicalPlan, Vec<BoundExpr>)> {
    let _ = st;
    Ok((plan, quals))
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
    if kind == SubLinkKind::Exists && !is_initplan {
        if let Some(simple_exists) = &tested {
            if let Some(hashed_any) = try_exists_to_any(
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
        }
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

/// Sentinel parameter number standing for the sub-plan's output column while simplifying an
/// `ANY`/`ALL` test expression with an inlinable SQL operator (PG `convert_testexpr` +
/// `eval_const_expressions`). User parameters are 1-based, so `0` never collides.
const SUBLINK_TEST_PARAM: u32 = 0;

/// Simplify a single-column `ANY`/`ALL` test expression when its operator is backed by an
/// inlinable SQL function (PG `subselect.c` `testexpr_is_hashable` after function inlining).
///
/// Rewrites `test op param` to `(lhs, new_op)` when inlining yields `lhs new_op param` (or an
/// `AND` of identical non-volatile copies) with `param` only on the RHS. Flipped or asymmetric
/// expressions are left untouched so hashing is abandoned without inverting operator order.
fn simplify_quantified_test(
    st: &PlannerState,
    test: Option<&BoundExpr>,
    ops: &[OpRef],
    root: &PlanNode,
) -> Result<(Option<(BoundExpr, OpRef)>, Option<BoundExpr>)> {
    let (Some(test_expr), [op], [col]) = (test, ops, root.out.as_slice()) else {
        return Ok((None, None));
    };
    if op.proc < pgarbor_common::FIRST_NORMAL_OID {
        return Ok((None, None));
    }
    let param = BoundExpr::new(ExprKind::Param(SUBLINK_TEST_PARAM), col.ty);
    let op_expr = OpExpr { op: op.clone(), args: vec![test_expr.clone(), param] };
    let Some(inlined) = crate::inline::simplify_operator(st.ctx, &op_expr, TypeId::BOOL, op.collation)? else {
        return Ok((None, None));
    };
    let conjuncts = crate::simplify::split_conjuncts(inlined.clone());
    let Some((first, rest)) = conjuncts.split_first() else {
        return Ok((None, Some(inlined)));
    };
    let multi = !rest.is_empty();
    let display = |keep: bool| keep.then_some(inlined.clone());
    if multi && !rest.iter().all(|c| c == first) {
        return Ok((None, display(true)));
    }
    let ExprKind::Op(inner) = &first.kind else {
        return Ok((None, display(true)));
    };
    if inner.args.len() != 2 {
        return Ok((None, display(true)));
    }
    let lhs = &inner.args[0];
    let rhs = &inner.args[1];
    let is_param = matches!(rhs.kind, ExprKind::Param(SUBLINK_TEST_PARAM));
    let leaks_param = lhs.any(&mut |x| matches!(x.kind, ExprKind::Param(SUBLINK_TEST_PARAM)));
    if !is_param || leaks_param {
        return Ok((None, display(true)));
    }
    if multi && (inner.op.volatility == Volatility::Volatile || lhs.volatility() == Volatility::Volatile) {
        return Ok((None, display(true)));
    }
    Ok((Some((lhs.clone(), inner.op.clone())), display(multi)))
}

/// `ANY`/`IN` may use a hash set when the sub-plan is uncorrelated, every operator is `=`, and the
/// tested values have the same type as the sub-plan output and an orderable (hashable) type.
fn hash_ok(st: &PlannerState, test: Option<&BoundExpr>, ops: &[OpRef], root: &PlanNode) -> Result<bool> {
    let test = match test {
        Some(t) => t,
        None => return Ok(false),
    };
    // Equal keys answer for an operator only if it is the strict, hashable equality of an operator class.
    let equality = |o: &OpRef| {
        let member = |method: IndexMethod, strategy| !st.ctx.env.families_of(o.op, method.am_oid(), strategy).is_empty();
        o.name == "="
            && o.strict
            && st.ctx.env.operator_info(o.op).is_none_or(|info| info.can_hash)
            && (member(IndexMethod::Btree, 3) || member(IndexMethod::Hash, 1))
    };
    if ops.is_empty() || !ops.iter().all(equality) {
        return Ok(false);
    }
    let lefts: Vec<&BoundExpr> = match &test.kind {
        ExprKind::Row(r) => r.args.iter().collect(),
        _ => vec![test],
    };
    if lefts.len() != ops.len() || lefts.len() != root.out.len() {
        return Ok(false);
    }
    for (left, col) in lefts.iter().zip(root.out.iter()) {
        let across = left.ty != col.ty && common_hash_type(left.ty, col.ty).is_some();
        if !across && !hashes(st.ctx.env, left.ty, col.ty)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Port of PG `convert_EXISTS_to_ANY` (`subselect.c:1789`): rewrite a simple correlated `EXISTS`
/// into an uncorrelated hashed `ANY` sub-query when every reference to the immediate outer query
/// level sits inside hashable equality conjuncts of `WHERE`.
fn convert_exists_to_any(st: &PlannerState, subselect: &BoundQuery) -> Result<Option<(BoundExpr, Vec<OpRef>, BoundQuery)>> {
    let QueryBody::Select(sel) = &subselect.body else { return Ok(None) };
    if !subselect.ctes.is_empty() || sel.from.is_empty() {
        return Ok(None);
    }
    let Some(where_expr) = sel.where_.clone() else { return Ok(None) };
    // Avoid side effects from nested sublinks and refuse volatile WHERE clauses (PG `contain_volatile_functions`).
    if where_expr.is_volatile_around_sublinks()
        || where_expr.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
    {
        return Ok(None);
    }
    let mut rest_sel = sel.clone();
    rest_sel.where_ = None;
    let mut outer_in_rest = false;
    walk_range(&mut rest_sel.range_table, 0, &mut |e, depth| {
        if matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth + 1) {
            outer_in_rest = true;
        }
        Ok(false)
    })?;
    for item in &mut rest_sel.from {
        walk_from(item, 0, &mut |e, depth| {
            if matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth + 1) {
                outer_in_rest = true;
            }
            Ok(false)
        })?;
    }
    if outer_in_rest {
        return Ok(None);
    }

    let hash_eq = |op: &OpRef| {
        let env = st.ctx.env;
        op.name == "="
            && env.operator_info(op.op).is_some_and(|info| info.can_hash)
            && (!env.families_of(op.op, IndexMethod::Btree.am_oid(), 3).is_empty()
                || !env.families_of(op.op, IndexMethod::Hash.am_oid(), 1).is_empty())
    };
    let has_level = |e: &BoundExpr, target: u32| -> Result<bool> {
        let mut found = false;
        walk_expr(&mut e.clone(), 0, &mut |n, depth| {
            if matches!(&n.kind, ExprKind::Column(c) if c.levels_up == depth + target) {
                found = true;
            }
            Ok(false)
        })?;
        Ok(found)
    };
    let has_outer_agg_or_grouping = |e: &BoundExpr| -> Result<bool> {
        let mut found = false;
        walk_expr(&mut e.clone(), 0, &mut |n, depth| {
            match &n.kind {
                ExprKind::Aggref(a) if a.levels_up > depth => found = true,
                ExprKind::Grouping(_) => found = true,
                _ => {}
            }
            Ok(false)
        })?;
        Ok(found)
    };

    let mut leftargs: Vec<BoundExpr> = Vec::new();
    let mut rightargs: Vec<BoundExpr> = Vec::new();
    let mut ops: Vec<OpRef> = Vec::new();
    let mut new_where: Vec<BoundExpr> = Vec::new();

    for q in crate::simplify::split_conjuncts(where_expr) {
        if let ExprKind::Op(o) = &q.kind
            && o.args.len() == 2
            && hash_eq(&o.op)
        {
            let lhs = &o.args[0];
            let rhs = &o.args[1];
            if has_level(lhs, 1)? {
                leftargs.push(lhs.clone());
                rightargs.push(rhs.clone());
                ops.push(o.op.clone());
                continue;
            }
            if has_level(rhs, 1)? {
                let Some(comm_oid) = st.ctx.env.operator_info(o.op.op).map(|i| i.commutator).filter(|&c| c != 0) else {
                    return Ok(None);
                };
                let Some(comm_op) = crate::index::op_ref(st.ctx.env, comm_oid, o.op.collation) else {
                    return Ok(None);
                };
                if !hash_eq(&comm_op) {
                    return Ok(None);
                }
                leftargs.push(rhs.clone());
                rightargs.push(lhs.clone());
                ops.push(comm_op);
                continue;
            }
        }
        new_where.push(q);
    }

    if leftargs.is_empty() {
        return Ok(None);
    }
    for e in new_where.iter().chain(rightargs.iter()) {
        if has_level(e, 1)? || has_outer_agg_or_grouping(e)? {
            return Ok(None);
        }
    }
    // Every pulled-up outer expression must refer strictly to the enclosing level (never the inner
    // subquery) and only to range entries registered as tables at `st.cur_level`. This also
    // ensures `VALUES (EXISTS(...))` cell expressions in `planner.rs` are never converted where
    // NULL and FALSE are distinguishable.
    let mut lowered_lefts = Vec::with_capacity(leftargs.len());
    for mut l in leftargs {
        if has_level(&l, 0)? {
            return Ok(None);
        }
        let mut ok = true;
        let mut seen_cur_table = false;
        l = l.transform(&mut |mut n: BoundExpr| -> Result<BoundExpr> {
            match &mut n.kind {
                ExprKind::Column(c) => {
                    if c.levels_up == 0 {
                        ok = false;
                    } else {
                        c.levels_up -= 1;
                        if c.levels_up == 0 {
                            if st.range_tables.contains_key(&(st.cur_level, c.rt_index)) {
                                seen_cur_table = true;
                            } else {
                                ok = false;
                            }
                        }
                    }
                }
                ExprKind::Aggref(a) => {
                    if a.levels_up == 0 {
                        ok = false;
                    } else {
                        a.levels_up -= 1;
                    }
                }
                ExprKind::WindowFunc(_) | ExprKind::Grouping(_) => ok = false,
                _ => {}
            }
            Ok(n)
        })?;
        if !ok || !seen_cur_table {
            return Ok(None);
        }
        lowered_lefts.push(l);
    }

    let mut any_query = subselect.clone();
    let output: Vec<OutputColumn> = rightargs
        .iter()
        .enumerate()
        .map(|(i, e)| OutputColumn { name: format!("col{}", i + 1), ty: e.ty, origin: None })
        .collect();
    let target_list: Vec<TargetEntry> = rightargs
        .into_iter()
        .enumerate()
        .map(|(i, expr)| TargetEntry { expr, name: format!("col{}", i + 1), junk: false, origin: None })
        .collect();
    any_query.output = output;
    if let QueryBody::Select(sel) = &mut any_query.body {
        sel.target_list = target_list;
        sel.where_ = crate::semijoin::conjunction(new_where);
    }

    let test = if lowered_lefts.len() == 1 {
        lowered_lefts.pop().ok_or_else(|| PgError::internal("missing EXISTS-to-ANY leftarg"))?
    } else {
        BoundExpr::new(
            ExprKind::Row(Box::new(RowExpr {
                args: lowered_lefts,
                names: Vec::new(),
                explicit_cast: false,
                join_alias: None,
                version: None,
            })),
            TypeId::of(oids::RECORD),
        )
    };
    Ok(Some((test, ops, any_query)))
}

/// Estimate outer probe count for comparing correlated `EXISTS` against a hashed `ANY` subplan.
fn estimate_exists_probes(st: &PlannerState, test: &BoundExpr, sibling_quals: &[BoundExpr]) -> Result<f64> {
    let mut rts: Vec<u32> = Vec::new();
    test.walk(&mut |n| {
        if let ExprKind::Column(c) = &n.kind
            && c.levels_up == 0
            && !rts.contains(&c.rt_index)
        {
            rts.push(c.rt_index);
        }
        true
    });
    if let [rt] = rts.as_slice()
        && let Some(&oid) = st.range_tables.get(&(st.cur_level, *rt))
        && let Some(rel) = st.ctx.env.snapshot().relation(oid)
    {
        let quals: Vec<BoundExpr> = sibling_quals
            .iter()
            .filter(|q| {
                !q.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
                    && crate::pushdown::expr_relids(q) == [*rt]
            })
            .cloned()
            .collect();
        let table = crate::plan::TableRef {
            oid,
            schema: String::new(),
            name: rel.name.clone(),
            alias: rel.name.clone(),
            ncols: rel.columns.len() as u32,
            col_types: rel.columns.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.type_id }).collect(),
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let scan = crate::logical::LogicalScan {
            rt_index: *rt,
            source: crate::logical::ScanSource::Table { table, is_virtual: oid < 16384 },
            quals,
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        return Ok(crate::cost::estimate_scan_rows(st, &scan)?.max(1.0));
    }
    let mut rows = 0.0_f64;
    for &rt in &rts {
        if let Some(&oid) = st.range_tables.get(&(st.cur_level, rt)) {
            if let Some(rel) = crate::relstats::RelEstimate::of(st, oid)? {
                rows = rows.max(rel.tuples);
            }
        }
    }
    if rows <= 0.0 {
        rows = st.ctx.options.default_table_rows;
    }
    for q in sibling_quals {
        if q.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))) {
            continue;
        }
        let relids = crate::pushdown::expr_relids(q);
        if !relids.is_empty() && relids.iter().all(|rt| rts.contains(rt)) {
            rows *= crate::cost::selectivity(q)?;
        }
    }
    Ok(rows.max(1.0))
}

/// Try converting a simple correlated `EXISTS` into an uncorrelated hashed `ANY` `SubPlan`.
/// Returns `Ok(Some(expr))` only when conversion succeeds, is hash-safe, fits `hash_mem`, and is
/// strictly cheaper than per-row `EXISTS` probing.
fn try_exists_to_any(
    st: &mut PlannerState,
    simple_exists: &BoundQuery,
    exists_root: &PlanNode,
    exists_args: &[BoundExpr],
    exists_volatility: Volatility,
    ty: TypeId,
    sibling_quals: &[BoundExpr],
) -> Result<Option<BoundExpr>> {
    let Some((any_test, any_ops, any_query)) = convert_exists_to_any(st, simple_exists)? else {
        return Ok(None);
    };
    let saved_subplans_len = st.subplans.len();
    let saved_plan_num = st.next_plan_num;
    let saved_initplan_cost = st.initplan_cost;
    let saved_converted_len = st.converted.len();
    let around = st.level_stack.clone();
    if around.last() != Some(&st.cur_level) {
        st.level_stack.push(st.cur_level);
    }
    let planned = planner::plan_query_share(&mut *st, &any_query, 0.0);
    st.level_stack = around;
    st.initplan_cost = saved_initplan_cost;
    st.converted.truncate(saved_converted_len);
    let any_root_res = planned;
    let Ok(mut any_root) = any_root_res else {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    };
    if st.subplans.len() != saved_subplans_len {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    let mut any_corr = Correlation::default();
    correlate_body(st, &mut any_root, &mut any_corr)?;
    if !any_corr.args.is_empty()
        || !hash_ok(st, Some(&any_test), &any_ops, &any_root)?
    {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    let mem_bytes = any_root.est.rows.max(1.0) * f64::from(any_root.est.width.max(8));
    if mem_bytes > st.ctx.options.hash_mem {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    let outer_rows = estimate_exists_probes(st, &any_test, sibling_quals)?;
    let exists_per_probe = exists_root.est.startup_cost
        + (exists_root.est.total_cost - exists_root.est.startup_cost) / exists_root.est.rows.max(1.0);
    let exists_total = outer_rows * exists_per_probe;
    let hash_build = any_root.est.total_cost + crate::cost::CPU_OPERATOR_COST * any_root.est.rows;
    let hash_per_probe = crate::cost::CPU_OPERATOR_COST * any_ops.len() as f64;
    let hash_total = hash_build + outer_rows * hash_per_probe;
    if hash_total >= exists_total {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    // Mirror PG 18.7 `AlternativeSubPlan` numbering: EXISTS claimed `saved_plan_num`, hashed ANY gets the next slot.
    st.next_plan_num = saved_plan_num + 1;
    let plan_num = st.next_plan_num;
    st.next_plan_num += 1;
    crate::initplans::note_subplan(st, SubLinkKind::Any, true, &any_root.est);
    let id = st.subplans.len() as u32;
    st.subplans.push(SubPlanDef {
        id,
        plan_num,
        kind: SubLinkKind::Any,
        plan: any_root,
        n_params: 0,
        is_initplan: true,
        volatility: any_corr.volatility,
    });
    // Retain the EXISTS alternative lazily so partitioned child scans with few rows can switch back
    // to `EXISTS(SubPlan N)` (`subselect:1138`) without adding dead subplans on unpartitioned tables.
    st.alt_subplans.insert(
        id,
        crate::context::AltSubPlan {
            exists_def: SubPlanDef {
                id: 0,
                plan_num: saved_plan_num,
                kind: SubLinkKind::Exists,
                plan: exists_root.clone(),
                n_params: exists_args.len() as u32,
                is_initplan: false,
                volatility: exists_volatility,
            },
            exists_args: exists_args.to_vec(),
            exists_per_probe,
            hash_build,
            hash_per_probe,
            assigned_exists_id: None,
        },
    );
    let sub = SubPlanRef {
        plan_id: id,
        kind: SubLinkKind::Any,
        test: Some(Box::new(any_test)),
        ops: any_ops,
        eq_ops: Vec::new(),
        args: Vec::new(),
        use_hash: true,
        unknown_eq_false: true,
    };
    Ok(Some(BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty)))
}

/// Whether a hash table of values of type `column` answers for a test value of type `test`.
pub(crate) fn hashes(env: &pgarbor_catalog::CatalogEnv, test: TypeId, column: TypeId) -> Result<bool> {
    // A hashed set compares key bytes; records are compared by their `=` operator, row by row.
    Ok(test.oid == column.oid && test.oid != oids::RECORD && is_orderable(env, test)? && is_hashable(env, test)?)
}

// ---------------------------------------------------------------------------------------------
// Correlation
// ---------------------------------------------------------------------------------------------

/// Result of rewriting the references of one sub-plan body.
pub(crate) struct Correlation {
    /// `(levels_up, rt_index, attnum)` of each parameter as the body's own level writes it.
    keys: Vec<(u32, u32, i16)>,
    /// Parameter values, in the owning level's terms (`Column{levels_up: k - 1}` for `Column{levels_up: k}`).
    pub(crate) args: Vec<BoundExpr>,
    /// Worst volatility of the body's expressions.
    pub(crate) volatility: Volatility,
}

impl Default for Correlation {
    fn default() -> Self {
        Correlation { keys: Vec::new(), args: Vec::new(), volatility: Volatility::Immutable }
    }
}

/// Rewrite every outer `Column` of the sub-plan tree `root` into a parameter (module docs, step 2).
/// The trees of a body that has two share `corr`.
pub(crate) fn correlate_body(st: &PlannerState, root: &mut PlanNode, corr: &mut Correlation) -> Result<()> {
    let root_level = root.level;
    // Levels of derived tables and WITH queries inside the sub-query itself are not outer levels.
    correlate_tree(root, &|level, levels_up| st.levels_out(level, root_level, levels_up), corr)
}

/// [`correlate_body`]; `out` tells how many levels out of the root's a column of a node's level is (0: not outside).
fn correlate_tree(root: &mut PlanNode, out: &dyn Fn(u32, u32) -> u32, corr: &mut Correlation) -> Result<()> {
    let Correlation { keys, args, volatility } = corr;
    visit_node_exprs_mut(root, 0, &mut |x: &mut BoundExpr, level: u32, loops: u32| -> Result<()> {
        let taken = std::mem::replace(x, BoundExpr::bool_const(false));
        let rewritten = taken.transform(&mut |n: BoundExpr| -> Result<BoundExpr> { correlate_column(n, &|levels_up| out(level, levels_up), loops, keys, args) })?;
        let v = rewritten.volatility();
        if v > *volatility {
            *volatility = v;
        }
        *x = rewritten;
        Ok(())
    })
}

/// Replace one reference to a column outside the sub-query by a parameter reference (other expressions
/// are returned as is). `out` maps its `levels_up` to the levels out of the sub-query's own, and the expression sits
/// on the inner side of `loops` nested loops, each of which puts its own parameters before the sub-plan's.
fn correlate_column(
    n: BoundExpr,
    out: &dyn Fn(u32) -> u32,
    loops: u32,
    keys: &mut Vec<(u32, u32, i16)>,
    args: &mut Vec<BoundExpr>,
) -> Result<BoundExpr> {
    let col = match &n.kind {
        ExprKind::Column(c) => Some((*c, out(c.levels_up))),
        _ => None,
    };
    let (c, levels) = match col {
        Some((c, levels)) if levels > 0 => (c, levels),
        _ => return Ok(n),
    };
    let key = (levels, c.rt_index, c.attnum);
    let index = match keys.iter().position(|k| *k == key) {
        Some(i) => i,
        None => {
            keys.push(key);
            args.push(BoundExpr::column(key.0 - 1, c.rt_index, c.attnum, n.ty));
            keys.len() - 1
        }
    };
    let ty = n.ty;
    Ok(BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: loops, index: index as u32 }), ty))
}

// ---------------------------------------------------------------------------------------------
// Generic walk over every expression of a plan tree (node-owned expressions only; sub-plan bodies
// stored in `Plan::subplans` are separate trees and are not visited).
// ---------------------------------------------------------------------------------------------

/// Apply `f` to every expression stored in `node` (and its descendants): node fields, planner scratch
/// `vars` and `ordering`. `f` also gets the query level of the node and the number of nested loops whose
/// inner side holds it (`loops` for `node` itself).
fn visit_node_exprs_mut(
    node: &mut PlanNode,
    loops: u32,
    f: &mut dyn FnMut(&mut BoundExpr, u32, u32) -> Result<()>,
) -> Result<()> {
    let level = node.level;
    let own = &mut |e: &mut BoundExpr| f(e, level, loops);
    visit_kind_exprs_mut(&mut node.kind, own)?;
    visit_vec(&mut node.vars, own)?;
    for k in node.ordering.iter_mut() {
        own(&mut k.expr)?;
    }
    for (child, loops) in node.children_mut_in_loops(loops) {
        visit_node_exprs_mut(child, loops, f)?;
    }
    Ok(())
}

fn visit_vec(v: &mut [BoundExpr], f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    for e in v.iter_mut() {
        f(e)?;
    }
    Ok(())
}

fn visit_opt(e: &mut Option<BoundExpr>, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    if let Some(x) = e {
        f(x)?;
    }
    Ok(())
}

fn visit_sort_keys(keys: &mut [crate::plan::SortKeySpec], f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    for k in keys.iter_mut() {
        f(&mut k.expr)?;
    }
    Ok(())
}

fn visit_frame_bound(b: &mut FrameBound, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => f(e),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => Ok(()),
    }
}

/// The expressions of one node kind (exhaustive over `NodeKind`; children are visited by the caller).
fn visit_kind_exprs_mut(kind: &mut NodeKind, f: &mut dyn FnMut(&mut BoundExpr) -> Result<()>) -> Result<()> {
    match kind {
        NodeKind::Gather(n) => {
            for k in n.merge.iter_mut() {
                f(&mut k.expr)?;
            }
        }
        NodeKind::Result(n) => {
            visit_vec(&mut n.exprs, f)?;
            visit_opt(&mut n.one_time_filter, f)?;
        }
        NodeKind::SeqScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e)?;
            }
            if let Some(tid) = &mut n.tid {
                for v in tid.values_mut() {
                    f(v)?;
                }
                visit_vec(&mut tid.conds, f)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::IndexScan(n) => {
            for k in n.bounds.eq.iter_mut() {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => f(e)?,
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &mut n.bounds.lower {
                f(&mut r.value)?;
            }
            if let Some(r) = &mut n.bounds.upper {
                f(&mut r.value)?;
            }
            if let Some(m) = &mut n.method {
                for value in m.values_mut() {
                    f(value)?;
                }
                visit_vec(&mut m.order_by, f)?;
            }
            visit_vec(&mut n.index_cond, f)?;
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapHeapScan(n) => {
            visit_vec(&mut n.recheck, f)?;
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapIndexScan(n) => {
            let bounds = n.bounds.iter_mut().flat_map(|b| b.values_mut());
            for value in n.probes.iter_mut().filter_map(|p| p.test.value_mut()).chain(bounds) {
                f(value)?;
            }
            visit_vec(&mut n.index_cond, f)?;
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => visit_opt(&mut n.filter, f)?,
        NodeKind::VirtualScan(n) => {
            for (_, e) in n.eq_filters.iter_mut() {
                f(e)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::ValuesScan(n) => {
            for row in n.rows.iter_mut() {
                visit_vec(row, f)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::FunctionScan(n) => {
            for item in n.funcs.iter_mut() {
                f(&mut item.expr)?;
            }
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::CteScan(n) => {
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::WorkTableScan(n) => {
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::TransitionScan(n) => {
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::Filter(n) => {
            f(&mut n.predicate)?;
        }
        NodeKind::Project(n) => {
            visit_vec(&mut n.exprs, f)?;
        }
        NodeKind::BindCtes(n) => {
            for bind in &mut n.binds {
                visit_vec(&mut bind.params, f)?;
            }
        }
        NodeKind::ProjectSet(n) => {
            visit_vec(&mut n.exprs, f)?;
        }
        NodeKind::NestedLoop(n) => {
            visit_opt(&mut n.qual, f)?;
            visit_vec(&mut n.inner_params, f)?;
        }
        NodeKind::HashJoin(n) => {
            visit_vec(&mut n.outer_keys, f)?;
            visit_vec(&mut n.inner_keys, f)?;
            visit_opt(&mut n.qual, f)?;
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter_mut() {
                f(&mut k.expr)?;
            }
            for k in n.right_keys.iter_mut() {
                f(&mut k.expr)?;
            }
            visit_opt(&mut n.qual, f)?;
        }
        NodeKind::Aggregate(n) => {
            visit_vec(&mut n.group_keys, f)?;
            for agg in n.aggs.iter_mut() {
                visit_vec(&mut agg.args, f)?;
                visit_vec(&mut agg.direct_args, f)?;
                visit_opt(&mut agg.filter, f)?;
                visit_sort_keys(&mut agg.order_by, f)?;
            }
            visit_opt(&mut n.having, f)?;
        }
        NodeKind::WindowAgg(n) => {
            visit_vec(&mut n.partition_by, f)?;
            visit_sort_keys(&mut n.order_by, f)?;
            visit_frame_bound(&mut n.frame.start, f)?;
            visit_frame_bound(&mut n.frame.end, f)?;
            for call in n.funcs.iter_mut() {
                visit_vec(&mut call.args, f)?;
                visit_opt(&mut call.filter, f)?;
            }
            visit_opt(&mut n.run_condition, f)?;
            visit_opt(&mut n.filter, f)?;
        }
        NodeKind::Sort(n) => {
            visit_sort_keys(&mut n.keys, f)?;
        }
        NodeKind::Limit(n) => {
            visit_opt(&mut n.count, f)?;
            visit_opt(&mut n.offset, f)?;
            visit_sort_keys(&mut n.ties_keys, f)?;
        }
        NodeKind::ModifyTable(n) => {
            for (_, _, e) in n.target.checks.iter_mut() {
                f(e)?;
            }
            for w in n.target.wco.iter_mut() {
                f(&mut w.expr)?;
            }
            if let Some(ins) = &mut n.insert {
                for (_, e) in ins.defaults.iter_mut() {
                    f(e)?;
                }
                for (_, e) in ins.generated.iter_mut() {
                    f(e)?;
                }
                if let Some(conflict) = &mut ins.on_conflict {
                    if let ConflictPlanAction::DoUpdate { assignments, where_ } = &mut conflict.action {
                        for (_, e) in assignments.iter_mut() {
                            f(e)?;
                        }
                        visit_opt(where_, f)?;
                    }
                }
            }
            if let Some(upd) = &mut n.update {
                for (_, e) in upd.assignments.iter_mut() {
                    f(e)?;
                }
                for (_, e) in upd.generated.iter_mut() {
                    f(e)?;
                }
            }
            if let Some(mg) = &mut n.merge {
                for a in mg.actions.iter_mut() {
                    visit_opt(&mut a.condition, f)?;
                    match &mut a.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter_mut().chain(u.generated.iter_mut()) {
                                f(e)?;
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            visit_vec(values, f)?;
                            for (_, e) in spec.defaults.iter_mut().chain(spec.generated.iter_mut()) {
                                f(e)?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            visit_vec(&mut n.returning, f)?;
        }
        NodeKind::Memoize(n) => visit_vec(&mut n.keys, f)?,
        // Nodes whose only children are plan nodes (no expressions of their own).
        NodeKind::Append(n) => {
            visit_sort_keys(&mut n.merge, f)?;
            if let Some(prune) = &mut n.prune {
                prune.each_expr_mut(&mut |e| f(e))?;
            }
        }
        NodeKind::Distinct(_) | NodeKind::SetOp(_) | NodeKind::Materialize(_) | NodeKind::LockRows(_) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::plan::{OutCol, ResultNode};
    use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
    use pgarbor_catalog::model::relation::{Persistence, RelKind};
    use pgarbor_catalog::{testing, CatalogEnv};
    use pgarbor_common::{PgError, Result as PgResult};
    use pgarbor_sql::ir::{BoundQuery, BoundStatement};
    use pgarbor_types::context::IoConfig;

    const INT4: TypeId = TypeId::of(23);

    fn col(levels_up: u32, rt_index: u32, attnum: i16) -> BoundExpr {
        BoundExpr::column(levels_up, rt_index, attnum, INT4)
    }

    fn result_node(exprs: Vec<BoundExpr>) -> PlanNode {
        let out: Vec<OutCol> = exprs.iter().map(|_| OutCol { name: "c".to_string(), ty: INT4 }).collect();
        PlanNode::new(NodeKind::Result(ResultNode { exprs, one_time_filter: None, unscanned: Vec::new() }), out)
    }

    fn result_exprs(node: &PlanNode) -> Vec<BoundExpr> {
        match &node.kind {
            NodeKind::Result(r) => r.exprs.clone(),
            _ => Vec::new(),
        }
    }

    #[test]
    fn outer_columns_become_parameters() -> PgResult<()> {
        let mut root = result_node(vec![col(1, 1, 2), col(2, 3, 1), col(1, 1, 2), col(0, 1, 1)]);
        let mut corr = Correlation::default();
        correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
        assert_eq!(corr.args, vec![col(0, 1, 2), col(1, 3, 1)]);
        assert_eq!(corr.volatility, Volatility::Immutable);
        let exprs = result_exprs(&root);
        assert_eq!(exprs[0].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
        assert_eq!(exprs[1].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 1 }));
        assert_eq!(exprs[2].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
        assert!(matches!(&exprs[3].kind, ExprKind::Column(c) if c.levels_up == 0));
        Ok(())
    }

    #[test]
    fn references_under_a_nested_loop_skip_its_parameters() -> PgResult<()> {
        let nested_loop = |outer: PlanNode, inner: PlanNode| {
            let kind = NodeKind::NestedLoop(Box::new(crate::plan::NestedLoopNode {
                inner_unique: false,
                join_type: crate::plan::JoinType::Inner,
                outer,
                inner,
                qual: None,
                inner_params: Vec::new(),
            }));
            PlanNode::new(kind, Vec::new())
        };
        let scan = |attnum| result_node(vec![col(1, 1, attnum)]);
        let mut root = nested_loop(scan(1), nested_loop(scan(2), scan(1)));
        let mut corr = Correlation::default();
        correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
        assert_eq!(corr.args, vec![col(0, 1, 1), col(0, 1, 2)]);
        let NodeKind::NestedLoop(top) = &root.kind else { return Err(PgError::internal("not a nested loop")) };
        let NodeKind::NestedLoop(low) = &top.inner.kind else { return Err(PgError::internal("not a nested loop")) };
        let seen: Vec<_> = [&top.outer, &low.outer, &low.inner].iter().map(|n| result_exprs(n)[0].kind.clone()).collect();
        let outer_ref = |levels_up, index| ExprKind::OuterRef(OuterRef { levels_up, index });
        assert_eq!(seen, vec![outer_ref(0, 0), outer_ref(1, 1), outer_ref(2, 0)]);
        Ok(())
    }

    #[test]
    fn nested_sub_plan_args_are_resolved() -> PgResult<()> {
        // A nested sub-plan inside the body whose argument refers to the owner's owner (levels_up 2
        // from the body): after this walk it refers to the owner (levels_up 1 -> parameter).
        let nested = BoundExpr::new(
            ExprKind::SubPlan(Box::new(SubPlanRef {
                plan_id: 0,
                kind: SubLinkKind::Exists,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                args: vec![col(2, 5, 3)],
                use_hash: false,
                unknown_eq_false: false,
            })),
            TypeId::BOOL,
        );
        let mut root = result_node(vec![nested]);
        let mut corr = Correlation::default();
        correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
        assert_eq!(corr.args, vec![col(1, 5, 3)]);
        let exprs = result_exprs(&root);
        match &exprs[0].kind {
            ExprKind::SubPlan(sp) => {
                assert_eq!(sp.args, vec![BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }), INT4)]);
            }
            other => return Err(PgError::internal(format!("unexpected kind {other:?}"))),
        }
        Ok(())
    }

    #[test]
    fn plain_expressions_are_untouched() -> PgResult<()> {
        let mut root = result_node(vec![BoundExpr::constant(pgarbor_types::Datum::Null, INT4)]);
        let mut corr = Correlation::default();
        correlate_tree(&mut root, &|_, levels_up| levels_up, &mut corr)?;
        assert!(corr.args.is_empty());
        assert_eq!(result_exprs(&root)[0].kind, ExprKind::Const(pgarbor_types::Datum::Null));
        Ok(())
    }

    fn table_spec(name: &str) -> CreateTableSpec {
        CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("a", INT4), ColumnSpec::new("d", INT4)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        }
    }

    /// Catalog with tables `t(a, d)` and `u(a, d)`.
    fn two_tables() -> PgResult<CatalogEnv> {
        let (mut kv, env) = testing::bootstrapped()?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("t")).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&table_spec("u")).map(|_| ()))?;
        Ok(env)
    }

    fn bind_query(env: &CatalogEnv, sql: &str) -> PgResult<BoundQuery> {
        let raw = pgarbor_sql::parse_one(sql)?;
        let ctx = pgarbor_sql::BindContext {
            env,
            session: pgarbor_sql::BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let out = pgarbor_sql::bind(&raw, &ctx)?;
        match out.statement {
            BoundStatement::Query(q) => Ok(*q),
            _ => Err(PgError::internal("test statement is not a query")),
        }
    }

    fn find_subplan(e: &BoundExpr) -> Option<&SubPlanRef> {
        let mut found: Option<&SubPlanRef> = None;
        e.walk(&mut |x| {
            if let ExprKind::SubPlan(sp) = &x.kind {
                if found.is_none() {
                    found = Some(&**sp);
                }
            }
            true
        });
        found
    }

    fn plan_ctx(env: &CatalogEnv) -> PlanContext<'_> {
        PlanContext {
            env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        }
    }

    #[test]
    fn scalar_uncorrelated_is_initplan() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select a from t where a = (select max(d) from u)")?;
        let e = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, e)?;
        let sp = match find_subplan(&out) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(st.subplans.len(), 1);
        assert!(st.subplans[0].is_initplan);
        assert!(sp.args.is_empty());
        Ok(())
    }

    #[test]
    fn sub_plan_keeps_the_collation_of_the_sub_link() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select (select max(d) from u)")?;
        let link = q.as_select().and_then(|s| s.target_list.first().map(|t| t.expr.clone()));
        let Some(link) = link else { return Err(PgError::internal("test query has no target")) };
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, link.collated(950))?;
        assert!(matches!(out.kind, ExprKind::SubPlan(_)));
        assert_eq!(out.collation, 950);
        Ok(())
    }

    #[test]
    fn correlated_scalar_has_one_arg() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select (select max(d) from u where u.a = t.a) from t")?;
        let sel = match q.as_select() {
            Some(s) => s,
            None => return Err(PgError::internal("test query is not a select")),
        };
        let e = sel.target_list[0].expr.clone();
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, e)?;
        let sp = match find_subplan(&out) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(sp.args.len(), 1);
        assert!(matches!(&sp.args[0].kind, ExprKind::Column(c) if c.levels_up == 0));
        assert_eq!(st.subplans[0].n_params, 1);
        assert!(!st.subplans[0].is_initplan);
        Ok(())
    }

    #[test]
    fn uncorrelated_in_is_hashed() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select a from t where a in (select d from u)")?;
        let e = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, e)?;
        let sp = match find_subplan(&out) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(sp.kind, SubLinkKind::Any);
        assert!(sp.use_hash);
        Ok(())
    }

    #[test]
    fn not_in_stays_a_sub_plan() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select a from t where a not in (select d from u)")?;
        let e = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, e)?;
        assert!(find_subplan(&out).is_some());
        assert_eq!(st.subplans.len(), 1);
        Ok(())
    }

    #[test]
    fn nested_correlation_passes_args_down() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select a from t where exists (select 1 from u where exists (select 1 from u as u2 where u2.a = t.a))")?;
        let e = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let ctx = plan_ctx(&env);
        let mut st = PlannerState::new(&ctx);
        let out = process_sublinks(&mut st, e)?;
        // Inner sub-plan is created first (id 0), the outer one second (id 1).
        assert_eq!(st.subplans.len(), 2);
        assert_eq!(st.subplans[0].n_params, 1);
        assert_eq!(st.subplans[1].n_params, 1);
        let sp = match find_subplan(&out) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(sp.plan_id, 1);
        assert!(matches!(&sp.args[0].kind, ExprKind::Column(c) if c.levels_up == 0));
        Ok(())
    }

    #[test]
    fn exists_in_or_converts_to_hashed_any_when_cheaper() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select a from t where (exists(select 1 from u where u.a = t.d) or d < 0)")?;
        let w = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let mut ctx = plan_ctx(&env);
        ctx.options.default_table_rows = 10_000.0;
        let mut st = PlannerState::new(&ctx);
        st.range_tables.insert((0, 1), 16384);
        let out = process_sublinks_in(&mut st, vec![w])?;
        let sp = match find_subplan(&out[0]) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(sp.kind, SubLinkKind::Any);
        assert!(sp.use_hash);
        assert!(sp.args.is_empty());
        assert_eq!(st.subplans.len(), 1);
        assert_eq!(st.subplans[0].plan_num, 1);
        assert!(st.subplans[0].is_initplan);
        Ok(())
    }

    #[test]
    fn not_exists_converts_to_hashed_any_with_unknown_eq_false() -> PgResult<()> {
        let env = two_tables()?;
        let q = bind_query(&env, "select a from t where not exists(select 1 from u where u.a = t.d)")?;
        let w = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let mut ctx = plan_ctx(&env);
        ctx.options.default_table_rows = 10_000.0;
        let mut st = PlannerState::new(&ctx);
        st.range_tables.insert((0, 1), 16384);
        let out = process_sublinks_in(&mut st, vec![w])?;
        let sp = match find_subplan(&out[0]) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(sp.kind, SubLinkKind::Any);
        assert!(sp.use_hash);
        assert!(sp.unknown_eq_false);
        assert_eq!(st.subplans[0].plan_num, 1);
        Ok(())
    }

    #[test]
    fn exists_with_selective_sibling_keeps_exists() -> PgResult<()> {
        // With an index on `u(a)`, probing EXISTS ~50 times (10_000 * DEFAULT_EQ_SEL) is cheaper
        // than scanning all 10_000 rows of `u` to build a hash table.
        let (mut kv, env) = testing::bootstrapped()?;
        let pk_spec = |name: &str| {
            let mut spec = table_spec(name);
            spec.columns[0].not_null = Some(None);
            spec.constraints.push(pgarbor_catalog::ddl::spec::ConstraintSpec::new(
                pgarbor_catalog::ddl::spec::ConstraintSpecKind::PrimaryKey {
                    columns: vec!["a".to_string()],
                    include: Vec::new(),
                },
            ));
            spec
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&pk_spec("t")).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&pk_spec("u")).map(|_| ()))?;
        let q = bind_query(&env, "select a from t where (exists(select 1 from u where u.a = t.d) or d < 0) and a = 1")?;
        let w = match q.as_select().and_then(|s| s.where_.clone()) {
            Some(e) => e,
            None => return Err(PgError::internal("test query has no WHERE")),
        };
        let quals = crate::simplify::split_conjuncts(w);
        let mut ctx = plan_ctx(&env);
        ctx.options.default_table_rows = 10_000.0;
        let mut st = PlannerState::new(&ctx);
        st.range_tables.insert((0, 1), 16384);
        let out = process_sublinks_in(&mut st, quals)?;
        let sp = match out.iter().find_map(find_subplan) {
            Some(sp) => sp,
            None => return Err(PgError::internal("no SubPlan produced")),
        };
        assert_eq!(sp.kind, SubLinkKind::Exists);
        assert!(!sp.use_hash);
        Ok(())
    }

    fn bogus_int8_text_env(body: &str) -> PgResult<(CatalogEnv, pgarbor_common::Oid)> {
        use pgarbor_catalog::model::{ArgMode, FuncArg, FuncKind, FuncVolatility, Function};
        let (mut kv, env) = testing::bootstrapped()?;
        let int8_tbl = CreateTableSpec {
            namespace: 2200,
            name: "int8_tbl".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("q1", TypeId::INT8), ColumnSpec::new("q2", TypeId::INT8)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let inner_text = CreateTableSpec {
            namespace: 2200,
            name: "inner_text".to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new("c1", TypeId::TEXT)],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let f = Function {
            oid: 0,
            name: "bogus_int8_text_eq".into(),
            namespace: 2200,
            owner: 10,
            language: 14,
            kind: FuncKind::Function,
            volatility: FuncVolatility::Volatile,
            strict: false,
            leakproof: false,
            security_definer: false,
            parallel: b'u',
            ret: TypeId::BOOL.oid,
            retset: false,
            cost: 100.0,
            rows: 0.0,
            args: vec![
                FuncArg { name: String::new(), type_oid: TypeId::INT8.oid, mode: ArgMode::In, default: None },
                FuncArg { name: String::new(), type_oid: TypeId::TEXT.oid, mode: ArgMode::In, default: None },
            ],
            support: 0,
            config: Vec::new(),
            body: body.into(),
            probin: None,
            sql_body: None,
            extensions: Vec::new(),
            acl: None,
            depends_on: Vec::new(),
        };
        let mut fn_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
            use pgarbor_types::names::TypeName;
            t.create_table(&int8_tbl)?;
            t.create_table(&inner_text)?;
            fn_oid = t.create_function(&f, false)?;
            let qn = |name: &str| QName { schema: Some("public".to_string()), name: name.to_string() };
            let tn = |name: &str| TypeName {
                schema: None,
                name: name.to_string(),
                quoted: false,
                typmods: Vec::new(),
                deferred_typmod: None,
                array_dims: 0,
                interval_range: None,
            };
            let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
            let defs = vec![
                def("procedure", Some(DefVal::Oper(qn("bogus_int8_text_eq")))),
                def("leftarg", Some(DefVal::Type { tn: tn("int8"), setof: false, qname: None })),
                def("rightarg", Some(DefVal::Type { tn: tn("text"), setof: false, qname: None })),
            ];
            t.create_operator(&qn("="), &defs)?;
            Ok(())
        })?;
        Ok((env, fn_oid))
    }

    #[test]
    fn inlined_any_operator_cases() -> PgResult<()> {
        let bind_ctx_settings = || {
            let (_kv, dummy) = testing::bootstrapped()?;
            Ok(crate::inline::BodySettings::from(pgarbor_sql::BindContext {
                env: &dummy,
                session: pgarbor_sql::BindSession { database: "postgres".into() },
                io_config: IoConfig::default(),
                statement_timestamp: 0,
                declared_params: Vec::new(),
                transform_null_equals: false,
            }))
        };
        let explain = |body: &str| -> PgResult<(SubPlanRef, pgarbor_common::Oid, Vec<String>)> {
            let (env, fn_oid) = bogus_int8_text_env(body)?;
            let q = bind_query(&env, "select * from int8_tbl where q1 in (select c1 from inner_text)")?;
            let w = q.as_select().and_then(|s| s.where_.clone()).ok_or_else(|| PgError::internal("missing WHERE"))?;
            let ctx = PlanContext {
                env: &env,
                param_types: Vec::new(),
                param_values: None,
                options: PlanOptions { for_explain: true, ..PlanOptions::default() },
                rows_written: None,
                notices: Default::default(),
                functions: crate::inline::FunctionInlining::new(bind_ctx_settings),
            };
            let mut st = PlannerState::new(&ctx);
            let out = process_sublinks(&mut st, w)?;
            let sp = find_subplan(&out).cloned().ok_or_else(|| PgError::internal("missing SubPlan"))?;
            let plan = crate::planner::plan_statement(&BoundStatement::Query(Box::new(q)), &ctx)?;
            let sess = crate::explain_fmt::ExplainSession {
                planner: ctx.options.clone(),
                ..Default::default()
            };
            let lines = crate::explain::explain_plan(
                &plan,
                &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
                &sess,
            )?;
            Ok((sp, fn_oid, lines))
        };

        // Case 1: `$1::text = $2` inlines to `q1::text = param`, hashes with texteq.
        let (sp1, _, lines1) = explain("select $1::text = $2")?;
        assert!(sp1.use_hash, "expected hashed ANY for $1::text = $2, got {sp1:?}");
        assert!(sp1.ops[0].proc < pgarbor_common::FIRST_NORMAL_OID);
        assert_eq!(sp1.test.as_deref().map(|e| e.ty), Some(TypeId::TEXT));
        assert_eq!(
            lines1,
            vec![
                "Seq Scan on int8_tbl",
                "  Filter: (ANY ((q1)::text = (hashed SubPlan 1).col1))",
                "  SubPlan 1",
                "    ->  Seq Scan on inner_text",
            ],
            "unexpected Case 1 EXPLAIN: {lines1:?}"
        );

        // Case 2: `$1::text = $2 and $1::text = $2` hashes with texteq.
        let (sp2, _, lines2) = explain("select $1::text = $2 and $1::text = $2")?;
        assert!(sp2.use_hash, "expected hashed ANY for duplicated AND, got {sp2:?}");
        assert!(sp2.ops[0].proc < pgarbor_common::FIRST_NORMAL_OID);
        assert_eq!(sp2.test.as_deref().map(|e| e.ty), Some(TypeId::TEXT));
        assert!(lines2.iter().any(|l| l.contains("hashed SubPlan 1")), "unexpected Case 2 EXPLAIN: {lines2:?}");
        assert!(!lines2.iter().any(|l| l.contains("Materialize")), "unexpected Case 2 EXPLAIN: {lines2:?}");

        // Case 3: `$2 = $1::text` leaves subplan unhashed and keeps original operator order.
        let (sp3, fn3, lines3) = explain("select $2 = $1::text")?;
        assert!(!sp3.use_hash, "flipped operator must not hash: {sp3:?}");
        assert_eq!(sp3.ops[0].proc, fn3);
        assert!(lines3.iter().any(|l| l.contains("Materialize")), "unexpected Case 3 EXPLAIN: {lines3:?}");

        // Case 4: asymmetric AND leaves subplan unhashed and keeps original operator.
        let (sp4, fn4, lines4) = explain("select $1::text = $2 and $1::text <> $2")?;
        assert!(!sp4.use_hash, "asymmetric AND must not hash: {sp4:?}");
        assert_eq!(sp4.ops[0].proc, fn4);
        assert!(lines4.iter().any(|l| l.contains("Materialize")), "unexpected Case 4 EXPLAIN: {lines4:?}");
        Ok(())
    }

    #[test]
    fn null_lhs_quantified_sublink_materializes_and_prints_null_boolean() -> PgResult<()> {
        let env = two_tables()?;
        for (sql, want_prefix) in [
            ("select a from t where null::int in (select d from u)", "(ANY NULL::boolean)"),
            ("select a from t where coalesce(null::int, null::int) in (select d from u)", "(ANY NULL::boolean)"),
            ("select a from t where null::int = all (select d from u)", "(ALL NULL::boolean)"),
        ] {
            let q = bind_query(&env, sql)?;
            let ctx = PlanContext {
                env: &env,
                param_types: Vec::new(),
                param_values: None,
                options: PlanOptions { for_explain: true, ..PlanOptions::default() },
                rows_written: None,
                notices: Default::default(),
                functions: Default::default(),
            };
            let w = q.as_select().and_then(|s| s.where_.clone()).ok_or_else(|| PgError::internal("missing WHERE"))?;
            let mut st = PlannerState::new(&ctx);
            let out = process_sublinks(&mut st, w)?;
            let sp = find_subplan(&out).ok_or_else(|| PgError::internal("missing SubPlan"))?;
            assert!(!sp.use_hash, "expected unhashed subplan for {sql}");
            assert!(
                matches!(st.subplans[sp.plan_id as usize].plan.kind, NodeKind::Materialize(_)),
                "expected Materialize for {sql}, got {:?}",
                st.subplans[sp.plan_id as usize].plan.kind
            );
            assert_eq!(st.subplan_tests.get(&sp.plan_id), Some(&BoundExpr::null(TypeId::BOOL)));
            let plan = crate::planner::plan_statement(&BoundStatement::Query(Box::new(q)), &ctx)?;
            let sess = crate::explain_fmt::ExplainSession { planner: ctx.options.clone(), ..Default::default() };
            let lines = crate::explain::explain_plan(
                &plan,
                &pgarbor_sql::ir::ExplainOptions { costs: false, ..pgarbor_sql::ir::ExplainOptions::default() },
                &sess,
            )?;
            let joined = lines.join("\n");
            assert!(joined.contains(want_prefix), "missing {want_prefix} in:\n{joined}");
            assert!(joined.contains("Materialize"), "missing Materialize in:\n{joined}");
            assert!(!joined.contains("hashed SubPlan"), "unexpected hashed SubPlan in:\n{joined}");
        }
        Ok(())
    }
}
