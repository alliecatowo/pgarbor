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
use crate::join_cost::{hash_table, hashed, keeps_rows, merged, nested, remembered, InnerRows, Input, Pairs, Remembered};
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
        join_ways(st, seen, outer, inner, &quals, &residual, swapped, allow_keyless_full, &mut offer)?;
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
            build_nested_loop(st, seen, outer, inner, qual, Vec::new(), 0, nother)?
        }
        Method::Search { lookup, remembered } => {
            let Lookup { mut inner, params, rest } = *lookup;
            if let Some(found) = remembered {
                inner = memoized(st, inner, &params, false, found);
            }
            let nother = rest.len();
            let qual = crate::qual_order::filter(st, rest);
            build_nested_loop(st, seen, outer, inner, qual, params, 0, nother)?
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

/// Offer every way to join with `outer` as the outer side (PG `add_paths_to_joinrel`).
fn join_ways(
    st: &mut PlannerState,
    join: JoinType,
    outer: &JoinSide<'_>,
    inner: &JoinSide<'_>,
    quals: &[BoundExpr],
    residual: &[BoundExpr],
    swapped: bool,
    allow_keyless_full: bool,
    offer: &mut dyn FnMut(JoinWay),
) -> Result<()> {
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
                let merge = merged(*left, *right, spans, pairs, nkeys, filter, how, work_mem);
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

/// Whether a unique index, or how a sub-query is made, lets at most one row of `side` have given values of `keys`
/// (`innerrel_is_unique`). Each key
/// is under the collation of the comparison, whatever its own is (`sort_key`), and comes with the families of the operator that compares it: an index that tells values apart by another equality
/// says nothing about this one (`relation_has_unique_index_for`).
pub(crate) fn is_unique_by(st: &PlannerState, side: &LogicalPlan, keys: &[(BoundExpr, Vec<pgarbor_common::Oid>)]) -> bool {
    let LogicalNode::Scan(scan) = &side.node else { return false };
    let table = match &scan.source {
        ScanSource::Table { table, is_virtual: false } => table,
        ScanSource::Subquery(query) => return crate::join_removal::query_unique_by(st, query, scan.rt_index, keys),
        _ => return false,
    };
    // The unique index of a partitioned table holds over its partitions; the one of an inheritance parent does not.
    let partitioned = || st.ctx.env.snapshot().relation(table.oid).is_some_and(|r| r.kind == pgarbor_catalog::model::RelKind::PartitionedTable);
    if st.is_inherit_scan(side.level, scan.rt_index) && !partitioned() {
        return false;
    }
    // A key is equal to a value only when the collations agree: a unique index under a case-sensitive collation may
    // hold both `a` and `A`, which a case-insensitive equality makes equal.
    let column = |e: &BoundExpr, attnum: i16| {
        let e = match &e.kind {
            ExprKind::Collate(c) => &c.arg,
            _ => e,
        };
        matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index && c.attnum == attnum)
    };
    let constant = |attnum: i16, unique, family| scan.quals.iter().any(|q| match &q.kind {
        ExprKind::Op(o) if o.op.name == "=" && o.op.op < pgarbor_common::FIRST_NORMAL_OID => match o.args.as_slice() {
            [a, BoundExpr { kind: ExprKind::Const(_) | ExprKind::Param(_), .. }] => {
                column(a, attnum) && collations_agree(st, unique, o.op.collation) && equality_families(st, o.op.op).contains(&family)
            }
            _ => false,
        },
        _ => false,
    });
    let equated = |attnum: i16, unique, family| {
        constant(attnum, unique, family)
            || keys.iter().any(|(k, families)| column(k, attnum) && collations_agree(st, unique, k.collation) && families.contains(&family))
    };
    st.ctx.env.snapshot().indexes_of(table.oid).iter().any(|i| {
        i.unique && i.valid && i.immediate && i.predicate.is_none() && !i.key_columns().is_empty() && i.key_columns().iter().all(|k| {
            let family = opclass_family(st.ctx.env, k.opclass);
            k.column.zip(family).is_some_and(|(n, family)| equated(n, k.collation, family))
        })
    })
}

fn has_filter(node: &PlanNode) -> bool {
    match &node.kind {
        NodeKind::SeqScan(n) => n.filter.is_some(),
        NodeKind::IndexScan(n) => n.filter.is_some(),
        NodeKind::BitmapHeapScan(n) => n.filter.is_some(),
        _ => true,
    }
}

/// Whether reading the node twice may give other rows.
pub(crate) fn reads_volatile(node: &PlanNode) -> bool {
    let mut exprs = Vec::new();
    crate::setrefs::collect_exprs(&node.kind, &mut exprs);
    exprs.into_iter().any(is_volatile) || node.children().into_iter().any(reads_volatile)
}

/// `inner`, the inner side of a nested loop with the parameters `params`, with a cache in front of it.
fn memoized(st: &PlannerState, inner: PlanNode, params: &[BoundExpr], binary: bool, found: Remembered) -> PlanNode {
    let key = |(i, p): (usize, &BoundExpr)| {
        BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: 0, index: i as u32 }), p.ty).collated(p.collation)
    };
    let keys = params.iter().enumerate().map(key).collect();
    let (out, vars, ordering, est, level) = (inner.out.clone(), inner.vars.clone(), inner.ordering.clone(), inner.est, inner.vars_level());
    let mut node = st.new_node(NodeKind::Memoize(Box::new(MemoizeNode { input: inner, keys, binary })), out);
    node.vars = vars;
    node.ordering = ordering;
    let Cost { startup: startup_cost, total: total_cost } = found.input.cost;
    node.est = Estimate { startup_cost, total_cost, ..est };
    node.level = level;
    node
}

/// Operators evaluated to test `quals`.
fn operators(st: &PlannerState, quals: &[BoundExpr]) -> f64 {
    quals.iter().map(|q| crate::qual_order::per_row(st.ctx.env, &st.subplans, q)).sum()
}

// ---------------------------------------------------------------------------------------------
// Join ordering helpers
// ---------------------------------------------------------------------------------------------

/// Scan items that may reference earlier FROM items, and joins already marked LATERAL.
fn item_is_dependent(p: &LogicalPlan) -> bool {
    match &p.node {
        LogicalNode::Scan(s) => matches!(
            s.source,
            ScanSource::Function { .. } | ScanSource::Values { .. } | ScanSource::Subquery(_)
        ),
        LogicalNode::Join(j) => j.lateral,
        _ => false,
    }
}

/// Estimated rows of a FROM item (scan quals counted; other shapes use the default table size).
fn item_rows(st: &PlannerState, p: &LogicalPlan) -> Result<f64> {
    match &p.node {
        LogicalNode::Scan(s) => cost::estimate_scan_rows(st, s),
        _ => Ok(st.ctx.options.default_table_rows),
    }
}

/// `=` conjunct (by operator name).
fn is_equality(q: &BoundExpr) -> bool {
    matches!(&q.kind, ExprKind::Op(o) if o.op.name == "=" && o.args.len() == 2)
}

/// Does some equality conjunct connect the current set with the candidate item?
fn connected(qual_rels: &[Vec<u32>], set: &[u32], item: &[u32]) -> bool {
    qual_rels.iter().any(|r| {
        !r.is_empty()
            && r.iter().all(|x| set.contains(x) || item.contains(x))
            && r.iter().any(|x| set.contains(x))
            && r.iter().any(|x| item.contains(x))
    })
}

fn take_item(slots: &mut [Option<LogicalPlan>], i: usize) -> Result<LogicalPlan> {
    match slots.get_mut(i).and_then(|s| s.take()) {
        Some(p) => Ok(p),
        None => Err(PgError::internal("join item consumed twice")),
    }
}

/// Inner join node of two logical inputs: `vars`/`out` concatenated, `rels` merged.
fn make_join(left: LogicalPlan, right: LogicalPlan, quals: Vec<BoundExpr>, lateral: bool) -> LogicalPlan {
    let mut vars = left.vars.clone();
    vars.extend(right.vars.iter().cloned());
    let mut out = left.out.clone();
    out.extend(right.out.iter().cloned());
    let mut rels = left.rels.clone();
    rels.extend(right.rels.iter().copied());
    rels.sort_unstable();
    rels.dedup();
    let level = left.level;
    LogicalPlan {
        node: LogicalNode::Join(Box::new(LogicalJoin { join_type: JoinType::Inner, left, right, quals, lateral, above: None, from_list: None })),
        vars,
        out,
        rels,
        level,
    }
}

// ---------------------------------------------------------------------------------------------
// Equi-key extraction
// ---------------------------------------------------------------------------------------------

fn within(rels: &[u32], set: &[u32]) -> bool {
    !rels.is_empty() && rels.iter().all(|r| set.contains(r))
}

fn equi_candidate(st: &PlannerState, q: &BoundExpr, left_rels: &[u32], right_rels: &[u32]) -> Result<Option<EquiKey>> {
    let op = match &q.kind {
        ExprKind::Op(o) if o.op.name == "=" && o.args.len() == 2 => o,
        _ => return Ok(None),
    };
    let a = &op.args[0];
    let b = &op.args[1];
    if a.ty != b.ty || !is_orderable(st.ctx.env, a.ty)? || !is_orderable(st.ctx.env, b.ty)? {
        return Ok(None);
    }
    // Hash and merge joins compare key bytes, which follow a record's declared column types. A
    // join compares records with their `=` operator instead, in a nested loop.
    if a.ty.oid == oids::RECORD {
        return Ok(None);
    }
    // Such values (cube) match only by their `=` operator.
    if !has_equality_key(st.ctx.env, a.ty)? {
        return Ok(None);
    }
    if is_volatile(a) || is_volatile(b) {
        return Ok(None);
    }
    let ra = expr_relids(a);
    let rb = expr_relids(b);
    let (left, right) = if within(&ra, left_rels) && within(&rb, right_rels) {
        (a, b)
    } else if within(&ra, right_rels) && within(&rb, left_rels) {
        (b, a)
    } else {
        return Ok(None);
    };
    Ok(Some(EquiKey { left: left.clone(), right: right.clone(), op: op.op.clone() }))
}

struct TwoTypeOp {
    can_merge: bool,
    can_hash: bool,
    has_commutator: bool,
    /// `true` when the left operand of `=` reads `left_rels` and the right operand reads `right_rels`.
    left_is_first: bool,
}

/// Look up an equality operator (builtin or user-defined) spanning `left_rels` and `right_rels` that can merge or hash.
fn two_types_in(st: &PlannerState, q: &BoundExpr, left_rels: &[u32], right_rels: &[u32]) -> Option<TwoTypeOp> {
    let ExprKind::Op(o) = &q.kind else { return None };
    let [a, b] = o.args.as_slice() else { return None };
    let op = st.ctx.env.operator_info(o.op.op)?;
    if op.name != "=" || (!op.can_merge && !op.can_hash) {
        return None;
    }
    let (ra, rb) = (expr_relids(a), expr_relids(b));
    let left_is_first = if within(&ra, left_rels) && within(&rb, right_rels) {
        true
    } else if within(&ra, right_rels) && within(&rb, left_rels) {
        false
    } else {
        return None;
    };
    Some(TwoTypeOp {
        can_merge: op.can_merge,
        can_hash: op.can_hash,
        has_commutator: op.commutator != 0,
        left_is_first,
    })
}

/// The operator of `q` if it is an equality of two types that can merge or hash.
pub(crate) fn equality_of_two_types(q: &BoundExpr) -> Option<&'static BuiltinOperator> {
    let ExprKind::Op(o) = &q.kind else { return None };
    let [a, b] = o.args.as_slice() else { return None };
    builtin_operator(o.op.op).filter(|op| a.ty != b.ty && op.name == "=" && (op.can_merge || op.can_hash))
}

pub(crate) fn full_join_error() -> PgError {
    PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        "FULL JOIN is only supported with merge-joinable or hash-joinable join conditions",
    )
}

// ---------------------------------------------------------------------------------------------
// Physical helpers
// ---------------------------------------------------------------------------------------------

/// `e` as a sort key under `collation`. The operand itself stays as it is: its collation also decides
/// what it computes (`GREATEST`).
pub(crate) fn sort_key(e: &BoundExpr, collation: Oid) -> BoundExpr {
    if e.collation == collation {
        return e.clone();
    }
    let kind = ExprKind::Collate(Box::new(CollateExpr { arg: e.clone(), collation }));
    BoundExpr { kind, ty: e.ty, collation }
}

/// Does `ordering` begin with `keys` (ascending, NULLS LAST)?
fn ordering_matches(ordering: &[SortKeySpec], keys: &[BoundExpr]) -> bool {
    ordering.len() >= keys.len()
        && keys
            .iter()
            .zip(ordering.iter())
            .all(|(k, s)| s.orders(k) && !s.descending && !s.nulls_first)
}

fn sort_spec(expr: BoundExpr) -> SortKeySpec {
    SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None }
}

/// Estimate of a join node from its two physical inputs.
fn join_estimate(shape: &str, outer: &PlanNode, inner: &PlanNode, jt: JoinType, nkeys: usize, nother: usize) -> Result<Estimate> {
    let rows = cost::join_rows(outer.est.rows, inner.est.rows, jt, nkeys, nother)?;
    let width = outer.est.width + inner.est.width;
    cost::cost_node(shape, rows, width, &[outer.est, inner.est])
}

/// Output layout of a physical join: `outer ++ inner` (Semi/Anti: outer only).
pub(crate) fn join_layout(outer: &PlanNode, inner: &PlanNode, how: JoinType) -> (Vec<BoundExpr>, Vec<OutCol>) {
    let kept: &[&PlanNode] = match how {
        JoinType::Semi | JoinType::Anti => &[outer],
        JoinType::RightSemi | JoinType::RightAnti => &[inner],
        JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full => &[outer, inner],
    };
    let vars = kept.iter().flat_map(|side| side.vars.iter().cloned()).collect();
    let out = kept.iter().flat_map(|side| side.out.iter().cloned()).collect();
    (vars, out)
}

pub(crate) fn is_semi(jt: JoinType) -> bool {
    matches!(jt, JoinType::Semi | JoinType::Anti)
}

/// Put a `Sort` under `child` unless it is already ordered by `keys`.
fn ensure_sorted(st: &PlannerState, child: PlanNode, keys: &[BoundExpr]) -> Result<PlanNode> {
    if ordering_matches(&child.ordering, keys) {
        return Ok(child);
    }
    let specs: Vec<SortKeySpec> = keys.iter().map(|e| sort_spec(e.clone())).collect();
    let cost = Input::of(&child).sorted(st.ctx.options.work_mem).cost;
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..child.est };
    let out = child.out.clone();
    let vars = child.vars.clone();
    let mut node = st.new_node(NodeKind::Sort(Box::new(SortNode { input: child, keys: specs.clone(), limit: None, presorted: 0 })), out);
    node.vars = vars;
    node.ordering = specs;
    node.est = est;
    Ok(node)
}

/// Wrap a plan in `Materialize`: the inner side of a nested loop, whose rescans read the buffer, or a plan
/// that cannot go backwards itself.
pub(crate) fn materialized(st: &PlannerState, inner: PlanNode) -> Result<PlanNode> {
    let cost = Input::of(&inner).kept(st.ctx.options.work_mem).cost;
    let est = Estimate { startup_cost: cost.startup, total_cost: cost.total, ..inner.est };
    let out = inner.out.clone();
    let vars = inner.vars.clone();
    let ordering = inner.ordering.clone();
    let mut node = st.new_node(NodeKind::Materialize(Box::new(MaterializeNode { input: inner })), out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// Restore the logical `left ++ right` column order after a RIGHT->LEFT or swapped inner join.
fn finish_join(st: &PlannerState, j: &LogicalJoin, node: PlanNode, swapped: bool) -> Result<PlanNode> {
    if !swapped {
        return Ok(node);
    }
    let mut out = j.left.out.clone();
    out.extend(j.right.out.iter().cloned());
    let mut exprs = j.left.vars.clone();
    exprs.extend(j.right.vars.iter().cloned());
    index::name_unread(&mut exprs, &node.vars);
    // Physical children may carry slots the logical vars do not list (a DML target's rowid): use
    // the children's own layouts, left child first.
    if node.vars.len() > exprs.len() && node.vars.len() == node.out.len() {
        // Partition the physical layout into the logical left side (its vars, or the rowid slot of one of
        // its range entries) and the rest, keeping each side's physical order.
        let in_left = |v: &BoundExpr| {
            j.left.vars.contains(v)
                || matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && (c.attnum == crate::planner::ROWID_ATTNUM || index::is_unread(v)) && j.left.rels.contains(&c.rt_index))
        };
        let (mut lv, mut lo, mut rv, mut ro) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (v, o) in node.vars.iter().zip(node.out.iter()) {
            if in_left(v) {
                lv.push(v.clone());
                lo.push(o.clone());
            } else {
                rv.push(v.clone());
                ro.push(o.clone());
            }
        }
        lv.extend(rv);
        lo.extend(ro);
        exprs = lv;
        out = lo;
    }
    let est = cost::cost_node("project", node.est.rows, node.est.width, &[node.est])?;
    let ordering = node.ordering.clone();
    let mut p = st.new_node(NodeKind::Project(Box::new(ProjectNode::new(node, exprs.clone()))), out);
    p.vars = exprs;
    p.ordering = ordering;
    p.est = est;
    Ok(p)
}

/// Build a NestedLoop node over physical inputs (layout and estimate filled in).
fn build_nested_loop(
    st: &PlannerState,
    jt: JoinType,
    outer: PlanNode,
    inner: PlanNode,
    qual: Option<BoundExpr>,
    inner_params: Vec<BoundExpr>,
    nkeys: usize,
    nother: usize,
) -> Result<PlanNode> {
    let est = join_estimate("nestloop", &outer, &inner, jt, nkeys, nother)?;
    let (vars, out) = join_layout(&outer, &inner, jt);
    let ordering = outer.ordering.clone();
    let kind = NodeKind::NestedLoop(Box::new(NestedLoopNode { join_type: jt, inner_unique: false, outer, inner, qual, inner_params }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

fn plan_merge_join(
    st: &mut PlannerState,
    join_type: JoinType,
    (left, lkeys): (PlanNode, Vec<BoundExpr>),
    (right, rkeys): (PlanNode, Vec<BoundExpr>),
    kept: bool,
    residual: Vec<BoundExpr>,
) -> Result<PlanNode> {
    let left = ensure_sorted(st, left, &lkeys)?;
    let mut right = ensure_sorted(st, right, &rkeys)?;
    if kept {
        right = materialized(st, right)?;
    }
    let nother = residual.len();
    let qual = crate::qual_order::filter(st, residual);
    let merge_key = |e: &BoundExpr| MergeKey { expr: e.clone(), descending: false, nulls_first: false };
    let left_keys: Vec<MergeKey> = lkeys.iter().map(merge_key).collect();
    let right_keys: Vec<MergeKey> = rkeys.iter().map(merge_key).collect();
    let est = join_estimate("mergejoin", &left, &right, join_type, lkeys.len(), nother)?;
    let (vars, out) = join_layout(&left, &right, join_type);
    let ordering: Vec<SortKeySpec> = if matches!(join_type, JoinType::Right | JoinType::Full) {
        Vec::new()
    } else {
        lkeys.iter().map(|e| sort_spec(e.clone())).collect()
    };
    let kind = NodeKind::MergeJoin(Box::new(MergeJoinNode { join_type, inner_unique: false, left, right, left_keys, right_keys, qual }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

fn plan_hash_join(
    st: &mut PlannerState,
    join_type: JoinType,
    (outer, outer_keys): (PlanNode, Vec<BoundExpr>),
    (inner, inner_keys): (PlanNode, Vec<BoundExpr>),
    keys: &[EquiKey],
    residual: Vec<BoundExpr>,
) -> Result<PlanNode> {
    let eq_ops: Vec<OpRef> = keys.iter().map(|k| k.op.clone()).collect();
    let nother = residual.len();
    let qual = crate::qual_order::filter(st, residual);
    let est = join_estimate("hashjoin", &outer, &inner, join_type, keys.len(), nother)?;
    let (vars, out) = join_layout(&outer, &inner, join_type);
    let kind = NodeKind::HashJoin(Box::new(HashJoinNode { join_type, inner_unique: false, outer, inner, outer_keys, inner_keys, eq_ops, qual, parallel: false }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    // PostgreSQL gives the rows of a hash join no order: with several batches they have none.
    node.ordering = Vec::new();
    node.est = est;
    Ok(node)
}

// ---------------------------------------------------------------------------------------------
// Index nested loop and LATERAL
// ---------------------------------------------------------------------------------------------

/// The rows of a table looked up for each outer row (PG: a path with `required_outer`).
struct Lookup {
    /// The scan, with the join conditions it can check.
    inner: PlanNode,
    /// What the scan reads of the outer row.
    params: Vec<BoundExpr>,
    /// Join conditions that say nothing about the table.
    rest: Vec<BoundExpr>,
}

/// The cheapest look-up in the table `inner` by the join conditions `quals`, repeated `loops` times. `None` if there is
/// no index for any of them, nor a ctid. `plain` is the plan of the table by itself.
fn look_up(st: &mut PlannerState, inner: &LogicalPlan, plain: &PlanNode, quals: &[BoundExpr], loops: f64) -> Result<Option<Lookup>> {
    let LogicalNode::Scan(scan) = &inner.node else { return Ok(None) };
    let ScanSource::Table { is_virtual: false, .. } = &scan.source else { return Ok(None) };
    let rt = scan.rt_index;
    if matches!(plain.kind, NodeKind::Result(_)) {
        return Ok(None);
    }
    let mut lookup = scan.as_ref().clone();
    let mut rest = Vec::new();
    for q in quals {
        let marked = q.clone().transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            Ok(if matches!(&x.kind, ExprKind::Column(c) if c.rt_index != rt) { mark_column(x) } else { x })
        })?;
        let stays = is_volatile(q) || marked.any(&mut |e| matches!(e.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)));
        // Anything of the outer row that is not a plain column keeps its relation here.
        if !stays && expr_relids(&marked) == [rt] {
            lookup.quals.push(marked);
        } else {
            rest.push(q.clone());
        }
    }
    if rest.len() == quals.len() {
        return Ok(None);
    }
    let plan = LogicalPlan { node: LogicalNode::Scan(Box::new(lookup)), ..inner.clone() };
    st.wanted = Some(Wanted { loops: Some(loops), ..Wanted::default() });
    let mut inner = planner::plan_logical(st, &plan)?;
    if !searches_by_outer(&inner) {
        return Ok(None);
    }
    let mut params: Vec<BoundExpr> = Vec::new();
    map_exprs_in_node(&mut inner, &mut |x: BoundExpr| {
        let ExprKind::Column(c) = &x.kind else { return Ok(x) };
        if c.levels_up != MARK_LEVEL {
            return Ok(x);
        }
        let (column, ty) = (BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), x.ty), x.ty);
        let index = params.iter().position(|p| *p == column).unwrap_or_else(|| {
            params.push(column);
            params.len() - 1
        });
        Ok(BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: 0, index: index as u32 }), ty))
    })?;
    Ok(Some(Lookup { inner, params, rest }))
}

/// Whether the scan `node` finds its rows by a value of the outer row.
pub(crate) fn searches_by_outer(node: &PlanNode) -> bool {
    let by_outer = |conds: &[BoundExpr]| {
        conds.iter().any(|q| q.any(&mut |e| matches!(&e.kind, ExprKind::Column(c) if c.levels_up == MARK_LEVEL)))
    };
    match &node.kind {
        NodeKind::IndexScan(n) => by_outer(&n.index_cond),
        NodeKind::BitmapIndexScan(n) => by_outer(&n.index_cond),
        NodeKind::SeqScan(n) => n.tid.as_ref().is_some_and(|t| by_outer(&t.conds)),
        NodeKind::BitmapHeapScan(_) | NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {
            node.children().into_iter().any(searches_by_outer)
        }
        // The members of a tree, each under the projection that gives it the parent's columns.
        NodeKind::Append(n) => n.children.iter().any(searches_by_outer),
        NodeKind::Project(n) => searches_by_outer(&n.input),
        NodeKind::Filter(n) => searches_by_outer(&n.input),
        _ => false,
    }
}

fn mark_column(x: BoundExpr) -> BoundExpr {
    let ty = x.ty;
    match x.kind {
        ExprKind::Column(c) if c.levels_up == 0 => BoundExpr {
            kind: ExprKind::Column(ColumnRef { levels_up: MARK_LEVEL, ..c }),
            ty,
            collation: x.collation,
        },
        kind => BoundExpr { kind, ty, collation: x.collation },
    }
}

/// Whether PostgreSQL can hash the values of `exprs`, which a cache needs.
fn hashable(st: &PlannerState, exprs: &[BoundExpr]) -> Result<bool> {
    for e in exprs {
        if !is_hashable(st.ctx.env, e.ty)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// LATERAL join: nested loop whose inner side is parameterized by the outer columns it references.
fn plan_lateral_join(st: &mut PlannerState, j: &LogicalJoin, quals: Vec<BoundExpr>) -> Result<PlanNode> {
    if matches!(j.join_type, JoinType::Right | JoinType::Full) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "LATERAL is not supported with RIGHT or FULL JOIN",
        ));
    }
    let left = planner::plan_logical(st, &j.left)?;
    let mut right = planner::plan_logical(st, &j.right)?;
    let mut params: Vec<(ColumnRef, TypeId)> = Vec::new();
    rewrite_lateral_tree(st, &mut right, 0, j.right.level, &j.left.rels, &mut params)?;
    let param_exprs: Vec<BoundExpr> = params
        .iter()
        .map(|(c, ty)| BoundExpr::new(ExprKind::Column(*c), *ty))
        .collect();
    let nother = quals.len();
    let qual = crate::qual_order::filter(st, quals);
    let (outer, inner) = (Input::of(&left), Input::of(&right));
    let rows = join_size::join_rows(st, j.join_type, &j.quals, (&j.left, &j.right), (outer.rows, inner.rows))?;
    let first_only = is_semi(j.join_type).then_some((1.0, 1.0));
    let pairs = Pairs { join: j.join_type, on_keys: rows, first_only };
    let filter = operators(st, &j.quals);
    let cost_with = |inner: Input| nested(outer, inner, pairs, filter, false);
    let mut cost = cost_with(inner);
    let options = &st.ctx.options;
    if param_exprs.is_empty() {
        let kept = cost_with(inner.kept(options.work_mem));
        if options.enable_material && !keeps_rows(&right) && kept.total < cost.total {
            cost = kept;
            right = materialized(st, right)?;
        }
    } else if options.enable_memoize && outer.rows >= 2.0 && first_only.is_none() && !reads_volatile(&right) && hashable(st, &param_exprs)? {
        let (distinct, guess) = join_size::groups(st, &j.left, &param_exprs, outer.rows)?;
        let distinct = if guess { outer.rows } else { distinct };
        let cache = remembered(inner, outer.rows, distinct, options.hash_mem);
        let with_cache = cost_with(cache.input);
        if with_cache.total < cost.total {
            cost = with_cache;
            // What the sub-query does with the values is not known, so equal ones are not good enough.
            right = memoized(st, right, &param_exprs, true, cache);
        }
    }
    let mut node = build_nested_loop(st, j.join_type, left, right, qual, param_exprs, 0, nother)?;
    (node.est.startup_cost, node.est.total_cost, node.est.rows) = (cost.startup, cost.total, rows);
    if let Some(width) = narrow::join_width(st, j)? {
        node.est.width = width;
    }
    Ok(node)
}

/// A derived table starts a query level: its local Column(0, ...) variables must remain local.
/// Only references to the owning FROM level are parameters of this nested loop. `loops` counts the
/// nested loops inside the right side whose inner side holds `node`: their parameters come first.
pub(crate) fn rewrite_lateral_tree(
    st: &PlannerState,
    node: &mut PlanNode,
    loops: u32,
    owner: u32,
    rels: &[u32],
    params: &mut Vec<(ColumnRef, TypeId)>,
) -> Result<()> {
    let level = node.level;
    {
        let mut rewrite = |x: BoundExpr| -> Result<BoundExpr> {
            match &x.kind {
                ExprKind::Column(c) if (c.levels_up >= MARK_LEVEL || st.level_above(level, c.levels_up) == Some(owner)) && rels.contains(&c.rt_index) => {
                    let local = BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), x.ty);
                    Ok(lateral_rewrite(local, loops, rels, params))
                }
                _ => Ok(x),
            }
        };
        for v in &mut node.vars { map_in_place(v, &mut rewrite)?; }
        map_kind_exprs(&mut node.kind, &mut rewrite)?;
    }
    for (c, loops) in node.children_mut_in_loops(loops) {
        rewrite_lateral_tree(st, c, loops, owner, rels, params)?;
    }
    Ok(())
}

/// Rewrite outer column references and matching compound outer expressions (e.g. EC expressions
/// projected from a `HashAggregate` whose base columns are not individually exported) in a
/// nested-loop inner subtree into `OuterRef`, returning the deduplicated parameter list.
pub(crate) fn rewrite_nestloop_params(
    st: &PlannerState,
    node: &mut PlanNode,
    loops: u32,
    owner: u32,
    rels: &[u32],
    outer_exprs: &[BoundExpr],
    params: &mut Vec<(BoundExpr, TypeId)>,
) -> Result<()> {
    let level = node.level;
    {
        let mut rewrite = |x: BoundExpr| -> Result<(BoundExpr, bool)> {
            if !outer_exprs.is_empty() && level == owner {
                let has_mark = x.any(&mut |n| matches!(&n.kind, ExprKind::Column(c) if c.levels_up >= MARK_LEVEL));
                let matched = if has_mark {
                    let local = x.clone().transform(&mut |mut n| {
                        if let ExprKind::Column(c) = &mut n.kind
                            && c.levels_up >= MARK_LEVEL
                        {
                            c.levels_up = 0;
                        }
                        Ok::<_, PgError>(n)
                    })?;
                    outer_exprs.iter().find(|cand| **cand == local).cloned()
                } else {
                    outer_exprs.iter().find(|cand| **cand == x).cloned()
                };
                if let Some(local) = matched {
                    let ty = local.ty;
                    let index = match params.iter().position(|(p, _)| *p == local) {
                        Some(i) => i,
                        None => {
                            params.push((local, ty));
                            params.len() - 1
                        }
                    };
                    return Ok((BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: loops, index: index as u32 }), ty), false));
                }
            }
            match &x.kind {
                ExprKind::Column(c)
                    if (c.levels_up >= MARK_LEVEL || st.level_above(level, c.levels_up) == Some(owner))
                        && rels.contains(&c.rt_index) =>
                {
                    let ty = x.ty;
                    let local = BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, ..*c }), ty);
                    let index = match params.iter().position(|(p, _)| *p == local) {
                        Some(i) => i,
                        None => {
                            params.push((local, ty));
                            params.len() - 1
                        }
                    };
                    Ok((BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: loops, index: index as u32 }), ty), false))
                }
                _ => Ok((x, true)),
            }
        };
        for v in &mut node.vars {
            let old = std::mem::replace(v, BoundExpr::bool_const(false));
            *v = old.transform_down(&mut rewrite)?;
        }
        map_kind_exprs_down(&mut node.kind, &mut rewrite)?;
    }
    for (c, loops) in node.children_mut_in_loops(loops) {
        rewrite_nestloop_params(st, c, loops, owner, rels, outer_exprs, params)?;
    }
    Ok(())
}

/// Top-down mirror of [`map_kind_exprs`] so compound outer expressions match before descending into their columns.
fn map_kind_exprs_down(kind: &mut NodeKind, f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>) -> Result<()> {
    let apply = |e: &mut BoundExpr, f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>| -> Result<()> {
        let old = std::mem::replace(e, BoundExpr::bool_const(false));
        *e = old.transform_down(&mut *f)?;
        Ok(())
    };
    let apply_opt = |e: &mut Option<BoundExpr>, f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>| -> Result<()> {
        if let Some(x) = e.as_mut() {
            apply(x, f)?;
        }
        Ok(())
    };
    let apply_list = |v: &mut [BoundExpr], f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>| -> Result<()> {
        for x in v.iter_mut() {
            apply(x, f)?;
        }
        Ok(())
    };
    let apply_sort_keys = |v: &mut [SortKeySpec], f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>| -> Result<()> {
        for k in v.iter_mut() {
            apply(&mut k.expr, f)?;
        }
        Ok(())
    };
    let apply_range = |r: &mut Option<RangeEnd>, f: &mut dyn FnMut(BoundExpr) -> Result<(BoundExpr, bool)>| -> Result<()> {
        if let Some(r) = r.as_mut() {
            apply(&mut r.value, f)?;
        }
        Ok(())
    };
    match kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(n) => {
            apply_list(&mut n.exprs, f)?;
            apply_opt(&mut n.one_time_filter, f)?;
        }
        NodeKind::SeqScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                apply(e, f)?;
            }
            if let Some(tid) = &mut n.tid {
                for v in tid.values_mut() {
                    apply(v, f)?;
                }
                apply_list(&mut tid.conds, f)?;
            }
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::IndexScan(n) => {
            for k in n.bounds.eq.iter_mut() {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => apply(e, f)?,
                    KeyEq::IsNull => {}
                }
            }
            apply_range(&mut n.bounds.lower, f)?;
            apply_range(&mut n.bounds.upper, f)?;
            if let Some(m) = &mut n.method {
                for value in m.values_mut() {
                    apply(value, f)?;
                }
                apply_list(&mut m.order_by, f)?;
            }
            apply_list(&mut n.index_cond, f)?;
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapHeapScan(n) => {
            apply_list(&mut n.recheck, f)?;
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapIndexScan(n) => {
            let bounds = n.bounds.iter_mut().flat_map(|b| b.values_mut());
            for value in n.probes.iter_mut().filter_map(|p| p.test.value_mut()).chain(bounds) {
                apply(value, f)?;
            }
            apply_list(&mut n.index_cond, f)?;
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => apply_opt(&mut n.filter, f)?,
        NodeKind::VirtualScan(n) => {
            for (_, e) in n.eq_filters.iter_mut() {
                apply(e, f)?;
            }
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in n.rows.iter_mut() {
                    apply_list(row, f)?;
                }
            }
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::FunctionScan(n) => {
            for fi in n.funcs.iter_mut() {
                apply(&mut fi.expr, f)?;
            }
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::CteScan(n) => apply_opt(&mut n.filter, f)?,
        NodeKind::WorkTableScan(n) => apply_opt(&mut n.filter, f)?,
        NodeKind::TransitionScan(n) => apply_opt(&mut n.filter, f)?,
        NodeKind::Filter(n) => apply(&mut n.predicate, f)?,
        NodeKind::Project(n) => apply_list(&mut n.exprs, f)?,
        NodeKind::ProjectSet(n) => apply_list(&mut n.exprs, f)?,
        NodeKind::BindCtes(n) => {
            for bind in &mut n.binds {
                apply_list(&mut bind.params, f)?;
            }
        }
        NodeKind::NestedLoop(n) => {
            apply_opt(&mut n.qual, f)?;
            apply_list(&mut n.inner_params, f)?;
        }
        NodeKind::HashJoin(n) => {
            apply_list(&mut n.outer_keys, f)?;
            apply_list(&mut n.inner_keys, f)?;
            apply_opt(&mut n.qual, f)?;
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter_mut() {
                apply(&mut k.expr, f)?;
            }
            for k in n.right_keys.iter_mut() {
                apply(&mut k.expr, f)?;
            }
            apply_opt(&mut n.qual, f)?;
        }
        NodeKind::Aggregate(n) => {
            apply_list(&mut n.group_keys, f)?;
            for a in n.aggs.iter_mut() {
                apply_list(&mut a.args, f)?;
                apply_list(&mut a.direct_args, f)?;
                apply_opt(&mut a.filter, f)?;
                apply_sort_keys(&mut a.order_by, f)?;
            }
            apply_opt(&mut n.having, f)?;
        }
        NodeKind::WindowAgg(n) => {
            apply_list(&mut n.partition_by, f)?;
            apply_sort_keys(&mut n.order_by, f)?;
            for w in n.funcs.iter_mut() {
                apply_list(&mut w.args, f)?;
                apply_opt(&mut w.filter, f)?;
            }
            apply_opt(&mut n.run_condition, f)?;
            apply_opt(&mut n.filter, f)?;
        }
        NodeKind::Sort(n) => apply_sort_keys(&mut n.keys, f)?,
        NodeKind::Limit(n) => {
            apply_opt(&mut n.count, f)?;
            apply_opt(&mut n.offset, f)?;
            apply_sort_keys(&mut n.ties_keys, f)?;
        }
        NodeKind::Memoize(n) => apply_list(&mut n.keys, f)?,
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_)
        | NodeKind::ModifyTable(_) => {}
        NodeKind::Append(n) => {
            apply_sort_keys(&mut n.merge, f)?;
            if let Some(prune) = &mut n.prune {
                prune.each_expr_mut(&mut |e| apply(e, f))?;
            }
        }
    }
    Ok(())
}

/// Rewrite one outer column reference of a LATERAL right side into `OuterRef`, registering it as a
/// parameter (deduplicated by column).
fn lateral_rewrite(x: BoundExpr, loops: u32, left_rels: &[u32], params: &mut Vec<(ColumnRef, TypeId)>) -> BoundExpr {
    let ty = x.ty;
    let found: Option<ColumnRef> = if let ExprKind::Column(c) = &x.kind {
        if c.levels_up == 0 && left_rels.contains(&c.rt_index) {
            Some(*c)
        } else {
            None
        }
    } else {
        None
    };
    let c = match found {
        Some(c) => c,
        None => return x,
    };
    let index = match params.iter().position(|(p, _)| *p == c) {
        Some(i) => i,
        None => {
            params.push((c, ty));
            params.len() - 1
        }
    };
    BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: loops, index: index as u32 }), ty)
}

// ---------------------------------------------------------------------------------------------
// Expression rewriting over a physical subtree
// ---------------------------------------------------------------------------------------------

/// Apply `f` (bottom-up) to every expression of `node` and its children, including planner scratch
/// `vars`.
fn map_exprs_in_node(node: &mut PlanNode, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    for v in node.vars.iter_mut() {
        map_in_place(v, f)?;
    }
    map_kind_exprs(&mut node.kind, f)?;
    for c in node.children_mut() {
        map_exprs_in_node(c, f)?;
    }
    Ok(())
}

fn map_in_place(e: &mut BoundExpr, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    let old = std::mem::replace(e, BoundExpr::bool_const(false));
    *e = old.transform(&mut *f)?;
    Ok(())
}

fn map_opt(e: &mut Option<BoundExpr>, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    if let Some(x) = e.as_mut() {
        map_in_place(x, f)?;
    }
    Ok(())
}

fn map_list(v: &mut [BoundExpr], f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    for x in v.iter_mut() {
        map_in_place(x, f)?;
    }
    Ok(())
}

fn map_sort_keys(v: &mut [SortKeySpec], f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    for k in v.iter_mut() {
        map_in_place(&mut k.expr, f)?;
    }
    Ok(())
}

fn map_range(r: &mut Option<RangeEnd>, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    if let Some(r) = r.as_mut() {
        map_in_place(&mut r.value, f)?;
    }
    Ok(())
}

fn map_kind_exprs(kind: &mut NodeKind, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
    match kind {
        NodeKind::Gather(_) => {}
        NodeKind::Result(n) => {
            map_list(&mut n.exprs, f)?;
            map_opt(&mut n.one_time_filter, f)?;
        }
        NodeKind::SeqScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                map_in_place(e, f)?;
            }
            if let Some(tid) = &mut n.tid {
                for v in tid.values_mut() {
                    map_in_place(v, f)?;
                }
                map_list(&mut tid.conds, f)?;
            }
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::IndexScan(n) => {
            for k in n.bounds.eq.iter_mut() {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => map_in_place(e, f)?,
                    KeyEq::IsNull => {}
                }
            }
            map_range(&mut n.bounds.lower, f)?;
            map_range(&mut n.bounds.upper, f)?;
            if let Some(m) = &mut n.method {
                for value in m.values_mut() {
                    map_in_place(value, f)?;
                }
                map_list(&mut m.order_by, f)?;
            }
            map_list(&mut n.index_cond, f)?;
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapHeapScan(n) => {
            map_list(&mut n.recheck, f)?;
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::BitmapIndexScan(n) => {
            let bounds = n.bounds.iter_mut().flat_map(|b| b.values_mut());
            for value in n.probes.iter_mut().filter_map(|p| p.test.value_mut()).chain(bounds) {
                map_in_place(value, f)?;
            }
            map_list(&mut n.index_cond, f)?;
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => map_opt(&mut n.filter, f)?,
        NodeKind::VirtualScan(n) => {
            for (_, e) in n.eq_filters.iter_mut() {
                map_in_place(e, f)?;
            }
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in n.rows.iter_mut() {
                    map_list(row, f)?;
                }
            }
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::FunctionScan(n) => {
            for fi in n.funcs.iter_mut() {
                map_in_place(&mut fi.expr, f)?;
            }
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::CteScan(n) => map_opt(&mut n.filter, f)?,
        NodeKind::WorkTableScan(n) => map_opt(&mut n.filter, f)?,
        NodeKind::TransitionScan(n) => map_opt(&mut n.filter, f)?,
        NodeKind::Filter(n) => map_in_place(&mut n.predicate, f)?,
        NodeKind::Project(n) => map_list(&mut n.exprs, f)?,
        NodeKind::ProjectSet(n) => map_list(&mut n.exprs, f)?,
        NodeKind::BindCtes(n) => {
            for bind in &mut n.binds {
                map_list(&mut bind.params, f)?;
            }
        }
        NodeKind::NestedLoop(n) => {
            map_opt(&mut n.qual, f)?;
            map_list(&mut n.inner_params, f)?;
        }
        NodeKind::HashJoin(n) => {
            map_list(&mut n.outer_keys, f)?;
            map_list(&mut n.inner_keys, f)?;
            map_opt(&mut n.qual, f)?;
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter_mut() {
                map_in_place(&mut k.expr, f)?;
            }
            for k in n.right_keys.iter_mut() {
                map_in_place(&mut k.expr, f)?;
            }
            map_opt(&mut n.qual, f)?;
        }
        NodeKind::Aggregate(n) => {
            map_list(&mut n.group_keys, f)?;
            for a in n.aggs.iter_mut() {
                map_list(&mut a.args, f)?;
                map_list(&mut a.direct_args, f)?;
                map_opt(&mut a.filter, f)?;
                map_sort_keys(&mut a.order_by, f)?;
            }
            map_opt(&mut n.having, f)?;
        }
        NodeKind::WindowAgg(n) => {
            map_list(&mut n.partition_by, f)?;
            map_sort_keys(&mut n.order_by, f)?;
            for w in n.funcs.iter_mut() {
                map_list(&mut w.args, f)?;
                map_opt(&mut w.filter, f)?;
            }
            map_opt(&mut n.run_condition, f)?;
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::Sort(n) => map_sort_keys(&mut n.keys, f)?,
        NodeKind::Limit(n) => {
            map_opt(&mut n.count, f)?;
            map_opt(&mut n.offset, f)?;
            map_sort_keys(&mut n.ties_keys, f)?;
        }
        NodeKind::Memoize(n) => map_list(&mut n.keys, f)?,
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_)
        | NodeKind::ModifyTable(_) => {}
        NodeKind::Append(n) => {
            map_sort_keys(&mut n.merge, f)?;
            if let Some(prune) = &mut n.prune {
                prune.each_expr_mut(&mut |e| map_in_place(e, f))?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalScan, ScanSource};
    use crate::plan::TableRef;
    use pgarbor_catalog::testing;
    const INT4: pgarbor_common::Oid = 23;
    use pgarbor_common::Oid;
    use pgarbor_sql::ir::{OpExpr, OpRef};
    use pgarbor_types::catalog_data::Volatility;

    const INT4_EQ: Oid = 96;
    const INT4_LT: Oid = 97;

    fn col(rt: u32, attnum: i16) -> BoundExpr {
        BoundExpr::column(0, rt, attnum, TypeId::INT4)
    }

    fn binop(name: &str, oid: Oid, l: BoundExpr, r: BoundExpr) -> BoundExpr {
        let op = OpRef { op: oid, proc: 0, name: name.to_string(), volatility: Volatility::Immutable, strict: true, collation: 0 };
        BoundExpr { kind: ExprKind::Op(Box::new(OpExpr { op, args: vec![l, r] })), ty: TypeId::BOOL, collation: 0 }
    }

    fn one_row_plan(rt: u32) -> LogicalPlan {
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            })),
            vars: Vec::new(),
            out: Vec::new(),
            rels: vec![rt],
            level: 0,
        }
    }

    fn table_plan(rt: u32, oid: Oid, ncols: u32) -> LogicalPlan {
        let table = TableRef {
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
            oid,
            schema: "public".to_string(),
            name: format!("t{rt}"),
            alias: format!("t{rt}"),
            ncols,
            col_types: vec![TypeId::INT4; ncols as usize],
        };
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: rt,
                source: ScanSource::Table { table, is_virtual: false },
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            })),
            vars: (1..=ncols as i16).map(|a| col(rt, a)).collect(),
            out: (1..=ncols).map(|a| crate::plan::OutCol { name: format!("c{a}"), ty: TypeId::INT4 }).collect(),
            rels: vec![rt],
            level: 0,
        }
    }

    #[test]
    fn equi_key_is_extracted_in_either_order() -> Result<()> {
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
        let st = PlannerState::new(&ctx);
        let left = vec![1u32];
        let right = vec![2u32];
        let quals = vec![
            binop("=", INT4_EQ, col(1, 1), col(2, 1)),
            binop("=", INT4_EQ, col(2, 2), col(1, 2)),
            binop("<", INT4_LT, col(1, 1), col(2, 3)),
        ];
        let (keys, residual) = extract_equi_keys(&st, &quals, &left, &right)?;
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].left, col(1, 1));
        assert_eq!(keys[0].right, col(2, 1));
        // Swapped operands: the left-input expression is put first.
        assert_eq!(keys[1].left, col(1, 2));
        assert_eq!(keys[1].right, col(2, 2));
        assert_eq!(residual.len(), 1);
        Ok(())
    }

    #[test]
    fn constant_side_is_not_an_equi_key() -> Result<()> {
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
        let st = PlannerState::new(&ctx);
        let quals = vec![binop("=", INT4_EQ, col(1, 1), BoundExpr::param(1, TypeId::INT4))];
        let (keys, residual) = extract_equi_keys(&st, &quals, &[1], &[2])?;
        assert!(keys.is_empty());
        assert_eq!(residual.len(), 1);
        Ok(())
    }

    #[test]
    fn full_join_without_keys_is_0a000() -> Result<()> {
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
        let j = LogicalJoin {
            join_type: JoinType::Full,
            left: one_row_plan(1),
            right: one_row_plan(2),
            quals: vec![binop("<", INT4_LT, col(1, 1), col(2, 1))],
            lateral: false,
            above: None,
            from_list: None,
        };
        let err = match plan_join(&mut st, &j, 0.0) {
            Ok(_) => return Err(PgError::internal("FULL JOIN without keys must fail")),
            Err(e) => e,
        };
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert_eq!(
            err.message,
            "FULL JOIN is only supported with merge-joinable or hash-joinable join conditions"
        );
        Ok(())
    }

    #[test]
    fn keyless_full_join_on_false_keeps_syntactic_order() -> Result<()> {
        let (env, oids) = testing::with_tables(&[
            ("small_r", &[("a", INT4)]),
            ("big_l", &[("a", INT4)]),
        ])?;
        use pgarbor_catalog::model::stats::RowsWritten;
        let big = oids[1];
        let written = move |t: Oid| {
            let rows = if t == big { 10_000 } else { 2 };
            Ok(Some(RowsWritten { rows, versions: rows }))
        };
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions::default(),
            rows_written: Some(Box::new(written)),
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let j = LogicalJoin {
            join_type: JoinType::Full,
            left: table_plan(1, oids[1], 1),
            right: table_plan(2, oids[0], 1),
            quals: vec![BoundExpr::bool_const(false)],
            lateral: false,
            above: None,
            from_list: None,
        };
        let node = plan_join(&mut st, &j, 0.0)?;
        match &node.kind {
            NodeKind::HashJoin(h) => {
                assert_eq!(h.join_type, JoinType::Full);
                assert!(h.outer_keys.is_empty());
                assert!(h.inner_keys.is_empty());
                assert_eq!(h.outer.vars, vec![col(1, 1)]);
                assert_eq!(h.inner.vars, vec![col(2, 1)]);
            }
            other => return Err(PgError::internal(format!("expected keyless HashJoin, got {other:?}"))),
        }
        Ok(())
    }

    #[test]
    fn full_join_with_non_commutable_user_operator_swaps_to_valid_side() -> Result<()> {
        use pgarbor_catalog::ddl::ext_spec::{DefItem, DefVal, QName};
        use pgarbor_catalog::ddl::spec::{ColumnSpec, CreateTableSpec};
        use pgarbor_catalog::model::{Persistence, RelKind};
        use pgarbor_types::names::TypeName;

        let (mut kv, env) = testing::bootstrapped()?;
        let mk_table = |name: &str, col_name: &str| CreateTableSpec {
            namespace: 2200,
            name: name.to_string(),
            owner: 10,
            kind: RelKind::Table,
            persistence: Persistence::Permanent,
            columns: vec![ColumnSpec::new(col_name, TypeId::of(INT4))],
            constraints: Vec::new(),
            options: Vec::new(),
            if_not_exists: false,
            inherits: Vec::new(),
            extra: Default::default(),
        };
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&mk_table("t1", "b")).map(|_| ()))?;
        let (_, env) = testing::run(&mut kv, &env, |t| t.create_table(&mk_table("t2", "a")).map(|_| ()))?;
        let int4_tn = TypeName {
            schema: None,
            name: "int4".to_string(),
            quoted: false,
            typmods: Vec::new(),
            deferred_typmod: None,
            array_dims: 0,
            interval_range: None,
        };
        let def = |name: &str, value: Option<DefVal>| DefItem { name: name.to_string(), value, pos: None, arg_pos: None };
        let op_name = QName { schema: Some("public".to_string()), name: "=".to_string() };
        let defs = vec![
            def("procedure", Some(DefVal::Oper(QName { schema: Some("pg_catalog".to_string()), name: "int4eq".to_string() }))),
            def("leftarg", Some(DefVal::Type { tn: int4_tn.clone(), setof: false, qname: None })),
            def("rightarg", Some(DefVal::Type { tn: int4_tn, setof: false, qname: None })),
            def("merges", None),
        ];
        let mut op_oid = 0;
        let (_, env) = testing::run(&mut kv, &env, |t| {
            op_oid = t.create_operator(&op_name, &defs)?;
            Ok(())
        })?;
        let t1_oid = env.snapshot().user_relations().find(|r| r.name == "t1").map(|r| r.oid)
            .ok_or_else(|| PgError::internal("missing t1"))?;
        let t2_oid = env.snapshot().user_relations().find(|r| r.name == "t2").map(|r| r.oid)
            .ok_or_else(|| PgError::internal("missing t2"))?;

        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options: PlanOptions { enable_hashjoin: false, enable_mergejoin: true, ..PlanOptions::default() },
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        // `t2.a = t1.b` has `t2` on the left of a non-commutable user merge operator.
        // Distinct type OIDs keep it out of `extract_equi_keys` so `two_types_in` handles it.
        let mut left = table_plan(1, t1_oid, 1);
        let mut t1_col = col(1, 1);
        t1_col.ty = TypeId::of(pgarbor_common::FIRST_NORMAL_OID + 40);
        left.vars = vec![t1_col.clone()];
        let j = LogicalJoin {
            join_type: JoinType::Full,
            left,
            right: table_plan(2, t2_oid, 1),
            quals: vec![binop("=", op_oid, col(2, 1), t1_col)],
            lateral: false,
            above: None,
            from_list: None,
        };
        let node = plan_join(&mut st, &j, 0.0)?;
        // Must NOT return 0A000; must swap so t2 (rt 2) is outer and Project restores t1 ++ t2 order.
        match &node.kind {
            NodeKind::Project(p) => match &p.input.kind {
                NodeKind::HashJoin(h) => {
                    assert_eq!(h.join_type, JoinType::Full);
                    assert_eq!(h.outer.vars, vec![col(2, 1)]);
                }
                other => return Err(PgError::internal(format!("expected HashJoin under Project, got {other:?}"))),
            },
            other => return Err(PgError::internal(format!("expected Project restoring left++right order, got {other:?}"))),
        }
        Ok(())
    }

    #[test]
    fn lateral_rewrite_deduplicates_outer_columns() {
        let left_rels = [1u32];
        let mut params: Vec<(ColumnRef, TypeId)> = Vec::new();
        let a = lateral_rewrite(col(1, 1), 0, &left_rels, &mut params);
        let b = lateral_rewrite(col(1, 1), 0, &left_rels, &mut params);
        let c = lateral_rewrite(col(2, 1), 0, &left_rels, &mut params);
        assert_eq!(params.len(), 1);
        assert_eq!(a.kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
        assert_eq!(b.kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
        // Columns of the right side are left alone.
        assert_eq!(c, col(2, 1));
    }

    #[test]
    fn rewrite_nestloop_params_keeps_compound_outer_expr_intact() -> Result<()> {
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
        let st = PlannerState::new(&ctx);
        let compound = binop("+", 551, col(2, 1), col(2, 2));
        let mut node = PlanNode::new(
            NodeKind::SeqScan(crate::plan::SeqScan {
                table: TableRef {
                    oid: 1,
                    schema: "public".to_string(),
                    name: "p1".to_string(),
                    alias: "p1".to_string(),
                    ncols: 1,
                    col_types: vec![TypeId::INT4],
                    check_as: None,
                    select_cols: Vec::new(),
                    select_acl: None,
                },
                filter: Some(binop("=", INT4_EQ, col(3, 1), compound.clone())),
                with_rowid: false,
                system: Vec::new(),
                needed: vec![true],
                sample: None,
                tid: None,
            }),
            vec![crate::plan::OutCol { name: "a".to_string(), ty: TypeId::INT4 }],
        );
        let mut params = Vec::new();
        rewrite_nestloop_params(&st, &mut node, 0, 0, &[1, 2], std::slice::from_ref(&compound), &mut params)?;
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].0, compound);
        let NodeKind::SeqScan(scan) = node.kind else {
            return Err(PgError::internal("expected SeqScan"));
        };
        let Some(ExprKind::Op(eq)) = scan.filter.map(|e| e.kind) else {
            return Err(PgError::internal("expected Op filter"));
        };
        assert_eq!(eq.args[1].kind, ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }));
        Ok(())
    }

    #[test]
    fn equi_join_builds_hash_on_smaller_side() -> Result<()> {
        let (env, oids) = testing::with_tables(&[("t1", &[("a", INT4), ("b", INT4)]), ("t2", &[("a", INT4), ("b", INT4)])])?;
        use pgarbor_catalog::model::stats::RowsWritten;
        let large = oids[0];
        let written = move |t: Oid| {
            let rows = if t == large { 1_000_000 } else { 10 };
            Ok(Some(RowsWritten { rows, versions: rows }))
        };
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            // PostgreSQL prefers a merge join for these sizes.
            options: PlanOptions { enable_mergejoin: false, ..PlanOptions::default() },
            rows_written: Some(Box::new(written)),
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        let j = LogicalJoin {
            join_type: JoinType::Inner,
            left: table_plan(1, oids[0], 2),
            right: table_plan(2, oids[1], 2),
            quals: vec![binop("=", INT4_EQ, col(1, 1), col(2, 1))],
            lateral: false,
            above: None,
            from_list: None,
        };
        let node = plan_join(&mut st, &j, 0.0)?;
        match &node.kind {
            NodeKind::HashJoin(h) => {
                // The smaller input (u, 10 rows) is the build side and therefore the inner child.
                assert_eq!(h.outer_keys, vec![col(1, 1)]);
                assert_eq!(h.inner_keys, vec![col(2, 1)]);
            }
            other => return Err(PgError::internal(format!("expected HashJoin, got {other:?}"))),
        }
        Ok(())
    }

    #[test]
    fn non_equi_join_uses_materialized_nested_loop() -> Result<()> {
        let (env, oids) = testing::with_tables(&[
            ("t1", &[("a", INT4), ("b", INT4)]),
            ("t2", &[("a", INT4), ("b", INT4), ("c", INT4), ("d", INT4)]),
        ])?;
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
        let j = LogicalJoin {
            join_type: JoinType::Inner,
            left: table_plan(1, oids[0], 2),
            right: table_plan(2, oids[1], 4),
            quals: vec![binop("<", INT4_LT, col(1, 1), col(2, 4))],
            lateral: false,
            above: None,
            from_list: None,
        };
        let node = plan_join(&mut st, &j, 0.0)?;
        match &node.kind {
            NodeKind::NestedLoop(n) => {
                assert!(n.qual.is_some());
                assert!(matches!(n.inner.kind, NodeKind::Materialize(_)));
            }
            other => return Err(PgError::internal(format!("expected NestedLoop, got {other:?}"))),
        }
        Ok(())
    }
}
