//! UNION / INTERSECT / EXCEPT planning (PLN-10). PG references: `optimizer/prep/prepunion.c`
//! (`plan_set_operations`, `generate_union_paths`, `generate_nonunion_paths`, `recurse_set_operations`),
//! `plan/createplan.c` (`create_append_plan`, `create_setop_plan`), `nodeSetOp.c`.
//! Ported under the PostgreSQL License (THIRD_PARTY_NOTICES.md).
//!
//! ## Logical build (`build_setop`)
//! For `QueryBody::SetOp(SetOpBody { op, all, left, right, types })`:
//! * build both children with `build::build_query` (each child already produces the common types: the
//!   binder inserted the casts);
//! * `Union ALL` -> `LogicalSetOp { kind: UnionAll }`; nested UNION ALL of the same op are flattened
//!   by the physical planner into one `Append`;
//! * `Union` (distinct) -> `LogicalDistinct { key_slots: all, on: false }` over a `UnionAll`;
//! * `Intersect`/`Except` [ALL] -> `LogicalSetOp { kind: Setop(SetOpCmd::..) }`;
//! * `vars` of the result: `Column`-free placeholders - use the LEFT child's `vars` for `vars`
//!   (positions are what matter) with `out` = the set-op output (names of the left child, common types);
//!   `rels` empty.
//!
//! Operator precedence/nesting is already in the bound tree.
//!
//! ## Physical
//! * `UnionAll` -> `Append(children)`; children are planned independently; type/width equality asserted.
//! * Distinct over Append -> `Distinct { Hashed }` unless the caller needs sorted output (ORDER BY on all
//!   columns) -> `Sort`+`Distinct{Sorted}` (`union_paths` offers both, and the cheaper one is kept).
//! * `Intersect`/`Except`: `SetOpNode { cmd, sorted: false, left, right, collations: s.collations.clone() }` (executor hashes both sides).
//! * Estimates: Append sums; INTERSECT min; EXCEPT left.
//! * EXPLAIN naming: `Append`, `HashAggregate` (union distinct), `HashSetOp Intersect`, `HashSetOp
//!   Except All`.
use std::rc::Rc;

use pgarbor_common::{Oid, PgError, Result};
use pgarbor_sql::ir::{BoundExpr, BoundQuery, CoercionForm, ExprKind, FromItem, QueryBody, RangeKind, SetOpBody, SetOpKind};
use pgarbor_types::TypeId;

use crate::build;
use crate::context::PlannerState;
use crate::logical::{LogicalDistinct, LogicalNode, LogicalPlan, LogicalSetKind, LogicalSetOp};
use crate::paths::{Goal, Path, Rel};
use crate::plan::{OutCol, SetOpCmd, SortKeySpec};
use crate::sort_limit::has_groups;

#[path = "setop_paths.rs"]
mod setop_paths;

use setop_paths::{collated, distinguishable, matched_paths, union_all_paths};
pub(crate) use setop_paths::check_same_row_shape;

/// Logical plan of a set-operation body.
pub fn build_setop(st: &mut PlannerState, body: &SetOpBody) -> Result<LogicalPlan> {
    let left = input(st, &body.left)?;
    let right = input(st, &body.right)?;
    wrap_setop(body.op, body.all, &body.types, &body.collations, left, right)
}

/// The plan of one input, noting what it is made of ([`PlannerState::setop_inputs`]).
fn input(st: &mut PlannerState, q: &BoundQuery) -> Result<LogicalPlan> {
    let plan = build::build_query(st, q)?;
    if let QueryBody::Select(sel) = &q.body {
        // PG `is_safe_append_member`: do not flatten a wrapped SetOp whose outer target list applies
        // an implicit setop type coercion (such as `int[] -> bigint[]`), while allowing user FROM-subqueries
        // that compute expressions over a simple UNION ALL.
        let wraps_setop_with_coercion = sel.target_list.iter().any(|t| {
            matches!(&t.expr.kind, ExprKind::Cast(c) if c.form == CoercionForm::Implicit && !c.plan.is_noop())
        }) && sel.range_table.iter().any(|r| {
            matches!(&r.kind, RangeKind::Subquery { query } if matches!(query.body, QueryBody::SetOp(_)))
        });
        let bare = !wraps_setop_with_coercion && sel.where_.is_none() && matches!(sel.from.as_slice(), [FromItem::Range(_)]);
        st.setop_inputs.insert(plan.level, bare);
    }
    Ok(plan)
}

/// The paths of a `LogicalSetOp`.
pub(crate) fn setop_paths(st: &mut PlannerState, s: &LogicalSetOp, goal: Goal) -> Result<Rel> {
    match s.kind {
        LogicalSetKind::UnionAll => {
            let mut leaves = Vec::new();
            union_leaves(s, false, &mut leaves);
            union_all_paths(st, s, &leaves, &goal)
        }
        LogicalSetKind::Setop(cmd) => matched_paths(st, s, cmd, goal),
    }
}

// ---------------------------------------------------------------------------------------------
// Logical construction
// ---------------------------------------------------------------------------------------------

/// Wrap two already-built children into the logical plan of the set operation (module docs).
/// `types` are the common result types; names come from the left child.
fn wrap_setop(op: SetOpKind, all: bool, types: &[TypeId], collations: &[Oid], left: LogicalPlan, right: LogicalPlan) -> Result<LogicalPlan> {
    let width = types.len();
    if left.width() != width || right.width() != width || left.out.len() != width {
        return Err(PgError::internal(format!(
            "set operation children have {} and {} columns, expected {} (planner)",
            left.width(),
            right.width(),
            width
        )));
    }
    let out: Vec<OutCol> = left
        .out
        .iter()
        .zip(types.iter())
        .map(|(c, ty)| OutCol { name: c.name.clone(), ty: *ty })
        .collect();
    let vars = distinguishable(collated(left.vars.clone(), collations));
    let level = left.level;
    let collations = collations.to_vec();

    let node = match op {
        SetOpKind::Union => {
            let union_all = LogicalPlan {
                node: LogicalNode::SetOp(Box::new(LogicalSetOp { kind: LogicalSetKind::UnionAll, left, right, collations })),
                vars: vars.clone(),
                out: out.clone(),
                rels: Vec::new(),
                level,
            };
            if all {
                return Ok(union_all);
            }
            let key_slots: Vec<u32> = (0..width as u32).collect();
            LogicalNode::Distinct(Box::new(LogicalDistinct { input: union_all, key_slots, on: false }))
        }
        SetOpKind::Intersect => {
            let cmd = if all { SetOpCmd::IntersectAll } else { SetOpCmd::Intersect };
            LogicalNode::SetOp(Box::new(LogicalSetOp { kind: LogicalSetKind::Setop(cmd), left, right, collations }))
        }
        SetOpKind::Except => {
            let cmd = if all { SetOpCmd::ExceptAll } else { SetOpCmd::Except };
            LogicalNode::SetOp(Box::new(LogicalSetOp { kind: LogicalSetKind::Setop(cmd), left, right, collations }))
        }
    };
    Ok(LogicalPlan { node, vars, out, rels: Vec::new(), level })
}

// ---------------------------------------------------------------------------------------------
// Physical construction
// ---------------------------------------------------------------------------------------------

/// The inputs of a tree of `UNION`s that are done in one step (PG `plan_union_children`): `UNION ALL` below another one, and
/// any `UNION` below one that removes duplicates.
pub(crate) fn union_leaves<'p>(s: &'p LogicalSetOp, distinct: bool, out: &mut Vec<&'p LogicalPlan>) {
    let types = |lp: &LogicalPlan| lp.out.iter().map(|c| c.ty).collect::<Vec<_>>();
    for (side, other) in [(&s.left, &s.right), (&s.right, &s.left)] {
        let below: Option<&LogicalSetOp> = match &side.node {
            LogicalNode::SetOp(below) => Some(below.as_ref()),
            LogicalNode::Distinct(d) if distinct && !d.on => match &d.input.node {
                LogicalNode::SetOp(below) => Some(below.as_ref()),
                _ => None,
            },
            _ => None,
        };
        let parent_types = types(other);
        let same = |below: &&LogicalSetOp| {
            below.kind == LogicalSetKind::UnionAll
                && crate::optimizer::prepunion::same_union_signature(
                    true,
                    !distinct,
                    &types(&below.left),
                    &parent_types,
                    &below.collations,
                    &s.collations,
                )
                && crate::optimizer::prepunion::same_union_signature(
                    true,
                    !distinct,
                    &types(side),
                    &parent_types,
                    &below.collations,
                    &s.collations,
                )
        };
        match below.filter(same) {
            Some(below) => union_leaves(below, distinct, out),
            None => out.push(side),
        }
    }
}

/// An input of a set operation.
pub(crate) struct Child {
    pub rel: Rel,
    /// The order of all its columns, ascending.
    pub columns: Vec<SortKeySpec>,
    /// Those of them that are not the same in all rows.
    pub keys: Vec<SortKeySpec>,
    /// Different rows among its rows.
    pub groups: f64,
}

/// The paths of the inputs of a set operation (PG `build_setop_child_paths`): with `sorts` also in the order of all columns.
pub(crate) fn children(st: &mut PlannerState, inputs: &[&LogicalPlan], collations: &[Oid], sorts: bool) -> Result<Vec<Child>> {
    let mut out = Vec::with_capacity(inputs.len());
    for lp in inputs {
        out.push(crate::planner::at_level(st, lp.level, |st| child(st, lp, collations, sorts))?);
    }
    Ok(out)
}

fn has_outer_refs(lp: &LogicalPlan) -> bool {
    let mut found = false;
    let check = |e: &BoundExpr, out: &mut bool| {
        if !*out {
            *out = e.any(&mut |x| matches!(&x.kind, ExprKind::Column(c) if c.levels_up > 0));
        }
    };
    match &lp.node {
        LogicalNode::Scan(s) => {
            s.quals.iter().for_each(|q| check(q, &mut found));
            if let crate::logical::ScanSource::Subquery(child) = &s.source {
                found |= has_outer_refs(child);
            }
        }
        LogicalNode::Filter(f) => {
            f.quals.iter().for_each(|q| check(q, &mut found));
            found |= has_outer_refs(&f.input);
        }
        LogicalNode::Join(j) => {
            j.quals.iter().for_each(|q| check(q, &mut found));
            found |= has_outer_refs(&j.left) || has_outer_refs(&j.right);
        }
        LogicalNode::Project(p) => {
            p.exprs.iter().for_each(|e| check(e, &mut found));
            found |= has_outer_refs(&p.input);
        }
        LogicalNode::Sort(s) => {
            s.keys.iter().for_each(|k| check(&k.expr, &mut found));
            found |= has_outer_refs(&s.input);
        }
        LogicalNode::Limit(l) => {
            l.count.iter().chain(&l.offset).for_each(|e| check(e, &mut found));
            found |= has_outer_refs(&l.input);
        }
        LogicalNode::Distinct(d) => found |= has_outer_refs(&d.input),
        LogicalNode::Aggregate(a) => {
            a.group_exprs.iter().chain(&a.aggrefs).chain(&a.having).for_each(|e| check(e, &mut found));
            found |= has_outer_refs(&a.input);
        }
        LogicalNode::Window(w) => {
            w.partition_by.iter().chain(w.order_by.iter().map(|k| &k.expr)).chain(&w.funcs).for_each(|e| check(e, &mut found));
            found |= has_outer_refs(&w.input);
        }
        LogicalNode::SetOp(s) => found |= has_outer_refs(&s.left) || has_outer_refs(&s.right),
        LogicalNode::LockRows(l) => found |= has_outer_refs(&l.input),
        LogicalNode::BindCtes(b) => found |= has_outer_refs(&b.input),
    }
    found
}

fn child(st: &mut PlannerState, lp: &LogicalPlan, collations: &[Oid], sorts: bool) -> Result<Child> {
    let spec = |expr: BoundExpr| SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None };
    let columns: Vec<SortKeySpec> = collated(lp.vars.clone(), collations).into_iter().map(spec).collect();
    // Rows that come sorted by all columns need no sort of their own (PG `setop_pathkeys`).
    let goal = if sorts { Goal::default().ordered(columns.clone(), false) } else { Goal::default() };
    let rel = crate::upper::paths(st, lp, goal)?;
    let equal = Rc::clone(&rel.equal);
    let keys = equal.needed(&columns);
    let cheapest = Rc::clone(rel.cheapest()?);
    let mut all = rel.next();
    all.add(Path::clone(&cheapest));
    if sorts && !keys.is_empty() {
        for path in &rel.paths {
            if let Some(sorted) = crate::upper::in_order(st, lp, &rel, path, &keys, None)? {
                all.add(sorted);
            }
        }
    }
    // PG `build_setop_child_paths`: propagate the cheapest partial path when parallel-safe and non-lateral.
    if st.parallel_mode_ok && rel.consider_parallel && !has_outer_refs(lp)
        && let Some(partial) = rel.partial.first() {
            all.add_partial(Path::clone(partial));
        }
    let groups = match has_groups(lp) {
        true => cheapest.rows,
        false => crate::join_size::groups(st, lp, &lp.vars, cheapest.rows)?.0,
    };
    Ok(Child { rel: all, columns, keys, groups })
}

pub(super) fn is_distinct_arm(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Distinct(d) => !d.on,
        LogicalNode::Project(p) => is_distinct_arm(&p.input),
        LogicalNode::Filter(f) => is_distinct_arm(&f.input),
        LogicalNode::BindCtes(b) => is_distinct_arm(&b.input),
        _ => false,
    }
}

pub(super) fn is_window_arm(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Window(_) => true,
        LogicalNode::Project(p) => is_window_arm(&p.input),
        LogicalNode::Filter(f) => is_window_arm(&f.input),
        LogicalNode::BindCtes(b) => is_window_arm(&b.input),
        _ => false,
    }
}

/// Push a simple outer `Project` down through a `Subquery(UnionAll)` branch so nested
/// `SELECT expr(ss0.col) FROM (A UNION ALL B) ss0` flattens into single-level `UNION ALL`
/// branches whose expressions (e.g. `(ff + 2) + 1`, `(ff + 3) + 1`) match expression indexes
/// directly inside a 3-branch `Merge Append` (PG `equivclass.sql:304, 369`).
pub(super) fn flatten_projected_union<'p>(
    st: &PlannerState,
    lp: &'p LogicalPlan,
    out: &mut Vec<std::borrow::Cow<'p, LogicalPlan>>,
) {
    if let Some(pushed) = try_push_project_into_union_all(st, lp) {
        for branch in pushed {
            if let Some(nested) = try_push_project_into_union_all(st, &branch) {
                for leaf in nested {
                    flatten_projected_union_owned(st, leaf, out);
                }
            } else {
                out.push(std::borrow::Cow::Owned(branch));
            }
        }
        return;
    }
    out.push(std::borrow::Cow::Borrowed(lp));
}

fn flatten_projected_union_owned<'p>(
    st: &PlannerState,
    lp: LogicalPlan,
    out: &mut Vec<std::borrow::Cow<'p, LogicalPlan>>,
) {
    if let Some(pushed) = try_push_project_into_union_all(st, &lp) {
        for branch in pushed {
            flatten_projected_union_owned(st, branch, out);
        }
    } else {
        out.push(std::borrow::Cow::Owned(lp));
    }
}

fn is_pure_pushable_expr(e: &BoundExpr) -> bool {
    !e.contains_sublink()
        && !crate::cte::expr_volatile(e)
        && !e.contains_srf()
        && !e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(_)))
}

fn try_push_project_into_union_all(st: &PlannerState, lp: &LogicalPlan) -> Option<Vec<LogicalPlan>> {
    if st.setop_inputs.get(&lp.level) == Some(&false) {
        return None;
    }
    let LogicalNode::Project(outer) = &lp.node else { return None };
    if outer.has_srf || outer.n_visible != outer.exprs.len() || outer.exprs.len() != lp.out.len() {
        return None;
    }
    let LogicalNode::Scan(scan) = &outer.input.node else { return None };
    if !scan.quals.is_empty() || !scan.policies.is_empty() || scan.with_rowid || !scan.system.is_empty() {
        return None;
    }
    let crate::logical::ScanSource::Subquery(sub) = &scan.source else { return None };
    let LogicalNode::SetOp(inner) = &sub.node else { return None };
    if inner.kind != LogicalSetKind::UnionAll || sub.vars.is_empty() {
        return None;
    }
    // Outer projection must reference only columns of `scan.rt_index` at level 0 and stay pure.
    let valid_outer = outer.exprs.iter().zip(&lp.out).all(|(e, col)| {
        e.ty == col.ty
            && is_pure_pushable_expr(e)
            && !e.any(&mut |x| match &x.kind {
                ExprKind::Column(c) => {
                    c.levels_up != 0
                        || c.rt_index != scan.rt_index
                        || usize::try_from(c.attnum).ok().is_none_or(|n| n == 0 || n > sub.vars.len())
                }
                _ => false,
            })
    });
    if !valid_outer {
        return None;
    }
    let mut inner_leaves = Vec::new();
    union_leaves(inner, false, &mut inner_leaves);
    if inner_leaves.len() < 2 {
        return None;
    }
    let mut out = Vec::with_capacity(inner_leaves.len());
    for branch in inner_leaves {
        if st.setop_inputs.get(&branch.level) == Some(&false) {
            return None;
        }
        let LogicalNode::Project(bp) = &branch.node else { return None };
        if bp.has_srf || bp.n_visible != bp.exprs.len() || bp.exprs.len() != sub.vars.len() || branch.out.len() != sub.vars.len() {
            return None;
        }
        let pure_branch = bp.exprs.iter().zip(&sub.out).all(|(e, col)| e.ty == col.ty && is_pure_pushable_expr(e));
        if !pure_branch {
            return None;
        }
        let mut exprs = Vec::with_capacity(outer.exprs.len());
        for e in &outer.exprs {
            let mapped = e.clone().transform(&mut |x: BoundExpr| match &x.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == scan.rt_index => {
                    let idx = usize::try_from(c.attnum - 1).map_err(|_| PgError::internal("invalid union column index"))?;
                    let mut replacement = bp.exprs.get(idx).cloned().ok_or_else(|| PgError::internal("union column out of bounds"))?;
                    let coll = inner.collations.get(idx).copied().unwrap_or(0);
                    if coll != 0 {
                        replacement = replacement.collated(coll);
                    }
                    if x.collation != 0 {
                        replacement = replacement.collated(x.collation);
                    }
                    Ok(replacement)
                }
                _ => Ok(x),
            }).ok()?;
            exprs.push(mapped);
        }
        out.push(LogicalPlan {
            node: LogicalNode::Project(Box::new(crate::logical::LogicalProject {
                input: bp.input.clone(),
                exprs: exprs.clone(),
                n_visible: outer.n_visible,
                has_srf: false,
            })),
            vars: exprs,
            out: lp.out.clone(),
            rels: branch.rels.clone(),
            level: branch.level,
        });
    }
    Some(out)
}

#[cfg(test)]
#[path = "setop_tests.rs"]
mod tests;
