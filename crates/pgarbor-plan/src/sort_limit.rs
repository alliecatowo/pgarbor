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
//!
//! Implementation note (deviation, required by the lease acceptance "`select distinct b` with ORDER BY b ->
//! Sort + Distinct Sorted"): for plain `DISTINCT` WITH an ORDER BY the bottom-up order is
//! Project -> Sort -> Distinct -> Limit -> (final Project). The sort keys are the ORDER BY keys followed by
//! the remaining visible slots, so that rows equal on all visible slots are adjacent for `Sorted`
//! de-duplication and the output stays ordered by the ORDER BY keys (PG `create_distinct_paths` does the
//! same). Plain DISTINCT without ORDER BY and all DISTINCT ON forms keep the order above.
//!
//! ## Physical
//! * `plan_sort`: keys that say nothing new, because an equality ties them to a constant or to an earlier key, are
//!   dropped ([`Equal`]). Skip the `Sort` if the child's `ordering` satisfies the others
//!   ([`ordering_satisfies`]: requested keys are a PREFIX of the child's ordering, comparing structurally
//!   equal expressions, same direction and NULLS placement). Otherwise `Sort`; if the parent is a `Limit` with a
//!   constant count (and no ties) set `SortNode::limit = count + offset` (top-N).
//! * Each of the three tells the scan below through `PlannerState::wanted` what becomes of its rows, and the scan
//!   takes an index in that order where that is cheaper.
//! * `plan_limit`: `LimitNode` with expressions simplified; `Limit 0` constants may be replaced by a `Result`
//!   with `one_time_filter = false`.
//! * `plan_distinct`: `Hashed` (HashAggregate-like, `enable_hashagg`, hashable types) for plain DISTINCT
//!   without an ORDER BY requirement; `Sorted` when the child is ordered by the key slots (sort
//!   added otherwise) or for DISTINCT ON; EXPLAIN labels: Hashed -> `HashAggregate` with `Group Key:`,
//!   Sorted -> `Unique`.
use std::collections::HashMap;

use pgarbor_common::{PgError, Result};
use pgarbor_sql::ir::{ExprKind, BoundExpr, BoundQuery, BoundSelect, DistinctSpec, SortKey};
use pgarbor_types::{Datum, TypeId};

use crate::context::PlannerState;
use crate::logical::{LogicalBindCtes, LogicalDistinct, LogicalLimit, LogicalNode, LogicalPlan, LogicalProject, LogicalSort};
use crate::plan::{DistinctNode, DistinctStrategy, Estimate, LimitNode, NodeKind, PlanNode, SortKeySpec, SortNode};
use crate::planner::plan_logical;
use crate::pushdown::is_volatile;
use crate::scan_cost::{Cost, SortSize};
use crate::wanted::{gives, Equal, Grouping, RowCount, Share, Then, Wanted};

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

/// The projection with set-returning functions that runs above `Unique`, and the keys of the sort
/// and of the `Unique` rewritten to the rows below it.
struct Postponed {
    exprs: Vec<BoundExpr>,
    out: Vec<crate::plan::OutCol>,
    order_by: Vec<SortKey>,
    distinct: DistinctSpec,
}

/// PG `make_sort_input_target`: with ORDER BY, set-returning functions that are no sort key are
/// expanded after the sort, and so after DISTINCT ON has picked its rows. The projection below
/// then holds the input columns and the keys only.
fn postpone_srfs(projected: LogicalPlan, sel: &BoundSelect, q: &BoundQuery) -> (LogicalPlan, Option<Postponed>) {
    // PG `make_sort_input_target`: with no set among the keys, the sets are expanded after the sort, which
    // keeps the rows of one input row together and in order. `DISTINCT` reads them all first.
    let on: &[usize] = match &sel.distinct {
        DistinctSpec::None => &[],
        DistinctSpec::On(on) => on,
        DistinctSpec::All => return (projected, None),
    };
    let LogicalNode::Project(p) = &projected.node else { return (projected, None) };
    let is_plain_key = |&i: &usize| p.exprs.get(i).is_some_and(|e| !e.contains_srf());
    // Sets that the input has made already, as grouping keys, are columns of it by now.
    let makes_sets = p.exprs.iter().any(|e| e.contains_srf() && !p.input.vars.contains(e));
    let constant = |i: usize| p.exprs.get(i).is_some_and(|e| matches!(e.kind, ExprKind::Const(_)));
    if !p.has_srf
        || !makes_sets
        || q.order_by.is_empty()
        || q.order_by.iter().all(|k| constant(k.target_idx))
        || !q.order_by.iter().map(|k| &k.target_idx).chain(on).all(is_plain_key)
    {
        return (projected, None);
    }
    let mut lower = p.input.vars.clone();
    let mut lower_out = vec![None; lower.len()];
    // One lower slot per target: ORDER BY and DISTINCT ON naming the same target share its value, so a
    // volatile key is computed once per row (PG `make_sort_input_target` keys on the sort group).
    let mut slot_for: HashMap<usize, usize> = HashMap::new();
    let mut slot_of = |i: usize| {
        if let Some(&slot) = slot_for.get(&i) {
            return slot;
        }
        lower.push(p.exprs[i].clone());
        lower_out.push(projected.out.get(i).cloned());
        let slot = lower.len() - 1;
        slot_for.insert(i, slot);
        slot
    };
    let order_by: Vec<SortKey> = q.order_by.iter().map(|k| SortKey { target_idx: slot_of(k.target_idx), ..k.clone() }).collect();
    let distinct = match &sel.distinct {
        DistinctSpec::On(_) => DistinctSpec::On(on.iter().map(|&i| slot_of(i)).collect()),
        other => other.clone(),
    };
    let out: Vec<_> = lower
        .iter()
        .zip(lower_out)
        .map(|(e, o)| o.unwrap_or_else(|| crate::plan::OutCol { name: "?column?".into(), ty: e.type_id() }))
        .collect();
    let later = Postponed { exprs: p.exprs.clone(), out: projected.out.clone(), order_by, distinct };
    let below = LogicalProject { input: p.input.clone(), n_visible: lower.len(), exprs: lower.clone(), has_srf: false };
    let plan = LogicalPlan {
        node: LogicalNode::Project(Box::new(below)),
        vars: lower,
        out,
        rels: projected.rels.clone(),
        level: projected.level,
    };
    (plan, Some(later))
}

/// Append Distinct/Sort/Limit (and the junk-stripping projection) above `projected` (module docs).
pub fn build_sort_limit_distinct(st: &mut PlannerState, projected: LogicalPlan, sel: Option<&BoundSelect>, q: &BoundQuery) -> Result<LogicalPlan> {
    let _ = st;
    let n_visible = match &projected.node {
        LogicalNode::Project(p) => p.n_visible.min(projected.width()),
        _ => projected.width(),
    };
    let (mut cur, postponed) = match sel {
        Some(sel) => postpone_srfs(projected, sel, q),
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
            // ORDER BY keys first, then every remaining visible slot, so that Sorted de-duplication sees
            // equal rows adjacent and the output stays ordered by the ORDER BY keys.
            let mut keys = sort_key_specs(&q.order_by, &cur.vars)?;
            if !keys.is_empty() {
                for i in 0..n_visible {
                    let e = cur.vars[i].clone();
                    if !keys.iter().any(|k| k.expr == e) {
                        keys.push(asc_key(e));
                    }
                }
                cur = wrap_sort(cur, keys);
            }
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
            node: LogicalNode::Project(Box::new(LogicalProject { input: cur, exprs: later.exprs.clone(), n_visible, has_srf: true })),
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

/// Physical `Sort` (or the child itself when already ordered). `share` of the sorted rows is read.
pub fn plan_sort(st: &mut PlannerState, s: &LogicalSort, share: Share, top_n: Option<u64>) -> Result<PlanNode> {
    let keys = Equal::in_rows_of(&s.input).needed(&s.keys);
    st.wanted = Some(Wanted { keys: keys.clone(), then: Then::Read(share), loops: None, pick: None });
    let child = plan_logical(st, &s.input)?;
    if ordering_satisfies(&child.ordering, &keys)? {
        return Ok(child);
    }
    Ok(sort_node(st, child, keys, top_n, s.input.level))
}

/// Physical `Limit`.
pub fn plan_limit(st: &mut PlannerState, l: &LogicalLimit) -> Result<PlanNode> {
    // `LIMIT NULL` and `OFFSET 0` take every row, and are no step of the plan (PG `limit_needed`).
    let every = |e: Option<&BoundExpr>, zero: bool| {
        e.is_none_or(|e| e.is_null_const() || (zero && matches!(e.as_const(), Some(Datum::Int8(0) | Datum::Int4(0)))))
    };
    // The constant is often written with another type, so it is folded first.
    let count = l.count.clone().map(|e| crate::simplify::simplify_expr(st, e)).transpose()?;
    let offset = l.offset.clone().map(|e| crate::simplify::simplify_expr(st, e)).transpose()?;
    if every(count.as_ref(), false) && every(offset.as_ref(), true) {
        return plan_logical(st, &l.input);
    }
    let fraction = st.wanted.take().map_or(0.0, |w| w.share().fraction);
    let share = Share::of_limit(l.count.as_ref(), l.offset.as_ref(), st.ctx.param_values.as_deref(), fraction);
    let top_n = top_n_for(l.with_ties, l.count.as_ref(), l.offset.as_ref());
    st.wanted = Some(Wanted::some(share));
    let child = match (&l.input.node, top_n) {
        (LogicalNode::Sort(s), Some(_)) => plan_sort(st, s, share, top_n)?,
        _ => plan_logical(st, &l.input)?,
    };
    let out = child.out.clone();
    let vars = child.vars.clone();
    let ordering = child.ordering.clone();
    let (cost, rows) = share.limited(Cost { startup: child.est.startup_cost, total: child.est.total_cost }, child.est.rows);
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: child.est.width };
    let kind = NodeKind::Limit(Box::new(LimitNode {
        input: child,
        count: l.count.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?,
        offset: l.offset.clone().map(|e| crate::subplan::process_sublinks(st, e)).transpose()?,
        with_ties: l.with_ties,
        ties_keys: l.ties_keys.clone(),
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.est = est;
    node.ordering = ordering;
    node.level = l.input.level;
    Ok(node)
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

/// Physical `Distinct`.
pub fn plan_distinct(st: &mut PlannerState, d: &LogicalDistinct) -> Result<PlanNode> {
    let share = st.wanted.take().map_or_else(Share::default, |w| w.share());
    let equal = Equal::in_rows_of(&d.input);
    // The columns of a set operation have collations of their own.
    let collation = |slot: u32| d.input.vars.get(slot as usize).map_or(0, |v| v.collation);
    let keys_in = |vars: &[BoundExpr]| -> Result<Vec<BoundExpr>> {
        let key = |&slot: &u32| {
            let var = vars.get(slot as usize).map(|e| e.clone().collated(collation(slot)));
            var.ok_or_else(|| PgError::internal(format!("DISTINCT key slot {slot} does not exist")))
        };
        d.key_slots.iter().map(key).collect()
    };
    // PG has no hashing for anonymous records: they are deduplicated by comparison alone, so a
    // field type without a comparison raises only if two rows get as far as that field.
    if !matches!(d.input.node, LogicalNode::Sort(_)) {
        let exprs = keys_in(&d.input.vars)?;
        let keys: Vec<SortKeySpec> = equal.distinct(&exprs).into_iter().cloned().map(asc_key).collect();
        let grouping = Grouping {
            attnums: columns_of(&exprs),
            transitions: 0.0,
            aggregates: false,
            hashes: !d.on && hashable(st, &exprs)?,
            hash_disabled: !st.ctx.options.enable_hashagg,
            order: Vec::new(),
            share,
        };
        st.wanted = Some(Wanted { keys, then: Then::Group(grouping), loops: None, pick: None });
    } else {
        st.wanted = Some(Wanted::some(Share { fraction: share.fraction, ..Share::default() }));
    }
    let child = plan_logical(st, &d.input)?;
    let key_exprs = keys_in(&child.vars)?;
    let level = d.input.level;
    let needed: Vec<BoundExpr> = equal.distinct(&key_exprs).into_iter().cloned().collect();
    if needed.is_empty() && !key_exprs.is_empty() {
        return Ok(first_row(st, child, level));
    }
    let (input, strategy) = if ordering_covers_set(&child.ordering, &needed) {
        (child, DistinctStrategy::Sorted)
    } else if !d.on && st.ctx.options.enable_hashagg && hashable(st, &key_exprs)? {
        (child, DistinctStrategy::Hashed)
    } else {
        let keys: Vec<SortKeySpec> = needed.into_iter().map(asc_key).collect();
        (sort_node(st, child, keys, None, level), DistinctStrategy::Sorted)
    };
    let ordering = if strategy == DistinctStrategy::Sorted { input.ordering.clone() } else { Vec::new() };
    let out = input.out.clone();
    let vars = input.vars.clone();
    let est = input.est;
    let kind = NodeKind::Distinct(Box::new(DistinctNode {
        strategy,
        input,
        key_slots: d.key_slots.clone(),
        collations: d.key_slots.iter().map(|&slot| collation(slot)).collect(),
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.est = est;
    node.ordering = ordering;
    node.level = level;
    Ok(node)
}

/// All rows of `child` are duplicates: its first one is the result (PG `create_final_distinct_paths`).
fn first_row(st: &PlannerState, child: PlanNode, level: u32) -> PlanNode {
    let (out, vars, ordering) = (child.out.clone(), child.vars.clone(), child.ordering.clone());
    let one = Share { limit: Some(RowCount::Known(1.0)), ..Share::default() };
    let (cost, rows) = one.limited(Cost { startup: child.est.startup_cost, total: child.est.total_cost }, child.est.rows);
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, rows, width: child.est.width };
    let count = Some(BoundExpr::constant(Datum::Int8(1), TypeId::INT8));
    let limit = LimitNode { input: child, count, offset: None, with_ties: false, ties_keys: Vec::new() };
    let mut node = st.new_node(NodeKind::Limit(Box::new(limit)), out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    node.level = level;
    node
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

/// True when the first `m` entries of `have` (m = number of distinct key expressions) are exactly the key
/// expressions as a set. Rows equal on the keys are then contiguous in an input sorted by `have`.
fn ordering_covers_set(have: &[SortKeySpec], keys: &[BoundExpr]) -> bool {
    let mut distinct: Vec<&BoundExpr> = Vec::with_capacity(keys.len());
    for k in keys {
        if !distinct.iter().any(|d| *d == k) {
            distinct.push(k);
        }
    }
    let m = distinct.len();
    if have.len() < m {
        return false;
    }
    let prefix = &have[..m];
    prefix.iter().all(|h| distinct.iter().any(|d| h.orders(d)))
        && distinct.iter().all(|d| prefix.iter().any(|h| h.orders(d)))
}

/// Top-N bound for a `Sort` under a `Limit` (PG `count + offset`): only for constant non-negative counts
/// and offsets without WITH TIES. NULL count = no limit; NULL offset = 0. Anything else returns `None`
/// (the executor reports 2201W / 2201X at run time).
fn top_n_for(with_ties: bool, count: Option<&BoundExpr>, offset: Option<&BoundExpr>) -> Option<u64> {
    if with_ties {
        return None;
    }
    let count: u64 = match count?.as_const()? {
        Datum::Int8(n) if *n >= 0 => *n as u64,
        _ => return None,
    };
    let offset: u64 = match offset {
        None => 0,
        Some(e) => match e.as_const() {
            Some(Datum::Null) => 0,
            Some(Datum::Int8(o)) if *o >= 0 => *o as u64,
            _ => return None,
        },
    };
    count.checked_add(offset)
}

/// Whether the rows of `node` are a window's, in its order.
fn over_window(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::WindowAgg(_) => true,
        NodeKind::Project(p) => over_window(&p.input),
        _ => false,
    }
}

/// Build a `Sort` physical node over `child` (keeps the child's output slots and bind-time vars).
fn sort_node(st: &PlannerState, child: PlanNode, keys: Vec<SortKeySpec>, limit: Option<u64>, level: u32) -> PlanNode {
    let out = child.out.clone();
    let vars = child.vars.clone();
    let input = child.est;
    let size = SortSize { rows: input.rows, width: f64::from(input.width), kept: limit.map(|n| n as f64), memory: st.ctx.options.work_mem };
    let cost = Cost { startup: input.startup_cost, total: input.total_cost }.sorted(size);
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..input };
    // PG `create_ordered_paths` over a window: what the window's order already sorts is not sorted again.
    let presorted = if st.ctx.options.enable_incremental_sort && over_window(&child) {
        crate::window::sorted_prefix(&child.ordering, &keys).unwrap_or(0)
    } else {
        0
    };
    let mut node = st.new_node(NodeKind::Sort(Box::new(SortNode { input: child, presorted, keys: keys.clone(), limit })), out);
    node.vars = vars;
    node.est = est;
    node.ordering = keys;
    node.level = level;
    node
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
    fn covers_set_requires_exact_prefix_set() {
        let have = vec![key(col(1), false), key(col(2), false)];
        assert!(ordering_covers_set(&have, &[col(1)]));
        assert!(ordering_covers_set(&have, &[col(2), col(1)]));
        // the prefix of length 1 is [a], so {b} is not covered
        assert!(!ordering_covers_set(&have, &[col(2)]));
        // more keys than ordering entries
        assert!(!ordering_covers_set(&have, &[col(1), col(2), col(3)]));
        // duplicate key expressions count once
        assert!(ordering_covers_set(&have, &[col(1), col(1)]));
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

    #[test]
    fn top_n_is_count_plus_offset() {
        let ten = BoundExpr::constant(Datum::Int8(10), TypeId::of(20));
        let five = BoundExpr::constant(Datum::Int8(5), TypeId::of(20));
        let null = BoundExpr::null(TypeId::of(20));
        let neg = BoundExpr::constant(Datum::Int8(-1), TypeId::of(20));
        assert_eq!(top_n_for(false, Some(&ten), Some(&five)), Some(15));
        assert_eq!(top_n_for(false, Some(&ten), None), Some(10));
        assert_eq!(top_n_for(false, Some(&ten), Some(&null)), Some(10));
        assert_eq!(top_n_for(false, None, None), None);
        assert_eq!(top_n_for(false, Some(&null), None), None);
        assert_eq!(top_n_for(false, Some(&neg), None), None);
        assert_eq!(top_n_for(false, Some(&ten), Some(&neg)), None);
        assert_eq!(top_n_for(true, Some(&ten), Some(&five)), None);
    }
}
