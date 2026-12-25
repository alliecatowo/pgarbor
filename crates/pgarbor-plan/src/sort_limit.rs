//! ORDER BY / LIMIT / DISTINCT planning and ordering reasoning (PLN-09). PG references:
//! `optimizer/path/pathkeys.c` (`pathkeys_contained_in`, `make_pathkeys_for_sortclauses`),
//! `plan/planner.c` (`create_ordered_paths`, `create_distinct_paths`, `create_limit_path`),
//! `plan/createplan.c` (`make_sort`, `create_limit_plan`, `make_unique_from_sortclauses`),
//! `nodeSort.c` (bounded sort), `nodeLimit.c` (WITH TIES).
//!
//! ## Logical build (`build_sort_limit_distinct`)
//! Applied to the SELECT block's projected plan (`LogicalProject` over all target entries incl. junk):
//! 1. DISTINCT / DISTINCT ON (`sel.distinct`): `LogicalDistinct`. Plain `DISTINCT`: key = all visible
//!    slots; the ORDER BY keys (which `bind` guaranteed are among the visible entries) sort afterwards.
//!    `DISTINCT ON (..)`: key = the ON expressions' slots; the input is sorted by the ORDER BY keys
//!    first (the binder guaranteed the ON keys are a prefix of them) and `on = true`.
//! 2. ORDER BY (`q.order_by: Vec<SortKey>` with `target_idx` into the target list): `LogicalSort` with
//!    [`sort_key_specs`] (expr = target entry expression, direction, NULLS, `using_op`).
//! 3. LIMIT/OFFSET (`q.limit`, `q.offset`, `q.limit_with_ties`) -> `LogicalLimit` (ties keys = the sort
//!    keys; `WITH TIES` without sort keys is a binder error already).
//! 4. A final projection removes junk entries (`n_visible`) when there are any.
//! Order of nodes bottom-up: Project -> Distinct -> Sort -> Limit -> (final Project).
//! `DISTINCT ON` with an ORDER BY has the sort below: which row of a group comes first depends on it.
//!
//! ## Physical
//! These steps make paths ([`crate::paths`]) from those of their input:
//! * a sort is [`crate::upper::ordered`], and [`sort_node`] its node. Keys that say nothing new, because an equality ties
//!   them to a constant or to an earlier key, are dropped ([`Equal`]).
//! * [`limit_paths`]: the input is planned for the part of its rows that is read, and a sort keeps no more than these.
//! * [`distinct_paths`]: sorted input (`Unique`), or a hash table (`HashAggregate`) for plain DISTINCT of hashable types.
//!   The keys are sorted in the sequence of the ORDER BY, so that another sort is not needed.
use std::collections::HashMap;
use std::rc::Rc;

use pgarbor_sql::ir::ExprKind;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, BoundQuery, BoundSelect, DistinctSpec, SortKey};
use pgarbor_types::{oids, Datum, TypeId};

use crate::append::{append, Shape};
use crate::context::PlannerState;
use crate::cost::CPU_OPERATOR_COST;
use crate::logical::{LogicalBindCtes, LogicalDistinct, LogicalLimit, LogicalNode, LogicalPlan, LogicalProject, LogicalSetKind, LogicalSetOp, LogicalSort};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{DistinctNode, DistinctStrategy, LimitNode, NodeKind, PlanNode, SortKeySpec, SortNode};
use crate::pushdown::is_volatile;
use crate::scan_cost::Cost;
use crate::wanted::{gives, Equal, RowCount, Share};

/// A locking SELECT sorts before it locks (PG: `Limit -> LockRows -> Sort`), so that LIMIT locks
/// only the rows it pulls. A sort key that cannot be evaluated a second time, by the projection
/// above, keeps the sort on top.
pub(crate) fn sorts_below_lock(sel: &BoundSelect, q: &BoundQuery) -> bool {
    !q.locking.is_empty()
        && !q.order_by.is_empty()
        && !sel.has_target_srfs
        && q.order_by.iter().all(|k| {
            sel.target_list.get(k.target_idx).is_some_and(|t| !t.expr.contains_sublink() && !is_volatile(&t.expr))
        })
}

/// The sort of [`sorts_below_lock`], over the rows of the FROM/WHERE tree.
pub(crate) fn sort_below_lock(input: LogicalPlan, sel: &BoundSelect, q: &BoundQuery) -> Result<LogicalPlan> {
    let targets: Vec<BoundExpr> = sel.target_list.iter().map(|t| t.expr.clone()).collect();
    Ok(wrap_sort(input, sort_key_specs(&q.order_by, &targets)?))
}

/// The projection that runs above the sort and `Unique`, and the keys of the sort
/// and of the `Unique` rewritten to the rows below it.
struct Postponed {
    exprs: Vec<BoundExpr>,
    out: Vec<crate::plan::OutCol>,
    order_by: Vec<SortKey>,
    distinct: DistinctSpec,
    has_srf: bool,
}

/// PG `make_sort_input_target`: delegates target selection and ordering to
/// [`crate::optimizer::planner::make_sort_input_target`]. With ORDER BY, output columns that are
/// neither sort keys nor grouping keys are computed after the sort (and after DISTINCT ON has
/// picked its rows) when they expand sets (and no key does), are volatile, or are expensive and
/// only a part of the rows is read.
fn postpone_targets(st: &PlannerState, projected: LogicalPlan, sel: &BoundSelect, q: &BoundQuery) -> (LogicalPlan, Option<Postponed>) {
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
        if !dup_volatile {
            if let Some(existing) = lower.iter().position(|x| x == expr) {
                slot_for.insert(i, existing);
                return existing;
            }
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
                if let ExprKind::Column(c) = &n.kind {
                    if c.levels_up == depth {
                        let own = BoundExpr::column(0, c.rt_index, c.attnum, n.ty);
                        if !cols.contains(&own) {
                            cols.push(own);
                        }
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

/// Append Distinct/Sort/Limit (and the junk-stripping projection) above `projected` (module docs).
pub fn build_sort_limit_distinct(st: &mut PlannerState, projected: LogicalPlan, sel: Option<&BoundSelect>, q: &BoundQuery) -> Result<LogicalPlan> {
    let n_visible = match &projected.node {
        LogicalNode::Project(p) => p.n_visible.min(projected.width()),
        _ => projected.width(),
    };
    let (mut cur, postponed) = match sel {
        Some(sel) => postpone_targets(st, projected, sel, q),
        None => (projected, None),
    };
    let distinct = match &postponed {
        Some(later) => Some(&later.distinct),
        None => sel.map(|s| &s.distinct),
    };
    let q_order = match &postponed {
        Some(later) => &later.order_by,
        None => &q.order_by,
    };
    match distinct {
        Some(DistinctSpec::All) => {
            // Equal expressions share one sort-group reference in PostgreSQL, so `DISTINCT a, b, a` keys on `a, b`.
            // A volatile expression is evaluated for each entry, so each entry keys on its own value.
            let mut key_slots: Vec<u32> = Vec::with_capacity(n_visible);
            let mut seen: Vec<&BoundExpr> = Vec::with_capacity(n_visible);
            for i in 0..n_visible {
                let e = &cur.vars[i];
                if is_volatile(e) || !seen.contains(&e) {
                    seen.push(e);
                    key_slots.push(slot_u32(i)?);
                }
            }
            cur = wrap_distinct(cur, key_slots, false);
            let keys = sort_key_specs(&q.order_by, &cur.vars)?;
            if !keys.is_empty() {
                cur = wrap_sort(cur, keys);
            }
        }
        Some(DistinctSpec::On(idxs)) => {
            let keys = sort_key_specs(q_order, &cur.vars)?;
            if !keys.is_empty() {
                cur = wrap_sort(cur, keys);
            }
            let width = cur.width();
            let mut key_slots: Vec<u32> = Vec::with_capacity(idxs.len());
            for &i in idxs {
                check_slot(i, width, "DISTINCT ON")?;
                key_slots.push(slot_u32(i)?);
            }
            cur = wrap_distinct(cur, key_slots, true);
            // The first rows of the groups may be found in another order.
            let keys = sort_key_specs(q_order, &cur.vars)?;
            if !keys.is_empty() {
                cur = wrap_sort(cur, keys);
            }
        }
        // Already sorted below `LockRows`.
        _ if sel.is_some_and(|s| sorts_below_lock(s, q)) => {}
        _ => {
            let keys = sort_key_specs(q_order, &cur.vars)?;
            if !keys.is_empty() {
                cur = wrap_sort(cur, keys);
            }
        }
    }
    if let Some(later) = postponed {
        let rels = cur.rels.clone();
        let level = cur.level;
        cur = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject { input: cur, exprs: later.exprs.clone(), n_visible, has_srf: later.has_srf })),
            vars: later.exprs,
            out: later.out,
            rels,
            level,
        };
    }
    if q.limit.is_some() || q.offset.is_some() || q.limit_with_ties {
        let ties_keys = if q.limit_with_ties { sort_key_specs(&q.order_by, &cur.vars)? } else { Vec::new() };
        cur = wrap_limit(cur, q.limit.clone(), q.offset.clone(), q.limit_with_ties, ties_keys);
    }
    if n_visible < cur.width() {
        let exprs: Vec<BoundExpr> = cur.vars[..n_visible].to_vec();
        let out = cur.out[..n_visible].to_vec();
        let rels = cur.rels.clone();
        let level = cur.level;
        cur = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject { input: cur, exprs: exprs.clone(), n_visible, has_srf: false })),
            vars: exprs,
            out,
            rels,
            level,
        };
    }
    Ok(cur)
}

/// Convert bound `SortKey`s (target-list indexes) to executable key specs over `vars` (the projected
/// plan's output expressions): `SortKeySpec { expr: vars[key.target_idx].clone(), descending,
/// nulls_first, collation: 0 (or the expression's collation), using_op }`.
pub fn sort_key_specs(keys: &[SortKey], vars: &[BoundExpr]) -> Result<Vec<SortKeySpec>> {
    let mut out: Vec<SortKeySpec> = Vec::with_capacity(keys.len());
    for k in keys {
        let expr = match vars.get(k.target_idx) {
            Some(e) => e.clone(),
            None => return Err(PgError::internal(format!("ORDER BY refers to missing target entry {}", k.target_idx))),
        };
        out.push(SortKeySpec {
            expr,
            descending: k.descending,
            nulls_first: k.nulls_first,
            collation: 0,
            using_op: k.using_op.clone(),
        });
    }
    Ok(out)
}

/// Does an input with ordering `have` satisfy the requested ordering `want` (prefix semantics)?
pub fn ordering_satisfies(have: &[SortKeySpec], want: &[SortKeySpec]) -> Result<bool> {
    if want.len() > have.len() {
        return Ok(false);
    }
    Ok(want.iter().zip(have.iter()).all(|(w, h)| gives(h, w)))
}

/// The part of the rows a query reads that a `LIMIT` below it leaves, as [`Goal::fraction`] counts, when it is asked for
/// `fraction` itself (PG `preprocess_limit`).
fn part_below(share: &Share, fraction: f64) -> f64 {
    const GUESS: f64 = 0.1;
    let number = |n: Option<RowCount>| match n {
        None => Some(0.0),
        Some(RowCount::Known(n)) => Some(n),
        Some(RowCount::Unknown) => None,
    };
    let offset = number(share.offset);
    if share.limit.is_some() {
        let limit = number(share.limit).zip(offset).map_or(GUESS, |(count, offset)| count + offset);
        // Of a number of rows and a part of them the number is probably less.
        return match (fraction >= 1.0, limit >= 1.0) {
            _ if fraction <= 0.0 => limit,
            (true, true) | (false, false) => fraction.min(limit),
            (true, false) => fraction,
            (false, true) => limit,
        };
    }
    if fraction <= 0.0 || offset == Some(0.0) {
        return fraction;
    }
    let skipped = offset.unwrap_or(GUESS);
    match (fraction >= 1.0, skipped >= 1.0) {
        (true, true) => fraction + skipped,
        (true, false) => skipped,
        (false, true) => fraction,
        // All of them, it seems.
        (false, false) => if fraction + skipped >= 1.0 { 0.0 } else { fraction + skipped },
    }
}

/// `LIMIT` on each path of its input (PG `create_limit_path`).
pub(crate) fn limit_paths(st: &mut PlannerState, l: &LogicalLimit, goal: Goal) -> Result<Rel> {
    // `LIMIT NULL` and `OFFSET 0` take every row, and are no step of the plan (PG `limit_needed`).
    let every = |e: Option<&BoundExpr>, zero: bool| {
        e.is_none_or(|e| e.is_null_const() || (zero && matches!(e.as_const(), Some(Datum::Int8(0) | Datum::Int4(0)))))
    };
    // The constant is often written with another type, so it is folded first.
    let count = l.count.clone().map(|e| crate::simplify::simplify_expr(st, e)).transpose()?;
    let offset = l.offset.clone().map(|e| crate::simplify::simplify_expr(st, e)).transpose()?;
    if every(count.as_ref(), false) && every(offset.as_ref(), true) {
        return crate::upper::paths(st, &l.input, goal);
    }
    let share = Share::of_limit(count.as_ref(), offset.as_ref(), st.ctx.param_values.as_deref());
    let below = Goal {
        fraction: part_below(&share, goal.fraction),
        kept: share.kept().filter(|_| !l.with_ties),
        ..Goal::default()
    };
    let input = crate::upper::paths(st, &l.input, below)?;
    let shown = Rc::new((l.count.clone(), l.offset.clone(), l.with_ties, l.ties_keys.clone()));
    input.map(|path| {
        let (cost, rows) = share.limited(path.cost, path.rows);
        let shown = Rc::clone(&shown);
        let made = path.above(st, cost, move |st, child| {
            let (count, offset, with_ties, ties_keys) = shown.as_ref();
            let (out, vars) = (child.out.clone(), child.vars.clone());
            let kind = NodeKind::Limit(Box::new(LimitNode {
                input: child,
                count: count.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?,
                offset: offset.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?,
                with_ties: *with_ties,
                ties_keys: ties_keys.clone(),
            }));
            let mut node = st.new_node(kind, out);
            node.vars = vars;
            Ok(node)
        });
        Ok(Path { rows, ..made })
    })
}

/// Whether rows can be told apart by hashing these keys. PG has no hashing for anonymous records: they are
/// deduplicated by comparison alone, so a field type without a comparison raises only if two rows get as far as
/// that field.
fn hashable(st: &PlannerState, keys: &[BoundExpr]) -> Result<bool> {
    let mut hashable = true;
    for key in keys {
        hashable &= pgarbor_types::compare::is_hashable(st.ctx.env, key.ty)?;
    }
    Ok(hashable)
}

/// `DISTINCT` (PG `create_final_distinct_paths`), or `UNION` over the rows of an `Append`.
pub(crate) fn distinct_paths(st: &mut PlannerState, d: &LogicalDistinct, goal: Goal) -> Result<Rel> {
    // The columns of a set operation have collations of their own.
    let collation = |slot: u32| d.input.vars.get(slot as usize).map_or(0, |v| v.collation);
    let collations: Vec<Oid> = d.key_slots.iter().map(|&slot| collation(slot)).collect();
    let mut exprs = Vec::with_capacity(d.key_slots.len());
    for &slot in &d.key_slots {
        let var = d.input.vars.get(slot as usize).map(|e| e.clone().collated(collation(slot)));
        exprs.push(var.ok_or_else(|| PgError::internal(format!("DISTINCT key slot {slot} does not exist")))?);
    }
    let made = Made { slots: d.key_slots.clone(), collations };
    // PG has no hashing for anonymous records: they are deduplicated by comparison alone, so a
    // field type without a comparison raises only if two rows get as far as that field.
    let hashes = !d.on && hashable(st, &exprs)?;
    let sorts = sortable(st, &exprs)?;
    if let LogicalNode::SetOp(union) = &d.input.node {
        if union.kind == LogicalSetKind::UnionAll {
            return union_paths(st, d, union, &exprs, made, (hashes, sorts), goal);
        }
    }
    // `DISTINCT ON` takes the first row of each group in this order.
    let (source, first_by) = match &d.input.node {
        LogicalNode::Sort(s) if d.on => (&s.input, s.keys.as_slice()),
        _ => (&d.input, goal.order_by.as_slice()),
    };
    let equal = Equal::in_rows_of(source);
    let needed = equal.distinct(&exprs);
    let first_by = equal.needed(first_by);
    // The keys that the result is sorted by come first (PG `transformDistinctClause`).
    let mut keys: Vec<SortKeySpec> = first_by.iter().take_while(|k| needed.contains(&&k.expr)).cloned().collect();
    for e in needed {
        if !keys.iter().any(|k| k.expr == *e) {
            keys.push(asc_key(e.clone()));
        }
    }
    let keys = equal.needed(&keys);
    let columns = keys.len();
    let order = if d.on && first_by.len() > columns { first_by } else { keys.clone() };
    let input = crate::upper::paths(st, source, goal.ordered(order.clone(), true))?;
    let rows = input.cheapest()?.rows;
    let groups = if has_groups(source) { rows } else { crate::join_size::groups(st, source, &exprs, rows)?.0 };
    let mut out = input.next();
    if d.on && keys.is_empty() {
        for path in &input.paths {
            if let Some(sorted) = crate::upper::in_order(st, source, &input, path, &order, Some(1.0))? {
                out.add(first_row(st, &sorted));
            }
        }
        return Ok(out);
    }
    if keys.is_empty() && !exprs.is_empty() {
        // All rows are duplicates: the first one is the result.
        for path in &input.paths {
            out.add(first_row(st, path));
        }
        return Ok(out);
    }
    if sorts {
        for path in &input.paths {
            let mut sequences = vec![order.clone()];
            if st.ctx.options.enable_distinct_reordering {
                // The keys behind those of `DISTINCT ON` say which row is the first one, and stay behind them.
                if let Some((mut other, matched)) = crate::upper::resequenced(&input.equal, &path.order, &keys) {
                    other.extend(order[columns..].iter().cloned());
                    if matched == order.len() || st.ctx.options.enable_incremental_sort {
                        sequences.push(other);
                    }
                }
            }
            for keys in sequences {
                if let Some(sorted) = crate::upper::in_order(st, source, &input, path, &keys, None)? {
                    out.add(unique(st, &sorted, columns, groups, made.clone()));
                }
            }
        }
    }
    if hashes && (st.ctx.options.enable_hashagg || out.paths.is_empty()) {
        out.add(hashed(st, input.cheapest()?, &exprs, keys.len(), groups, made));
    }
    Ok(out)
}

/// The columns of a `Distinct` node.
#[derive(Clone)]
struct Made {
    slots: Vec<u32>,
    collations: Vec<Oid>,
}

fn distinct_node(st: &mut PlannerState, input: PlanNode, strategy: DistinctStrategy, made: &Made) -> PlanNode {
    let (out, vars) = (input.out.clone(), input.vars.clone());
    let kind = DistinctNode { strategy, input, key_slots: made.slots.clone(), collations: made.collations.clone() };
    let mut node = st.new_node(NodeKind::Distinct(Box::new(kind)), out);
    node.vars = vars;
    node
}

/// The first row of each run of equal ones (PG `create_upper_unique_path`).
fn unique(st: &PlannerState, input: &Path, keys: usize, groups: f64, made: Made) -> Path {
    let cost = Cost { total: input.cost.total + CPU_OPERATOR_COST * input.rows * keys as f64, ..input.cost };
    let path = input.above(st, cost, move |st, input| Ok(distinct_node(st, input, DistinctStrategy::Sorted, &made)));
    Path { rows: groups, ..path }
}

fn hashed(st: &PlannerState, input: &Path, exprs: &[BoundExpr], keys: usize, groups: f64, made: Made) -> Path {
    let cost = input.cost.hashed(input.rows, groups, keys, 0.0).spilled(input.rows, input.width, groups, 0, st.ctx.options.hash_mem);
    // PG `create_agg_path` (`pathnode.c:3442-3444`): add target-list evaluation cost per output row.
    let tlist_per_row: f64 = exprs
        .iter()
        .map(|e| crate::qual_order::per_row(st.ctx.env, &st.subplans, e) * CPU_OPERATOR_COST)
        .sum();
    let cost = Cost { total: cost.total + tlist_per_row * groups, ..cost };
    let path = input.above(st, cost, move |st, input| Ok(distinct_node(st, input, DistinctStrategy::Hashed, &made)));
    let disabled = input.disabled + u32::from(!st.ctx.options.enable_hashagg);
    Path { rows: groups, disabled, order: Vec::new(), ..path }
}

/// PG `generate_union_paths`: the rows of all inputs hashed or sorted, or the sorted inputs merged.
fn union_paths(st: &mut PlannerState, d: &LogicalDistinct, union: &LogicalSetOp, exprs: &[BoundExpr], made: Made, (hashes, sorts): (bool, bool), goal: Goal) -> Result<Rel> {
    let mut leaves = Vec::new();
    crate::setop::union_leaves(union, true, &mut leaves);
    let children = crate::setop::children(st, &leaves, &union.collations, sorts)?;
    let mut out = Rel::new(goal.first_rows(), Rc::default());
    let keys: Vec<SortKeySpec> = exprs.iter().cloned().map(asc_key).collect();
    let shape = Rc::new(Shape { vars: d.input.vars.clone(), out: d.input.out.clone(), ..Shape::default() });
    let all = append(st, children.iter().map(|c| c.rel.cheapest().cloned()).collect::<Result<_>>()?, Vec::new(), &shape);
    // The worst case: nothing is known about duplicates between the inputs.
    let groups = all.rows;
    if exprs.is_empty() {
        out.add(unique(st, &all, 0, 1.0, made));
        return Ok(out);
    }
    if hashes {
        out.add(hashed(st, &all, exprs, exprs.len(), groups, made.clone()));
    }
    if sorts {
        let sorted = crate::paths::sort(st, &all, keys.clone(), 0, 1.0, None);
        out.add(unique(st, &sorted, keys.len(), groups, made.clone()));
        let sorted: Option<Vec<Rc<Path>>> =
            children.iter().map(|c| c.rel.sorted(&c.keys, false).filter(|_| c.keys.len() == exprs.len()).cloned()).collect();
        if let Some(sorted) = sorted {
            let merged = append(st, sorted, keys, &shape);
            out.add(unique(st, &merged, exprs.len(), groups, made));
        }
    }
    Ok(out)
}

/// The rows of `lp` are groups, so there are as many different ones as rows, as far as PostgreSQL guesses.
pub(crate) fn has_groups(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Aggregate(_) => true,
        LogicalNode::Project(p) => has_groups(&p.input),
        LogicalNode::Window(w) => has_groups(&w.input),
        LogicalNode::Sort(s) => has_groups(&s.input),
        LogicalNode::Distinct(d) => has_groups(&d.input),
        _ => false,
    }
}

/// Whether rows can be sorted by these keys.
pub(crate) fn sortable(st: &PlannerState, keys: &[BoundExpr]) -> Result<bool> {
    let mut sortable = true;
    for key in keys {
        // The fields of an anonymous record are looked at when two are compared.
        sortable &= key.ty.oid == oids::RECORD || pgarbor_types::compare::is_orderable(st.ctx.env, key.ty)?;
    }
    Ok(sortable)
}

/// All rows of `input` are duplicates: its first one is the result.
fn first_row(st: &PlannerState, input: &Path) -> Path {
    let one = Share { limit: Some(RowCount::Known(1.0)), ..Share::default() };
    let (cost, rows) = one.limited(input.cost, input.rows);
    let path = input.above(st, cost, move |st, input| {
        let (out, vars) = (input.out.clone(), input.vars.clone());
        let count = Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
        let limit = LimitNode { input, count, offset: None, with_ties: false, ties_keys: Vec::new() };
        let mut node = st.new_node(NodeKind::Limit(Box::new(limit)), out);
        node.vars = vars;
        Ok(node)
    });
    Path { rows, ..path }
}

// ---------------------------------------------------------------------------------------------
// Private helpers
// ---------------------------------------------------------------------------------------------

/// Numbers of the columns `exprs` read, each once.
pub(crate) fn columns_of(exprs: &[BoundExpr]) -> Vec<i16> {
    let mut cols = Vec::new();
    for e in exprs {
        e.collect_columns(0, &mut cols);
    }
    let mut attnums: Vec<i16> = cols.iter().map(|c| c.attnum).collect();
    attnums.sort_unstable();
    attnums.dedup();
    attnums
}

/// Ascending, NULLS LAST key on `expr` (PG default for sort/distinct keys without explicit clauses).
fn asc_key(expr: BoundExpr) -> SortKeySpec {
    SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None }
}

fn slot_u32(i: usize) -> Result<u32> {
    u32::try_from(i).map_err(|_| PgError::internal("sort/distinct slot index out of range"))
}

fn check_slot(i: usize, width: usize, what: &str) -> Result<()> {
    if i < width {
        Ok(())
    } else {
        Err(PgError::internal(format!("{what} refers to missing target entry {i}")))
    }
}

/// `Sort` over `child` (keeps the child's output slots and bind-time vars), which is sorted by the first `presorted` keys.
/// Only the first `kept` rows are wanted.
pub(crate) fn sort_node(st: &mut PlannerState, child: PlanNode, keys: Vec<SortKeySpec>, kept: Option<f64>, presorted: usize) -> Result<PlanNode> {
    let input = crate::subplan::compute_keys(st, child, keys.iter().map(|k| &k.expr))?;
    let (out, vars) = (input.out.clone(), input.vars.clone());
    let limit = kept.filter(|k| (0.0..9e15).contains(k)).map(|k| k as u64);
    let mut node = st.new_node(NodeKind::Sort(Box::new(SortNode { input, keys, limit, presorted })), out);
    node.vars = vars;
    Ok(node)
}

/// Wrap `input` in a logical node that passes its output slots (vars, out, rels, level) through unchanged.
fn wrap_plan(input: LogicalPlan, node: impl FnOnce(LogicalPlan) -> LogicalNode) -> LogicalPlan {
    let vars = input.vars.clone();
    let out = input.out.clone();
    let rels = input.rels.clone();
    let level = input.level;
    LogicalPlan { node: node(input), vars, out, rels, level }
}

pub(crate) fn wrap_sort(input: LogicalPlan, keys: Vec<SortKeySpec>) -> LogicalPlan {
    wrap_plan(input, |input| LogicalNode::Sort(Box::new(LogicalSort { input, keys })))
}

/// Give the WITH queries of the level `input` is the top of their outer columns.
pub(crate) fn wrap_bind_ctes(input: LogicalPlan, binds: Vec<crate::plan::CteBind>) -> LogicalPlan {
    wrap_plan(input, |input| LogicalNode::BindCtes(Box::new(LogicalBindCtes { input, binds })))
}

fn wrap_distinct(input: LogicalPlan, key_slots: Vec<u32>, on: bool) -> LogicalPlan {
    wrap_plan(input, |input| LogicalNode::Distinct(Box::new(LogicalDistinct { input, key_slots, on })))
}

fn wrap_limit(input: LogicalPlan, count: Option<BoundExpr>, offset: Option<BoundExpr>, with_ties: bool, ties_keys: Vec<SortKeySpec>) -> LogicalPlan {
    wrap_plan(input, |input| LogicalNode::Limit(Box::new(LogicalLimit { input, count, offset, with_ties, ties_keys })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pgarbor_sql::ir::OpRef;
    use pgarbor_types::TypeId;
    use pgarbor_types::catalog_data::Volatility;

    fn col(attnum: i16) -> BoundExpr {
        BoundExpr::column(0, 1, attnum, TypeId::of(23))
    }

    fn key(e: BoundExpr, descending: bool) -> SortKeySpec {
        SortKeySpec { expr: e, descending, nulls_first: descending, collation: 0, using_op: None }
    }

    #[test]
    fn ordering_prefix_satisfied() {
        let have = vec![key(col(1), false), key(col(2), false)];
        assert!(ordering_satisfies(&have, &[key(col(1), false)]).unwrap());
        assert!(ordering_satisfies(&have, &have).unwrap());
        assert!(ordering_satisfies(&have, &[]).unwrap());
    }

    #[test]
    fn ordering_mismatch_not_satisfied() {
        let have = vec![key(col(1), false)];
        // wrong column
        assert!(!ordering_satisfies(&have, &[key(col(2), false)]).unwrap());
        // wrong direction
        assert!(!ordering_satisfies(&have, &[key(col(1), true)]).unwrap());
        // longer than the child ordering
        assert!(!ordering_satisfies(&have, &[key(col(1), false), key(col(2), false)]).unwrap());
        // not a prefix
        let have2 = vec![key(col(1), false), key(col(2), false)];
        assert!(!ordering_satisfies(&have2, &[key(col(2), false)]).unwrap());
    }

    #[test]
    fn ordering_using_op_must_match() {
        let op = OpRef {
            op: 97,
            proc: 65,
            name: "<".to_string(),
            volatility: Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let have = vec![key(col(1), false)];
        let mut want = key(col(1), false);
        want.using_op = Some(op);
        assert!(!ordering_satisfies(&have, &[want]).unwrap());
    }

    #[test]
    fn sort_key_specs_maps_target_entries() {
        let vars = vec![col(1), col(2)];
        let keys = vec![SortKey { target_idx: 1, descending: true, nulls_first: true, using_op: None }];
        let specs = sort_key_specs(&keys, &vars).unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].expr, col(2));
        assert!(specs[0].descending && specs[0].nulls_first);
        assert_eq!(specs[0].collation, 0);
        // missing target entry is an internal error, never a panic
        let bad = vec![SortKey { target_idx: 5, descending: false, nulls_first: false, using_op: None }];
        assert!(sort_key_specs(&bad, &vars).is_err());
    }

    /// PostgreSQL's `preprocess_limit`: the number of rows wins over a part of them.
    #[test]
    fn a_limit_says_which_part_of_the_input_is_read() {
        let known = |n: f64| Some(RowCount::Known(n));
        let share = |limit, offset| Share { limit, offset };
        assert_eq!(part_below(&share(known(10.0), known(5.0)), 0.0), 15.0);
        assert_eq!(part_below(&share(known(10.0), known(5.0)), 3.0), 3.0);
        assert_eq!(part_below(&share(known(10.0), None), 0.5), 10.0);
        assert_eq!(part_below(&share(Some(RowCount::Unknown), None), 0.0), 0.1);
        assert_eq!(part_below(&share(Some(RowCount::Unknown), None), 3.0), 3.0);
        assert_eq!(part_below(&share(None, known(5.0)), 0.0), 0.0);
        assert_eq!(part_below(&share(None, known(5.0)), 1.0), 6.0);
        assert_eq!(part_below(&share(None, Some(RowCount::Unknown)), 0.95), 0.0);
    }

    #[test]
    fn postpone_targets_defers_nonkey_sublink_alongside_srf() {
        use pgarbor_catalog::testing;
        use pgarbor_sql::ir::{FuncCallExpr, SubLink, SubLinkKind};
        use crate::context::{PlanContext, PlanOptions};
        use crate::logical::{LogicalScan, ScanSource};
        use crate::plan::OutCol;

        let (_kv, env) = testing::bootstrapped().expect("bootstrap");
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let st = PlannerState::new(&ctx);
        let two = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let tenthous = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let srf = BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: 1067,
                name: "generate_series".into(),
                args: vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4), two.clone()],
                variadic: false,
                retset: true,
                volatility: Volatility::Immutable,
                strict: true,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                input_collation: 0,
                packed_arg: false,
                identity_next: false,
                written_args: None,
            })),
            TypeId::INT4,
        );
        let sub_q = BoundQuery {
            body: pgarbor_sql::ir::QueryBody::Select(Box::new(BoundSelect {
                range_table: Vec::new(),
                from: Vec::new(),
                where_: None,
                target_list: vec![pgarbor_sql::ir::TargetEntry {
                    expr: BoundExpr::column(1, 1, 1, TypeId::INT4),
                    name: "two".into(),
                    junk: false,
                    origin: None,
                }],
                group_by: pgarbor_sql::ir::GroupBy::default(),
                having: None,
                distinct: DistinctSpec::None,
                windows: Vec::new(),
                has_aggs: false,
                has_windows: false,
                has_target_srfs: false,
                has_sublinks: false,
            })),
            ctes: Vec::new(),
            output: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            limit_with_ties: false,
            limit_all: false,
            locking: Vec::new(),
        };
        let arr_sub = BoundExpr::new(
            ExprKind::SubLink(Box::new(SubLink {
                kind: SubLinkKind::Array,
                test: None,
                ops: Vec::new(),
                eq_ops: Vec::new(),
                subquery: std::sync::Arc::new(sub_q.clone()),
            })),
            TypeId::of(oids::INT4_ARRAY),
        );
        let scan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::Values { rows: Vec::new() },
                quals: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                policies: Vec::new(),
                reads: None,
            })),
            vars: vec![two.clone(), tenthous.clone()],
            out: vec![OutCol { name: "two".into(), ty: TypeId::INT4 }, OutCol { name: "tenthous".into(), ty: TypeId::INT4 }],
            rels: vec![1],
            level: 0,
        };
        let proj = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject {
                input: scan,
                exprs: vec![srf, arr_sub.clone(), tenthous.clone()],
                n_visible: 2,
                has_srf: true,
            })),
            vars: Vec::new(),
            out: vec![
                OutCol { name: "generate_series".into(), ty: TypeId::INT4 },
                OutCol { name: "array".into(), ty: TypeId::of(oids::INT4_ARRAY) },
                OutCol { name: "tenthous".into(), ty: TypeId::INT4 },
            ],
            rels: vec![1],
            level: 0,
        };
        let sel = BoundSelect {
            range_table: Vec::new(),
            from: Vec::new(),
            where_: None,
            target_list: Vec::new(),
            group_by: pgarbor_sql::ir::GroupBy::default(),
            having: None,
            distinct: DistinctSpec::None,
            windows: Vec::new(),
            has_aggs: false,
            has_windows: false,
            has_target_srfs: true,
            has_sublinks: true,
        };
        let q = BoundQuery {
            order_by: vec![SortKey { target_idx: 2, descending: false, nulls_first: false, using_op: None }],
            ..sub_q
        };
        let (lower, postponed) = postpone_targets(&st, proj, &sel, &q);
        assert!(postponed.is_some());
        assert!(!lower.vars.iter().any(|e| e.contains_sublink()), "expected SubLink postponed out of lower: {:?}", lower.vars);
        assert!(lower.vars.contains(&two), "expected outer column `two` pulled into lower: {:?}", lower.vars);
        assert!(lower.vars.contains(&tenthous), "expected sort key `tenthous` in lower: {:?}", lower.vars);
    }
}
