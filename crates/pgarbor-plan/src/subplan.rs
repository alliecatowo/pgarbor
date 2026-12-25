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
use pgarbor_sql::ir::{BoundExpr, BoundQuery, DistinctSpec, QueryBody, ExprKind, FrameBound, OpRef, OuterRef, SubLink, SubLinkKind, SubPlanRef};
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
    if matches!(e.kind, ExprKind::Aggref(_) | ExprKind::WindowFunc(_)) {
        return Ok(e);
    }
    // Bottom-up: the `test` expression of a sub-link is already processed when the sub-link itself
    // is turned into a sub-plan (`map_children` visits `SubLink::test`).
    let collation = e.collation;
    sharing_row(st, row_comparison(&e), |st| {
        let BoundExpr { kind, ty, collation: own } = e.map_children(&mut |c| process_sublinks(&mut *st, c))?;
        let done = match kind {
            ExprKind::SubLink(sl) => make_subplan(st, *sl, ty)?,
            other => BoundExpr { kind: other, ty, collation: own },
        };
        Ok(done.keep_collation(collation))
    })
}

/// Does `e` hold a sub-select that is not a sub-plan yet?
pub(crate) fn has_sublink(e: &BoundExpr) -> bool {
    e.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_)))
}

/// [`process_sublinks`] for an expression over rows with the columns `vars`. Those are known by the expressions they are
/// the values of, so what is one of them stays as it is: `max((select x.a)) + 1` reads the result of the aggregate.
pub fn process_sublinks_over(st: &mut PlannerState, vars: &[BoundExpr], e: BoundExpr) -> Result<BoundExpr> {
    pgarbor_common::stack::check()?;
    if !has_sublink(&e) || vars.contains(&e) {
        return Ok(e);
    }
    sharing_row(st, row_comparison(&e), |st| {
        let BoundExpr { kind, ty, collation } = process_parts_over(st, vars, e)?;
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
    for e in exprs {
        out.push(process_sublinks(&mut *st, e)?);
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
    let ahead = std::mem::take(&mut st.planning_ahead);
    if !ahead && st.preplanned.is_empty() && !st.ctx.options.for_explain {
        return plan_sublink(st, sl, ty);
    }
    let written = BoundExpr::new(ExprKind::SubLink(Box::new(sl.clone())), ty);
    if !ahead {
        let level = st.cur_level;
        if let Some(found) = st.preplanned.iter().position(|(l, w, _)| *l == level && *w == written) {
            return Ok(st.preplanned.remove(found).2);
        }
    }
    let planned = plan_sublink(st, sl, ty);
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
fn plan_sublink(st: &mut PlannerState, mut sl: SubLink, ty: TypeId) -> Result<BoundExpr> {
    if sl.kind != SubLinkKind::Row {
        return plan_one_sublink(st, sl, ty);
    }
    let compared = sl.test.take();
    let query = std::sync::Arc::clone(&sl.subquery);
    let shared = st.row_shared.take();
    let mut sub = match &shared {
        Some(Some((planned, sub))) if *planned == query => sub.clone(),
        _ => {
            let BoundExpr { kind, .. } = plan_one_sublink(st, sl, TypeId::of(oids::RECORD))?;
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

fn plan_one_sublink(st: &mut PlannerState, sl: SubLink, ty: TypeId) -> Result<BoundExpr> {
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
    let planned = planner::plan_query_share(&mut *st, tested.as_ref().unwrap_or(&*subquery), fraction);
    st.level_stack = around;
    let mut root = planned?;
    let mut corr = Correlation::default();
    correlate_body(st, &mut root, &mut corr)?;
    // An aggregate this level evaluates for the sub-query is a result of its Aggregate node.
    for arg in &mut corr.args {
        let ExprKind::Column(c) = &arg.kind else { continue };
        let Some(index) = c.rt_index.checked_sub(OUTER_AGG_RT).filter(|_| c.levels_up == 0) else { continue };
        *arg = st
            .outer_aggs
            .get(index as usize)
            .cloned()
            .ok_or_else(|| PgError::internal("aggregate of an enclosing query was not collected"))?;
    }
    let n_params = corr.args.len() as u32;
    // PG `build_subplan`: `splan->parParam` contains only parameters from the level that owns the sub-plan.
    // A sub-plan whose parameters all come from enclosing levels is still an InitPlan (indirectly correlated).
    let unrelated = corr.args.iter().all(|a| matches!(&a.kind, ExprKind::Column(c) if c.levels_up > 0));
    let is_initplan = unrelated;
    let use_hash = kind == SubLinkKind::Any && unrelated && hash_ok(st, test.as_deref(), &ops, &root)?;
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
    st.subplans.push(SubPlanDef {
        id,
        plan_num,
        kind,
        plan: root,
        n_params,
        is_initplan,
        volatility: corr.volatility,
    });
    let sub = SubPlanRef { plan_id: id, kind, test, ops, eq_ops, args: corr.args, use_hash };
    Ok(BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty))
}

/// `ANY`/`IN` may use a hash set when the sub-plan is uncorrelated, every operator is `=`, and the
/// tested values have the same type as the sub-plan output and an orderable (hashable) type.
fn hash_ok(st: &PlannerState, test: Option<&BoundExpr>, ops: &[OpRef], root: &PlanNode) -> Result<bool> {
    let test = match test {
        Some(t) => t,
        None => return Ok(false),
    };
    // Equal keys answer for an operator only if it is the equality of an operator class: any other is called.
    let equality = |o: &OpRef| {
        let member = |method: IndexMethod, strategy| !st.ctx.env.families_of(o.op, method.am_oid(), strategy).is_empty();
        o.name == "=" && (member(IndexMethod::Btree, 3) || member(IndexMethod::Hash, 1))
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
}
