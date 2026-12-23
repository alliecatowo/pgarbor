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
//!    * keys non-empty, `enable_hashjoin`: **HashJoin** with the SMALLER estimated input as the build
//!      (inner) side when the join type allows (INNER/FULL/SEMI-with-swap rules; LEFT/SEMI/ANTI build on
//!      the nullable/inner side only: for LEFT the right input builds; swap an INNER join if the left is
//!      estimated smaller). FULL JOIN requires hashable or mergeable keys, else 0A000 `FULL JOIN is
//!      only supported with merge-joinable or hash-joinable join conditions` (PG message, SQLSTATE
//!      0A000).
//!    * both inputs already ordered by the keys (`PlanNode::ordering`, e.g. index scans) or
//!      `enable_hashjoin` off: **MergeJoin** (insert `Sort` below inputs that are not ordered).
//!    * no equi keys: **NestedLoop** (INNER/LEFT/SEMI/ANTI; the right side wrapped in `Materialize` when
//!      it is not a cheap rescannable scan and `enable_material`); FULL/RIGHT without keys: 0A000 as above.
//!    * **Look-ups** (`look_up`): where one input is a table that an index or a ctid lets search by a join
//!      condition, a NestedLoop with `inner_params` = the outer columns the conditions read. The scan checks all
//!      conditions on the table; the others go to `qual`. It is taken if it costs less (`join_cost`) than the
//!      join without it.
//!    * LATERAL right side: NestedLoop with `inner_params` = the outer columns the right side
//!      references (rewritten to `OuterRef`).
//! 4. Output `vars = left.vars ++ right.vars` (Semi/Anti: left only), `out` accordingly, `ordering`:
//!    NestedLoop/HashJoin(probe order) keep the outer ordering; MergeJoin: its key order.
//! 5. `Plan` estimates via `cost::join_rows` etc.
use std::borrow::Cow;

use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, CollateExpr, ColumnRef, ExprKind, OpExpr, OpRef, OuterRef};
use pgarbor_types::compare::{has_equality_key, is_orderable};
use pgarbor_types::{oids, TypeId};

use crate::context::PlannerState;
use crate::cost;
use crate::explain_fmt::is_disabled;
use crate::join_cost::{hashed, looked_up, merged, nested, Input};
use crate::scan_cost::{Cost, SortSize};
use crate::wanted::{Share, Wanted};
use crate::index;
use crate::logical::{LogicalJoin, LogicalNode, LogicalPlan, ScanSource};
use crate::plan::{
    Estimate, HashJoinNode, JoinType, KeyEq, MaterializeNode, MergeJoinNode, MergeKey, NestedLoopNode,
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
const MARK_LEVEL: u32 = 1 << 30;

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

    // Dependent items (LATERAL, table functions, VALUES and derived tables may reference earlier FROM
    // items) and large FROM lists keep the syntactic left-deep order.
    if n > MAX_REORDER_ITEMS || all.iter().any(item_is_dependent) {
        let mut parts = all.into_iter();
        let mut cur = match parts.next() {
            Some(p) => p,
            None => return Err(PgError::internal("join tree without FROM items")),
        };
        for p in parts {
            let lateral = item_is_dependent(&p);
            cur = make_join(cur, p, Vec::new(), lateral);
        }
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
fn disabled(st: &PlannerState, node: &PlanNode) -> u32 {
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
        (scan.policies, scan.quals) = planner::scan_conditions(st, scan)?;
    }
    Ok(Cow::Owned(side))
}

/// Physical plan of a logical join (module docs step 1-5), of which `share` of the rows are read.
pub fn plan_join(st: &mut PlannerState, j: &LogicalJoin, share: Share) -> Result<PlanNode> {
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
    if full && keys.is_empty() && !residual.iter().all(|q| matches!(q.kind, ExprKind::Const(_))) {
        return Err(full_join_error());
    }
    let left = planner::plan_logical(st, &left_side)?;
    let right = planner::plan_logical(st, &right_side)?;

    let options = &st.ctx.options;
    let (hash_on, merge_on) = (options.enable_hashjoin, options.enable_mergejoin);
    let (nestloop_on, materialize) = (options.enable_nestloop, options.enable_material);
    let lkeys: Vec<BoundExpr> = keys.iter().map(|k| k.left.clone()).collect();
    let rkeys: Vec<BoundExpr> = keys.iter().map(|k| k.right.clone()).collect();
    let (left_sorted, right_sorted) = (ordering_matches(&left.ordering, &lkeys), ordering_matches(&right.ordering, &rkeys));
    let method = if keys.is_empty() && !full {
        Method::Nested
    } else if !keys.is_empty() && merge_on && ((left_sorted && right_sorted) || !hash_on) {
        Method::Merge
    } else {
        Method::Hash
    };

    // The rows of one side looked up for each row of the other.
    let sides: &[bool] = match j.join_type {
        JoinType::Inner => &[false, true],
        JoinType::Left | JoinType::Semi | JoinType::Anti => &[false],
        JoinType::Right => &[true],
        JoinType::Full => &[],
    };
    let mut best: Option<(u32, Cost, bool, Lookup)> = None;
    let sel = |quals: &[BoundExpr]| quals.iter().map(cost::selectivity).product::<Result<f64>>();
    let cheaper = |a: (u32, f64), b: (u32, f64)| a.0 < b.0 || (a.0 == b.0 && a.1 < b.1);
    let mut pairs = None;
    for &swapped in sides {
        let (outer, inner, inner_node) = if swapped { (&right, &*left_side, &left) } else { (&left, &*right_side, &right) };
        let Some(lookup) = look_up(st, inner, inner_node, &quals, outer.est.rows)? else { continue };
        let (outer_in, inner_in) = (Input::of(outer), Input::of(&lookup.inner));
        let filter = operators(st, &lookup.rest);
        let found = outer_in.rows * inner_in.rows * sel(&lookup.rest)?;
        pairs = Some(pairs.map_or(found, |p: f64| p.min(found)));
        let cost = looked_up(outer_in, inner_in, j.join_type, filter);
        let off = disabled(st, outer) + disabled(st, &lookup.inner) + u32::from(!nestloop_on);
        let limited = share.limited(cost, found).0.total;
        if best.as_ref().is_none_or(|(o, c, ..)| cheaper((off, limited), (*o, share.limited(*c, found).0.total))) {
            best = Some((off, cost, swapped, lookup));
        }
    }

    // The same join without a look-up.
    let (l, r) = (Input::of(&left), Input::of(&right));
    let pairs_found = match pairs {
        Some(pairs) => pairs.max(1.0),
        None => cost::join_rows(l.rows, r.rows, JoinType::Inner, keys.len(), residual.len())?,
    };
    let filter = operators(st, &residual);
    let sides_off = disabled(st, &left) + disabled(st, &right);
    let swapped = match j.join_type {
        JoinType::Inner | JoinType::Full if !keys.is_empty() => {
            let sides = ((&*left_side, &left), (&*right_side, &right));
            crate::hash_side::hashes_left(st, sides.0, sides.1, &keys, filter)?
        }
        _ => None,
    };
    let swapped = swapped.unwrap_or_else(|| hash_swaps(j.join_type, &left, &right));
    let (off, cost) = match method {
        Method::Nested => {
            let (outer, inner) = if j.join_type == JoinType::Right { (r, l) } else { (l, r) };
            (!nestloop_on, nested(outer, inner, filter, materialize))
        }
        Method::Merge => {
            let sorted = |input: Input, ordered: bool| {
                let size = SortSize { rows: input.rows, width: input.width, kept: None, memory: st.ctx.options.work_mem };
                if ordered { input } else { Input { cost: input.cost.sorted(size), ..input } }
            };
            (!merge_on, merged(sorted(l, left_sorted), sorted(r, right_sorted), keys.len(), pairs_found, filter))
        }
        Method::Hash => {
            let (outer, inner) = if swapped { (r, l) } else { (l, r) };
            (!hash_on, hashed(outer, inner, keys.len(), pairs_found, filter, 2.0 * st.ctx.options.work_mem))
        }
    };
    let off = sides_off + u32::from(off);
    // How many rows the join has, if the statistics of a look-up told.
    let known_rows = pairs.map(|pairs| match j.join_type {
        JoinType::Inner | JoinType::Full => pairs.max(1.0),
        JoinType::Left => pairs.max(l.rows),
        JoinType::Right => pairs.max(r.rows),
        JoinType::Semi => pairs.min(l.rows).max(1.0),
        JoinType::Anti => (l.rows - pairs).max(1.0),
    });
    let mut node = match best {
        Some((o, c, swapped, lookup)) if cheaper((o, share.limited(c, pairs_found).0.total), (off, share.limited(cost, pairs_found).0.total)) => {
            let Lookup { inner, params, rest } = lookup;
            let outer = if swapped { right } else { left };
            let jt = if j.join_type == JoinType::Right { JoinType::Left } else { j.join_type };
            let nother = rest.len();
            let qual = crate::qual_order::filter(st, rest);
            let mut node = build_nested_loop(st, jt, outer, inner, qual, params, 0, nother)?;
            (node.est.startup_cost, node.est.total_cost) = (c.startup, c.total);
            finish_join(st, j, node, swapped)?
        }
        _ => {
            let mut node = match method {
                Method::Nested => plan_nested_loop_no_keys(st, j, left, right, residual)?,
                Method::Merge => plan_merge_join(st, j, left, right, &keys, residual)?,
                Method::Hash => plan_hash_join(st, j, left, right, &keys, residual, swapped)?,
            };
            set_cost(&mut node, cost);
            node
        }
    };
    if let Some(rows) = known_rows {
        set_rows(&mut node, rows);
    }
    Ok(node)
}

/// How two inputs are joined without looking the rows of one of them up.
enum Method {
    Nested,
    Merge,
    Hash,
}

/// The join below the projection that [`finish_join`] may have put on it, and that projection.
fn set_cost(node: &mut PlanNode, cost: Cost) {
    (node.est.startup_cost, node.est.total_cost) = (cost.startup, cost.total);
    if let NodeKind::Project(p) = &mut node.kind {
        set_cost(&mut p.input, cost);
    }
}

fn set_rows(node: &mut PlanNode, rows: f64) {
    node.est.rows = rows;
    if let NodeKind::Project(p) = &mut node.kind {
        set_rows(&mut p.input, rows);
    }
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
        node: LogicalNode::Join(Box::new(LogicalJoin { join_type: JoinType::Inner, left, right, quals, lateral })),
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

fn full_join_error() -> PgError {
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
fn sort_key(e: &BoundExpr, collation: Oid) -> BoundExpr {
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
fn join_layout(outer: &PlanNode, inner: &PlanNode, semi: bool) -> (Vec<BoundExpr>, Vec<OutCol>) {
    let mut vars = outer.vars.clone();
    let mut out = outer.out.clone();
    if !semi {
        vars.extend(inner.vars.iter().cloned());
        out.extend(inner.out.iter().cloned());
    }
    (vars, out)
}

fn is_semi(jt: JoinType) -> bool {
    matches!(jt, JoinType::Semi | JoinType::Anti)
}

/// Put a `Sort` under `child` unless it is already ordered by `keys`.
fn ensure_sorted(st: &PlannerState, child: PlanNode, keys: &[BoundExpr]) -> Result<PlanNode> {
    if ordering_matches(&child.ordering, keys) {
        return Ok(child);
    }
    let specs: Vec<SortKeySpec> = keys.iter().map(|e| sort_spec(e.clone())).collect();
    let est = cost::cost_node("sort", child.est.rows, child.est.width, &[child.est])?;
    let out = child.out.clone();
    let vars = child.vars.clone();
    let mut node = st.new_node(NodeKind::Sort(Box::new(SortNode { input: child, keys: specs.clone(), limit: None })), out);
    node.vars = vars;
    node.ordering = specs;
    node.est = est;
    Ok(node)
}

/// Wrap the inner side of a nested loop in `Materialize` (rescans read the buffer).
fn maybe_materialize(st: &PlannerState, inner: PlanNode) -> Result<PlanNode> {
    if !st.ctx.options.enable_material {
        return Ok(inner);
    }
    let est = cost::cost_node("materialize", inner.est.rows, inner.est.width, &[inner.est])?;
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
    let mut p = st.new_node(NodeKind::Project(Box::new(ProjectNode { input: node, exprs: exprs.clone() })), out);
    p.vars = exprs;
    p.ordering = ordering;
    p.est = est;
    Ok(p)
}

fn plan_nested_loop_no_keys(st: &mut PlannerState, j: &LogicalJoin, left: PlanNode, right: PlanNode, residual: Vec<BoundExpr>) -> Result<PlanNode> {
    let nother = residual.len();
    let qual = crate::qual_order::filter(st, residual);
    let swapped = j.join_type == JoinType::Right;
    let (outer, inner, jt) = if swapped {
        (right, left, JoinType::Left)
    } else {
        (left, right, j.join_type)
    };
    let inner = maybe_materialize(st, inner)?;
    let node = build_nested_loop(st, jt, outer, inner, qual, Vec::new(), 0, nother)?;
    finish_join(st, j, node, swapped)
}

/// Build a NestedLoop node over physical inputs (layout and estimate filled in).
#[allow(clippy::too_many_arguments)]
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
    let (vars, out) = join_layout(&outer, &inner, is_semi(jt));
    let ordering = outer.ordering.clone();
    let kind = NodeKind::NestedLoop(Box::new(NestedLoopNode { join_type: jt, outer, inner, qual, inner_params }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

fn plan_merge_join(
    st: &mut PlannerState,
    j: &LogicalJoin,
    left: PlanNode,
    right: PlanNode,
    keys: &[EquiKey],
    residual: Vec<BoundExpr>,
) -> Result<PlanNode> {
    let lkeys: Vec<BoundExpr> = keys.iter().map(|k| sort_key(&k.left, k.op.collation)).collect();
    let rkeys: Vec<BoundExpr> = keys.iter().map(|k| sort_key(&k.right, k.op.collation)).collect();
    let left = ensure_sorted(st, left, &lkeys)?;
    let right = ensure_sorted(st, right, &rkeys)?;
    let nother = residual.len();
    let qual = crate::qual_order::filter(st, residual);
    let left_keys: Vec<MergeKey> = lkeys
        .iter()
        .map(|e| MergeKey { expr: e.clone(), descending: false, nulls_first: false })
        .collect();
    let right_keys: Vec<MergeKey> = rkeys
        .iter()
        .map(|e| MergeKey { expr: e.clone(), descending: false, nulls_first: false })
        .collect();
    let est = join_estimate("mergejoin", &left, &right, j.join_type, keys.len(), nother)?;
    let semi = is_semi(j.join_type);
    let (vars, out) = join_layout(&left, &right, semi);
    let ordering: Vec<SortKeySpec> = if matches!(j.join_type, JoinType::Inner | JoinType::Left | JoinType::Semi | JoinType::Anti) {
        lkeys.iter().map(|e| sort_spec(e.clone())).collect()
    } else {
        Vec::new()
    };
    let kind = NodeKind::MergeJoin(Box::new(MergeJoinNode {
        join_type: j.join_type,
        left,
        right,
        left_keys,
        right_keys,
        qual,
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    Ok(node)
}

/// Whether a hash join builds on the left input, if `hash_side` cannot tell. It builds on the right one, except: RIGHT is
/// rewritten to LEFT with the inputs swapped (the preserved side probes), and INNER/FULL build on the smaller input.
fn hash_swaps(jt: JoinType, left: &PlanNode, right: &PlanNode) -> bool {
    match jt {
        JoinType::Right => true,
        JoinType::Inner | JoinType::Full => left.est.rows < right.est.rows,
        _ => false,
    }
}

fn plan_hash_join(
    st: &mut PlannerState,
    j: &LogicalJoin,
    left: PlanNode,
    right: PlanNode,
    keys: &[EquiKey],
    residual: Vec<BoundExpr>,
    swap: bool,
) -> Result<PlanNode> {
    let jt = j.join_type;
    let probe_jt = if jt == JoinType::Right { JoinType::Left } else { jt };
    let lkeys: Vec<BoundExpr> = keys.iter().map(|k| k.left.clone()).collect();
    let rkeys: Vec<BoundExpr> = keys.iter().map(|k| k.right.clone()).collect();
    let eq_ops: Vec<OpRef> = keys.iter().map(|k| k.op.clone()).collect();
    let nother = residual.len();
    let qual = crate::qual_order::filter(st, residual);
    let (outer, inner, outer_keys, inner_keys) = if swap {
        (right, left, rkeys, lkeys)
    } else {
        (left, right, lkeys, rkeys)
    };
    let est = join_estimate("hashjoin", &outer, &inner, probe_jt, keys.len(), nother)?;
    let (vars, out) = join_layout(&outer, &inner, is_semi(probe_jt));
    let ordering = outer.ordering.clone();
    let kind = NodeKind::HashJoin(Box::new(HashJoinNode {
        join_type: probe_jt,
        outer,
        inner,
        outer_keys,
        inner_keys,
        eq_ops,
        qual,
    }));
    let mut node = st.new_node(kind, out);
    node.vars = vars;
    node.ordering = ordering;
    node.est = est;
    finish_join(st, j, node, swap)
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
    if st.is_inherit_scan(inner.level, rt) || matches!(plain.kind, NodeKind::Result(_)) {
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
        let (column, ty) = (BoundExpr::new(ExprKind::Column(ColumnRef { levels_up: 0, ..c.clone() }), x.ty), x.ty);
        let index = params.iter().position(|p| *p == column).unwrap_or_else(|| {
            params.push(column);
            params.len() - 1
        });
        Ok(BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: 0, index: index as u32 }), ty))
    })?;
    Ok(Some(Lookup { inner, params, rest }))
}

/// Whether the scan `node` finds its rows by a value of the outer row.
fn searches_by_outer(node: &PlanNode) -> bool {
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
    let inner = if param_exprs.is_empty() { maybe_materialize(st, right)? } else { right };
    let node = build_nested_loop(st, j.join_type, left, inner, qual, param_exprs, 0, nother)?;
    Ok(node)
}

/// A derived table starts a query level: its local Column(0, ...) variables must remain local.
/// Only references to the owning FROM level are parameters of this nested loop. `loops` counts the
/// nested loops inside the right side whose inner side holds `node`: their parameters come first.
fn rewrite_lateral_tree(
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
                ExprKind::Column(c) if st.level_above(level, c.levels_up) == Some(owner) && rels.contains(&c.rt_index) => {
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
        NodeKind::VirtualScan(n) => {
            for (_, e) in n.eq_filters.iter_mut() {
                map_in_place(e, f)?;
            }
            map_opt(&mut n.filter, f)?;
        }
        NodeKind::ValuesScan(n) => {
            for row in n.rows.iter_mut() {
                map_list(row, f)?;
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
        }
        NodeKind::Sort(n) => map_sort_keys(&mut n.keys, f)?,
        NodeKind::Limit(n) => {
            map_opt(&mut n.count, f)?;
            map_opt(&mut n.offset, f)?;
            map_sort_keys(&mut n.ties_keys, f)?;
        }
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Append(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_)
        | NodeKind::ModifyTable(_) => {}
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
    use pgarbor_sql::ir::OpRef;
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
        };
        let err = match plan_join(&mut st, &j, Share::default()) {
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
            options: PlanOptions::default(),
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
        };
        let node = plan_join(&mut st, &j, Share::default())?;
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
        };
        let node = plan_join(&mut st, &j, Share::default())?;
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
