//! Postponing non-key target expressions above Sort / DISTINCT ON (PG `make_sort_input_target`).
use std::collections::HashMap;

use pgarbor_sql::ir::{BoundExpr, BoundQuery, BoundSelect, DistinctSpec, ExprKind, SortKey};

use crate::context::PlannerState;
use crate::logical::{LogicalNode, LogicalPlan, LogicalProject};
use crate::pushdown::is_volatile;

/// The projection that runs above the sort and `Unique`, and the keys of the sort
/// and of the `Unique` rewritten to the rows below it.
pub(super) struct Postponed {
    pub(super) exprs: Vec<BoundExpr>,
    pub(super) out: Vec<crate::plan::OutCol>,
    pub(super) order_by: Vec<SortKey>,
    pub(super) distinct: DistinctSpec,
    pub(super) has_srf: bool,
}

/// PG `make_sort_input_target`: delegates target selection and ordering to
/// [`crate::optimizer::planner::make_sort_input_target`]. With ORDER BY, output columns that are
/// neither sort keys nor grouping keys are computed after the sort (and after DISTINCT ON has
/// picked its rows) when they expand sets (and no key does), are volatile, or are expensive and
/// only a part of the rows is read.
pub(super) fn postpone_targets(st: &PlannerState, projected: LogicalPlan, sel: &BoundSelect, q: &BoundQuery) -> (LogicalPlan, Option<Postponed>) {
    // `DISTINCT` reads every column first.
    let on: &[usize] = match &sel.distinct {
        DistinctSpec::None => &[],
        DistinctSpec::On(on) => on,
        DistinctSpec::All => return (projected, None),
    };
    let LogicalNode::Project(p) = &projected.node else { return (projected, None) };
    let constant = |i: usize| p.exprs.get(i).is_some_and(|e| matches!(e.kind, ExprKind::Const(_)));
    if q.order_by.is_empty() || q.order_by.iter().all(|k| constant(k.target_idx)) {
        return (projected, None);
    }
    let keys: Vec<usize> = q.order_by.iter().map(|k| k.target_idx).chain(on.iter().copied()).collect();
    let is_key = |i: usize| keys.contains(&i) || sel.group_by.exprs.contains(&i);
    // Sets that the input has made already, as grouping keys, are columns of it by now.
    let makes_set = |e: &BoundExpr| crate::srf_cost::makes_set(e, &p.input.vars);
    let sets = p.has_srf
        && p.exprs.iter().any(makes_set)
        && keys.iter().all(|&i| p.exprs.get(i).is_some_and(|e| !e.contains_srf()));
    let computed = |i: usize, e: &BoundExpr| !is_key(i) && !e.contains_srf() && !p.input.vars.contains(e) && !e.contains_sublink();
    let volatile = |i: usize, e: &BoundExpr| computed(i, e) && crate::cte::calls_volatile(e);
    let dear = |i: usize, e: &BoundExpr| computed(i, e) && crate::qual_order::per_row(st.ctx.env, &st.subplans, e) > 10.0;
    // PG `select_parallel:1254`: when SRFs are postponed to a post-sort `ProjectSet`, also postpone
    // non-key `SubLink` targets (e.g. `ARRAY(SELECT ...)`) so they run above `Sort` / `Gather Merge`
    // rather than inside `Gather Merge`'s input target list.
    let sublink_later = |i: usize, e: &BoundExpr| sets && !is_key(i) && !p.input.vars.contains(e) && e.contains_sublink();
    let later = |i: usize| {
        p.exprs
            .get(i)
            .is_some_and(|e| volatile(i, e) || dear(i, e) || sublink_later(i, e) || (sets && makes_set(e) && !is_key(i)))
    };
    // Mark sortgroupref positions: keys, grouping expressions, and columns kept below (already-materialized
    // input vars, or non-postponed sublinks) stay in the sort input target.
    let sortgrouprefs: Vec<bool> = p
        .exprs
        .iter()
        .enumerate()
        .map(|(i, e)| is_key(i) || p.input.vars.contains(e) || (!sets && e.contains_sublink()))
        .collect();
    let target = crate::optimizer::planner::make_sort_input_target(
        st,
        &p.exprs,
        &sortgrouprefs,
        sets,
        q.limit.is_some(),
        0.0,
    );
    if !target.needs_post_sort_projection {
        return (projected, None);
    }
    // The projection above takes what the one below has computed by its expression, so a volatile call that
    // is written twice would be computed once.
    let shared = |e: &BoundExpr| crate::cte::calls_volatile(e) && p.exprs.iter().enumerate().any(|(i, other)| !later(i) && other == e);
    if p.exprs.iter().enumerate().any(|(i, e)| later(i) && shared(e)) {
        return (projected, None);
    }
    let mut lower: Vec<BoundExpr> = Vec::with_capacity(p.exprs.len().max(target.exprs.len()));
    let mut lower_out: Vec<Option<crate::plan::OutCol>> = Vec::with_capacity(p.exprs.len().max(target.exprs.len()));
    let mut slot_for: HashMap<usize, usize> = HashMap::new();
    let slot_of = |i: usize,
                   lower: &mut Vec<BoundExpr>,
                   lower_out: &mut Vec<Option<crate::plan::OutCol>>,
                   slot_for: &mut HashMap<usize, usize>| {
        if let Some(&slot) = slot_for.get(&i) {
            return slot;
        }
        let expr = &p.exprs[i];
        let dup_volatile = is_volatile(expr) && p.exprs.iter().filter(|other| *other == expr).count() > 1;
        if !dup_volatile
            && let Some(existing) = lower.iter().position(|x| x == expr) {
                slot_for.insert(i, existing);
                return existing;
            }
        lower.push(expr.clone());
        lower_out.push(projected.out.get(i).cloned());
        let slot = lower.len() - 1;
        slot_for.insert(i, slot);
        slot
    };
    // Emit non-postponed expressions in PG `make_sort_input_target` order (target-list order,
    // followed by Vars/Aggrefs/WindowFuncs pulled from postponed targets).
    for expr in &target.exprs {
        if let Some((i, _)) = p.exprs.iter().enumerate().find(|(i, e)| !later(*i) && *e == expr && !slot_for.contains_key(i)) {
            slot_of(i, &mut lower, &mut lower_out, &mut slot_for);
        } else if !p.exprs.iter().enumerate().any(|(i, e)| sublink_later(i, e) && e == expr) && !lower.contains(expr) {
            let out_col = p.input.vars.iter().position(|v| v == expr).and_then(|k| p.input.out.get(k).cloned());
            lower.push(expr.clone());
            lower_out.push(out_col);
        }
    }
    // Volatile targets that are written alike each have their own value; preserve any duplicates.
    for (i, e) in p.exprs.iter().enumerate() {
        if !later(i) && is_volatile(e) && !slot_for.contains_key(&i) {
            slot_of(i, &mut lower, &mut lower_out, &mut slot_for);
        }
    }
    let order_by: Vec<SortKey> = q
        .order_by
        .iter()
        .map(|k| SortKey { target_idx: slot_of(k.target_idx, &mut lower, &mut lower_out, &mut slot_for), ..k.clone() })
        .collect();
    let distinct = match &sel.distinct {
        DistinctSpec::On(_) => {
            DistinctSpec::On(on.iter().map(|&i| slot_of(i, &mut lower, &mut lower_out, &mut slot_for)).collect())
        }
        other => other.clone(),
    };
    for (i, e) in p.exprs.iter().enumerate() {
        if !later(i) && !p.input.vars.contains(e) && !e.contains_sublink() {
            slot_of(i, &mut lower, &mut lower_out, &mut slot_for);
        } else if sublink_later(i, e) {
            // Pull outer columns referenced inside postponed `SubLink`s so `ProjectSet` can supply them.
            let mut cols = Vec::new();
            let _ = pgarbor_sql::binder::rule_walk::walk_expr(&mut e.clone(), 0, &mut |n, depth| {
                if let ExprKind::Column(c) = &n.kind
                    && c.levels_up == depth {
                        let own = BoundExpr::column(0, c.rt_index, c.attnum, n.ty);
                        if !cols.contains(&own) {
                            cols.push(own);
                        }
                    }
                Ok(false)
            });
            for col in cols {
                if !lower.contains(&col) {
                    let out_col = p.input.vars.iter().position(|v| v == &col).and_then(|k| p.input.out.get(k).cloned());
                    lower.push(col);
                    lower_out.push(out_col);
                }
            }
        }
    }
    let out: Vec<_> = lower
        .iter()
        .zip(lower_out)
        .map(|(e, o)| o.unwrap_or_else(|| crate::plan::OutCol { name: "?column?".into(), ty: e.type_id() }))
        .collect();
    let below_has_srf = lower.iter().any(|e| !p.input.vars.contains(e) && makes_set(e));
    let has_srf = target.have_postponed_srfs || p.exprs.iter().enumerate().any(|(i, e)| later(i) && makes_set(e));
    let kept = Postponed { exprs: p.exprs.clone(), out: projected.out.clone(), order_by, distinct, has_srf };
    let below = LogicalProject { input: p.input.clone(), n_visible: lower.len(), exprs: lower.clone(), has_srf: below_has_srf };
    let plan = LogicalPlan {
        node: LogicalNode::Project(Box::new(below)),
        vars: lower,
        out,
        rels: projected.rels.clone(),
        level: projected.level,
    };
    (plan, Some(kept))
}
