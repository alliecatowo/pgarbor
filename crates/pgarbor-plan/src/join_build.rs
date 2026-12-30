use super::*;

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

pub(super) fn has_filter(node: &PlanNode) -> bool {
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
pub(super) fn memoized(st: &PlannerState, inner: PlanNode, params: &[BoundExpr], binary: bool, found: Remembered) -> PlanNode {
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
pub(super) fn operators(st: &PlannerState, quals: &[BoundExpr]) -> f64 {
    quals.iter().map(|q| crate::qual_order::per_row(st.ctx.env, &st.subplans, q)).sum()
}

// ---------------------------------------------------------------------------------------------
// Join ordering helpers
// ---------------------------------------------------------------------------------------------

/// Scan items that may reference earlier FROM items, and joins already marked LATERAL.
pub(super) fn item_is_dependent(p: &LogicalPlan) -> bool {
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
pub(super) fn item_rows(st: &PlannerState, p: &LogicalPlan) -> Result<f64> {
    match &p.node {
        LogicalNode::Scan(s) => cost::estimate_scan_rows(st, s),
        _ => Ok(st.ctx.options.default_table_rows),
    }
}

/// `=` conjunct (by operator name).
pub(super) fn is_equality(q: &BoundExpr) -> bool {
    matches!(&q.kind, ExprKind::Op(o) if o.op.name == "=" && o.args.len() == 2)
}

/// Does some equality conjunct connect the current set with the candidate item?
pub(super) fn connected(qual_rels: &[Vec<u32>], set: &[u32], item: &[u32]) -> bool {
    qual_rels.iter().any(|r| {
        !r.is_empty()
            && r.iter().all(|x| set.contains(x) || item.contains(x))
            && r.iter().any(|x| set.contains(x))
            && r.iter().any(|x| item.contains(x))
    })
}

pub(super) fn take_item(slots: &mut [Option<LogicalPlan>], i: usize) -> Result<LogicalPlan> {
    match slots.get_mut(i).and_then(|s| s.take()) {
        Some(p) => Ok(p),
        None => Err(PgError::internal("join item consumed twice")),
    }
}

/// Inner join node of two logical inputs: `vars`/`out` concatenated, `rels` merged.
pub(super) fn make_join(left: LogicalPlan, right: LogicalPlan, quals: Vec<BoundExpr>, lateral: bool) -> LogicalPlan {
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

pub(super) fn equi_candidate(st: &PlannerState, q: &BoundExpr, left_rels: &[u32], right_rels: &[u32]) -> Result<Option<EquiKey>> {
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

pub(super) struct TwoTypeOp {
    pub(super) can_merge: bool,
    pub(super) can_hash: bool,
    pub(super) has_commutator: bool,
    /// `true` when the left operand of `=` reads `left_rels` and the right operand reads `right_rels`.
    pub(super) left_is_first: bool,
}

/// Look up an equality operator (builtin or user-defined) spanning `left_rels` and `right_rels` that can merge or hash.
pub(super) fn two_types_in(st: &PlannerState, q: &BoundExpr, left_rels: &[u32], right_rels: &[u32]) -> Option<TwoTypeOp> {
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
pub(super) fn ordering_matches(ordering: &[SortKeySpec], keys: &[BoundExpr]) -> bool {
    ordering.len() >= keys.len()
        && keys
            .iter()
            .zip(ordering.iter())
            .all(|(k, s)| s.orders(k) && !s.descending && !s.nulls_first)
}

pub(super) fn sort_spec(expr: BoundExpr) -> SortKeySpec {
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
pub(super) fn finish_join(st: &PlannerState, j: &LogicalJoin, node: PlanNode, swapped: bool) -> Result<PlanNode> {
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

pub(super) struct NestedLoopSpec {
    pub qual: Option<BoundExpr>,
    pub inner_params: Vec<BoundExpr>,
    pub nkeys: usize,
    pub nother: usize,
}

/// Build a NestedLoop node over physical inputs (layout and estimate filled in).
pub(super) fn build_nested_loop(
    st: &PlannerState,
    jt: JoinType,
    outer: PlanNode,
    inner: PlanNode,
    spec: NestedLoopSpec,
) -> Result<PlanNode> {
    let NestedLoopSpec { qual, inner_params, nkeys, nother } = spec;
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

pub(super) fn plan_merge_join(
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

pub(super) fn plan_hash_join(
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
pub(super) struct Lookup {
    /// The scan, with the join conditions it can check.
    pub(super) inner: PlanNode,
    /// What the scan reads of the outer row.
    pub(super) params: Vec<BoundExpr>,
    /// Join conditions that say nothing about the table.
    pub(super) rest: Vec<BoundExpr>,
}

/// The cheapest look-up in the table `inner` by the join conditions `quals`, repeated `loops` times. `None` if there is
/// no index for any of them, nor a ctid. `plain` is the plan of the table by itself.
pub(super) fn look_up(st: &mut PlannerState, inner: &LogicalPlan, plain: &PlanNode, quals: &[BoundExpr], loops: f64) -> Result<Option<Lookup>> {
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
pub(super) fn hashable(st: &PlannerState, exprs: &[BoundExpr]) -> Result<bool> {
    for e in exprs {
        if !is_hashable(st.ctx.env, e.ty)? {
            return Ok(false);
        }
    }
    Ok(true)
}

