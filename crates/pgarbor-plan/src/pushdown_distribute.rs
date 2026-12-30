use pgarbor_common::Result;
use pgarbor_sql::ir::{BoolOp, BoundExpr, ColumnRef, ExprKind, OpExpr, OpRef};
use pgarbor_types::TypeId;

use crate::logical::{LogicalFilter, LogicalJoin, LogicalNode, LogicalPlan};
use crate::plan::JoinType;
use super::{expr_relids, is_volatile, not_true};

// ---------------------------------------------------------------------------------------------
// Distribution
// ---------------------------------------------------------------------------------------------

/// Push `quals` (WHERE-level: each holds for every output row of `plan`) as deep as legal. Quals that
/// cannot move are returned as a `Filter` above the node.
pub(crate) fn distribute(plan: LogicalPlan, quals: Vec<BoundExpr>) -> Result<LogicalPlan> {
    let LogicalPlan {
        node,
        vars,
        out,
        rels,
        level,
    } = plan;
    let (node, residual) = match node {
        LogicalNode::Scan(mut s) => {
            let mut keep: Vec<BoundExpr> = Vec::new();
            for q in quals {
                let ids = expr_relids(&q);
                if (ids.is_empty() && !is_volatile(&q)) || !subset(&ids, &rels) {
                    keep.push(q);
                } else {
                    s.quals.push(q);
                }
            }
            (LogicalNode::Scan(s), keep)
        }
        LogicalNode::Filter(f) => {
            let LogicalFilter { input, quals: fq, .. } = *f;
            let joinish = matches!(
                input.node,
                LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_)
            );
            let mut down: Vec<BoundExpr> = Vec::new();
            let mut keep: Vec<BoundExpr> = Vec::new();
            if joinish {
                for q in quals {
                    if pushable_ids(&q).is_some() {
                        down.push(q);
                    } else {
                        keep.push(q);
                    }
                }
            } else {
                keep = quals;
            }
            let input = distribute(input, down)?;
            (
                LogicalNode::Filter(Box::new(LogicalFilter { input, quals: fq, above: None })),
                keep,
            )
        }
        LogicalNode::Join(j) => {
            let (j, keep) = distribute_join(*j, quals)?;
            (LogicalNode::Join(Box::new(j)), keep)
        }
        LogicalNode::Project(mut p) => {
            // `build::compute_group_keys` places a `Project` over the scan/join below `Aggregate`;
            // push safe non-volatile quals through it so they run as scan/join filters (matching
            // PG 18.7, e.g. `subselect:1883` evaluating stable `tattle` in both Filter and Output).
            let joinish = !p.has_srf
                && matches!(
                    p.input.node,
                    LogicalNode::Scan(_) | LogicalNode::Join(_) | LogicalNode::Filter(_) | LogicalNode::Project(_)
                );
            let mut down: Vec<BoundExpr> = Vec::new();
            let mut keep: Vec<BoundExpr> = Vec::new();
            if joinish {
                for q in quals {
                    let can_push = !is_volatile(&q)
                        && !q.contains_srf()
                        && !q.any(&mut |x| {
                            matches!(
                                x.kind,
                                ExprKind::SubLink(_)
                                    | ExprKind::SubPlan(_)
                                    | ExprKind::Aggref(_)
                                    | ExprKind::WindowFunc(_)
                                    | ExprKind::Grouping(_)
                                    | ExprKind::InputRef(_)
                            )
                        })
                        && {
                            let ids = expr_relids(&q);
                            !ids.is_empty() && subset(&ids, &p.input.rels)
                        }
                        && {
                            let mut cols = Vec::new();
                            q.collect_columns(0, &mut cols);
                            cols.into_iter().all(|c| {
                                c.levels_up != 0
                                    || p.input.vars.iter().any(|v| {
                                        matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == c.attnum)
                                    })
                            })
                        };
                    if can_push {
                        down.push(q);
                    } else {
                        keep.push(q);
                    }
                }
            } else {
                keep = quals;
            }
            if !down.is_empty() {
                p.input = distribute(p.input, down)?;
            }
            (LogicalNode::Project(p), keep)
        }
        other => (other, quals),
    };
    let plan = LogicalPlan {
        node,
        vars,
        out,
        rels,
        level,
    };
    Ok(wrap_residual(plan, residual))
}

/// Distribute quals through a join. Returns the rebuilt join and the quals that must stay above it.
fn distribute_join(j: LogicalJoin, quals: Vec<BoundExpr>) -> Result<(LogicalJoin, Vec<BoundExpr>)> {
    let LogicalJoin {
        join_type,
        left,
        right,
        quals: own,
        lateral,
        above,
        from_list,
    } = j;
    let lrels = left.rels.clone();
    let rrels = right.rels.clone();
    let mut to_left: Vec<BoundExpr> = Vec::new();
    let mut to_right: Vec<BoundExpr> = Vec::new();
    let mut keep: Vec<BoundExpr> = Vec::new();
    let mut residual: Vec<BoundExpr> = Vec::new();

    match join_type {
        JoinType::Inner => {
            // Both the WHERE-level quals and the ON quals are conditions on the output rows.
            for q in quals.into_iter().chain(own) {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &lrels) => to_left.push(q),
                    Some(ids) if subset(&ids, &rrels) => to_right.push(q),
                    _ => keep.push(q),
                }
            }
        }
        JoinType::Left | JoinType::Semi | JoinType::Anti => {
            // The left side is preserved: WHERE quals on it move left; ON quals on the right move right.
            for q in quals {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &lrels) => to_left.push(q),
                    _ => residual.push(q),
                }
            }
            for q in own {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &rrels) => {
                        // Do not prematurely push an outer LEFT JOIN's ON qual referencing only the
                        // left side of a nested LEFT JOIN (`t1 LJ (t2 LJ t3 ON P23) ON P12`,
                        // `join:2561`) so `optimizer/initsplan.rs` can still apply outer-join
                        // identity 3 when `P23` is strict on `t2`.
                        let delay_for_oj3 = join_type == JoinType::Left
                            && matches!(&right.node, LogicalNode::Join(rj)
                                if rj.join_type == JoinType::Left
                                    && subset(&ids, &rj.left.rels)
                                    && rj.quals.iter().any(|rq| not_true(rq, &rj.left.rels)));
                        if delay_for_oj3 {
                            keep.push(q);
                        } else {
                            to_right.push(q);
                        }
                    }
                    _ => keep.push(q),
                }
            }
        }
        JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => {
            for q in quals {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &rrels) => to_right.push(q),
                    _ => residual.push(q),
                }
            }
            for q in own {
                match pushable_ids(&q) {
                    Some(ids) if subset(&ids, &lrels) => to_left.push(q),
                    _ => keep.push(q),
                }
            }
        }
        JoinType::Full => {
            // Nothing crosses a FULL join.
            residual.extend(quals);
            keep.extend(own);
        }
    }

    let left = distribute(left, to_left)?;
    let right = distribute(right, to_right)?;
    Ok((
        LogicalJoin {
            join_type,
            left,
            right,
            quals: keep,
            lateral,
            above,
            from_list,
        },
        residual,
    ))
}

/// Wrap `plan` in a `Filter` holding `residual` (no-op when empty). The filter exposes the same slots.
pub(super) fn wrap_residual(plan: LogicalPlan, residual: Vec<BoundExpr>) -> LogicalPlan {
    if residual.is_empty() {
        return plan;
    }
    let vars = plan.vars.clone();
    let out = plan.out.clone();
    let rels = plan.rels.clone();
    let level = plan.level;
    LogicalPlan {
        node: LogicalNode::Filter(Box::new(LogicalFilter {
            input: plan,
            quals: residual,
            above: None,
        })),
        vars,
        out,
        rels,
        level,
    }
}

/// `Some(relids)` when `q` is deterministic and references at least one relation.
fn pushable_ids(q: &BoundExpr) -> Option<Vec<u32>> {
    if is_volatile(q) {
        return None;
    }
    let ids = expr_relids(q);
    if ids.is_empty() {
        None
    } else {
        Some(ids)
    }
}

/// Collect the quals that hold for every output row of `p` (not under a null-extended side) so their
/// equalities can feed constant propagation.
pub(super) fn collect_implied_sources(p: &LogicalPlan, nullable: bool, out: &mut Vec<BoundExpr>) {
    match &p.node {
        LogicalNode::Filter(f) => {
            if !nullable {
                out.extend(f.quals.iter().cloned());
            }
            collect_implied_sources(&f.input, nullable, out);
        }
        LogicalNode::Join(j) => {
            if !nullable && j.join_type == JoinType::Inner {
                out.extend(j.quals.iter().cloned());
            }
            let (ln, rn) = match j.join_type {
                JoinType::Inner => (nullable, nullable),
                JoinType::Left | JoinType::Semi | JoinType::Anti => (nullable, true),
                JoinType::Right | JoinType::RightSemi | JoinType::RightAnti => (true, nullable),
                JoinType::Full => (true, true),
            };
            collect_implied_sources(&j.left, ln, out);
            collect_implied_sources(&j.right, rn, out);
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Constant propagation helpers
// ---------------------------------------------------------------------------------------------

/// A plain (non-volatile-sensitive) column key of the equivalence structure.
pub(super) struct ColKey {
    pub(super) col: ColumnRef,
    pub(super) ty: TypeId,
}

pub(super) fn key_index(keys: &mut Vec<ColKey>, parent: &mut Vec<usize>, col: ColumnRef, ty: TypeId) -> usize {
    for (i, k) in keys.iter().enumerate() {
        if k.col == col {
            return i;
        }
    }
    keys.push(ColKey { col, ty });
    parent.push(parent.len());
    keys.len() - 1
}

pub(super) fn find(parent: &mut [usize], mut x: usize) -> usize {
    loop {
        let p = parent[x];
        if p == x {
            return x;
        }
        let gp = parent[p];
        parent[x] = gp;
        x = gp;
    }
}

pub(super) fn union(parent: &mut [usize], a: usize, b: usize) {
    let ra = find(parent, a);
    let rb = find(parent, b);
    if ra != rb {
        parent[rb] = ra;
    }
}

pub(super) fn plain_column(e: &BoundExpr) -> Option<ColumnRef> {
    match &e.kind {
        ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 => Some(*c),
        _ => None,
    }
}

pub(super) fn is_nonnull_const(e: &BoundExpr) -> bool {
    e.is_const() && !e.is_null_const()
}

pub(super) fn make_eq(op: OpRef, left: BoundExpr, right: BoundExpr) -> BoundExpr {
    BoundExpr {
        kind: ExprKind::Op(Box::new(OpExpr {
            op,
            args: vec![left, right],
        })),
        ty: TypeId::BOOL,
        collation: 0,
    }
}

/// Structural equality, also accepting the operands in swapped order for a binary operator.
pub(super) fn is_same_eq(x: &BoundExpr, cand: &BoundExpr) -> bool {
    if x == cand {
        return true;
    }
    match (&x.kind, &cand.kind) {
        (ExprKind::Op(xo), ExprKind::Op(co)) => {
            xo.op == co.op
                && xo.args.len() == 2
                && co.args.len() == 2
                && xo.args[0] == co.args[1]
                && xo.args[1] == co.args[0]
        }
        _ => false,
    }
}

pub(super) fn flatten_and<'a>(e: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match &e.kind {
        ExprKind::Bool(b) if b.op == BoolOp::And => {
            for a in &b.args {
                flatten_and(a, out);
            }
        }
        _ => out.push(e),
    }
}

pub(super) fn subset(ids: &[u32], rels: &[u32]) -> bool {
    ids.iter().all(|i| rels.contains(i))
}

pub(super) fn touches(ids: &[u32], rels: &[u32]) -> bool {
    ids.iter().any(|i| rels.contains(i))
}
