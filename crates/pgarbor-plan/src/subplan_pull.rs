//! Quantified `ANY`/`ALL` test simplification, hashing eligibility, and `EXISTS`-to-`ANY` rewrite.
use pgarbor_catalog::model::IndexMethod;
use pgarbor_common::{PgError, Result};
use pgarbor_sql::binder::rule_walk::{walk_expr, walk_from, walk_range};
use pgarbor_sql::ir::{BoundExpr, BoundQuery, ExprKind, OpExpr, OpRef, OutputColumn, QueryBody, RowExpr, SubLinkKind, SubPlanRef, TargetEntry};
use pgarbor_types::catalog_data::Volatility;
use pgarbor_types::keycodec::common_hash_type;
use pgarbor_types::{oids, TypeId};

use super::subplan_rewrite::{correlate_body, hashes, Correlation};
use crate::context::PlannerState;
use crate::plan::{PlanNode, SubPlanDef};
use crate::planner;

/// Sentinel parameter number standing for the sub-plan's output column while simplifying an
/// `ANY`/`ALL` test expression with an inlinable SQL operator (PG `convert_testexpr` +
/// `eval_const_expressions`). User parameters are 1-based, so `0` never collides.
const SUBLINK_TEST_PARAM: u32 = 0;

/// Simplify a single-column `ANY`/`ALL` test expression when its operator is backed by an
/// inlinable SQL function (PG `subselect.c` `testexpr_is_hashable` after function inlining).
///
/// Rewrites `test op param` to `(lhs, new_op)` when inlining yields `lhs new_op param` (or an
/// `AND` of identical non-volatile copies) with `param` only on the RHS. Flipped or asymmetric
/// expressions are left untouched so hashing is abandoned without inverting operator order.
type SimplifiedQuantified = (Option<(BoundExpr, OpRef)>, Option<BoundExpr>);

pub(super) fn simplify_quantified_test(
    st: &PlannerState,
    test: Option<&BoundExpr>,
    ops: &[OpRef],
    root: &PlanNode,
) -> Result<SimplifiedQuantified> {
    let (Some(test_expr), [op], [col]) = (test, ops, root.out.as_slice()) else {
        return Ok((None, None));
    };
    if op.proc < pgarbor_common::FIRST_NORMAL_OID {
        return Ok((None, None));
    }
    let param = BoundExpr::new(ExprKind::Param(SUBLINK_TEST_PARAM), col.ty);
    let op_expr = OpExpr { op: op.clone(), args: vec![test_expr.clone(), param] };
    let Some(inlined) = crate::inline::simplify_operator(st.ctx, &op_expr, TypeId::BOOL, op.collation)? else {
        return Ok((None, None));
    };
    let conjuncts = crate::simplify::split_conjuncts(inlined.clone());
    let Some((first, rest)) = conjuncts.split_first() else {
        return Ok((None, Some(inlined)));
    };
    let multi = !rest.is_empty();
    let display = |keep: bool| keep.then_some(inlined.clone());
    if multi && !rest.iter().all(|c| c == first) {
        return Ok((None, display(true)));
    }
    let ExprKind::Op(inner) = &first.kind else {
        return Ok((None, display(true)));
    };
    if inner.args.len() != 2 {
        return Ok((None, display(true)));
    }
    let lhs = &inner.args[0];
    let rhs = &inner.args[1];
    let is_param = matches!(rhs.kind, ExprKind::Param(SUBLINK_TEST_PARAM));
    let leaks_param = lhs.any(&mut |x| matches!(x.kind, ExprKind::Param(SUBLINK_TEST_PARAM)));
    if !is_param || leaks_param {
        return Ok((None, display(true)));
    }
    if multi && (inner.op.volatility == Volatility::Volatile || lhs.volatility() == Volatility::Volatile) {
        return Ok((None, display(true)));
    }
    Ok((Some((lhs.clone(), inner.op.clone())), display(multi)))
}

/// `ANY`/`IN` may use a hash set when the sub-plan is uncorrelated, every operator is `=`, and the
/// tested values have the same type as the sub-plan output and an orderable (hashable) type.
pub(super) fn hash_ok(st: &PlannerState, test: Option<&BoundExpr>, ops: &[OpRef], root: &PlanNode) -> Result<bool> {
    let test = match test {
        Some(t) => t,
        None => return Ok(false),
    };
    // Equal keys answer for an operator only if it is the strict, hashable equality of an operator class.
    let equality = |o: &OpRef| {
        let member = |method: IndexMethod, strategy| !st.ctx.env.families_of(o.op, method.am_oid(), strategy).is_empty();
        o.name == "="
            && o.strict
            && st.ctx.env.operator_info(o.op).is_none_or(|info| info.can_hash)
            && (member(IndexMethod::Btree, 3) || member(IndexMethod::Hash, 1))
    };
    if ops.is_empty() || !ops.iter().all(equality) {
        return Ok(false);
    }
    let lefts: Vec<&BoundExpr> = match &test.kind {
        ExprKind::Row(r) => r.args.iter().collect(),
        _ => vec![test],
    };
    if lefts.len() != ops.len() || lefts.len() != root.out.len() {
        return Ok(false);
    }
    for (left, col) in lefts.iter().zip(root.out.iter()) {
        let across = left.ty != col.ty && common_hash_type(left.ty, col.ty).is_some();
        if !across && !hashes(st.ctx.env, left.ty, col.ty)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Port of PG `convert_EXISTS_to_ANY` (`subselect.c:1789`): rewrite a simple correlated `EXISTS`
/// into an uncorrelated hashed `ANY` sub-query when every reference to the immediate outer query
/// level sits inside hashable equality conjuncts of `WHERE`.
fn convert_exists_to_any(st: &PlannerState, subselect: &BoundQuery) -> Result<Option<(BoundExpr, Vec<OpRef>, BoundQuery)>> {
    let QueryBody::Select(sel) = &subselect.body else { return Ok(None) };
    if !subselect.ctes.is_empty() || sel.from.is_empty() {
        return Ok(None);
    }
    let Some(where_expr) = sel.where_.clone() else { return Ok(None) };
    // Avoid side effects from nested sublinks and refuse volatile WHERE clauses (PG `contain_volatile_functions`).
    if where_expr.is_volatile_around_sublinks()
        || where_expr.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
    {
        return Ok(None);
    }
    let mut rest_sel = sel.clone();
    rest_sel.where_ = None;
    let mut outer_in_rest = false;
    walk_range(&mut rest_sel.range_table, 0, &mut |e, depth| {
        if matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth + 1) {
            outer_in_rest = true;
        }
        Ok(false)
    })?;
    for item in &mut rest_sel.from {
        walk_from(item, 0, &mut |e, depth| {
            if matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth + 1) {
                outer_in_rest = true;
            }
            Ok(false)
        })?;
    }
    if outer_in_rest {
        return Ok(None);
    }

    let hash_eq = |op: &OpRef| {
        let env = st.ctx.env;
        op.name == "="
            && env.operator_info(op.op).is_some_and(|info| info.can_hash)
            && (!env.families_of(op.op, IndexMethod::Btree.am_oid(), 3).is_empty()
                || !env.families_of(op.op, IndexMethod::Hash.am_oid(), 1).is_empty())
    };
    let has_level = |e: &BoundExpr, target: u32| -> Result<bool> {
        let mut found = false;
        walk_expr(&mut e.clone(), 0, &mut |n, depth| {
            if matches!(&n.kind, ExprKind::Column(c) if c.levels_up == depth + target) {
                found = true;
            }
            Ok(false)
        })?;
        Ok(found)
    };
    let has_outer_agg_or_grouping = |e: &BoundExpr| -> Result<bool> {
        let mut found = false;
        walk_expr(&mut e.clone(), 0, &mut |n, depth| {
            match &n.kind {
                ExprKind::Aggref(a) if a.levels_up > depth => found = true,
                ExprKind::Grouping(_) => found = true,
                _ => {}
            }
            Ok(false)
        })?;
        Ok(found)
    };

    let mut leftargs: Vec<BoundExpr> = Vec::new();
    let mut rightargs: Vec<BoundExpr> = Vec::new();
    let mut ops: Vec<OpRef> = Vec::new();
    let mut new_where: Vec<BoundExpr> = Vec::new();

    for q in crate::simplify::split_conjuncts(where_expr) {
        if let ExprKind::Op(o) = &q.kind
            && o.args.len() == 2
            && hash_eq(&o.op)
        {
            let lhs = &o.args[0];
            let rhs = &o.args[1];
            if has_level(lhs, 1)? {
                leftargs.push(lhs.clone());
                rightargs.push(rhs.clone());
                ops.push(o.op.clone());
                continue;
            }
            if has_level(rhs, 1)? {
                let Some(comm_oid) = st.ctx.env.operator_info(o.op.op).map(|i| i.commutator).filter(|&c| c != 0) else {
                    return Ok(None);
                };
                let Some(comm_op) = crate::index::op_ref(st.ctx.env, comm_oid, o.op.collation) else {
                    return Ok(None);
                };
                if !hash_eq(&comm_op) {
                    return Ok(None);
                }
                leftargs.push(rhs.clone());
                rightargs.push(lhs.clone());
                ops.push(comm_op);
                continue;
            }
        }
        new_where.push(q);
    }

    if leftargs.is_empty() {
        return Ok(None);
    }
    for e in new_where.iter().chain(rightargs.iter()) {
        if has_level(e, 1)? || has_outer_agg_or_grouping(e)? {
            return Ok(None);
        }
    }
    // Every pulled-up outer expression must refer strictly to the enclosing level (never the inner
    // subquery) and only to range entries registered as tables at `st.cur_level`. This also
    // ensures `VALUES (EXISTS(...))` cell expressions in `planner.rs` are never converted where
    // NULL and FALSE are distinguishable.
    let mut lowered_lefts = Vec::with_capacity(leftargs.len());
    for mut l in leftargs {
        if has_level(&l, 0)? {
            return Ok(None);
        }
        let mut ok = true;
        let mut seen_cur_table = false;
        l = l.transform(&mut |mut n: BoundExpr| -> Result<BoundExpr> {
            match &mut n.kind {
                ExprKind::Column(c) => {
                    if c.levels_up == 0 {
                        ok = false;
                    } else {
                        c.levels_up -= 1;
                        if c.levels_up == 0 {
                            if st.range_tables.contains_key(&(st.cur_level, c.rt_index)) {
                                seen_cur_table = true;
                            } else {
                                ok = false;
                            }
                        }
                    }
                }
                ExprKind::Aggref(a) => {
                    if a.levels_up == 0 {
                        ok = false;
                    } else {
                        a.levels_up -= 1;
                    }
                }
                ExprKind::WindowFunc(_) | ExprKind::Grouping(_) => ok = false,
                _ => {}
            }
            Ok(n)
        })?;
        if !ok || !seen_cur_table {
            return Ok(None);
        }
        lowered_lefts.push(l);
    }

    let mut any_query = subselect.clone();
    let output: Vec<OutputColumn> = rightargs
        .iter()
        .enumerate()
        .map(|(i, e)| OutputColumn { name: format!("col{}", i + 1), ty: e.ty, origin: None })
        .collect();
    let target_list: Vec<TargetEntry> = rightargs
        .into_iter()
        .enumerate()
        .map(|(i, expr)| TargetEntry { expr, name: format!("col{}", i + 1), junk: false, origin: None })
        .collect();
    any_query.output = output;
    if let QueryBody::Select(sel) = &mut any_query.body {
        sel.target_list = target_list;
        sel.where_ = crate::semijoin::conjunction(new_where);
    }

    let test = if lowered_lefts.len() == 1 {
        lowered_lefts.pop().ok_or_else(|| PgError::internal("missing EXISTS-to-ANY leftarg"))?
    } else {
        BoundExpr::new(
            ExprKind::Row(Box::new(RowExpr {
                args: lowered_lefts,
                names: Vec::new(),
                explicit_cast: false,
                join_alias: None,
                version: None,
            })),
            TypeId::of(oids::RECORD),
        )
    };
    Ok(Some((test, ops, any_query)))
}

/// Estimate outer probe count for comparing correlated `EXISTS` against a hashed `ANY` subplan.
fn estimate_exists_probes(st: &PlannerState, test: &BoundExpr, sibling_quals: &[BoundExpr]) -> Result<f64> {
    let mut rts: Vec<u32> = Vec::new();
    test.walk(&mut |n| {
        if let ExprKind::Column(c) = &n.kind
            && c.levels_up == 0
            && !rts.contains(&c.rt_index)
        {
            rts.push(c.rt_index);
        }
        true
    });
    if let [rt] = rts.as_slice()
        && let Some(&oid) = st.range_tables.get(&(st.cur_level, *rt))
        && let Some(rel) = st.ctx.env.snapshot().relation(oid)
    {
        let quals: Vec<BoundExpr> = sibling_quals
            .iter()
            .filter(|q| {
                !q.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_)))
                    && crate::pushdown::expr_relids(q) == [*rt]
            })
            .cloned()
            .collect();
        let table = crate::plan::TableRef {
            oid,
            schema: String::new(),
            name: rel.name.clone(),
            alias: rel.name.clone(),
            ncols: rel.columns.len() as u32,
            col_types: rel.columns.iter().map(|c| if c.dropped { TypeId::of(0) } else { c.type_id }).collect(),
            check_as: None,
            select_cols: Vec::new(),
            select_acl: None,
        };
        let scan = crate::logical::LogicalScan {
            rt_index: *rt,
            source: crate::logical::ScanSource::Table { table, is_virtual: oid < 16384 },
            quals,
            policies: Vec::new(),
            with_rowid: false,
            system: Vec::new(),
            reads: None,
        };
        return Ok(crate::cost::estimate_scan_rows(st, &scan)?.max(1.0));
    }
    let mut rows = 0.0_f64;
    for &rt in &rts {
        if let Some(&oid) = st.range_tables.get(&(st.cur_level, rt))
            && let Some(rel) = crate::relstats::RelEstimate::of(st, oid)? {
                rows = rows.max(rel.tuples);
            }
    }
    if rows <= 0.0 {
        rows = st.ctx.options.default_table_rows;
    }
    for q in sibling_quals {
        if q.any(&mut |x| matches!(x.kind, ExprKind::SubLink(_) | ExprKind::SubPlan(_))) {
            continue;
        }
        let relids = crate::pushdown::expr_relids(q);
        if !relids.is_empty() && relids.iter().all(|rt| rts.contains(rt)) {
            rows *= crate::cost::selectivity(q)?;
        }
    }
    Ok(rows.max(1.0))
}

/// Try converting a simple correlated `EXISTS` into an uncorrelated hashed `ANY` `SubPlan`.
/// Returns `Ok(Some(expr))` only when conversion succeeds, is hash-safe, fits `hash_mem`, and is
/// strictly cheaper than per-row `EXISTS` probing.
pub(super) fn try_exists_to_any(
    st: &mut PlannerState,
    simple_exists: &BoundQuery,
    exists_root: &PlanNode,
    exists_args: &[BoundExpr],
    exists_volatility: Volatility,
    ty: TypeId,
    sibling_quals: &[BoundExpr],
) -> Result<Option<BoundExpr>> {
    let Some((any_test, any_ops, any_query)) = convert_exists_to_any(st, simple_exists)? else {
        return Ok(None);
    };
    let saved_subplans_len = st.subplans.len();
    let saved_plan_num = st.next_plan_num;
    let saved_initplan_cost = st.initplan_cost;
    let saved_converted_len = st.converted.len();
    let around = st.level_stack.clone();
    if around.last() != Some(&st.cur_level) {
        st.level_stack.push(st.cur_level);
    }
    let planned = planner::plan_query_share(&mut *st, &any_query, 0.0);
    st.level_stack = around;
    st.initplan_cost = saved_initplan_cost;
    st.converted.truncate(saved_converted_len);
    let any_root_res = planned;
    let Ok(mut any_root) = any_root_res else {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    };
    if st.subplans.len() != saved_subplans_len {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    let mut any_corr = Correlation::default();
    correlate_body(st, &mut any_root, &mut any_corr)?;
    if !any_corr.args.is_empty()
        || !hash_ok(st, Some(&any_test), &any_ops, &any_root)?
    {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    let mem_bytes = any_root.est.rows.max(1.0) * f64::from(any_root.est.width.max(8));
    if mem_bytes > st.ctx.options.hash_mem {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    let outer_rows = estimate_exists_probes(st, &any_test, sibling_quals)?;
    let exists_per_probe = exists_root.est.startup_cost
        + (exists_root.est.total_cost - exists_root.est.startup_cost) / exists_root.est.rows.max(1.0);
    let exists_total = outer_rows * exists_per_probe;
    let hash_build = any_root.est.total_cost + crate::cost::cpu_operator_cost() * any_root.est.rows;
    let hash_per_probe = crate::cost::cpu_operator_cost() * any_ops.len() as f64;
    let hash_total = hash_build + outer_rows * hash_per_probe;
    if hash_total >= exists_total {
        st.subplans.truncate(saved_subplans_len);
        st.next_plan_num = saved_plan_num;
        return Ok(None);
    }
    // Mirror PG 18.7 `AlternativeSubPlan` numbering: EXISTS claimed `saved_plan_num`, hashed ANY gets the next slot.
    st.next_plan_num = saved_plan_num + 1;
    let plan_num = st.next_plan_num;
    st.next_plan_num += 1;
    crate::initplans::note_subplan(st, SubLinkKind::Any, true, &any_root.est);
    let id = st.subplans.len() as u32;
    st.subplans.push(SubPlanDef {
        id,
        plan_num,
        kind: SubLinkKind::Any,
        plan: any_root,
        n_params: 0,
        is_initplan: true,
        volatility: any_corr.volatility,
    });
    // Retain the EXISTS alternative lazily so partitioned child scans with few rows can switch back
    // to `EXISTS(SubPlan N)` (`subselect:1138`) without adding dead subplans on unpartitioned tables.
    st.alt_subplans.insert(
        id,
        crate::context::AltSubPlan {
            exists_def: SubPlanDef {
                id: 0,
                plan_num: saved_plan_num,
                kind: SubLinkKind::Exists,
                plan: exists_root.clone(),
                n_params: exists_args.len() as u32,
                is_initplan: false,
                volatility: exists_volatility,
            },
            exists_args: exists_args.to_vec(),
            exists_per_probe,
            hash_build,
            hash_per_probe,
            assigned_exists_id: None,
        },
    );
    let sub = SubPlanRef {
        plan_id: id,
        kind: SubLinkKind::Any,
        test: Some(Box::new(any_test)),
        ops: any_ops,
        eq_ops: Vec::new(),
        args: Vec::new(),
        use_hash: true,
        unknown_eq_false: true,
    };
    Ok(Some(BoundExpr::new(ExprKind::SubPlan(Box::new(sub)), ty)))
}
