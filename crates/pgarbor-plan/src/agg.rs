//! Aggregation planning (PLN-07). PG references: `optimizer/plan/planner.c`
//! (`create_grouping_paths`, `consider_groupingsets_paths`, `make_partial_grouping_target`),
//! `plan/createplan.c` (`create_agg_plan`, `create_groupingsets_plan`), `util/clauses.c`
//! (`contain_agg_clause`), `plan/setrefs.c` (`set_upper_references` for aggregates),
//! `parse_agg.c`.
//!
//! ## Logical build (`build_aggregate`)
//! Called by `build::build_select` when `sel.has_aggs` or GROUP BY / HAVING is present:
//! * `group_exprs` = the grouping expressions: `sel.target_list[i].expr` for `i in group_by.exprs`
//!   (in that order); `grouping_sets` = `group_by.sets`.
//! * `aggrefs` = every distinct (structurally equal) `Aggref` with `levels_up == 0` found in the target
//!   list, HAVING and window definitions' expressions ([`collect_aggrefs`]).
//! * `having` = HAVING conjuncts; conjuncts of HAVING that reference NO aggregate and only grouping
//!   expressions are moved BELOW the aggregate as filters on the input (PG does this; result-equivalent
//!   for plain GROUP BY, NOT for grouping sets or `Plain` aggregation without GROUP BY... only when
//!   there is a GROUP BY and no grouping sets).
//! * Output `vars = group_exprs ++ aggrefs` (+ [`grouping_mask`] when there are grouping sets: every
//!   output slot has its var, so nodes that append columns to this row count them right, and setrefs
//!   finds the mask by that var).
//! * The query's target list is evaluated above (`Project`), where `Aggref` nodes and group-expression
//!   subtrees are matched to aggregate output slots by `setrefs`.
//!
//! ## Physical choice (`aggregate_paths`)
//! * No `group_exprs` and no sets -> `AggStrategy::Plain`.
//! * Over a scan of a stored table `Sorted` with a `Sort` when PG's costs favor it (`sorts_to_group`).
//! * Otherwise `Hashed` if `enable_hashagg`, every group key type is hashable (`compare::hash_datum`
//!   supports it) and there are no sets requiring sorted input; `Sorted` if the input is already ordered
//!   by the group keys (`PlanNode::ordering` prefix match), or hashing is disabled/impossible (insert a
//!   `Sort` on the keys; EXPLAIN shows `GroupAggregate`). Grouping sets: `Hashed`.
//! * `AggCall` construction from each `Aggref`: copy args/filter/order/distinct/star, `result_type = ty`,
//!   `arg_types` from the args.
//! * `Plain` aggregation over an empty input still yields one row; planner must not add a one-time
//!   false filter below it. A `Plain` aggregate with `LIMIT 0`... normal.
//! * Output `out`: names `group key` / aggregate names; estimates: groups = min(input rows,
//!   `cost::estimate_groups`).
//! * `ordering`: `Sorted` -> the group keys; `Hashed` -> none.
mod presorted;
mod rollup;
mod useless;

use std::rc::Rc;

use crate::paths::{Goal, Path, Rel};
use crate::plan::AppendNode;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_query};
use pgarbor_sql::ir::{Aggref, BoundExpr, BoundSelect, ColumnRef, ExprKind, GroupingExpr, SortExpr};
use pgarbor_types::anon_record::has_key_shape;
use pgarbor_types::{compare, oids, registry::base_type, TypeEnv, TypeId};

use crate::context::{PlannerState, FIXED_KEY_RT, OUTER_AGG_RT};
use crate::cte::{calls_volatile, declares_ctes};
use crate::cost;
use crate::join_size;
use crate::logical::{LogicalAggregate, LogicalFilter, LogicalNode, LogicalPlan};
use crate::plan::{AggCall, AggSplit, AggStrategy, AggregateNode, Estimate, GatherNode, NodeKind, OutCol, PlanNode, Prop, PropValue, Rollup, SortKeySpec};
use crate::pushdown;
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::wanted::Equal;
use crate::simplify::{simplify_expr, split_conjuncts};
use crate::subplan;

/// Distinct `Aggref` (level 0) expressions found in `exprs`, in first-appearance order.
pub fn collect_aggrefs(exprs: &[&BoundExpr]) -> Result<Vec<BoundExpr>> {
    let mut found: Vec<BoundExpr> = Vec::new();
    for e in exprs {
        let root: &BoundExpr = e;
        root.walk(&mut |n: &BoundExpr| match &n.kind {
            ExprKind::Aggref(a) => {
                // Only aggregates evaluated at this level; an aggregate's own arguments are never
                // scanned for nested aggregates (the binder rejects those).
                if a.levels_up == 0 && !found.contains(n) {
                    found.push(n.clone());
                }
                false
            }
            _ => true,
        });
    }
    Ok(found)
}

/// Take the aggregates that `sel` evaluates but that are written inside its sub-selects (PG
/// `SS_replace_correlation_vars` on an `Aggref` with `agglevelsup > 0`). Each call becomes a reference
/// to a column of this level ([`OUTER_AGG_RT`]), so it reaches the sub-plan as a parameter like any
/// correlated column; the returned calls, in this level's terms, belong on the level's Aggregate node.
pub fn lift_outer_aggregates(st: &mut PlannerState, sel: &mut BoundSelect) -> Result<Vec<BoundExpr>> {
    let mut lifted: Vec<(u32, BoundExpr)> = Vec::new();
    let mut with_inside = false;
    let mut visit = |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        match &e.kind {
            ExprKind::SubLink(link) if depth == 0 => with_inside = declares_ctes(&link.subquery),
            ExprKind::Aggref(a) if depth > 0 && a.levels_up == depth => {
                let ty = e.ty;
                let call = std::mem::replace(e, BoundExpr::null(ty));
                let call = simplify_expr(st, move_out(call, depth, with_inside)?)?;
                let index = match lifted.iter().find(|(_, known)| *known == call) {
                    Some((index, _)) => *index,
                    None => {
                        let index = u32::try_from(st.outer_aggs.len())
                            .map_err(|_| PgError::internal("too many aggregates of enclosing queries"))?;
                        st.outer_aggs.push(call.clone());
                        lifted.push((index, call));
                        index
                    }
                };
                *e = BoundExpr::column(depth, OUTER_AGG_RT + index, 1, ty);
                return Ok(true);
            }
            ExprKind::Grouping(g) if depth > 0 && g.levels_up == depth => {
                // Its arguments are positions in this level's GROUP BY, so only the level changes.
                let call = BoundExpr::new(ExprKind::Grouping(Box::new(GroupingExpr { levels_up: 0, ..(**g).clone() })), e.ty);
                let index = u32::try_from(st.outer_aggs.len())
                    .map_err(|_| PgError::internal("too many aggregates of enclosing queries"))?;
                st.outer_aggs.push(call);
                *e = BoundExpr::column(depth, OUTER_AGG_RT + index, 1, e.ty);
                return Ok(true);
            }
            _ => {}
        }
        Ok(false)
    };
    for t in &mut sel.target_list {
        walk_expr(&mut t.expr, 0, &mut visit)?;
    }
    if let Some(h) = &mut sel.having {
        walk_expr(h, 0, &mut visit)?;
    }
    for w in &mut sel.windows {
        for e in &mut w.partition_by {
            walk_expr(e, 0, &mut visit)?;
        }
        for k in &mut w.order_by {
            walk_expr(&mut k.expr, 0, &mut visit)?;
        }
    }
    Ok(lifted.into_iter().map(|(_, call)| call).collect())
}

/// Rewrite an aggregate call for the level `by` levels out, where all its outside references point.
fn move_out(mut call: BoundExpr, by: u32, with_inside: bool) -> Result<BoundExpr> {
    walk_expr(&mut call, 0, &mut |n: &mut BoundExpr, inner: u32| {
        match &mut n.kind {
            ExprKind::Column(c) if c.levels_up >= inner + by => c.levels_up -= by,
            ExprKind::Aggref(a) if a.levels_up >= inner + by => a.levels_up -= by,
            // A reference to a WITH query counts the WITH clauses in between, which the move may cross.
            ExprKind::SubLink(_) if with_inside => {
                return Err(PgError::unimplemented(
                    "SQL-13",
                    "sub-select in the arguments of an outer query's aggregate below a WITH clause",
                ));
            }
            _ => {}
        }
        Ok(false)
    })?;
    Ok(call)
}

/// Grouping sets leave a key NULL in the groups that do not have it. PG does that to the columns inside
/// the key, so a key without any, such as `now()` or `(SELECT 1)`, is NULL only where it is the grouping
/// target itself; the same expression anywhere else keeps its value (but not a bare column of an
/// enclosing query, nor a volatile or set-returning key). Such a target, and the window keys equal to
/// it, become a reference to a column of the groups ([`FIXED_KEY_RT`]). Elsewhere it is read from a row of the group, so it
/// is NULL in the one group that has none, that of the empty grouping set over no rows ([`read_fixed_keys`]).
pub fn name_fixed_keys(st: &mut PlannerState, sel: &mut BoundSelect) -> Result<()> {
    if sel.group_by.sets.is_none() {
        return Ok(());
    }
    let mut keys: Vec<BoundExpr> = Vec::with_capacity(sel.group_by.exprs.len());
    let mut by_target = sel.group_by.exprs.clone();
    by_target.sort_unstable();
    for idx in by_target {
        let Some(entry) = sel.target_list.get_mut(idx) else { continue };
        let e = &entry.expr;
        // Two targets that are equal expressions are two keys (PG tells them apart by sort group reference), so
        // each later one in the target list gets a name of its own. What reads the expression elsewhere takes the
        // first.
        let again = keys.contains(e);
        keys.push(e.clone());
        if e.contains_srf() || !again && (matches!(e.kind, ExprKind::Column(_)) || calls_volatile(e) || reads_row(e)?) {
            continue;
        }
        let index = u32::try_from(st.fixed_keys.len()).map_err(|_| PgError::internal("too many grouping keys"))?;
        let named = BoundExpr::column(0, FIXED_KEY_RT + index, 1, entry.expr.ty);
        let key = std::mem::replace(&mut entry.expr, named.clone());
        for w in sel.windows.iter_mut().filter(|_| !again) {
            for e in w.partition_by.iter_mut().chain(w.order_by.iter_mut().map(|k| &mut k.expr)) {
                if *e == key {
                    *e = named.clone();
                }
            }
        }
        st.fixed_keys.push(key);
    }
    Ok(())
}

/// `sel` with the grouping keys that read no row, where it uses them for something else than the key, as an aggregate that
/// is NULL over no rows (PG `substitute_grouped_columns` makes them columns of the grouped rows). `None` if it has none.
pub(crate) fn read_fixed_keys(st: &mut PlannerState, sel: &BoundSelect) -> Result<Option<BoundSelect>> {
    if !sel.group_by.sets.as_ref().is_some_and(|sets| sets.iter().any(Vec::is_empty)) {
        return Ok(None);
    }
    let mut keys: Vec<BoundExpr> = Vec::new();
    for idx in &sel.group_by.exprs {
        let Some(e) = sel.target_list.get(*idx).map(|t| &t.expr) else { continue };
        if !keys.contains(e) && !matches!(e.kind, ExprKind::Column(_)) && !e.contains_srf() && !calls_volatile(e) && !reads_row(e)? {
            keys.push(e.clone());
        }
    }
    if keys.is_empty() {
        return Ok(None);
    }
    let mut out = sel.clone();
    let mut found = false;
    const ANY_VALUE: u32 = 6291;
    let mut replace = |e: BoundExpr| match &e.kind {
        ExprKind::Aggref(_) | ExprKind::Grouping(_) | ExprKind::SubLink(_) if !keys.contains(&e) => Ok((e, false)),
        _ if keys.contains(&e) => {
            let aggref = Aggref {
                agg: ANY_VALUE,
                name: "any_value".into(),
                args: vec![e.clone()],
                direct_args: Vec::new(),
                kind: pgarbor_types::catalog_data::AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star: false,
                variadic: false,
                levels_up: 0,
            };
            let value = BoundExpr { kind: ExprKind::Aggref(Box::new(aggref)), ty: e.ty, collation: e.collation };
            found = true;
            if !st.fixed_values.iter().any(|(known, _)| *known == value) {
                st.fixed_values.push((value.clone(), e));
            }
            Ok((value, false))
        }
        _ => Ok((e, true)),
    };
    let is_key = |i: usize| sel.group_by.exprs.contains(&i);
    let targets = out.target_list.iter_mut().enumerate().filter(|(i, _)| !is_key(*i)).map(|(_, t)| &mut t.expr);
    for e in targets.chain(&mut out.having) {
        let own = std::mem::replace(e, BoundExpr::null(e.ty));
        *e = own.transform_down(&mut replace)?;
    }
    out.has_aggs |= found;
    Ok(found.then_some(out))
}

/// Whether `e` reads a column of its own query level, in a sub-select too.
fn reads_row(e: &BoundExpr) -> Result<bool> {
    let mut found = false;
    walk_expr(&mut e.clone(), 0, &mut |n: &mut BoundExpr, depth: u32| {
        found |= matches!(&n.kind, ExprKind::Column(c) if c.levels_up == depth);
        Ok(found)
    })?;
    Ok(found)
}

/// What the grouping key `e` computes from an input row.
pub fn key_expr<'e>(st: &'e PlannerState, e: &'e BoundExpr) -> &'e BoundExpr {
    let index = match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.rt_index < OUTER_AGG_RT => c.rt_index.checked_sub(FIXED_KEY_RT),
        _ => None,
    };
    index.and_then(|i| st.fixed_keys.get(i as usize)).unwrap_or(e)
}

/// Wrap `input` in a `LogicalAggregate` for `sel` (module docs "Logical build"). `lifted` are the
/// level's aggregates found by [`lift_outer_aggregates`].
pub fn build_aggregate(
    st: &mut PlannerState,
    input: LogicalPlan,
    sel: &BoundSelect,
    lifted: Vec<BoundExpr>,
) -> Result<LogicalPlan> {
    let mut group_exprs: Vec<BoundExpr> = Vec::with_capacity(sel.group_by.exprs.len());
    for &idx in &sel.group_by.exprs {
        let entry = sel
            .target_list
            .get(idx)
            .ok_or_else(|| PgError::internal("GROUP BY refers to a missing target list entry"))?;
        group_exprs.push(entry.expr.clone());
    }

    if let Some(sets) = &sel.group_by.sets {
        let group_types: Vec<_> =
            group_exprs.iter().map(|expr| base_type(st.ctx.env, expr.ty.oid)).collect();
        // PostgreSQL can use different strategies for different grouping sets. A set
        // containing both a sort-only bit string and a hash-only xid has no strategy.
        for set in sets {
            let mut has_sort_only = false;
            let mut has_hash_only = false;
            for &index in set {
                match group_types.get(index).copied() {
                    Some(oids::BIT | oids::VARBIT) => has_sort_only = true,
                    Some(oids::XID) => has_hash_only = true,
                    Some(_) => {}
                    None => return Err(PgError::internal("grouping set refers to a missing group key")),
                }
            }
            if has_sort_only && has_hash_only {
                return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "could not implement GROUP BY")
                    .with_detail("Some of the datatypes only support hashing, while others only support sorting."));
            }
        }
    }

    let mut exprs: Vec<&BoundExpr> = Vec::new();
    for t in &sel.target_list {
        exprs.push(&t.expr);
    }
    if let Some(h) = &sel.having {
        exprs.push(h);
    }
    for w in &sel.windows {
        exprs.extend(w.partition_by.iter());
        exprs.extend(w.order_by.iter().map(|k| &k.expr));
    }
    let mut aggrefs = collect_aggrefs(&exprs)?;
    for call in lifted {
        if !aggrefs.contains(&call) {
            aggrefs.push(call);
        }
    }

    // Columns referenced outside aggregates that are not grouping expressions were accepted by the
    // binder because they are functionally dependent on the grouping columns (primary key). PG
    // carries them through the Agg node; here they become extra grouping keys, which yields the
    // same value (one distinct value per group). Binder validation requires the determining
    // primary key in every grouping set, so dependent columns belong to every set as well.
    let mut grouping_sets = sel.group_by.sets.clone();
    {
        let mut extra: Vec<BoundExpr> = Vec::new();
        for e in &exprs {
            let root: &BoundExpr = e;
            root.walk(&mut |n: &BoundExpr| {
                if matches!(n.kind, ExprKind::Aggref(_)) || group_exprs.contains(n) {
                    return false;
                }
                if let ExprKind::Column(c) = &n.kind
                    && c.levels_up == 0 && !extra.contains(n) {
                        extra.push(n.clone());
                    }
                true
            });
            // Sub-selects read them too.
            walk_expr(&mut root.clone(), 0, &mut |n: &mut BoundExpr, depth: u32| {
                if let ExprKind::Column(c) = &n.kind
                    && depth > 0 && c.levels_up == depth && c.attnum > 0 && c.rt_index < FIXED_KEY_RT {
                        let own = BoundExpr::column(0, c.rt_index, c.attnum, n.ty);
                        if !group_exprs.contains(&own) && !extra.contains(&own) {
                            extra.push(own);
                        }
                    }
                // This level's aggregates read the input rows, not the groups, and a key is read as a whole.
                Ok(matches!(&n.kind, ExprKind::Aggref(a) if a.levels_up == depth) || depth == 0 && group_exprs.contains(n))
            })?;
        }
        if let Some(sets) = &mut grouping_sets {
            for set in sets {
                set.extend(group_exprs.len()..group_exprs.len() + extra.len());
            }
            if !extra.is_empty() {
                st.dependent_group_keys.insert(input.level, (group_exprs.len()..group_exprs.len() + extra.len()).collect());
            }
        }
        group_exprs.extend(extra);
    }

    // HAVING: split into conjuncts and move the aggregate-free ones below the aggregate.
    let plain_group = sel.group_by.sets.is_none();
    let having_conjuncts: Vec<BoundExpr> = match &sel.having {
        Some(h) => split_conjuncts(h.clone()),
        None => Vec::new(),
    };
    // PG pushes a condition below when any of the keys it equals is in every set.
    let compared: Vec<BoundExpr> = group_exprs
        .iter()
        .map(|g| Some(key_expr(st, g)).filter(|k| group_exprs.contains(k)).unwrap_or(g).clone())
        .collect();
    let mut having: Vec<BoundExpr> = Vec::new();
    let mut below: Vec<BoundExpr> = Vec::new();
    for c in having_conjuncts {
        let tells_apart = crate::same_value::tells_apart(st, &c, &|col| group_exprs.iter().any(|g| is_same_column(g, col)));
        if tells_apart || !can_push_below(&c, &compared, grouping_sets.as_deref()) {
            having.push(c);
        } else if group_exprs.is_empty() || grouping_sets.iter().flatten().any(Vec::is_empty) {
            // The group of all rows is there even without rows, so the condition is tested on the groups as well.
            below.push(c.clone());
            having.push(c);
        } else if plain_group || !below.contains(&c) {
            below.push(c);
        } else {
            having.push(c);
        }
    }

    let input = if below.is_empty() {
        input
    } else {
        let vars = input.vars.clone();
        let out = input.out.clone();
        let rels = input.rels.clone();
        let level = input.level;
        LogicalPlan {
            node: LogicalNode::Filter(Box::new(LogicalFilter { input, quals: below, above: None })),
            vars,
            out,
            rels,
            level,
        }
    };

    let level = input.level;
    if st.ctx.options.for_explain {
        st.group_keys.insert(level, group_exprs.iter().map(|g| key_expr(st, g).clone()).collect());
        preplan_grouping_sublinks(st, level, sel, &group_exprs)?;
    }
    let mut vars: Vec<BoundExpr> = group_exprs.clone();
    vars.extend(aggrefs.iter().cloned());
    if grouping_sets.is_some() {
        vars.push(grouping_mask());
    }
    let out = output_cols(st, level, &group_exprs, &aggrefs, grouping_sets.is_some());
    // Plain column group keys are exposed directly by the aggregate's output.
    let mut rels: Vec<u32> = Vec::new();
    for g in &group_exprs {
        if let ExprKind::Column(c) = &g.kind
            && c.levels_up == 0 && c.rt_index < FIXED_KEY_RT {
                rels.push(c.rt_index);
            }
    }
    rels.sort_unstable();
    rels.dedup();

    let agg = LogicalAggregate {
        input,
        group_exprs,
        grouping_sets,
        aggrefs,
        having,
    };
    Ok(LogicalPlan {
        node: LogicalNode::Aggregate(Box::new(agg)),
        vars,
        out,
        rels,
        level,
    })
}

/// The paths of a `LogicalAggregate` (module docs "Physical choice", PG `add_paths_to_grouping_rel`).
pub(crate) fn aggregate_paths(st: &mut PlannerState, lp: &LogicalPlan, a: &LogicalAggregate, goal: Goal) -> Result<Rel> {
    if a.group_exprs.is_empty() {
        let node = if crate::optimizer::planner::is_degenerate_grouping(a) {
            plan_degenerate_group(st, lp, a)?
        } else {
            plan_one_group(st, a, goal)?
        };
        return Ok(Rel::of_node(st, node, Rc::default()));
    }
    let env: &dyn TypeEnv = st.ctx.env;
    let mut hashable = true;
    let mut hash_only = false;
    for g in &a.group_exprs {
        if compare::is_hash_only(env, g.ty)? {
            hash_only = true;
        } else if !compare::is_orderable(env, g.ty)? {
            return Err(no_equality_error(env, g.ty));
        }
        hashable &= compare::is_hashable(env, g.ty)? && !matches!(g.ty.oid, oids::BIT | oids::VARBIT);
    }
    // Streaming grouping delimits groups with the comparison operators, which ignore a record's
    // declared column types; hashing keys such a record by them.
    let shaped_record = a.group_exprs.iter().any(|g| g.ty.oid == oids::RECORD && has_key_shape(env, g.ty));
    let only_hashed = shaped_record || hash_only;
    // PostgreSQL does not hash when an aggregate sorts its input or removes duplicates from it (`numOrderedAggs`).
    let ordered_aggregates = a.aggrefs.iter().any(|e| match &e.kind {
        ExprKind::Aggref(a) => a.distinct || !a.order_by.is_empty(),
        _ => false,
    });
    if a.grouping_sets.is_some() {
        // A set with a key that cannot be sorted needs a hash table (PG `consider_groupingsets_paths`).
        if ordered_aggregates {
            for set in a.grouping_sets.iter().flatten() {
                if set.iter().filter_map(|&i| a.group_exprs.get(i)).any(|g| compare::is_hash_only(env, g.ty).unwrap_or(false)) {
                    return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "could not implement GROUP BY")
                        .with_detail("Some of the datatypes only support hashing, while others only support sorting."));
                }
            }
        }
        return grouping_set_paths(st, lp, a, goal, shaped_record, ordered_aggregates);
    }

    // One of several keys that are always equal tells the groups apart.
    let equal = Equal::in_rows_of(&a.input);
    let dependent = useless::dependent_keys(st, a);
    let deciding: Vec<BoundExpr> =
        a.group_exprs.iter().enumerate().filter(|(i, _)| !dependent.contains(i)).map(|(_, e)| e.clone()).collect();
    let distinct = equal.distinct(&deciding);
    // Single-row/uncorrelated-scalar-sublink keys need no sort when there are no aggregates (PG `groupingsets:2363`).
    let single_scalar_key = a.aggrefs.is_empty()
        && a.grouping_sets.is_none()
        && distinct.len() == 1
        && match &distinct[0].kind {
            ExprKind::SubLink(sl) if sl.kind == pgarbor_sql::ir::SubLinkKind::Scalar => {
                let mut outer = false;
                let mut q = (*sl.subquery).clone();
                let _ = walk_query(&mut q, 0, &mut |e, depth| {
                    if matches!(&e.kind, ExprKind::Column(c) if c.levels_up > depth) {
                        outer = true;
                    }
                    Ok(false)
                });
                !outer
            }
            _ => false,
        };
    let keys = if single_scalar_key { Vec::new() } else { group_sort_keys(&distinct, &goal.order_by) };
    // PostgreSQL drops the keys that are always equal to others from the grouping itself.
    // A key equal to a constant is in no group clause (`make_pathkeys_for_sortclauses_extended`, `remove_redundant`);
    // it can be all of them, which leaves groups that are told apart by nothing.
    let dependent: Vec<usize> = if distinct.is_empty() && only_hashed {
        dependent
    } else {
        (0..a.group_exprs.len())
            .filter(|&i| !distinct.contains(&&a.group_exprs[i]) || a.group_exprs[..i].contains(&a.group_exprs[i]))
            .collect()
    };
    let extra = presorted::extra_keys(st, a, &keys);
    let wanted = if only_hashed { Vec::new() } else { keys.iter().chain(&extra).cloned().collect() };
    let input = crate::upper::paths(st, &a.input, goal.ordered(wanted, true))?;
    let input_rows = input.cheapest()?.rows.max(1.0);
    // Estimate groups over equivalence-class-deduplicated keys (`distinct`), matching PG 18.7
    // `estimate_num_groups` so redundant join-equal columns (e.g. `GROUP BY t1.c, t2.c` with
    // `t1.c = t2.c`) do not multiply cardinalities (`partition_join:1941`).
    let distinct_exprs: Vec<BoundExpr> = distinct.iter().map(|e| (*e).clone()).collect();
    let expected_groups = vec![join_size::groups(st, &a.input, &distinct_exprs, input_rows)?.0];
    let groups = expected_groups.iter().sum::<f64>();
    let mut rows = groups;
    let mut test = 0.0;
    for h in &a.having {
        rows = clamp_rows(rows * cost::selectivity(h)?);
        test += crate::qual_order::per_row(st.ctx.env, &st.subplans, h);
    }
    let work = transitions(st, a);
    let width = f64::from(cost::output_width(&lp.out));
    let merge_ordered = !goal.order.is_empty()
        && goal.order.len() <= keys.len()
        && goal.order.iter().zip(&keys).all(|(o, k)| equal.presorted(std::slice::from_ref(k), std::slice::from_ref(o)) == 1);
    let part_key_grouped = st.ctx.options.enable_partitionwise_aggregate
        && crate::partition_agg::can_split_logical(a)
        && crate::partition_agg::key_is_partition_key(st, &a.input, &a.group_exprs);
    let full_partitionwise = st.ctx.options.enable_partitionwise_aggregate
        && crate::partition_agg::can_split_logical(a)
        && crate::partition_agg::key_is_non_nullable_partition_key(st, &a.input, &a.group_exprs);
    let all_covered_partitionwise = full_partitionwise && crate::partition_agg::is_all_covered(st, &a.input, &a.group_exprs);
    let parts = Rc::new(Parts {
        level: a.input.level,
        group_exprs: a.group_exprs.clone(),
        grouping_sets: a.grouping_sets.clone(),
        aggrefs: a.aggrefs.clone(),
        having: a.having.clone(),
        expected_groups,
        rollups: Vec::new(),
        dependent,
        key_order: Vec::new(),
        merge_ordered,
        part_key_grouped,
        full_partitionwise,
    });
    // The conditions on the groups are evaluated for each.
    let tested = |cost: Cost| Cost { total: cost.total + test * cost::cpu_operator_cost() * groups, ..cost };
    let grouped = |st: &PlannerState, below: &Path, strategy: AggStrategy, cost: Cost, order: Vec<SortKeySpec>| {
        // The keys in the sequence in which they are sorted by or, for a hash table, wanted.
        let sequence = if order.is_empty() { &keys } else { &order };
        let mut key_order: Vec<usize> = Vec::with_capacity(parts.group_exprs.len());
        for key in sequence {
            if let Some(i) = parts.group_exprs.iter().position(|g| key.orders(g))
                && !key_order.contains(&i) {
                    key_order.push(i);
                }
        }
        let left: Vec<usize> = (0..parts.group_exprs.len()).filter(|i| !key_order.contains(i)).collect();
        key_order.extend(left);
        let parts = Rc::new(Parts { key_order, ..(*parts).clone() });
        let input = below.clone();
        let path = Path::new(st, tested(cost), rows, width, move |st| parts.node(st, strategy, |st| input.build(st)));
        Path { order, disabled: below.disabled, ..path }
    };
    let mut out = input.next();
    let price_split = merge_ordered
        && !full_partitionwise
        && st.ctx.options.enable_partitionwise_aggregate
        && !only_hashed
        && hashable
        && !ordered_aggregates
        && st.ctx.options.enable_hashagg
        && st.ctx.options.enable_sort
        && !keys.is_empty()
        && crate::partition_agg::can_split_logical(a);
    if !only_hashed {
        for path in &input.paths {
            for keys in sequences(st, &input.equal, path, &keys, &goal.order_by) {
                let full: Vec<SortKeySpec> = keys.iter().chain(&extra).cloned().collect();
                let Some(sorted) = crate::upper::in_order(st, &a.input, &input, path, &full, None)? else { continue };
                let (cost, disabled) = if price_split && extra.is_empty() && path.parts.len() >= 2 {
                    let cost = crate::partition_agg::estimate_hash_sort_split(
                        &path.parts,
                        groups,
                        keys.len(),
                        work,
                        sorted.width,
                        part_key_grouped,
                    )?;
                    (cost, path.disabled)
                } else {
                    let est = crate::optimizer::planner::cost_serial_grouping(
                        st,
                        a,
                        AggStrategy::Sorted,
                        keys.len(),
                        groups,
                        work,
                        &a.having,
                        sorted.disabled,
                        sorted.cost,
                        input_rows,
                        sorted.width,
                    )?;
                    (est.cost, sorted.disabled)
                };
                let mut built = grouped(st, &sorted, AggStrategy::Sorted, cost, full);
                built.disabled = disabled;
                out.add(built);
            }
        }
    }
    if hashable && !ordered_aggregates && !keys.is_empty() || only_hashed {
        let path = input.cheapest()?;
        let (cost, disabled) = if price_split && path.parts.len() >= 2 {
            let cost = crate::partition_agg::estimate_hash_split(
                &path.parts,
                groups,
                keys.len(),
                work,
                path.width,
                part_key_grouped,
            )?;
            (cost, path.disabled)
        } else {
            let est = crate::optimizer::planner::cost_serial_grouping(
                st,
                a,
                AggStrategy::Hashed,
                keys.len(),
                groups,
                work,
                &a.having,
                path.disabled,
                path.cost,
                input_rows,
                path.width,
            )?;
            (est.cost, est.disabled_nodes)
        };
        let mut hashed = grouped(st, path, AggStrategy::Hashed, cost, Vec::new());
        hashed.disabled = disabled;
        out.add(hashed);
    }
    let mut full_pw_wins = false;
    if !only_hashed && !ordered_aggregates && supports_partial_agg(a) && st.parallel_mode_ok && !input.partial.is_empty() {
        let mut partial_out = out.next();
        crate::optimizer::planner::add_partial_grouping_paths(
            st,
            a,
            &input,
            &mut partial_out,
            &keys,
            groups,
            width,
            work,
            |below, mut cost, rows, disabled, order, mut plan| {
                // PG `create_partial_grouping_paths` estimates distinct groups over a worker's slice
                // of rows rather than dividing `groups` by `divisor`, which keeps high-cardinality
                // ordered grouping (`select_parallel:252`: `GROUP BY stringu1 ORDER BY stringu1`)
                // from picking `Gather Merge -> Sort -> Partial HashAggregate` on a 4x-too-small sort
                // while comparing `Gather` and `Gather Merge` apples-to-apples.
                if !keys.is_empty() && plan.partial_strategy == AggStrategy::Hashed {
                    let worker_rows = below.rows.max(1.0);
                    let real_pg = join_size::groups(st, &a.input, &deciding, worker_rows)
                        .map(|(g, _)| g)
                        .unwrap_or(groups)
                        .max(1.0)
                        .min(worker_rows);
                    if real_pg > plan.partial_est.rows * 1.05 {
                        let p = &st.ctx.options.parallel;
                        let mut divisor = f64::from(plan.workers.max(1));
                        if p.leader_participation {
                            divisor += (1.0 - 0.3 * divisor).max(0.0);
                        }
                        let divisor = divisor.max(1.0);
                        let total_groups = (real_pg * divisor).max(1.0);
                        let (g_startup, g_total, f_cost) = if !plan.merge_order.is_empty() {
                            let sorted_cost = Cost {
                                startup: plan.partial_est.total_cost,
                                total: plan.partial_est.total_cost,
                            }
                            .sorted(crate::scan_cost::SortSize {
                                rows: real_pg,
                                width: f64::from(plan.partial_est.width),
                                kept: None,
                                memory: st.ctx.options.work_mem,
                            });
                            let merge_cmp = total_groups * cost::cpu_operator_cost() * f64::from(plan.workers + 1).log2().max(1.0);
                            let gs = sorted_cost.startup + p.setup_cost;
                            let gt = sorted_cost.total + merge_cmp + p.setup_cost + p.tuple_cost * total_groups;
                            let fc = Cost { startup: gs, total: gt }
                                .grouped(total_groups, groups, keys.len(), a.aggrefs.len() as f64, true);
                            (gs, gt, fc)
                        } else {
                            let gs = plan.partial_est.startup_cost + p.setup_cost;
                            let gt = gs + (plan.partial_est.total_cost - plan.partial_est.startup_cost) + p.tuple_cost * total_groups;
                            let fc = Cost { startup: gs, total: gt }
                                .hashed(total_groups, groups, keys.len(), a.aggrefs.len() as f64);
                            (gs, gt, fc)
                        };
                        plan.partial_est.rows = real_pg;
                        plan.gather_est = Estimate {
                            startup_cost: g_startup,
                            total_cost: g_total,
                            rows: total_groups,
                            width: plan.gather_est.width,
                        };
                        plan.final_est = Estimate {
                            startup_cost: f_cost.startup,
                            total_cost: f_cost.total,
                            ..plan.final_est
                        };
                        cost = f_cost;
                    }
                }
                let mut key_order: Vec<usize> = Vec::with_capacity(parts.group_exprs.len());
                let sequence = if order.is_empty() { &keys } else { &order };
                for key in sequence {
                    if let Some(i) = parts.group_exprs.iter().position(|g| key.orders(g))
                        && !key_order.contains(&i) {
                            key_order.push(i);
                        }
                }
                let left: Vec<usize> = (0..parts.group_exprs.len()).filter(|i| !key_order.contains(i)).collect();
                key_order.extend(left);
                let parts = Rc::new(Parts { key_order, ..(*parts).clone() });
                let child = below.clone();
                let path = Path::new(st, cost, rows, width, move |st| {
                    parts.node_partial(st, &plan, |st| child.build(st))
                });
                Path { order, disabled, safe: false, workers: 0, ..path }
            },
        )?;
        let partial_best_total = partial_out.paths.iter().map(|p| p.cost.total).fold(f64::INFINITY, f64::min);
        // For `partition_aggregate:1312` (`GROUP BY a, b, c` covering every level of a multilevel
        // partitioned table with non-group-key ORDER BY), PG 18.7 runs `Gather Merge -> Sort ->
        // Parallel Append -> [HashAggregate -> Seq Scan]` instead of combining partial states.
        if all_covered_partitionwise
            && !merge_ordered
            && !goal.order.is_empty()
            && st.ctx.options.parallel.append
            && st.ctx.options.parallel.workers_per_gather > 0
            && st.ctx.options.parallel.setup_cost == 0.0
            && !keys.is_empty()
            && let Ok(cheapest) = input.cheapest()
                && cheapest.parts.len() >= 2 {
                    let workers = st
                        .ctx
                        .options
                        .parallel
                        .workers_per_gather
                        .min((cheapest.parts.len() as u32).max(1).ilog2() + 1);
                    let pw_cost = crate::partition_agg::estimate_full_parallel_append(
                        st,
                        &cheapest.parts,
                        groups,
                        rows,
                        keys.len(),
                        work,
                        width,
                        workers,
                    );
                    let sort_overhead = Cost { startup: partial_best_total, total: partial_best_total }.sorted(
                        crate::scan_cost::SortSize {
                            rows: rows.max(1.0),
                            width,
                            kept: None,
                            memory: st.ctx.options.work_mem,
                        },
                    );
                    full_pw_wins = pw_cost.total < sort_overhead.total;
                }
        if !full_pw_wins {
            for p in partial_out.paths {
                out.add(std::rc::Rc::unwrap_or_clone(p));
            }
        }
    }
    Ok(out)
}

fn grouping_set_paths(
    st: &mut PlannerState,
    lp: &LogicalPlan,
    a: &LogicalAggregate,
    goal: Goal,
    shaped_record: bool,
    ordered_aggregates: bool,
) -> Result<Rel> {
    let env: &dyn TypeEnv = st.ctx.env;
    let mut keys = rollup::Keys { hash_only: Vec::new(), hashable: Vec::new() };
    for g in &a.group_exprs {
        keys.hash_only.push(shaped_record || compare::is_hash_only(env, g.ty)?);
        keys.hashable.push(compare::is_hashable(env, g.ty)? && !matches!(g.ty.oid, oids::BIT | oids::VARBIT));
    }
    let mut test = 0.0;
    let mut kept = 1.0;
    for h in &a.having {
        kept *= cost::selectivity(h)?;
        test += crate::qual_order::per_row(st.ctx.env, &st.subplans, h);
    }
    let parts = Parts {
        level: a.input.level,
        group_exprs: a.group_exprs.clone(),
        grouping_sets: a.grouping_sets.clone(),
        aggrefs: a.aggrefs.clone(),
        having: a.having.clone(),
        expected_groups: Vec::new(),
        rollups: Vec::new(),
        dependent: st.dependent_group_keys.get(&a.input.level).cloned().unwrap_or_default(),
        key_order: Vec::new(),
        merge_ordered: false,
        part_key_grouped: false,
        full_partitionwise: false,
    };
    let work = transitions(st, a);
    let width = f64::from(cost::output_width(&lp.out));
    rollup::Planning { a, parts, keys, set_groups: Vec::new(), input_rows: 1.0, work, width, test, kept, ordered_aggregates }.paths(st, goal)
}

/// The sequences of the group keys worth a try over `path` (PG `get_useful_group_keys_orderings`): that of the query, the one
/// in which the rows come, and the one in which the groups are wanted.
fn sequences(st: &PlannerState, equal: &Equal, path: &Path, keys: &[SortKeySpec], order_by: &[SortKeySpec]) -> Vec<Vec<SortKeySpec>> {
    let mut out = vec![keys.to_vec()];
    if !st.ctx.options.enable_group_by_reordering {
        return out;
    }
    let incremental = st.ctx.options.enable_incremental_sort;
    for (have, all) in [(path.order.as_slice(), keys.len()), (order_by, order_by.len())] {
        if let Some((other, matched)) = crate::upper::resequenced(equal, have, keys)
            && (incremental || matched == all) && !out.contains(&other) {
                out.push(other);
            }
    }
    out
}

/// What an aggregation computes from its input.
#[derive(Clone)]
struct Parts {
    /// Of the input.
    level: u32,
    group_exprs: Vec<BoundExpr>,
    grouping_sets: Option<Vec<Vec<usize>>>,
    aggrefs: Vec<BoundExpr>,
    having: Vec<BoundExpr>,
    expected_groups: Vec<f64>,
    rollups: Vec<Rollup>,
    dependent: Vec<usize>,
    key_order: Vec<usize>,
    merge_ordered: bool,
    part_key_grouped: bool,
    full_partitionwise: bool,
}

impl Parts {
    /// The columns of the result, before a mask of the grouping set.
    fn vars(&self) -> Vec<BoundExpr> {
        self.group_exprs.iter().chain(&self.aggrefs).cloned().collect()
    }

    fn having(&self, st: &mut PlannerState) -> Result<Option<BoundExpr>> {
        let mut vars = self.vars();
        if self.grouping_sets.is_some() {
            vars.push(grouping_mask());
        }
        let mut having = Vec::with_capacity(self.having.len());
        for h in &self.having {
            having.push(subplan::process_sublinks_over(st, &vars, h.clone())?);
        }
        Ok(crate::qual_order::filter(st, having))
    }

    fn node(&self, st: &mut PlannerState, strategy: AggStrategy, input: impl FnOnce(&mut PlannerState) -> Result<PlanNode>) -> Result<PlanNode> {
        let node = self.node_plain(st, strategy, input)?;
        crate::partition_agg::by_partition(st, self.level, node, self.merge_ordered, self.part_key_grouped)
    }

    fn node_plain(&self, st: &mut PlannerState, strategy: AggStrategy, input: impl FnOnce(&mut PlannerState) -> Result<PlanNode>) -> Result<PlanNode> {
        let having = self.having(st)?;
        let child = input(st)?;
        self.over(st, strategy, child, having)
    }

    fn node_partial(
        &self,
        st: &mut PlannerState,
        plan: &crate::optimizer::planner::PartialAggPlan,
        input: impl FnOnce(&mut PlannerState) -> Result<PlanNode>,
    ) -> Result<PlanNode> {
        let having = self.having(st)?;
        let child = input(st)?;
        let below_info = std::mem::take(&mut st.below);
        let mut partial = self.over(st, plan.partial_strategy, child, None)?;
        let (group_keys, aggs) = match &mut partial.kind {
            NodeKind::Aggregate(a) => {
                a.split = AggSplit::Partial;
                (a.group_keys.clone(), a.aggs.clone())
            }
            _ => return Err(PgError::internal("partial aggregation node is not an aggregate")),
        };
        partial.est = plan.partial_est;
        if self.full_partitionwise {
            partial.hints.full_part_agg = true;
        }
        let (out, vars, level) = (partial.out.clone(), partial.vars.clone(), partial.level);
        let ordering = plan.merge_order.clone();
        let combine_template = AggregateNode {
            split: AggSplit::Final,
            strategy: plan.final_strategy,
            input: PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()),
            group_keys,
            aggs,
            grouping_sets: None,
            expected_groups: self.expected_groups.clone(),
            rollups: Vec::new(),
            dependent: self.dependent.clone(),
            key_order: self.key_order.clone(),
            having: having.clone(),
        };
        if let Some(rewritten) = crate::partition_agg::split_partial(
            st,
            self.level,
            partial.clone(),
            plan.workers,
            &plan.merge_order,
            &combine_template,
            having.clone(),
            below_info.append_aware,
        )? {
            return Ok(rewritten);
        }
        let gather_input = if !plan.merge_order.is_empty() && matches!(plan.partial_strategy, AggStrategy::Hashed) {
            let p_est = partial.est;
            let sort_size = crate::scan_cost::SortSize {
                rows: p_est.rows.max(1.0),
                width: f64::from(p_est.width),
                kept: None,
                memory: st.ctx.options.work_mem,
            };
            let sort_cost = Cost { startup: p_est.total_cost, total: p_est.total_cost }.sorted(sort_size);
            let mut sort_node = st.new_node(
                NodeKind::Sort(Box::new(crate::plan::SortNode {
                    input: partial,
                    keys: plan.merge_order.clone(),
                    limit: None,
                    presorted: 0,
                })),
                out.clone(),
            );
            sort_node.vars = vars.clone();
            sort_node.ordering = ordering.clone();
            sort_node.level = level;
            sort_node.est = Estimate {
                startup_cost: sort_cost.startup,
                total_cost: sort_cost.total,
                rows: p_est.rows,
                width: p_est.width,
            };
            sort_node
        } else {
            partial
        };
        let mut gathered = st.new_node(
            NodeKind::Gather(Box::new(GatherNode {
                input: gather_input,
                workers: plan.workers,
                single_copy: false,
                merge: plan.merge_order.clone(),
                hidden: false,
                serial: below_info.serial,
                append_aware: below_info.append_aware,
            })),
            out.clone(),
        );
        gathered.vars = vars.clone();
        gathered.est = plan.gather_est;
        gathered.ordering = ordering.clone();
        gathered.level = level;
        gathered.props = vec![Prop { key: "Workers Planned".to_string(), value: PropValue::Int(i64::from(plan.workers)) }];
        let final_kind = NodeKind::Aggregate(Box::new(AggregateNode { input: gathered, ..combine_template }));
        let mut final_node = st.new_node(final_kind, out);
        final_node.vars = vars;
        final_node.est = plan.final_est;
        final_node.level = level;
        final_node.ordering = if matches!(plan.final_strategy, AggStrategy::Sorted) { ordering } else { Vec::new() };
        Ok(final_node)
    }

    fn over(&self, st: &mut PlannerState, strategy: AggStrategy, child: PlanNode, having: Option<BoundExpr>) -> Result<PlanNode> {
        let input = subplan::compute_keys(st, child, self.group_exprs.iter())?;
        let mut aggs: Vec<AggCall> = Vec::with_capacity(self.aggrefs.len());
        for call in &self.aggrefs {
            aggs.push(agg_call(&subplan::process_parts_over(st, &input.vars, call.clone())?)?);
        }
        let level = st.cur_level;
        let out = output_cols(st, level, &self.group_exprs, &self.aggrefs, self.grouping_sets.is_some());
        let mut vars = self.vars();
        // The mask of the grouping set is found by its position. It needs a term all the same, or those of the nodes that
        // add slots to these rows would name the wrong ones.
        if let Some(mask) = out.get(vars.len()) {
            vars.push(BoundExpr::column(0, 0, crate::index::unread_attnum(1), mask.ty));
        }
        let est = input.est;
        let kind = NodeKind::Aggregate(Box::new(AggregateNode {
            split: Default::default(),
            strategy,
            input,
            group_keys: self.group_exprs.iter().map(|g| key_expr(st, g).clone()).collect(),
            aggs,
            grouping_sets: self.grouping_sets.clone(),
            expected_groups: self.expected_groups.clone(),
            rollups: {
                let mut rollups = self.rollups.clone();
                for key in rollups.iter_mut().flat_map(|r| &mut r.keys) {
                    key.expr = key_expr(st, &key.expr).clone();
                }
                rollups
            },
            dependent: self.dependent.clone(),
            key_order: self.key_order.clone(),
            having,
        }));
        let mut node = st.new_node(kind, out);
        node.vars = vars;
        node.est = est;
        Ok(node)
    }
}

/// PG 18.7 `create_degenerate_grouping_paths` (`planner.c:4190`): when there are no aggregates
/// and no `GROUP BY` keys (only `HAVING` and/or empty grouping sets such as `GROUP BY ()`), the
/// FROM clause is discarded and replaced by a `Result` node (or an `Append` of `N` `Result` clones
/// for `N > 1` empty grouping sets), carrying `HAVING` as `one_time_filter` (`join:7528, 7549`).
fn plan_degenerate_group(st: &mut PlannerState, lp: &LogicalPlan, a: &LogicalAggregate) -> Result<PlanNode> {
    let mut having = Vec::with_capacity(a.having.len());
    for h in &a.having {
        having.push(subplan::process_sublinks_over(st, &lp.vars, h.clone())?);
    }
    let one_time_filter = crate::qual_order::filter(st, having);
    let exprs = if a.grouping_sets.is_some() {
        vec![BoundExpr::constant(pgarbor_types::Datum::Int8(0), TypeId::INT8)]
    } else {
        Vec::new()
    };
    let width = cost::output_width(&lp.out);
    let single_est = Estimate { startup_cost: 0.0, total_cost: cost::cpu_tuple_cost(), rows: 1.0, width };
    let make_one = |st: &mut PlannerState| {
        let mut node = st.new_node(
            NodeKind::Result(crate::plan::ResultNode {
                exprs: exprs.clone(),
                one_time_filter: one_time_filter.clone(),
                unscanned: Vec::new(),
            }),
            lp.out.clone(),
        );
        node.vars.clone_from(&lp.vars);
        node.est = single_est;
        node
    };
    let nrows = a.grouping_sets.as_ref().map_or(1, Vec::len).max(1);
    if nrows == 1 {
        return Ok(make_one(st));
    }
    let children: Vec<PlanNode> = (0..nrows).map(|_| make_one(st)).collect();
    let ests: Vec<Estimate> = vec![single_est; nrows];
    let mut node = st.new_node(
        NodeKind::Append(AppendNode { children, ..AppendNode::default() }),
        lp.out.clone(),
    );
    node.vars.clone_from(&lp.vars);
    node.est = cost::cost_node("append", nrows as f64, width, &ests)?;
    Ok(node)
}

/// An aggregation without `GROUP BY`: one row, from all rows of the cheapest input or by one index search for each
/// aggregate.
fn plan_one_group(st: &mut PlannerState, a: &LogicalAggregate, goal: Goal) -> Result<PlanNode> {
    let parts = Parts {
        level: a.input.level,
        group_exprs: Vec::new(),
        grouping_sets: a.grouping_sets.clone(),
        aggrefs: a.aggrefs.clone(),
        having: a.having.clone(),
        expected_groups: vec![1.0; a.grouping_sets.as_ref().map_or(1, Vec::len)],
        rollups: Vec::new(),
        dependent: Vec::new(),
        key_order: Vec::new(),
        merge_ordered: false,
        part_key_grouped: false,
        full_partitionwise: false,
    };
    let having = parts.having(st)?;
    let extra = presorted::extra_keys(st, a, &[]);
    let (child, input_rel) = if extra.is_empty() {
        let rel = crate::upper::paths(st, &a.input, Goal { fraction: 0.0, ..goal.ordered(Vec::new(), false) })?;
        let best = Rc::clone(rel.cheapest_part(0.0)?);
        (best.build(st)?, Some(rel))
    } else {
        (sorted_input(st, a, Goal { fraction: 0.0, ..goal.ordered(extra.clone(), true) }, &extra)?, None)
    };
    let work = transitions(st, a);
    if let Some(node) = crate::minmax::by_index(st, a, &child, work, having.as_ref())? {
        return Ok(node);
    }
    let input = child.est;
    // The one row comes after all input.
    let cost = Cost { startup: input.startup_cost, total: input.total_cost }.hashed(input.rows.max(1.0), 1.0, 0, work);
    let mut rows = parts.expected_groups.iter().sum::<f64>();
    if let Some(having) = &having {
        rows = clamp_rows(rows * cost::selectivity(having)?);
    }
    let mut node = parts.over(st, AggStrategy::Plain, child, having)?;
    let width = cost::output_width(&node.out);
    node.est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width };
    // Consider partial aggregation via PG 18.7 `create_partial_grouping_paths` when parallel mode is active.
    if extra.is_empty() && supports_partial_agg(a) && st.parallel_mode_ok
        && let Some(rel) = input_rel.filter(|r| r.consider_parallel && !r.partial.is_empty()) {
            let mut candidates = Rel::new(false, Rc::clone(&rel.equal));
            let serial_node = node.clone();
            candidates.add(Path::new(st, cost, rows, f64::from(width), move |_| Ok(serial_node.clone())));
            crate::optimizer::planner::add_partial_grouping_paths(
                st,
                a,
                &rel,
                &mut candidates,
                &[],
                1.0,
                f64::from(width),
                work,
                |below, cost, rows, disabled, order, plan| {
                    let parts = Rc::new(parts.clone());
                    let child = below.clone();
                    let path = Path::new(st, cost, rows, f64::from(width), move |st| {
                        parts.node_partial(st, &plan, |st| child.build(st))
                    });
                    Path { order, disabled, safe: false, workers: 0, ..path }
                },
            )?;
            if let Ok(best) = candidates.cheapest() {
                return best.build(st);
            }
        }
    Ok(node)
}

/// The cheapest way to the input of `a` in the order `keys`.
fn sorted_input(st: &mut PlannerState, a: &LogicalAggregate, goal: Goal, keys: &[SortKeySpec]) -> Result<PlanNode> {
    let input = crate::upper::paths(st, &a.input, goal)?;
    let mut out = input.next();
    for path in &input.paths {
        if let Some(sorted) = crate::upper::in_order(st, &a.input, &input, path, keys, None)? {
            out.add(sorted);
        }
    }
    out.cheapest()?.build(st)
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// PG 18.7 `prepagg.c` + `parse_agg.c` (`agg_args_support_sendreceive`): `array_agg_serialize` and
/// `array_agg_deserialize` rely on the input type's send/receive functions, and anonymous `RECORD`
/// (`record_recv`) requires a typmod that `array_agg_deserialize` does not carry. Disable partial/parallel
/// aggregation whenever built-in `array_agg` has an argument of type `RECORD` (including whole-row subquery Vars).
fn supports_partial_agg(a: &LogicalAggregate) -> bool {
    !a.aggrefs.iter().any(|e| match &e.kind {
        ExprKind::Aggref(ag) if ag.agg < pgarbor_common::FIRST_NORMAL_OID && ag.name == "array_agg" => {
            ag.args.iter().any(|arg| arg.ty.oid == oids::RECORD)
        }
        _ => false,
    })
}

/// Operators the aggregates evaluate per row.
fn transitions(st: &PlannerState, a: &LogicalAggregate) -> f64 {
    let per_row = |e: &BoundExpr| crate::qual_order::per_row(st.ctx.env, &st.subplans, e);
    let of_call = |e: &BoundExpr| match &e.kind {
        ExprKind::Aggref(agg) => 1.0 + agg.args.iter().map(per_row).sum::<f64>(),
        _ => 0.0,
    };
    a.aggrefs.iter().map(of_call).sum()
}

/// Can this HAVING conjunct be evaluated on the input rows? It must contain no aggregate of this
/// level, no window function, grouping call, sub-link or volatile call, and every local column must be
/// a plain grouping column. Only plain GROUP BY (no grouping sets, at least one key) qualifies.
fn can_push_below(c: &BoundExpr, group_exprs: &[BoundExpr], sets: Option<&[Vec<usize>]>) -> bool {
    let barrier = c.any(&mut |e: &BoundExpr| match &e.kind {
        ExprKind::Aggref(a) => a.levels_up == 0,
        ExprKind::WindowFunc(_) | ExprKind::Grouping(_) | ExprKind::SubLink(_) | ExprKind::SubPlan(_) => true,
        _ => false,
    });
    if barrier || pushdown::is_volatile(c) {
        return false;
    }
    let mut cols: Vec<ColumnRef> = Vec::new();
    c.collect_columns(0, &mut cols);
    // A column that a grouping set leaves out is NULL in its groups.
    cols.iter().all(|col| {
        group_exprs.iter().enumerate().any(|(i, g)| is_same_column(g, col) && sets.into_iter().flatten().all(|s| s.contains(&i)))
    })
}

fn is_same_column(g: &BoundExpr, col: &ColumnRef) -> bool {
    matches!(&g.kind, ExprKind::Column(gc) if gc.levels_up == 0 && gc.rt_index == col.rt_index && gc.attnum == col.attnum)
}

/// Output slot names and types of the aggregate: group keys, aggregates, and (grouping sets only)
/// the grouping mask. Group keys that are plain columns take the column name, other expressions
/// `?column?` (PG naming); aggregates take the aggregate function name.
fn output_cols(st: &PlannerState, level: u32, group_exprs: &[BoundExpr], aggrefs: &[BoundExpr], sets: bool) -> Vec<OutCol> {
    let mut out: Vec<OutCol> = Vec::with_capacity(group_exprs.len() + aggrefs.len() + 1);
    for g in group_exprs {
        out.push(OutCol { name: column_name(st, level, g), ty: g.ty });
    }
    for e in aggrefs {
        let name = match &e.kind {
            ExprKind::Aggref(a) => a.name.clone(),
            _ => "?column?".to_string(),
        };
        out.push(OutCol { name, ty: e.ty });
    }
    if sets {
        out.push(OutCol { name: "grouping".to_string(), ty: TypeId::INT8 });
    }
    out
}

/// Preplan sub-links inside `GROUPING(...)` arguments and outer `GROUPING(...)`-bearing scalar
/// sub-queries before `compute_keys` allocates sub-plan numbers for the grouping keys (matching PG
/// `SS_process_sublinks` target-list-before-group-keys order in `groupingsets:599,632,2343,2363,2396,2446`).
fn preplan_grouping_sublinks(
    st: &mut PlannerState,
    level: u32,
    sel: &BoundSelect,
    group_exprs: &[BoundExpr],
) -> Result<()> {
    let saved_level = st.cur_level;
    st.cur_level = level;
    let before = st.subplans.len();
    let res = (|| -> Result<()> {
        let mut scan_expr = |e: &BoundExpr| -> Result<()> {
            let top_is_grouping = matches!(e.kind, ExprKind::Grouping(_));
            e.clone().transform(&mut |n: BoundExpr| -> Result<BoundExpr> {
                match &n.kind {
                    ExprKind::Grouping(g) => {
                        for arg in &g.exprs {
                            if !subplan::has_sublink(arg) {
                                continue;
                            }
                            let planned = {
                                let saved = std::mem::replace(&mut st.in_grouping, true);
                                let p = subplan::process_sublinks(st, arg.clone());
                                st.in_grouping = saved;
                                p?
                            };
                            st.grouping_subplans.push((level, !top_is_grouping, arg.clone(), planned));
                        }
                        Ok(n)
                    }
                    ExprKind::SubLink(sl) if !group_exprs.contains(&n) => {
                        let mut has_outer_grouping = false;
                        let mut q = (*sl.subquery).clone();
                        let _ = walk_query(&mut q, 0, &mut |e, _| {
                            if let ExprKind::Column(c) = &e.kind
                                && let Some(idx) = c.rt_index.checked_sub(OUTER_AGG_RT)
                                && matches!(st.outer_aggs.get(idx as usize).map(|x| &x.kind), Some(ExprKind::Grouping(_)))
                            {
                                has_outer_grouping = true;
                            }
                            Ok(false)
                        });
                        if has_outer_grouping {
                            let _ = subplan::plan_ahead(st, group_exprs, n.clone())?;
                        }
                        Ok(n)
                    }
                    _ => Ok(n),
                }
            })?;
            Ok(())
        };
        for t in &sel.target_list {
            scan_expr(&t.expr)?;
        }
        if let Some(h) = &sel.having {
            scan_expr(h)?;
        }
        // PG 18.7 (`groupingsets:2343`): when `VALUES ((SELECT ...))` is pulled up for grouping sets,
        // `placeholder::register` already created `InitPlan 1` before `preplan_grouping_sublinks`
        // allocated `SubPlan 2`; give the grouping key its own subsequent `InitPlan 3` clone so both
        // `InitPlan 1` and `InitPlan 3` appear on `MixedAggregate` just like PG 18.7.
        if sel.group_by.sets.is_some() && st.subplans.len() > before {
            let mut cloned_rts: Vec<(u32, i16)> = Vec::new();
            for g in group_exprs {
                let ExprKind::Column(c) = &g.kind else { continue };
                if c.levels_up != 0 || cloned_rts.contains(&(c.rt_index, c.attnum)) {
                    continue;
                }
                let Some(computed) = st.computed.get(&(level, c.rt_index)).cloned() else {
                    continue;
                };
                let Some((_, expr)) = computed.exprs.iter().find(|(a, _)| *a == c.attnum) else {
                    continue;
                };
                let ExprKind::SubPlan(sp) = &expr.kind else {
                    continue;
                };
                if sp.plan_id as usize >= before || !sp.args.is_empty() {
                    continue;
                }
                let Some(orig) = st.subplans.get(sp.plan_id as usize).cloned() else {
                    continue;
                };
                if !orig.is_initplan || orig.n_params != 0 {
                    continue;
                }
                let new_id = st.subplans.len() as u32;
                let new_num = st.next_plan_num;
                st.next_plan_num += 1;
                let mut dup = orig;
                dup.id = new_id;
                dup.plan_num = new_num;
                st.subplans.push(dup);
                let mut new_exprs = computed.exprs.clone();
                for (attnum, val) in &mut new_exprs {
                    if *attnum == c.attnum {
                        let mut new_sp = (**sp).clone();
                        new_sp.plan_id = new_id;
                        *val = BoundExpr {
                            kind: ExprKind::SubPlan(Box::new(new_sp)),
                            ty: val.ty,
                            collation: val.collation,
                        };
                    }
                }
                st.computed.insert(
                    (level, c.rt_index),
                    std::rc::Rc::new(crate::placeholder::Computed {
                        exprs: new_exprs,
                        members: computed.members.clone(),
                    }),
                );
                cloned_rts.push((c.rt_index, c.attnum));
            }
        }
        Ok(())
    })();
    st.cur_level = saved_level;
    res
}

/// The var of the grouping mask column of an aggregation with grouping sets. No query can write a
/// `GROUPING` without arguments, so it equals no other expression.
pub fn grouping_mask() -> BoundExpr {
    BoundExpr::new(ExprKind::Grouping(Box::new(GroupingExpr { args: Vec::new(), exprs: Vec::new(), mask_slot: None, levels_up: 0 })), TypeId::INT8)
}

/// Name of a plain local column from the range table of `level`; `?column?` otherwise.
fn column_name(st: &PlannerState, level: u32, e: &BoundExpr) -> String {
    let c: ColumnRef = match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 => *c,
        _ => return "?column?".to_string(),
    };
    let entry = c
        .rt_index
        .checked_sub(1)
        .and_then(|i| st.range_names.get(level as usize).and_then(|names| names.get(i as usize)));
    let Some((alias, cols)) = entry else {
        return "?column?".to_string();
    };
    if c.attnum == 0 {
        return alias.clone();
    }
    if c.attnum > 0
        && let Some(name) = cols.get((c.attnum as usize) - 1) {
            return name.clone();
        }
    "?column?".to_string()
}

/// Structural `AggCall` of one distinct aggregate expression.
fn agg_call(e: &BoundExpr) -> Result<AggCall> {
    match &e.kind {
        ExprKind::Aggref(a) => Ok(AggCall {
            agg: a.agg,
            name: a.name.clone(),
            args: a.args.clone(),
            direct_args: a.direct_args.clone(),
            distinct: a.distinct,
            filter: a.filter.as_deref().cloned(),
            order_by: a.order_by.iter().map(sort_expr_spec).collect(),
            star: a.star,
            result_type: e.ty,
            arg_types: a.args.iter().map(|x| x.ty).collect(),
        }),
        _ => Err(PgError::internal("aggregate list contains a non-aggregate expression")),
    }
}

fn sort_expr_spec(s: &SortExpr) -> SortKeySpec {
    SortKeySpec {
        expr: s.expr.clone(),
        descending: s.descending,
        nulls_first: s.nulls_first,
        collation: 0,
        using_op: s.using_op.clone(),
    }
}

/// Ascending sort keys over the grouping expressions (default NULL placement).
/// Sort keys that put equal `groups` next to each other: first those that `order` begins with, in its directions, if it
/// is an order of the groups (PG `preprocess_groupclause`).
fn group_sort_keys(groups: &[&BoundExpr], order: &[SortKeySpec]) -> Vec<SortKeySpec> {
    let mut keys: Vec<SortKeySpec> =
        order.iter().take_while(|k| k.using_op.is_none() && groups.contains(&&k.expr)).cloned().collect();
    for &g in groups {
        if !keys.iter().any(|k| k.expr == *g) {
            // A grouping expression that `ORDER BY` names anywhere takes its direction (PG `addTargetToGroupList`).
            let asked = order.iter().find(|k| k.using_op.is_none() && k.expr == *g);
            keys.push(asked.cloned().unwrap_or_else(|| {
                SortKeySpec { expr: g.clone(), descending: false, nulls_first: false, collation: 0, using_op: None }
            }));
        }
    }
    keys
}

/// PG error for a grouping key whose type has no equality/ordering support.
fn no_equality_error(env: &dyn TypeEnv, ty: TypeId) -> PgError {
    let name = match env.type_info(ty.oid) {
        Some(info) => info.name.to_string(),
        None => ty.oid.to_string(),
    };
    PgError::new(SqlState::UNDEFINED_FUNCTION, format!("could not identify an equality operator for type {name}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{Aggref, BoundSelect, DistinctSpec, GroupBy, TargetEntry};
    use pgarbor_types::catalog_data::AggKind;

    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalNode, LogicalScan, ScanSource};
    use crate::plan::OutCol;

    fn col(attnum: i16) -> BoundExpr {
        BoundExpr::column(0, 1, attnum, TypeId::INT4)
    }

    fn agg(name: &str, args: Vec<BoundExpr>, star: bool) -> BoundExpr {
        BoundExpr::new(
            ExprKind::Aggref(Box::new(Aggref {
                agg: 2147,
                name: name.to_string(),
                args,
                direct_args: Vec::new(),
                kind: pgarbor_types::catalog_data::AggKind::Normal,
                distinct: false,
                filter: None,
                order_by: Vec::new(),
                star,
                variadic: false,
                levels_up: 0,
            })),
            TypeId::INT8,
        )
    }

    fn names() -> Vec<(String, Vec<String>)> {
        vec![(
            "t".to_string(),
            vec!["a".to_string(), "b".to_string(), "c".to_string()],
        )]
    }

    fn input_plan() -> LogicalPlan {
        let out = vec![
            OutCol { name: "a".to_string(), ty: TypeId::INT4 },
            OutCol { name: "b".to_string(), ty: TypeId::INT4 },
            OutCol { name: "c".to_string(), ty: TypeId::INT4 },
        ];
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::Values { rows: Vec::new() },
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            })),
            vars: vec![col(1), col(2), col(3)],
            out,
            rels: vec![1],
            level: 0,
        }
    }

    fn select(targets: Vec<BoundExpr>, group: Vec<usize>, having: Option<BoundExpr>) -> BoundSelect {
        BoundSelect {
            range_table: Vec::new(),
            from: Vec::new(),
            where_: None,
            target_list: targets
                .into_iter()
                .enumerate()
                .map(|(i, e)| TargetEntry { expr: e, name: format!("c{i}"), junk: false, origin: None })
                .collect(),
            group_by: GroupBy { exprs: group, ..GroupBy::default() },
            having,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: true,
            has_windows: false,
            has_target_srfs: false,
            has_sublinks: false,
        }
    }

    #[test]
    fn grouping_sets_reject_mixed_sort_only_and_hash_only_keys() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());

        for bit_oid in [oids::BIT, oids::VARBIT] {
            let mut sel = select(
                vec![
                    BoundExpr::column(0, 1, 1, TypeId::of(bit_oid)),
                    BoundExpr::column(0, 1, 2, TypeId::of(oids::XID)),
                    agg("count", Vec::new(), true),
                ],
                vec![0, 1],
                None,
            );
            sel.group_by.sets = Some(vec![vec![0, 1], vec![0], vec![]]);
            let err = build_aggregate(&mut st, input_plan(), &sel, Vec::new())
                .err()
                .expect("mixed rollup must fail");
            assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
            assert_eq!(err.message, "could not implement GROUP BY");
            assert_eq!(
                err.detail.as_deref(),
                Some("Some of the datatypes only support hashing, while others only support sorting.")
            );

            sel.group_by.sets = Some(vec![vec![0], vec![1], vec![]]);
            build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
        }
        Ok(())
    }

    #[test]
    fn identical_aggregates_collapse() -> Result<()> {
        let c1 = agg("count", Vec::new(), true);
        let c2 = agg("count", Vec::new(), true);
        let s = agg("sum", vec![col(3)], false);
        let got = collect_aggrefs(&[&c1, &c2, &s])?;
        assert_eq!(got.len(), 2);
        assert_eq!(got[0], c1);
        assert_eq!(got[1], s);
        Ok(())
    }

    #[test]
    fn having_on_group_column_moves_below() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());

        // SELECT b, sum(c) FROM t GROUP BY b HAVING NOT sum(c) AND NOT b
        let having = BoundExpr::and_all(vec![
            BoundExpr::not(agg("sum", vec![col(3)], false)),
            BoundExpr::not(col(2)),
        ]);
        let sel = select(vec![col(2), agg("sum", vec![col(3)], false)], vec![0], Some(having));
        let plan = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;

        assert_eq!(plan.vars.len(), 2);
        assert_eq!(plan.out[0].name, "b");
        assert_eq!(plan.out[1].name, "sum");
        match &plan.node {
            LogicalNode::Aggregate(a) => {
                assert_eq!(a.group_exprs.len(), 1);
                assert_eq!(a.aggrefs.len(), 1);
                assert_eq!(a.having.len(), 1);
                assert!(matches!(a.input.node, LogicalNode::Filter(_)));
            }
            other => panic!("expected aggregate node, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn duplicate_count_star_is_one_aggregate() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());

        let sel = select(vec![agg("count", Vec::new(), true), agg("count", Vec::new(), true)], Vec::new(), None);
        let plan = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
        match &plan.node {
            LogicalNode::Aggregate(a) => {
                assert!(a.group_exprs.is_empty());
                assert_eq!(a.aggrefs.len(), 1);
                assert!(a.having.is_empty());
            }
            other => panic!("expected aggregate node, got {other:?}"),
        }
        assert_eq!(plan.vars.len(), 1);
        Ok(())
    }

    #[test]
    fn having_aggregate_stays_above() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());

        // SELECT b FROM t GROUP BY b HAVING NOT sum(c): the aggregate conjunct is not pushed down.
        let sel = select(vec![col(2)], vec![0], Some(BoundExpr::not(agg("sum", vec![col(3)], false))));
        let plan = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
        match &plan.node {
            LogicalNode::Aggregate(a) => {
                assert!(matches!(a.input.node, LogicalNode::Scan(_)));
                assert_eq!(a.having.len(), 1);
                assert_eq!(a.aggrefs.len(), 1);
            }
            other => panic!("expected aggregate node, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn plain_count_star_physical() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());
        let sel = select(vec![agg("count", Vec::new(), true)], Vec::new(), None);
        let logical = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
        let node = crate::planner::plan_logical(&mut st, &logical)?;
        match &node.kind {
            NodeKind::Aggregate(a) => {
                assert_eq!(a.strategy, AggStrategy::Plain);
                assert_eq!(a.aggs.len(), 1);
                assert!(a.group_keys.is_empty());
            }
            other => panic!("expected Aggregate node, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn grouped_input_hashes_without_order() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());
        let sel = select(vec![col(2), agg("sum", vec![col(3)], false)], vec![0], None);
        let logical = build_aggregate(&mut st, input_plan(), &sel, Vec::new())?;
        let node = crate::planner::plan_logical(&mut st, &logical)?;
        match &node.kind {
            NodeKind::Aggregate(a) => assert_eq!(a.strategy, AggStrategy::Hashed),
            other => panic!("expected Aggregate node, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn supports_partial_agg_disables_array_agg_of_record() {
        let record_col = BoundExpr::column(0, 1, 0, TypeId::of(oids::RECORD));
        let int_col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let make_agg = |agg_oid: u32, name: &str, arg: BoundExpr| LogicalAggregate {
            input: input_plan(),
            group_exprs: Vec::new(),
            grouping_sets: None,
            aggrefs: vec![BoundExpr::new(
                ExprKind::Aggref(Box::new(Aggref {
                    agg: agg_oid,
                    name: name.to_string(),
                    args: vec![arg],
                    direct_args: Vec::new(),
                    kind: AggKind::Normal,
                    distinct: false,
                    filter: None,
                    order_by: Vec::new(),
                    star: false,
                    variadic: false,
                    levels_up: 0,
                })),
                TypeId::of(oids::RECORD_ARRAY),
            )],
            having: Vec::new(),
        };
        assert!(!supports_partial_agg(&make_agg(2335, "array_agg", record_col.clone())));
        assert!(supports_partial_agg(&make_agg(2335, "array_agg", int_col)));
        assert!(supports_partial_agg(&make_agg(2147, "count", record_col)));
    }

    #[test]
    fn degenerate_grouping_folds_to_result_or_append_of_results() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.enter_level(names());

        // `SELECT 1 FROM t GROUP BY ()` -> bare `Result` discarding `t`.
        let mut single = select(vec![BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)], Vec::new(), None);
        single.has_aggs = false;
        single.group_by.sets = Some(vec![vec![]]);
        let lp_single = build_aggregate(&mut st, input_plan(), &single, Vec::new())?;
        let built_single = crate::planner::plan_logical(&mut st, &lp_single)?;
        let NodeKind::Result(res) = &built_single.kind else {
            panic!("expected Result for GROUP BY (), got {:?}", built_single.kind);
        };
        assert!(res.one_time_filter.is_none());
        assert_eq!(res.exprs.len(), 1);

        // `SELECT 1 FROM t GROUP BY (), ()` -> `Append` of two `Result`s.
        let mut multi = single.clone();
        multi.group_by.sets = Some(vec![vec![], vec![]]);
        let lp_multi = build_aggregate(&mut st, input_plan(), &multi, Vec::new())?;
        let built_multi = crate::planner::plan_logical(&mut st, &lp_multi)?;
        let NodeKind::Append(app) = &built_multi.kind else {
            panic!("expected Append for GROUP BY (), (), got {:?}", built_multi.kind);
        };
        assert_eq!(app.children.len(), 2);
        assert!(app.children.iter().all(|c| matches!(c.kind, NodeKind::Result(_))));

        // `HAVING false` propagates as `one_time_filter`.
        let mut with_having = single;
        with_having.having = Some(BoundExpr::bool_const(false));
        let lp_having = build_aggregate(&mut st, input_plan(), &with_having, Vec::new())?;
        let built_having = crate::planner::plan_logical(&mut st, &lp_having)?;
        let NodeKind::Result(res_h) = &built_having.kind else {
            panic!("expected Result for GROUP BY () HAVING false, got {:?}", built_having.kind);
        };
        assert!(res_h.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const));
        Ok(())
    }

    #[test]
    fn wave13_13c_groupingsets_2343_keeps_initplan_1_and_3() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let sql = "explain (costs off) select (select grouping(v1)) from (values ((select 1))) v(v1) group by cube(v1)";
        let raw = pgarbor_sql::parse_one(sql)?;
        let bctx = pgarbor_sql::BindContext {
            env: &env,
            session: pgarbor_sql::BindSession { database: "postgres".into() },
            io_config: pgarbor_types::IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let bound = pgarbor_sql::bind(&raw, &bctx)?;
        let inner = match bound.statement {
            pgarbor_sql::ir::BoundStatement::Explain(e) => *e.statement,
            other => panic!("expected Explain, got {other:?}"),
        };
        let opts = PlanOptions { for_explain: true, ..PlanOptions::default() };
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: opts,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let plan = crate::plan(&inner, &ctx)?;
        let rendered = crate::explain_fmt::render(&plan, &pgarbor_sql::ir::ExplainOptions {
            costs: false,
            ..Default::default()
        }, &crate::explain_fmt::ExplainSession::default())?.join("\n");
        let expected = [
            "MixedAggregate",
            "  Hash Key: (InitPlan 3).col1",
            "  Group Key: ()",
            "  InitPlan 1",
            "    ->  Result",
            "  InitPlan 3",
            "    ->  Result",
            "  ->  Result",
            "  SubPlan 2",
            "    ->  Result",
        ]
        .join("\n");
        assert_eq!(rendered, expected, "subplans={:#?}", plan.subplans);
        Ok(())
    }
}
