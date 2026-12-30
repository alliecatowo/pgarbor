//! Join ordering and join algorithm selection (PLN-06). PG references:
//! `optimizer/path/joinpath.c` (`add_paths_to_joinrel`, `match_unsorted_outer`, `hash_inner_and_outer`,
//! `sort_inner_and_outer`), `joinrels.c` (`make_join_rel`), `allpaths.c` (`standard_join_search`
//! simplified), `util/restrictinfo.c`/`equivclass.c` (`select_equality_operators`),
//! `plan/createplan.c` (`create_nestloop_plan`, `create_hashjoin_plan`, `create_mergejoin_plan`,
//! `get_switched_clauses`).
//!
//! ## Join ordering (`order_join_tree`, called while building the logical plan)
//! Input: a list of FROM items (each a logical plan) plus the AND-ed WHERE conjuncts. Inner joins
//! commute: build a left-deep tree greedily: start from the item with the smallest estimated rows
//! (scan quals counted, `cost::estimate_scan_rows`); repeatedly add the remaining item that is
//! connected to the current set by an equality conjunct (prefer the one with a unique-index lookup
//! possibility on the new item), falling back to the smallest unconnected item (cross join, last).
//! LATERAL items keep their dependency order. Explicit outer joins are NOT reordered
//! (their syntactic nesting is preserved); only maximal inner-join groups are. Item count above 8: keep
//! syntactic order (PG `join_collapse_limit`). Join quals are attached by `pushdown`.
//!
//! ## `plan_join(st, j)` physical choice
//! 1. Plan both inputs (`planner::plan_logical`).
//! 2. Split `j.quals` into **equi-join keys** and residual: a conjunct `L = R` (operator `=` resolved
//!    for the operands, hashable/mergeable type) where `expr_relids(L)` is within the left input's rels and
//!    `expr_relids(R)` within the right's (or swapped: swap them) and neither side is volatile; the rest
//!    is the residual `qual`.
//! 3. Strategy by join type (RIGHT is rewritten to LEFT by swapping inputs - keep the output column
//!    order via a final `Project` that restores `left ++ right` order):
//!    `join_ways` offers every way to join, with either input as the outer one, and the one that costs least is taken as
//!    PG's `add_path` and `set_cheapest` do (`JoinWay::beats`, costs in `join_cost`, sizes in `join_size`):
//!    * **HashJoin** with keys. The hash table is on the inner side. FULL JOIN without keys has one bucket; a FULL JOIN
//!      with conditions but no keys is 0A000 `FULL JOIN is only supported with merge-joinable or hash-joinable join
//!      conditions`.
//!    * **MergeJoin** with keys, of inputs that come in their order (indexes) or with a `Sort`, and a `Materialize` over
//!      the inner one if its rows are read again.
//!    * **NestedLoop** but for RIGHT and FULL, with or without a `Materialize` over the inner side.
//!    * **Look-ups** (`look_up`): where the inner side is a table that an index or a ctid lets search by a join
//!      condition, a NestedLoop with `inner_params` = the outer columns the conditions read, with or without a `Memoize`
//!      over the inner side. The scan checks all conditions on the table; the others go to `qual`.
//!    * LATERAL right side: NestedLoop with `inner_params` = the outer columns the right side
//!      references (rewritten to `OuterRef`).
//! 4. Output `vars = left.vars ++ right.vars` (Semi/Anti: left only), `out` accordingly, `ordering`:
//!    NestedLoop keeps the outer ordering; MergeJoin: its key order; HashJoin has none.
use std::borrow::Cow;

use pgarbor_catalog::index_am::opclass_family;
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, CollateExpr, ColumnRef, ExprKind, OpRef, OuterRef};
use pgarbor_types::catalog_data::{builtin_operator, BuiltinOperator};
use pgarbor_types::compare::{has_equality_key, is_hashable, is_orderable};
use pgarbor_types::{oids, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::explain_fmt::is_disabled;
use crate::join_cost::{hash_table, hashed, keeps_rows, merged, nested, remembered, InnerRows, Input, MergeCostParams, Pairs, Remembered};
use crate::join_size;
use crate::relstats::clamp_rows;
use crate::scan_cost::Cost;
use crate::wanted::Wanted;
use crate::index;
use crate::narrow;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, ScanSource};
use crate::plan::{
    Estimate, HashJoinNode, JoinType, KeyEq, MaterializeNode, MemoizeNode, MergeJoinNode, MergeKey, NestedLoopNode,
    NodeKind, OutCol, PlanNode, ProjectNode, RangeEnd, SortKeySpec, SortNode,
};
use crate::planner;
use crate::pushdown::{expr_relids, is_volatile};

/// Equi-join key candidate extracted from a join qual.
// CONTRACT
#[derive(Clone, Debug, PartialEq)]
pub struct EquiKey {
    /// Expression over the left input only.
    pub left: BoundExpr,
    /// Expression over the right input only.
    pub right: BoundExpr,
    /// Both sides are hashed or sorted under `op.collation`, which is not always their own.
    pub op: pgarbor_sql::ir::OpRef,
}

/// Largest FROM item count that is reordered (PG `join_collapse_limit` analogue).
const MAX_REORDER_ITEMS: usize = 8;

/// Marker level used for outer-row columns while an index lookup is planned: `choose_scan` sees them
/// as outer references (levels_up >= 1) and they are rewritten back to `OuterRef` afterwards. Chosen
/// far above any real query nesting depth so it never collides with a correlated reference.
pub(crate) const MARK_LEVEL: u32 = 1 << 30;

fn take_first(parts: &mut impl Iterator<Item = LogicalPlan>) -> Result<LogicalPlan> {
    parts.next().ok_or_else(|| PgError::internal("join tree without FROM items"))
}

/// Note on the joins that combine the `n` items of a FROM list that they are its commas.
fn mark_from_list(st: &mut PlannerState, plan: &mut LogicalPlan, n: usize) {
    st.from_lists += 1;
    let list = st.from_lists;
    let mut at = plan;
    // The joins form a left-deep chain: the one at the top has no item after its right side.
    for after in 0..n.saturating_sub(1) {
        let LogicalNode::Join(j) = &mut at.node else { break };
        j.from_list = Some((list, after));
        at = &mut j.left;
    }
}

/// Combine independent FROM items and AND-ed quals into a join tree (module docs "Join ordering").
/// Returns the plan and the quals that were not attached (the caller hands them to pushdown).
pub fn order_join_tree(st: &mut PlannerState, items: Vec<LogicalPlan>, quals: Vec<BoundExpr>) -> Result<(LogicalPlan, Vec<BoundExpr>)> {
    let n = items.len();
    let mut it = items.into_iter();
    let first = match it.next() {
        Some(p) => p,
        None => return Err(PgError::internal("join tree without FROM items")),
    };
    let rest: Vec<LogicalPlan> = it.collect();
    if rest.is_empty() {
        return Ok((first, quals));
    }
    let mut all = Vec::with_capacity(n);
    all.push(first);
    all.extend(rest);

    // The join search orders the items itself and, like PostgreSQL, takes them as written.
    let mut seen = Vec::new();
    if all.iter().all(|p| crate::optimizer::is_known(p, p.level, &mut seen)) {
        let mut parts = all.into_iter();
        let mut cur = take_first(&mut parts)?;
        for p in parts {
            let lateral = item_is_dependent(&p);
            cur = make_join(cur, p, Vec::new(), lateral);
        }
        mark_from_list(st, &mut cur, n);
        return Ok((cur, quals));
    }

    // Dependent items (LATERAL, table functions, VALUES and derived tables may reference earlier FROM
    // items) and large FROM lists keep the syntactic left-deep order.
    if n > MAX_REORDER_ITEMS || all.iter().any(item_is_dependent) {
        let mut parts = all.into_iter();
        let mut cur = take_first(&mut parts)?;
        for p in parts {
            let lateral = item_is_dependent(&p);
            cur = make_join(cur, p, Vec::new(), lateral);
        }
        mark_from_list(st, &mut cur, n);
        return Ok((cur, quals));
    }

    // Greedy left-deep ordering.
    let stref: &PlannerState = st;
    let rows: Vec<f64> = all.iter().map(|p| item_rows(stref, p)).collect::<Result<Vec<f64>>>()?;
    let item_rels: Vec<Vec<u32>> = all.iter().map(|p| p.rels.clone()).collect();
    // Relation sets of equality conjuncts (empty for non-equality conjuncts).
    let qual_rels: Vec<Vec<u32>> = quals
        .iter()
        .map(|q| if is_equality(q) { expr_relids(q) } else { Vec::new() })
        .collect();
    let mut slots: Vec<Option<LogicalPlan>> = all.into_iter().map(Some).collect();
    let mut used = vec![false; n];

    let start = (0..n)
        .min_by(|&a, &b| rows[a].partial_cmp(&rows[b]).unwrap_or(std::cmp::Ordering::Equal))
        .unwrap_or(0);
    used[start] = true;
    let mut set_rels: Vec<u32> = item_rels[start].clone();
    let mut cur = take_item(&mut slots, start)?;

    for _ in 1..n {
        // Best candidate: connected beats unconnected, then fewer estimated rows, then lower index.
        let mut best: Option<(usize, bool)> = None;
        for i in 0..n {
            if used[i] {
                continue;
            }
            let conn = connected(&qual_rels, &set_rels, &item_rels[i]);
            let better = match best {
                None => true,
                Some((bi, bconn)) => (conn && !bconn) || (conn == bconn && rows[i] < rows[bi]),
            };
            if better {
                best = Some((i, conn));
            }
        }
        let (i, _) = match best {
            Some(b) => b,
            None => return Err(PgError::internal("join ordering ran out of items")),
        };
        used[i] = true;
        set_rels.extend(item_rels[i].iter().copied());
        let next = take_item(&mut slots, i)?;
        cur = make_join(cur, next, Vec::new(), false);
    }
    mark_from_list(st, &mut cur, n);
    Ok((cur, quals))
}

/// Split join conjuncts into equi keys and the residual (module docs step 2).
pub fn extract_equi_keys(st: &PlannerState, quals: &[BoundExpr], left_rels: &[u32], right_rels: &[u32]) -> Result<(Vec<EquiKey>, Vec<BoundExpr>)> {
    let mut keys = Vec::new();
    let mut residual = Vec::new();
    for q in quals {
        match equi_candidate(st, q, left_rels, right_rels)? {
            Some(k) => keys.push(k),
            None => residual.push(q.clone()),
        }
    }
    Ok((keys, residual))
}

/// How many nodes of the plan an `enable_*` parameter switches off.
pub(crate) fn disabled(st: &PlannerState, node: &PlanNode) -> u32 {
    let own = u32::from(is_disabled(&node.kind, &st.ctx.options));
    own + node.children().into_iter().map(|c| disabled(st, c)).sum::<u32>()
}

/// Make the sub-queries in the conditions of a table scan plans, once for all the ways to plan the scan.
fn settle<'a>(st: &mut PlannerState, side: &'a LogicalPlan) -> Result<Cow<'a, LogicalPlan>> {
    if !matches!(&side.node, LogicalNode::Scan(scan) if matches!(scan.source, ScanSource::Table { is_virtual: false, .. })) {
        return Ok(Cow::Borrowed(side));
    }
    let mut side = side.clone();
    if let LogicalNode::Scan(scan) = &mut side.node {
        (scan.policies, scan.quals) = planner::scan_conditions(st, side.level, scan)?;
    }
    Ok(Cow::Owned(side))
}

/// A way to join the inputs `a` and `b`, of which `swapped` makes `b` the outer one.
struct JoinWay {
    swapped: bool,
    method: Method,
    cost: Cost,
    /// How many nodes an `enable_*` parameter switches off.
    disabled: u32,
    /// The inner rows are unique by the keys.
    unique: bool,
}

enum Method {
    /// Every inner row for every outer row.
    Nested { kept: bool },
    /// The inner rows looked up for each outer row, remembered for this many values if there is a number.
    Search { lookup: Box<Lookup>, remembered: Option<Remembered> },
    /// The inputs may be planned another way, so that they come sorted.
    Merge { sorted: Box<[Option<PlanNode>; 2]>, kept: bool },
    Hash,
}

impl JoinWay {
    /// Whether this way replaces `old`, which was found before, when `fraction` of the `rows` rows
    /// is read (PG `add_path`, `get_cheapest_fractional_path`).
    fn beats(&self, old: &JoinWay, rows: f64, fraction: f64) -> bool {
        let part = if fraction >= 1.0 { fraction / rows.max(1.0) } else { fraction };
        if part <= 0.0 || part >= 1.0 {
            return crate::paths::replaces((self.disabled, self.cost), (old.disabled, old.cost));
        }
        self.disabled.cmp(&old.disabled).then(self.cost.part(part).total_cmp(&old.cost.part(part))).is_lt()
    }
}

/// Physical plan of a logical join (module docs step 1-5), of which `fraction` is read (`Goal::fraction`).
pub fn plan_join(st: &mut PlannerState, j: &LogicalJoin, fraction: f64) -> Result<PlanNode> {
    // Only the quals and the table scans are copied: `j` holds the whole join tree below, once per level.
    let quals = crate::subplan::process_sublinks_in(st, j.quals.clone())?;
    if j.lateral {
        return plan_lateral_join(st, j, quals);
    }
    let left_side = settle(st, &j.left)?;
    let right_side = settle(st, &j.right)?;
    let (keys, residual) = extract_equi_keys(st, &quals, &j.left.rels, &j.right.rels)?;
    // PG `select_mergejoin_clauses` disregards constant clauses, so `FULL JOIN .. ON TRUE` or `ON FALSE` is a join
    // without keys: a hash join with one bucket does it.
    let full = j.join_type == JoinType::Full;
    // An equality of two types (`date = timestamp`) or a user-defined merge/hash operator is no key here. PG merges or
    // hashes on it, so the join runs with the equality as a join condition of the one bucket. A clause with the inner
    // operand on the left requires a valid commutator (PG `joinpath.c:2371-2373, 2671-2676`).
    let full_dir_ok = |swapped: bool| {
        if !full || !keys.is_empty() {
            return true;
        }
        let mut all_merge = true;
        let mut any_hash = false;
        for q in &residual {
            match two_types_in(st, q, &j.left.rels, &j.right.rels) {
                Some(op) => {
                    let outer_is_left = op.left_is_first != swapped;
                    if !outer_is_left && !op.has_commutator {
                        all_merge = false;
                        continue;
                    }
                    all_merge &= op.can_merge;
                    any_hash |= op.can_hash;
                }
                None => all_merge &= matches!(q.kind, ExprKind::Const(_)),
            }
        }
        all_merge || any_hash
    };
    let forward_ok = full_dir_ok(false);
    let reverse_ok = full_dir_ok(true);
    if full && keys.is_empty() && !forward_ok && !reverse_ok {
        return Err(full_join_error());
    }
    let left = planner::plan_logical(st, &left_side)?;
    let right = planner::plan_logical(st, &right_side)?;

    // A RIGHT join is a LEFT join of the inputs the other way round.
    let mirrored = j.join_type == JoinType::Right;
    let join_type = if mirrored { JoinType::Left } else { j.join_type };
    let lkeys: Vec<BoundExpr> = keys.iter().map(|k| sort_key(&k.left, k.op.collation)).collect();
    let rkeys: Vec<BoundExpr> = keys.iter().map(|k| sort_key(&k.right, k.op.collation)).collect();
    let ops: Vec<OpRef> = keys.iter().map(|k| k.op.clone()).collect();
    let (l, r) = (JoinSide { plan: &left_side, node: &left, keys: &lkeys, ops: &ops }, JoinSide { plan: &right_side, node: &right, keys: &rkeys, ops: &ops });
    let (a, b) = if mirrored { (r, l) } else { (l, r) };
    let rows = join_size::join_rows(st, join_type, &quals, (a.plan, b.plan), (Input::of(a.node).rows, Input::of(b.node).rows))?;
    let mut best: Option<JoinWay> = None;
    let mut offer = |way: JoinWay| {
        if best.as_ref().is_none_or(|old| way.beats(old, rows, fraction)) {
            best = Some(way);
        }
    };
    for swapped in [false, true] {
        let (outer, inner) = if swapped { (&b, &a) } else { (&a, &b) };
        // Which join it is when seen from the outer side. Semijoins and antijoins return the rows of their outer side,
        // and a nested loop cannot return inner rows without a partner.
        let seen = match (join_type, swapped) {
            (JoinType::Left, true) => JoinType::Right,
            (JoinType::Semi | JoinType::Anti, true) => continue,
            (jt, _) => jt,
        };
        let allow_keyless_full = if swapped { !forward_ok && reverse_ok } else { forward_ok };
        let way_ctx = JoinWayContext { join: seen, quals: &quals, residual: &residual, swapped, allow_keyless_full };
        join_ways(st, &way_ctx, outer, inner, &mut offer)?;
    }
    let Some(way) = best else { return Err(PgError::internal("no way to join two inputs")) };

    let swapped = way.swapped != mirrored;
    let seen = if way.swapped && join_type == JoinType::Left { JoinType::Right } else { join_type };
    let ((mut outer, okeys), (mut inner, ikeys)) = if swapped { ((right, rkeys), (left, lkeys)) } else { ((left, lkeys), (right, rkeys)) };
    let mut node = match way.method {
        Method::Nested { kept } => {
            // No row of the other side can join, so it is not read at all (PG marks it dummy).
            let unread = seen == JoinType::Left && matches!(quals.as_slice(), [q] if q.is_false_const());
            if unread {
                inner = planner::dummy_result(st, inner);
            }
            let nother = quals.len();
            let qual = crate::qual_order::filter(st, quals);
            if kept && !unread {
                inner = materialized(st, inner)?;
            }
            build_nested_loop(st, seen, outer, inner, NestedLoopSpec { qual, inner_params: Vec::new(), nkeys: 0, nother })?
        }
        Method::Search { lookup, remembered } => {
            let Lookup { mut inner, params, rest } = *lookup;
            if let Some(found) = remembered {
                inner = memoized(st, inner, &params, false, found);
            }
            let nother = rest.len();
            let qual = crate::qual_order::filter(st, rest);
            build_nested_loop(st, seen, outer, inner, NestedLoopSpec { qual, inner_params: params, nkeys: 0, nother })?
        }
        Method::Merge { sorted, kept } => {
            let [first, second] = *sorted;
            outer = first.unwrap_or(outer);
            inner = second.unwrap_or(inner);
            plan_merge_join(st, seen, (outer, okeys), (inner, ikeys), kept, residual)?
        }
        Method::Hash => plan_hash_join(st, seen, (outer, okeys), (inner, ikeys), &keys, residual)?,
    };
    let proven = way.unique;
    match &mut node.kind {
        NodeKind::NestedLoop(n) => n.inner_unique = proven,
        NodeKind::HashJoin(n) => n.inner_unique = proven,
        NodeKind::MergeJoin(n) => n.inner_unique = proven,
        _ => {}
    }
    (node.est.startup_cost, node.est.total_cost) = (way.cost.startup, way.cost.total);
    node.est.rows = rows;
    if let Some(width) = narrow::join_width(st, j)? {
        node.est.width = width;
    }
    finish_join(st, j, node, swapped)
}

/// An input of a join.
struct JoinSide<'a> {
    plan: &'a LogicalPlan,
    /// The cheapest way to read it.
    node: &'a PlanNode,
    /// Its side of the equalities.
    keys: &'a [BoundExpr],
    /// The equality operator of each key.
    ops: &'a [OpRef],
}

struct JoinWayContext<'a> {
    join: JoinType,
    quals: &'a [BoundExpr],
    residual: &'a [BoundExpr],
    swapped: bool,
    allow_keyless_full: bool,
}

/// Offer every way to join with `outer` as the outer side (PG `add_paths_to_joinrel`).
fn join_ways(
    st: &mut PlannerState,
    ctx: &JoinWayContext<'_>,
    outer: &JoinSide<'_>,
    inner: &JoinSide<'_>,
    offer: &mut dyn FnMut(JoinWay),
) -> Result<()> {
    let JoinWayContext { join, quals, residual, swapped, allow_keyless_full } = *ctx;
    let options = &st.ctx.options;
    let (work_mem, hash_mem) = (options.work_mem, options.hash_mem);
    let (keep, remember) = (options.enable_material, options.enable_memoize);
    let off = [options.enable_nestloop, options.enable_mergejoin, options.enable_hashjoin, options.enable_sort].map(|on| u32::from(!on));
    let [nested_off, merge_off, hash_off, sort_off] = off;
    let sides = (outer.plan, inner.plan);
    let (o, i) = (Input::of(outer.node), Input::of(inner.node));
    let rows = (o.rows, i.rows);
    let equalities: Vec<BoundExpr> = quals.iter().filter(|q| !residual.contains(q)).cloned().collect();
    let compared: Vec<_> = inner.keys.iter().zip(inner.ops).map(|(k, op)| (sort_key(k, op.collation), equality_families(st, op.op))).collect();
    let unique = !is_semi(join) && is_unique_by(st, inner.plan, &compared);
    let first_only = if unique || is_semi(join) {
        // PostgreSQL takes the share of all pairs for that of the outer rows when the inner rows are only unique
        // (`compute_semi_anti_join_factors`).
        let semi = join_size::selectivity(st, quals, sides, rows, is_semi(join))?;
        let all = join_size::selectivity(st, quals, sides, rows, false)?;
        Some((semi, if semi > 0.0 { (all * i.rows / semi).max(1.0) } else { 1.0 }))
    } else {
        None
    };
    let on_keys = clamp_rows(join_size::selectivity(st, &equalities, sides, rows, false)? * o.rows * i.rows);
    let pairs = Pairs { join, on_keys, first_only };
    let filter = operators(st, residual);
    let sides_off = disabled(st, outer.node) + disabled(st, inner.node);
    let nkeys = outer.keys.len();

    // Merge joins. A side comes sorted by itself, or with a sort on top of its cheapest plan.
    if nkeys > 0 {
        let presorted = [sorted_input(st, outer)?, sorted_input(st, inner)?];
        let spans = join_size::merge_spans(st, join, (&outer.keys[0], &inner.keys[0]), sides, rows)?;
        let ways = |side: usize, cheapest: Input, node: &PlanNode| {
            let mut ways = vec![(cheapest.sorted(work_mem), true, disabled(st, node) + sort_off)];
            if let Some(node) = &presorted[side] {
                ways.push((Input { rows: cheapest.rows, ..Input::of(node) }, false, disabled(st, node)));
            }
            ways
        };
        let (outers, inners) = (ways(0, o, outer.node), ways(1, i, inner.node));
        // PostgreSQL sorts the outer rows only to go with the cheapest inner plan (`sort_inner_and_outer`).
        let cheapest_sorted = ordering_matches(&inner.node.ordering, inner.keys);
        for (left, sorts_left, left_off) in &outers {
            for (right, sorts_right, right_off) in &inners {
                if *sorts_left && !*sorts_right && !cheapest_sorted {
                    continue;
                }
                let how = InnerRows {
                    sorted: *sorts_right,
                    goes_back: *sorts_right || presorted[1].as_ref().is_some_and(goes_back),
                    once: first_only.is_some() && residual.is_empty(),
                    may_keep: keep,
                };
                let merge = merged(*left, *right, pairs, MergeCostParams { spans, keys: nkeys, filter, how, memory: work_mem });
                let sorted = [(sorts_left, 0), (sorts_right, 1)].map(|(sorts, side)| if *sorts { None } else { presorted[side].clone() });
                let method = Method::Merge { sorted: Box::new(sorted), kept: merge.kept };
                offer(JoinWay { swapped, unique, method, cost: merge.cost, disabled: left_off + right_off + merge_off });
            }
        }
    }

    // Nested loops.
    if !matches!(join, JoinType::Right | JoinType::Full) {
        let all = operators(st, quals);
        let mut nest = |inner: Input, kept: bool| {
            let cost = nested(o, inner, pairs, all, false);
            offer(JoinWay { swapped, unique, method: Method::Nested { kept }, cost, disabled: sides_off + nested_off });
        };
        nest(i, false);
        if keep && !keeps_rows(inner.node) {
            nest(i.kept(work_mem), true);
        }
        if let Some(lookup) = look_up(st, inner.plan, inner.node, quals, o.rows)? {
            let found = Input::of(&lookup.inner);
            let rest = operators(st, &lookup.rest);
            let searched = lookup.rest.is_empty() && !has_filter(&lookup.inner);
            let off = disabled(st, outer.node) + disabled(st, &lookup.inner) + nested_off;
            let mut best = (nested(o, found, pairs, rest, searched), None);
            // A search that ends with the first row leaves its entry incomplete.
            if remember && o.rows >= 2.0 && (first_only.is_none() || unique) && !reads_volatile(&lookup.inner) {
                let (distinct, guess) = join_size::groups(st, outer.plan, &lookup.params, o.rows)?;
                let distinct = if guess { o.rows } else { distinct };
                let cache = remembered(found, o.rows, distinct, hash_mem);
                // A cache does not count as a search (`has_indexed_join_quals`).
                let cost = nested(o, cache.input, pairs, rest, false);
                if cost.total < best.0.total {
                    best = (cost, Some(cache));
                }
            }
            offer(JoinWay { swapped, unique, method: Method::Search { lookup: Box::new(lookup), remembered: best.1 }, cost: best.0, disabled: off });
        }
    }

    // Hash joins. For keyless FULL JOIN, keep the syntactic left side as outer so unmatched row order matches PG 18.7
    // `Merge Full Join` (swapping only when a non-commutable operator requires the reversed side on the left).
    if (nkeys > 0 && hashable(st, inner.keys)?) || (nkeys == 0 && join == JoinType::Full && allow_keyless_full) {
        let (buckets, batches) = hash_table(i.rows, i.width, hash_mem);
        let keys: Vec<Option<&BoundExpr>> = inner.keys.iter().map(Some).collect();
        let (mut bucket, joint) = join_size::joint_bucket(st, inner.plan.level, &keys, |rt| crate::narrow::scan_of(inner.plan, rt))?;
        for (key, _) in inner.keys.iter().zip(joint).filter(|(_, joint)| !joint) {
            bucket = bucket.min(join_size::bucket_share(st, inner.plan, key, i.rows, buckets * batches)?);
        }
        let cost = hashed(o, i, pairs, nkeys, bucket, filter, hash_mem);
        offer(JoinWay { swapped, unique, method: Method::Hash, cost, disabled: sides_off + hash_off });
    }
    Ok(())
}

/// The plan of a table that returns its rows in the order of the join keys without a sort, if there is one. The cheapest
/// plan of anything may do so, too.
fn sorted_input(st: &mut PlannerState, side: &JoinSide<'_>) -> Result<Option<PlanNode>> {
    if ordering_matches(&side.node.ordering, side.keys) {
        return Ok(Some(side.node.clone()));
    }
    let LogicalNode::Scan(scan) = &side.plan.node else { return Ok(None) };
    let ScanSource::Table { is_virtual: false, table } = &scan.source else { return Ok(None) };
    if scan.with_rowid || st.ctx.env.snapshot().indexes_of(table.oid).is_empty() {
        return Ok(None);
    }
    let keys: Vec<SortKeySpec> = side.keys.iter().map(|k| sort_spec(k.clone())).collect();
    // The first row comes soonest from an index in this order.
    let goal = crate::paths::Goal { order: keys, ..crate::paths::Goal::part(1.0) };
    let rel = crate::upper::paths(st, side.plan, goal.clone())?;
    let Some(path) = rel.sorted(&rel.equal.needed(&goal.order), true).cloned() else { return Ok(None) };
    Ok(Some(path.build(st)?).filter(|n| ordering_matches(&n.ordering, side.keys)))
}

/// Whether the node can go back to a row it returned before (`ExecSupportsMarkRestore`).
pub(crate) fn goes_back(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::Project(n) => goes_back(&n.input),
        // Of the index methods only btree can (`amcanmarkpos`).
        NodeKind::IndexScan(n) => n.method.is_none(),
        // An incremental sort keeps only the rows of one group.
        NodeKind::Sort(n) => n.presorted == 0,
        NodeKind::Materialize(_) => true,
        _ => false,
    }
}

/// Whether what is unique under the collation `unique` is unique for a comparison under `compared` (PG
/// `collations_agree_on_equality`). Deterministic collations all say that the same strings, and no others, are equal.
/// 0 stands for code point order in an expression and for no collation in an index, both deterministic.
pub(crate) fn collations_agree(st: &PlannerState, unique: pgarbor_common::Oid, compared: pgarbor_common::Oid) -> bool {
    let deterministic = |c| c == 0 || st.ctx.env.collation_info(c).is_some_and(|c| c.deterministic);
    unique == compared || deterministic(unique) && deterministic(compared)
}

/// The btree families in which `operator` is the equality.
pub(crate) fn equality_families(st: &PlannerState, operator: pgarbor_common::Oid) -> Vec<pgarbor_common::Oid> {
    st.ctx.env.families_of(operator, IndexMethod::Btree.am_oid(), 3)
}

#[path = "join_build.rs"]
mod join_build;
#[path = "join_lateral.rs"]
mod join_lateral;
pub(crate) use join_build::{
    equality_of_two_types, full_join_error, is_semi, is_unique_by, join_layout, materialized,
    reads_volatile, searches_by_outer, sort_key,
};
pub(crate) use join_lateral::rewrite_nestloop_params;
use join_build::{
    build_nested_loop, connected, equi_candidate, finish_join, has_filter, hashable, is_equality,
    item_is_dependent, item_rows, look_up, make_join, memoized, operators, ordering_matches,
    plan_hash_join, plan_merge_join, sort_spec, take_item, two_types_in, Lookup, NestedLoopSpec,
};
use join_lateral::{map_exprs_in_node, plan_lateral_join};
#[cfg(test)]
use join_lateral::lateral_rewrite;

#[cfg(test)]
#[path = "join_tests.rs"]
mod tests;
