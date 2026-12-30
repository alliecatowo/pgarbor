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
mod outer_agg;
mod parts;
mod paths;
mod presorted;
mod rollup;
mod useless;
#[cfg(test)]
mod tests;

pub use outer_agg::lift_outer_aggregates;
pub(crate) use paths::aggregate_paths;

use parts::Parts;

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_query};
use pgarbor_sql::ir::{Aggref, BoundExpr, BoundSelect, ColumnRef, ExprKind, GroupingExpr, SortExpr};
use pgarbor_types::{oids, registry::base_type, TypeId};

use crate::context::{PlannerState, FIXED_KEY_RT, OUTER_AGG_RT};
use crate::cte::calls_volatile;
use crate::logical::{LogicalAggregate, LogicalFilter, LogicalNode, LogicalPlan};
use crate::plan::{AggCall, OutCol, SortKeySpec};
use crate::pushdown;
use crate::simplify::split_conjuncts;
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
