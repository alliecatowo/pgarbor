use super::*;

/// LATERAL join: nested loop whose inner side is parameterized by the outer columns it references.
pub(super) fn plan_lateral_join(st: &mut PlannerState, j: &LogicalJoin, quals: Vec<BoundExpr>) -> Result<PlanNode> {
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
    let mut node = build_nested_loop(
        st,
        j.join_type,
        left,
        right,
        NestedLoopSpec { qual, inner_params: param_exprs, nkeys: 0, nother },
    )?;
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
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                apply(e, f)?;
            }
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
pub(super) fn lateral_rewrite(x: BoundExpr, loops: u32, left_rels: &[u32], params: &mut Vec<(ColumnRef, TypeId)>) -> BoundExpr {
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
pub(super) fn map_exprs_in_node(node: &mut PlanNode, f: &mut dyn FnMut(BoundExpr) -> Result<BoundExpr>) -> Result<()> {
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
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                map_in_place(e, f)?;
            }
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

