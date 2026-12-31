//! What conditions cost, which of them may see a row before row security has passed it, and the order in which they are
//! evaluated (PG `cost_qual_eval`, `contain_leaked_vars`, `order_qual_clauses`).
use pgarbor_types::TypeEnv;
use pgarbor_catalog::model::Relation;
use pgarbor_catalog::CatalogEnv;
use pgarbor_common::{Oid, Result};
use pgarbor_sql::ir::{BoundExpr, CollateExpr, ExprKind};
use pgarbor_types::cast::CastStep;
use pgarbor_types::catalog_data::{builtin_cost, builtin_leakproof, builtin_proc};

use crate::context::PlannerState;
use crate::cost::cpu_operator_cost;
use crate::logical::Policy;
use crate::plan::SubPlanDef;
use crate::scan_cost::array_length;
use crate::simplify::{make_and, simplify_quals, split_conjuncts};

/// `procost` of a function.
fn function_cost(env: &CatalogEnv, proc: Oid) -> f64 {
    match env.snapshot().function(proc) {
        Some(f) if builtin_proc(proc).is_none() => f64::from(f.cost),
        _ => f64::from(builtin_cost(proc)),
    }
}

pub(crate) fn function_leakproof(env: &CatalogEnv, proc: Oid) -> bool {
    match env.snapshot().function(proc) {
        Some(f) if builtin_proc(proc).is_none() => f.leakproof,
        _ => builtin_leakproof(proc),
    }
}

/// Cost of evaluating `e` for one row, in units of a plain operator.
pub(crate) fn per_row(env: &CatalogEnv, subplans: &[SubPlanDef], e: &BoundExpr) -> f64 {
    let mut total = 0.0;
    e.walk(&mut |n| {
        let delta = match &n.kind {
            ExprKind::FuncCall(f) => function_cost(env, f.func),
            ExprKind::Op(o) => function_cost(env, o.op.proc),
            ExprKind::DistinctFrom(d) => function_cost(env, d.eq.proc),
            ExprKind::NullIf(i) => function_cost(env, i.eq.proc),
            ExprKind::RowCompare(r) => r.ops.iter().map(|o| function_cost(env, o.proc)).sum(),
            ExprKind::ScalarArrayOp(s) => {
                let one = function_cost(env, s.op.proc);
                let elements = array_length(&s.right);
                let listed = matches!(s.right.kind, ExprKind::Const(_) | ExprKind::Array(_));
                // A long list is hashed: one hash of the value and one comparison.
                if listed && elements >= 9.0 && matches!((s.use_or, s.op.name.as_str()), (true, "=") | (false, "<>")) {
                    1.0 + one
                } else {
                    // Half of the elements are compared before the answer is known.
                    one * elements * 0.5
                }
            }
            // PG `cost_qual_eval_walker` charges nothing to convert a row to a row type it inherits from.
            ExprKind::Cast(c)
                if matches!(c.plan.steps.as_slice(), [CastStep::RecordCoerce { .. }])
                    && TypeEnv::rowtype_inherits(env, c.plan.from.oid, c.plan.to.oid) =>
            {
                0.0
            }
            ExprKind::Cast(c) => c
                .plan
                .steps
                .iter()
                .map(|step| match step {
                    CastStep::Func { proc, .. } => function_cost(env, *proc),
                    // The output function of one type, the input function of the other.
                    CastStep::ViaIo { .. } => 2.0,
                    CastStep::Relabel => 0.0,
                    _ => 1.0,
                })
                .sum(),
            ExprKind::MinMax(_) | ExprKind::SqlValue(_) | ExprKind::CoerceToDomain(_) | ExprKind::SqlJson(_) => 1.0,
            ExprKind::SubPlan(sub) => {
                let def = subplans.get(sub.plan_id as usize).filter(|d| !d.is_initplan);
                let each = def.map_or(0.0, |d| d.plan.est.total_cost / cpu_operator_cost());
                // A hashed result is looked up.
                total += if sub.use_hash { sub.ops.len() as f64 } else { each };
                return false;
            }
            ExprKind::Aggref(_) | ExprKind::WindowFunc(_) => return false,
            _ => 0.0,
        };
        total += delta;
        true
    });
    total
}

/// Whether the function behind operator `op` tells nothing about its arguments.
pub(crate) fn operator_leakproof(env: &CatalogEnv, op: Oid) -> bool {
    env.operator_info(op).is_some_and(|o| function_leakproof(env, o.proc))
}

/// Whether evaluating `e` can tell nothing of a row but its result.
pub(crate) fn leakproof(env: &CatalogEnv, e: &BoundExpr) -> bool {
    let reads_row = |e: &BoundExpr| e.any(&mut |n| matches!(&n.kind, ExprKind::Column(c) if c.levels_up == 0));
    let mut safe = true;
    e.walk(&mut |n| {
        let node_safe = match &n.kind {
            ExprKind::FuncCall(f) => function_leakproof(env, f.func),
            ExprKind::Op(o) => function_leakproof(env, o.op.proc),
            ExprKind::DistinctFrom(d) => function_leakproof(env, d.eq.proc),
            ExprKind::NullIf(i) => function_leakproof(env, i.eq.proc),
            ExprKind::ScalarArrayOp(s) => function_leakproof(env, s.op.proc),
            ExprKind::RowCompare(r) => r.ops.iter().all(|o| function_leakproof(env, o.proc)),
            ExprKind::Cast(c) => c.plan.steps.iter().all(|step| match step {
                CastStep::Func { proc, .. } => function_leakproof(env, *proc),
                CastStep::Relabel => true,
                _ => false,
            }),
            ExprKind::Const(_) | ExprKind::Param(_) | ExprKind::Column(_) | ExprKind::OuterRef(_) => true,
            ExprKind::Bool(_) | ExprKind::NullTest(_) | ExprKind::BooleanTest(_) | ExprKind::Case(_) => true,
            ExprKind::CaseTestValue | ExprKind::Coalesce(_) | ExprKind::Collate(_) | ExprKind::Array(_) => true,
            ExprKind::Row(_) | ExprKind::FieldSelect(_) => true,
            _ => false,
        };
        // The operand of a simple CASE reaches its comparisons through a placeholder. It stands for the row: an operand
        // that does not depend on it was put in its place before.
        let reads_operand = |n: &BoundExpr| n.any(&mut |n| matches!(n.kind, ExprKind::CaseTestValue));
        safe &= node_safe || !(reads_row(n) || reads_operand(n));
        safe
    });
    safe
}

/// Whether an index may evaluate `q`, a condition of a scan with these row security conditions, for rows that they
/// have not passed yet (PG `restriction_is_securely_promotable`).
pub(crate) fn may_go_first(env: &CatalogEnv, policies: &[Policy], q: &BoundExpr) -> bool {
    let lowest = policies.iter().map(|p| p.level).min();
    lowest.is_none_or(|lowest| policies.iter().any(|p| p.level == lowest && p.qual == *q)) || leakproof(env, q)
}

/// `quals` with the equalities PG makes equivalence classes of after the others: it takes them out of the conditions of a
/// scan and puts what follows from the classes at their end (`process_equivalence`, `generate_base_implied_equalities`).
pub(crate) fn equalities_last(env: &CatalogEnv, secured: bool, quals: Vec<BoundExpr>) -> Vec<BoundExpr> {
    let in_class = |q: &BoundExpr| match &q.kind {
        ExprKind::Op(o) if o.args.len() == 2 => {
            env.operator_info(o.op.op).is_some_and(|info| info.can_merge)
                && pgarbor_catalog::index_am::btree_strategy(o.op.op).is_none_or(|strategy| strategy == 3)
                && o.args[0] != o.args[1]
                // The value of a sub-query is a parameter to the clause.
                && !q.is_volatile_around_sublinks()
                && (!secured || leakproof(env, q))
        }
        _ => false,
    };
    let (classes, mut out): (Vec<_>, Vec<_>) = quals.into_iter().partition(in_class);
    out.extend(classes);
    out
}

/// `e`, a condition on `rel` as range entry `rt`, without the `COLLATE` clauses that give a column the collation it has.
/// Every operator and function already knows the collation it uses.
pub(crate) fn without_own_collations(rel: &Relation, rt: u32, e: BoundExpr) -> Result<BoundExpr> {
    e.transform_down(&mut |e| match e.kind {
        ExprKind::Collate(c) if is_own(rel, rt, &c) => Ok((c.arg, true)),
        _ => Ok((e, true)),
    })
}

fn is_own(rel: &Relation, rt: u32, c: &CollateExpr) -> bool {
    let ExprKind::Column(column) = &c.arg.kind else { return false };
    let own = usize::try_from(column.attnum).ok().and_then(|n| rel.columns.get(n.checked_sub(1)?));
    column.levels_up == 0 && column.rt_index == rt && own.is_some_and(|own| own.collation == c.collation)
}

/// `quals` in the order in which they are tested: by security level, then the cheap ones first.
pub(crate) fn in_order(st: &PlannerState, policies: &[Policy], quals: Vec<BoundExpr>) -> Vec<BoundExpr> {
    if quals.len() < 2 {
        return quals;
    }
    let env = st.ctx.env;
    let mut items: Vec<(u32, f64, BoundExpr)> = quals
        .into_iter()
        .map(|q| {
            let cost = per_row(env, &st.subplans, &q);
            let level = policies.iter().find(|p| p.qual == q).map_or(u32::MAX, |p| p.level);
            // A cheap one that leaks nothing need not wait for its level.
            let level = if st.row_secured && cost < 10.0 && leakproof(env, &q) { 0 } else { level };
            (level, cost, q)
        })
        .collect();
    items.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
    items.into_iter().map(|(.., q)| q).collect()
}

/// The conditions of a scan from its row security conditions, one for each security level.
pub(crate) fn policies(st: &mut PlannerState, levels: Vec<BoundExpr>) -> Result<Vec<Policy>> {
    st.row_secured |= !levels.is_empty();
    let mut out = Vec::new();
    for (level, qual) in (0..).zip(levels) {
        let quals = simplify_quals(st, split_conjuncts(qual))?;
        out.extend(quals.into_iter().map(|qual| Policy { level, qual, merged: false }));
    }
    Ok(out)
}

/// The filter of a node that is no scan with row security.
pub(crate) fn filter(st: &PlannerState, quals: Vec<BoundExpr>) -> Option<BoundExpr> {
    make_and(in_order(st, &[], quals))
}

/// Move parameterized join equalities (`Op` with a mergeable btree equality referencing
/// another relation `rt_index != scan_rt`, or `OuterRef` when `allow_outer_ref` is true —
/// distinguishing `NestLoopParam` join clauses from correlated subquery `OuterRef`s like
/// `join:2389`), without `SubPlan`, ahead of restriction `IS NOT NULL` tests and btree range
/// inequalities on the same operand in an `IndexScan`'s `index_cond`, updating `tested` indices
/// accordingly. This matches PG 18.7 `indxpath.c` (`partition_join:777`:
/// `Index Cond: ((a = t4_1.a) AND (a IS NOT NULL))`, `join:4353,4474`:
/// `Index Cond: ((unique2 = (11)) AND (unique2 < 42))`) without altering `Seq Scan` `Filter:`
/// ordering (`memoize:184`).
pub(crate) fn order_index_cond(
    env: &CatalogEnv,
    scan_rt: u32,
    index_cond: &mut Vec<BoundExpr>,
    tested: &mut [usize],
    allow_outer_ref: bool,
) {
    if index_cond.len() < 2 {
        return;
    }
    let param_eq_scan_arg = |e: &BoundExpr| -> Option<BoundExpr> {
        let ExprKind::Op(o) = &e.kind else { return None };
        if o.args.len() != 2
            || !env.operator_info(o.op.op).is_some_and(|info| info.can_merge)
            || !pgarbor_catalog::index_am::btree_strategy(o.op.op).is_none_or(|s| s == 3)
            || e.any(&mut |x| matches!(x.kind, ExprKind::SubPlan(_)))
        {
            return None;
        }
        let refs_outer = |x: &BoundExpr| {
            x.any(&mut |n| {
                (allow_outer_ref && matches!(&n.kind, ExprKind::OuterRef(_)))
                    || matches!(&n.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index != scan_rt)
            })
        };
        if !refs_outer(&o.args[0]) && refs_outer(&o.args[1]) {
            Some(o.args[0].clone())
        } else if refs_outer(&o.args[0]) && !refs_outer(&o.args[1]) {
            Some(o.args[1].clone())
        } else {
            None
        }
    };
    let is_restriction_on = |e: &BoundExpr, target_arg: &BoundExpr| -> bool {
        match &e.kind {
            ExprKind::NullTest(nt) => !nt.is_null && !nt.row_semantics && nt.arg == *target_arg,
            ExprKind::Op(o) if o.args.len() == 2 => {
                let is_ineq = matches!(pgarbor_catalog::index_am::btree_strategy(o.op.op), Some(1 | 2 | 4 | 5));
                is_ineq
                    && o.args[0] == *target_arg
                    && matches!(&o.args[1].kind, ExprKind::Const(_))
            }
            _ => false,
        }
    };
    let mut order: Vec<usize> = (0..index_cond.len()).collect();
    let mut changed = false;
    let mut i = 0;
    while i < order.len() {
        let Some(target_arg) = param_eq_scan_arg(&index_cond[order[i]]) else {
            i += 1;
            continue;
        };
        if let Some(nn_pos) = (0..i).find(|&j| is_restriction_on(&index_cond[order[j]], &target_arg)) {
            let moved = order.remove(i);
            order.insert(nn_pos, moved);
            changed = true;
        }
        i += 1;
    }
    if !changed {
        return;
    }
    let mut new_pos = vec![0usize; index_cond.len()];
    for (pos, &old_idx) in order.iter().enumerate() {
        new_pos[old_idx] = pos;
    }
    let old = std::mem::take(index_cond);
    *index_cond = order.into_iter().map(|idx| old[idx].clone()).collect();
    for t in tested.iter_mut() {
        if let Some(&mapped) = new_pos.get(*t) {
            *t = mapped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::order_index_cond;
    use pgarbor_catalog::testing;
    use pgarbor_sql::ir::{BoundExpr, ExprKind, NullTest, OpExpr, OpRef, OuterRef};
    use pgarbor_types::TypeId;

    #[test]
    fn order_index_cond_puts_param_join_eq_before_not_null_and_remaps_tested() {
        let (_kv, env) = testing::bootstrapped().expect("bootstrapped");
        let col_a = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let col_c = BoundExpr::column(0, 1, 3, TypeId::INT4);
        let eq_op = OpRef {
            op: 96,
            proc: 65,
            name: "=".into(),
            volatility: pgarbor_types::catalog_data::Volatility::Immutable,
            strict: true,
            collation: 0,
        };
        let is_not_null = BoundExpr::new(
            ExprKind::NullTest(Box::new(NullTest { arg: col_a.clone(), is_null: false, row_semantics: false })),
            TypeId::BOOL,
        );
        let param_eq = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: eq_op.clone(),
                args: vec![col_a.clone(), BoundExpr::new(ExprKind::OuterRef(OuterRef { levels_up: 0, index: 0 }), TypeId::INT4)],
            })),
            TypeId::BOOL,
        );
        let lead_eq = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr { op: eq_op, args: vec![col_c, BoundExpr::constant(pgarbor_types::Datum::Int4(1), TypeId::INT4)] })),
            TypeId::BOOL,
        );

        let mut conds = vec![lead_eq.clone(), is_not_null.clone(), param_eq.clone()];
        let mut tested = vec![1usize, 2usize];
        order_index_cond(&env, 1, &mut conds, &mut tested, true);
        assert_eq!(conds, vec![lead_eq, param_eq, is_not_null]);
        assert_eq!(tested, vec![2, 1]);
    }
}
