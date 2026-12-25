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
use pgarbor_sql::ir::{BoundExpr, BoundQuery, CastExpr, CoercionForm, ExprKind, FromItem, QueryBody, RangeKind, SetOpBody, SetOpKind};
use pgarbor_types::cast::{CastContext, CastPlan, CastStep};
use pgarbor_types::TypeId;

use crate::build;
use crate::context::PlannerState;
use crate::logical::{LogicalDistinct, LogicalNode, LogicalPlan, LogicalSetKind, LogicalSetOp};
use crate::append::{Input, Shape};
use crate::cost::CPU_OPERATOR_COST;
use crate::paths::{Goal, Path, Rel};
use crate::plan::{AppendNode, NodeKind, OutCol, PlanNode, ProjectNode, SetOpCmd, SetOpNode, SortKeySpec, SubqueryScan};
use crate::scan_cost::Cost;
use crate::sort_limit::{has_groups, sortable};
use crate::wanted::Equal;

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
        let below = match &side.node {
            LogicalNode::SetOp(below) => Some(below),
            LogicalNode::Distinct(d) if distinct && !d.on => match &d.input.node {
                LogicalNode::SetOp(below) => Some(below),
                _ => None,
            },
            _ => None,
        };
        let parent_types = types(other);
        let same = |below: &&Box<LogicalSetOp>| {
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
    if st.parallel_mode_ok && rel.consider_parallel && !has_outer_refs(lp) {
        if let Some(partial) = rel.partial.first() {
            all.add_partial(Path::clone(partial));
        }
    }
    let groups = match has_groups(lp) {
        true => cheapest.rows,
        false => crate::join_size::groups(st, lp, &lp.vars, cheapest.rows)?.0,
    };
    Ok(Child { rel: all, columns, keys, groups })
}

/// The columns of a node.
type Layout = Rc<(Vec<BoundExpr>, Vec<OutCol>)>;

fn is_distinct_arm(lp: &LogicalPlan) -> bool {
    match &lp.node {
        LogicalNode::Distinct(d) => !d.on,
        LogicalNode::Project(p) => is_distinct_arm(&p.input),
        LogicalNode::Filter(f) => is_distinct_arm(&f.input),
        LogicalNode::BindCtes(b) => is_distinct_arm(&b.input),
        _ => false,
    }
}

fn is_window_arm(lp: &LogicalPlan) -> bool {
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
fn flatten_projected_union<'p>(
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

/// `UNION ALL`, whose inputs PostgreSQL treats like the members of an inheritance tree (`flatten_simple_union_all`).
fn union_all_paths(st: &mut PlannerState, s: &LogicalSetOp, leaves: &[&LogicalPlan], goal: &Goal) -> Result<Rel> {
    let orig_first = *leaves.first().ok_or_else(|| PgError::internal("UNION ALL without children (planner)"))?;
    let orig_vars = distinguishable(collated(orig_first.vars.clone(), &s.collations));
    let mut flat: Vec<std::borrow::Cow<'_, LogicalPlan>> = Vec::with_capacity(leaves.len());
    for lp in leaves {
        flatten_projected_union(st, lp, &mut flat);
    }
    let flat_refs: Vec<&LogicalPlan> = flat.iter().map(|c| c.as_ref()).collect();
    let leaves = flat_refs.as_slice();
    let first = *leaves.first().ok_or_else(|| PgError::internal("UNION ALL without children (planner)"))?;
    let vars = distinguishable(collated(first.vars.clone(), &s.collations));
    let shape = Shape { vars, out: first.out.clone(), ..Shape::default() };
    // The keys that are columns of the result (matched against the pre-flattening first branch
    // so callers asking for the outer projection's sort key still drive Merge Append below).
    let slots: Vec<usize> = goal.order.iter().map_while(|k| orig_vars.iter().position(|v| k.orders(v))).collect();
    let flattened = orig_vars != shape.vars;
    let remapped_order: Vec<SortKeySpec> = slots
        .iter()
        .zip(&goal.order)
        .filter_map(|(slot, k)| shape.vars.get(*slot).map(|expr| SortKeySpec { expr: expr.clone(), ..k.clone() }))
        .collect();
    let append_goal = if flattened && !remapped_order.is_empty() {
        let mut g = goal.clone();
        g.order = remapped_order;
        g
    } else {
        goal.clone()
    };
    let mut read: Vec<&LogicalPlan> = leaves.iter().copied().filter(|lp| !crate::append::is_empty(lp)).collect();
    if read.is_empty() {
        read.push(first);
    }
    // PG `prepunion.c` (`build_setop_child_paths`): keep a `Subquery Scan on "*SELECT* N"` boundary above
    // non-flattened `UNION ALL` arms (such as `SELECT DISTINCT`); `explain_scan` / `trivial_subqueryscan`
    // elides it again whenever the outer query reads all columns unchanged.
    let single_rt_vars = shape.vars.iter().all(|v| matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.rt_index == 1));
    let wrap_distinct = single_rt_vars && read.len() >= 2 && read.iter().any(|lp| is_distinct_arm(lp));
    let wrap_window = read.len() >= 2 && read.iter().any(|lp| is_window_arm(lp));
    let mut inputs = Vec::with_capacity(read.len());
    for (idx, lp) in read.into_iter().enumerate() {
        let own = collated(lp.vars.clone(), &s.collations);
        let key = |(slot, k): (&usize, &SortKeySpec)| own.get(*slot).map(|expr| SortKeySpec { expr: expr.clone(), ..k.clone() });
        let keys: Vec<SortKeySpec> = slots.iter().zip(&goal.order).filter_map(key).collect();
        let below = Goal { order: keys.clone(), order_by: Vec::new(), every_order: false, ..goal.clone() };
        let mut rel = crate::upper::paths(st, lp, below)?;
        if st.setop_inputs.get(&lp.level) == Some(&false) {
            for path in &mut rel.paths {
                *path = Rc::new(Path { parts: Vec::new(), prune: None, ..Path::clone(path) });
            }
        }
        let wrap_window_arm = wrap_window && is_window_arm(lp);
        let wrap_arm = lp.width() > 0 && ((wrap_distinct && is_distinct_arm(lp)) || wrap_window_arm);
        if wrap_arm {
            let col_names: Vec<String> = lp.out.iter().map(|c| c.name.clone()).collect();
            let sub_level = st.enter_level(vec![(format!("*SELECT* {}", idx + 1), col_names)]);
            st.leave_level();
            let sub_vars: Vec<BoundExpr> = lp
                .out
                .iter()
                .enumerate()
                .map(|(i, c)| BoundExpr::column(0, 1, (i + 1) as i16, c.ty).collated(s.collations.get(i).copied().unwrap_or(0)))
                .collect();
            let wrapped = rel
                .paths
                .iter()
                .map(|path| {
                    let sub_vars = sub_vars.clone();
                    let out_cols = lp.out.clone();
                    let made = path.above(st, path.cost, move |st, child| {
                        let width = child.width();
                        let passed: Vec<BoundExpr> = child
                            .vars
                            .iter()
                            .enumerate()
                            .map(|(i, e)| BoundExpr::input_ref(i as u32, e.ty))
                            .collect();
                        let child_level = child.level;
                        let est = child.est;
                        let boundary = SubqueryScan { level: sub_level, rt_index: 1, width, merged: false, whole: false, copied: wrap_window_arm };
                        let mut projection = ProjectNode::new(child, passed);
                        projection.scan = Some(Box::new(boundary));
                        let mut node = st.new_node(NodeKind::Project(Box::new(projection)), out_cols.clone());
                        node.level = child_level;
                        node.vars = sub_vars.clone();
                        node.est = est;
                        Ok(node)
                    });
                    Rc::new(made)
                })
                .collect();
            rel.paths = wrapped;
        }
        inputs.push(Input { rel, keys });
    }
    let shape_vars = shape.vars.clone();
    let mut rel = crate::append::paths(st, &inputs, &append_goal, shape)?;
    if flattened {
        let remap = |order: &[SortKeySpec]| -> Vec<SortKeySpec> {
            order
                .iter()
                .map_while(|k| {
                    shape_vars
                        .iter()
                        .position(|v| k.orders(v))
                        .and_then(|i| orig_vars.get(i))
                        .map(|expr| SortKeySpec { expr: expr.clone(), ..k.clone() })
                })
                .collect()
        };
        for path in &mut rel.paths {
            if !path.order.is_empty() {
                *path = Rc::new(Path { order: remap(&path.order), ..Path::clone(path) });
            }
        }
        for path in &mut rel.partial {
            if !path.order.is_empty() {
                *path = Rc::new(Path { order: remap(&path.order), ..Path::clone(path) });
            }
        }
    }
    // PG `generate_union_paths` for UNION ALL: also offer Gather over the partial/parallel Append path.
    // Only safe when every child carries a driving scan, because `Gather`'s `serial` list indexes
    // `driving_scans()` and would otherwise execute scanless children (e.g. `Result`) in every worker.
    let all_have_driving = inputs.iter().all(|i| !i.rel.partial.is_empty());
    if st.parallel_mode_ok && rel.consider_parallel && all_have_driving {
        if let Some(papath) = rel.partial.first().cloned() {
            if let Some(mut gpath) = crate::append::gather_path(st, &papath) {
                // PG `generate_union_paths` passes the union rel's own row estimate to
                // `create_gather_path` rather than recomputing `partial_rows * divisor`, which
                // can exceed `Append(Gather, ...)` by rounding and lose the fuzzy tie-break.
                if let Some(best) = rel.paths.first() {
                    let old_rows = gpath.rows;
                    gpath.rows = best.rows;
                    gpath.cost.total += st.ctx.options.parallel.tuple_cost * (best.rows - old_rows);
                }
                rel.add(gpath);
            }
        }
    }
    Ok(rel)
}

/// The output columns of a set operation: those of its left input under the common collations.
fn collated(vars: Vec<BoundExpr>, collations: &[Oid]) -> Vec<BoundExpr> {
    let collations = collations.iter().copied().chain(std::iter::repeat(0));
    vars.into_iter().zip(collations).map(|(v, c)| v.collated(c)).collect()
}

/// The left input may give one value twice (`SELECT x, x ... UNION ALL SELECT 1, 2`), but in the result they are two
/// columns. The nodes above find a column by its expression, so a repeated one gets a relabeling that changes neither
/// its value nor how EXPLAIN shows it.
fn distinguishable(vars: Vec<BoundExpr>) -> Vec<BoundExpr> {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(vars.len());
    for mut var in vars {
        while out.contains(&var) {
            let (ty, collation) = (var.ty, var.collation);
            let plan = CastPlan { from: ty, to: ty, context: CastContext::Implicit, steps: vec![CastStep::Relabel] };
            var = BoundExpr::new(ExprKind::Cast(Box::new(CastExpr { arg: var, plan, form: CoercionForm::Implicit })), ty).collated(collation);
        }
        out.push(var);
    }
    out
}

/// INTERSECT / EXCEPT [ALL] (PG `generate_nonunion_paths`): a `SetOpNode` that hashes, or merges sorted inputs. The output
/// row has the layout of the left input.
fn matched_paths(st: &mut PlannerState, s: &LogicalSetOp, cmd: SetOpCmd, goal: Goal) -> Result<Rel> {
    let exprs = collated(s.left.vars.clone(), &s.collations);
    let sorts = sortable(st, &exprs)?;
    let mut hashes = true;
    for e in &exprs {
        hashes &= pgarbor_types::compare::is_hashable(st.ctx.env, e.ty)?;
    }
    // Sorting takes the columns of a record as they come; the hash table takes all types that can be compared.
    let hashes = hashes || !sorts;
    let sides = children(st, &[&s.left, &s.right], &s.collations, sorts)?;
    let [left_orig, right_orig] = sides.as_slice() else { return Err(PgError::internal("a set operation without two inputs")) };
    let except = matches!(cmd, SetOpCmd::Except | SetOpCmd::ExceptAll);
    // Delegate capability validation, INTERSECT smaller-input swap, and strategy selection to PG `prepunion`.
    let (l_cheapest, r_cheapest) = (left_orig.rel.cheapest()?, right_orig.rel.cheapest()?);
    let col_types: Vec<TypeId> = s.left.out.iter().map(|c| c.ty).collect();
    let col_collations: Vec<Oid> = s.collations.iter().copied().chain(std::iter::repeat(0)).take(col_types.len()).collect();
    let group_clauses: Vec<crate::optimizer::prepunion::SortGroupClause> = col_types
        .iter()
        .map(|_| crate::optimizer::prepunion::SortGroupClause {
            tle_sort_group_ref: 0,
            eqop: 0,
            sortop: u32::from(sorts),
            nulls_first: false,
            hashable: hashes,
        })
        .collect();
    let mk_subquery = |rtindex: u32, side: &Child, cheapest: &Path| {
        let tlist: Vec<crate::optimizer::prepunion::SetOpTargetEntry> = s
            .left
            .out
            .iter()
            .zip(&col_collations)
            .enumerate()
            .map(|(i, (col, &coll))| crate::optimizer::prepunion::SetOpTargetEntry {
                expr: BoundExpr::column(0, rtindex, (i + 1) as i16, col.ty).collated(coll),
                resno: (i + 1) as i16,
                resname: col.name.clone(),
                ressortgroupref: 0,
                resjunk: false,
            })
            .collect();
        let path = crate::optimizer::prepunion::SetOpPath {
            kind: crate::optimizer::prepunion::SetOpPathKind::LeafPlaceholder { rtindex },
            cost: cheapest.cost,
            rows: cheapest.rows,
            width: cheapest.width,
            disabled_nodes: cheapest.disabled,
            pathkeys: Vec::new(),
            parallel_safe: cheapest.safe,
            parallel_workers: 0,
        };
        crate::optimizer::prepunion::SetOpSubquery {
            rtindex,
            processed_tlist: tlist.clone(),
            parse_target_list: tlist,
            has_grouping_or_distinct: false,
            consider_parallel: false,
            has_lateral_refs: false,
            limit_tuples: -1.0,
            setop_pathkeys: (1..=col_types.len() as u32).collect(),
            paths: vec![path.clone()],
            partial_paths: Vec::new(),
            cheapest_total_path: Some(path),
            estimated_groups: Some(side.groups),
        }
    };
    let subqueries = vec![
        None,
        Some(mk_subquery(1, left_orig, l_cheapest)),
        Some(mk_subquery(2, right_orig, r_cheapest)),
    ];
    let op = crate::optimizer::prepunion::SetOperationStmt {
        op: if except {
            crate::optimizer::prepunion::SetOpKind::Except
        } else {
            crate::optimizer::prepunion::SetOpKind::Intersect
        },
        all: matches!(cmd, SetOpCmd::IntersectAll | SetOpCmd::ExceptAll),
        larg: crate::optimizer::prepunion::SetOpTree::Leaf(1),
        rarg: crate::optimizer::prepunion::SetOpTree::Leaf(2),
        col_types,
        col_collations,
        group_clauses,
    };
    let mut prep_root = crate::optimizer::prepunion::SetOpRoot {
        st,
        topop: &op,
        has_recursion: false,
        wt_param_id: -1,
        tuple_fraction: goal.fraction,
        has_outer_plan_params: false,
        query_pathkeys: Vec::new(),
        non_recursive_path: None,
        processed_tlist: Vec::new(),
        subqueries,
        plan_leaf: None,
        coerce_expr: None,
        estimate_groups: None,
    };
    let prep_rel = crate::optimizer::prepunion::plan_set_operations(&mut prep_root)?;
    let mut probe = match prep_rel.cheapest_total_path.as_ref().map(|p| &p.kind) {
        Some(crate::optimizer::prepunion::SetOpPathKind::SetOp { lpath, .. }) => Some(lpath.as_ref()),
        _ => None,
    };
    let swapped = loop {
        match probe.map(|p| &p.kind) {
            Some(crate::optimizer::prepunion::SetOpPathKind::SubqueryScan { rtindex, .. }) => break *rtindex == 2,
            Some(crate::optimizer::prepunion::SetOpPathKind::Sort { subpath, .. })
            | Some(crate::optimizer::prepunion::SetOpPathKind::IncrementalSort { subpath, .. })
            | Some(crate::optimizer::prepunion::SetOpPathKind::Projection { subpath, .. }) => probe = Some(subpath.as_ref()),
            _ => break false,
        }
    };
    let (left, right) = if swapped { (right_orig, left_orig) } else { (left_orig, right_orig) };
    let (l, r) = (left.rel.cheapest()?, right.rel.cheapest()?);
    let groups = left.groups;
    let rows = match cmd {
        SetOpCmd::Except | SetOpCmd::Intersect => groups,
        SetOpCmd::ExceptAll => l.rows,
        SetOpCmd::IntersectAll => l.rows.min(r.rows),
    };
    let columns = exprs.len() as f64;
    let layout: Layout = Rc::new((distinguishable(exprs.clone()), s.left.out.clone()));
    let mut out = Rel::new(goal.first_rows(), Rc::default());
    let make = |st: &PlannerState, l: &Rc<Path>, r: &Rc<Path>, sorted: bool, cost: Cost| {
        let (l, r, layout, collations) = (Rc::clone(l), Rc::clone(r), Rc::clone(&layout), s.collations.clone());
        let (disabled, width) = (l.disabled + r.disabled, l.width);
        let path = Path::new(st, cost, rows, width, move |st| {
            // In the order of the query: the names of tables and sub-plans count from there.
            let (left, right) = if swapped {
                let right = r.build(st)?;
                (l.build(st)?, right)
            } else {
                (l.build(st)?, r.build(st)?)
            };
            check_same_row_shape(&left, &right)?;
            let kind = SetOpNode { cmd, sorted, left, right, collations: collations.clone() };
            let mut node = st.new_node(NodeKind::SetOp(Box::new(kind)), layout.1.clone());
            node.vars.clone_from(&layout.0);
            Ok(node)
        });
        Path { disabled, ..path }
    };
    let compared = |l: &Path, r: &Path| CPU_OPERATOR_COST * (l.rows + r.rows) * columns;
    if hashes {
        let startup = l.cost.total + r.cost.total + compared(l, r);
        let mut path = make(st, l, r, false, Cost { startup, total: startup + CPU_OPERATOR_COST * rows });
        let entry = (l.width / 8.0).ceil() * 8.0 + 16.0;
        path.disabled += u32::from(!st.ctx.options.enable_hashagg) + u32::from(entry * groups > st.ctx.options.hash_mem);
        out.add(path);
    }
    if sorts {
        // PostgreSQL takes no order for the right one if a column is the same in all rows.
        let sorted = |st: &PlannerState, side: &Child, cheapest: &Path| match side.rel.sorted(&side.keys, false) {
            Some(path) if side.keys.len() == side.columns.len() => Rc::clone(path),
            _ => Rc::new(crate::paths::sort(st, cheapest, side.columns.clone(), 0, 1.0, None)),
        };
        let (l, r) = (sorted(st, left, l), sorted(st, right, r));
        let total = l.cost.total + r.cost.total + compared(&l, &r) + CPU_OPERATOR_COST * rows;
        let path = make(st, &l, &r, true, Cost { startup: l.cost.startup + r.cost.startup, total });
        let spec = |expr: BoundExpr| SortKeySpec { expr, descending: false, nulls_first: false, collation: 0, using_op: None };
        let order = Equal::default().needed(&distinguishable(exprs).into_iter().map(spec).collect::<Vec<_>>());
        out.add(Path { order, ..path });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------------------------

/// Both inputs of a set operation must produce the same number of columns and the same types (the
/// binder inserted the casts; a mismatch here is a planner bug, reported as XX000).
pub(crate) fn check_same_row_shape(a: &PlanNode, b: &PlanNode) -> Result<()> {
    if a.width() != b.width() {
        return Err(PgError::internal(format!(
            "set operation inputs have {} and {} columns (planner)",
            a.width(),
            b.width()
        )));
    }
    if a.out_types() != b.out_types() {
        return Err(PgError::internal("set operation inputs have different column types (planner)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use pgarbor_catalog::testing;
    use pgarbor_types::Datum;

    use crate::context::{PlanContext, PlanOptions};
    use crate::logical::{LogicalScan, ScanSource};
    use crate::plan::ResultNode;

    fn konst(ty: TypeId) -> BoundExpr {
        BoundExpr { kind: ExprKind::Const(Datum::Null), ty, collation: 0 }
    }

    fn leaf_plan(names: &[&str], types: &[TypeId]) -> LogicalPlan {
        LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 0,
                source: ScanSource::OneRow,
                quals: Vec::new(),
                with_rowid: false, system: Vec::new(), policies: Vec::new(), reads: None,
            })),
            vars: types.iter().map(|t| konst(*t)).collect(),
            out: names
                .iter()
                .zip(types.iter())
                .map(|(n, t)| OutCol { name: n.to_string(), ty: *t })
                .collect(),
            rels: Vec::new(),
            level: 0,
        }
    }

    fn phys_leaf(names: &[&str], types: &[TypeId], rows: f64) -> PlanNode {
        let out: Vec<OutCol> = names
            .iter()
            .zip(types.iter())
            .map(|(n, t)| OutCol { name: n.to_string(), ty: *t })
            .collect();
        let mut n = PlanNode::new(NodeKind::Result(ResultNode { exprs: Vec::new(), one_time_filter: None, unscanned: Vec::new() }), out);
        n.vars = types.iter().map(|t| konst(*t)).collect();
        n.est = crate::plan::Estimate { startup_cost: 0.0, total_cost: rows, rows, width: 8 };
        n
    }

    fn setop_kind(p: &LogicalPlan) -> Option<LogicalSetKind> {
        match &p.node {
            LogicalNode::SetOp(s) => Some(s.kind),
            _ => None,
        }
    }

    #[test]
    fn union_all_wraps_setop_with_left_names() -> Result<()> {
        let l = leaf_plan(&["a", "b"], &[TypeId::INT4, TypeId::TEXT]);
        let r = leaf_plan(&["x", "y"], &[TypeId::INT4, TypeId::TEXT]);
        let p = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4, TypeId::TEXT], &[0; 2], l, r)?;
        assert_eq!(setop_kind(&p), Some(LogicalSetKind::UnionAll));
        let names: Vec<&str> = p.out.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["a", "b"]);
        assert_eq!(p.out[1].ty, TypeId::TEXT);
        assert!(p.rels.is_empty());
        Ok(())
    }

    #[test]
    fn union_distinct_wraps_distinct_over_union_all() -> Result<()> {
        let l = leaf_plan(&["a", "b"], &[TypeId::INT4, TypeId::TEXT]);
        let r = leaf_plan(&["x", "y"], &[TypeId::INT4, TypeId::TEXT]);
        let p = wrap_setop(SetOpKind::Union, false, &[TypeId::INT4, TypeId::TEXT], &[0; 2], l, r)?;
        match &p.node {
            LogicalNode::Distinct(d) => {
                assert_eq!(d.key_slots, vec![0u32, 1u32]);
                assert!(!d.on);
                assert_eq!(setop_kind(&d.input), Some(LogicalSetKind::UnionAll));
            }
            _ => panic!("UNION must be a Distinct over a UnionAll"),
        }
        Ok(())
    }

    #[test]
    fn intersect_and_except_map_to_setop_cmds() -> Result<()> {
        let types = [TypeId::INT4];
        let cases = [
            (SetOpKind::Intersect, false, SetOpCmd::Intersect),
            (SetOpKind::Intersect, true, SetOpCmd::IntersectAll),
            (SetOpKind::Except, false, SetOpCmd::Except),
            (SetOpKind::Except, true, SetOpCmd::ExceptAll),
        ];
        for (op, all, cmd) in cases {
            let l = leaf_plan(&["a"], &types);
            let r = leaf_plan(&["a"], &types);
            let p = wrap_setop(op, all, &types, &[], l, r)?;
            assert_eq!(setop_kind(&p), Some(LogicalSetKind::Setop(cmd)));
        }
        Ok(())
    }

    /// `SELECT 7, 7 UNION ALL SELECT ...`: the second column is not the first.
    #[test]
    fn equal_columns_of_the_left_input_stay_two_columns() -> Result<()> {
        let ty = TypeId::INT4;
        let left = || {
            let mut plan = leaf_plan(&["a", "b", "c"], &[ty, ty, ty]);
            plan.vars = vec![konst(ty), konst(ty), konst(ty)];
            plan
        };
        for all in [true, false] {
            for op in [SetOpKind::Union, SetOpKind::Intersect, SetOpKind::Except] {
                let vars = wrap_setop(op, all, &[ty, ty, ty], &[], left(), left())?.vars;
                assert!(vars[0] == konst(ty) && vars[1] != vars[0] && vars[2] != vars[0] && vars[2] != vars[1]);
            }
        }
        Ok(())
    }

    #[test]
    fn mismatched_child_width_is_internal_error() {
        let l = leaf_plan(&["a", "b"], &[TypeId::INT4, TypeId::INT4]);
        let r = leaf_plan(&["a"], &[TypeId::INT4]);
        let res = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4, TypeId::INT4], &[0; 2], l, r);
        assert!(res.is_err());
    }

    #[test]
    fn nested_unions_are_one_step() -> Result<()> {
        let leaf = |name: &str| leaf_plan(&[name], &[TypeId::INT4]);
        let count = |lp: &LogicalPlan, distinct: bool| {
            let mut leaves = Vec::new();
            match &lp.node {
                LogicalNode::SetOp(s) => union_leaves(s, distinct, &mut leaves),
                LogicalNode::Distinct(d) => match &d.input.node {
                    LogicalNode::SetOp(s) => union_leaves(s, distinct, &mut leaves),
                    _ => {}
                },
                _ => {}
            }
            leaves.len()
        };
        let union = |all, l, r| wrap_setop(SetOpKind::Union, all, &[TypeId::INT4], &[0; 1], l, r);
        assert_eq!(count(&union(true, union(true, leaf("a"), leaf("b"))?, leaf("c"))?, false), 3);
        // Duplicates are removed at the end, so an inner UNION need not do it.
        assert_eq!(count(&union(false, union(false, leaf("a"), leaf("b"))?, leaf("c"))?, true), 3);
        assert_eq!(count(&union(false, union(true, leaf("a"), leaf("b"))?, leaf("c"))?, true), 3);
        // Below UNION ALL the inner UNION counts.
        assert_eq!(count(&union(true, union(false, leaf("a"), leaf("b"))?, leaf("c"))?, false), 2);
        Ok(())
    }

    fn path(cost: Cost, rows: f64, width: f64) -> Rc<Path> {
        let make = Rc::new(|_: &mut PlannerState<'_>| Err(PgError::internal("not to be built")));
        Rc::new(Path { disabled: 0, cost, rows, width, order: Vec::new(), level: 0, parts: Vec::new(), prune: None, safe: false, workers: 0, make })
    }

    /// PostgreSQL 18.6: `SELECT unique1 FROM tenk1 UNION ALL SELECT fivethous FROM tenk1` costs 0.29..815.29, and merging the
    /// same rows, the second ones sorted, 1109.68..1604.68.
    #[test]
    fn append_and_merge_append_cost_what_postgresql_says() {
        let near = |a: f64, b: f64| (a - b).abs() < 0.006;
        let by_index = path(Cost { startup: 0.285, total: 270.285 }, 10000.0, 4.0);
        let (cost, rows) = crate::append::append_cost(&[Rc::clone(&by_index), path(Cost { startup: 0.0, total: 445.0 }, 10000.0, 4.0)], false);
        assert!(near(cost.startup, 0.29) && near(cost.total, 815.29) && rows == 20000.0, "{cost:?}");
        let sorted = path(Cost { startup: 1109.386, total: 1134.386 }, 10000.0, 4.0);
        let (cost, rows) = crate::append::append_cost(&[by_index, sorted], true);
        assert!(near(cost.startup, 1109.68) && near(cost.total, 1604.68) && rows == 20000.0, "{cost:?}");
    }
    #[test]
    fn differing_column_types_are_internal_error() {
        let a = phys_leaf(&["a"], &[TypeId::INT4], 1.0);
        let b = phys_leaf(&["a"], &[TypeId::TEXT], 1.0);
        assert!(check_same_row_shape(&a, &b).is_err());
        assert!(check_same_row_shape(&a, &a).is_ok());
    }

    #[test]
    fn plan_union_all_of_three_selects_is_one_append() -> Result<()> {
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
        let a = leaf_plan(&["a"], &[TypeId::INT4]);
        let b = leaf_plan(&["b"], &[TypeId::INT4]);
        let c = leaf_plan(&["c"], &[TypeId::INT4]);
        let inner = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4], &[0; 1], a, b)?;
        let outer = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4], &[0; 1], inner, c)?;
        let node = crate::planner::plan_logical(&mut st, &outer)?;
        match &node.kind {
            NodeKind::Append(app) => assert_eq!(app.children.len(), 3),
            _ => panic!("UNION ALL must plan to Append"),
        }
        assert_eq!(node.out[0].name, "a");
        Ok(())
    }

    #[test]
    fn has_outer_refs_detects_correlated_setop_child() {
        let mut lp = leaf_plan(&["a"], &[TypeId::INT4]);
        assert!(!has_outer_refs(&lp));
        if let LogicalNode::Scan(ref mut scan) = lp.node {
            scan.quals.push(BoundExpr::column(1, 1, 1, TypeId::INT4));
        }
        assert!(has_outer_refs(&lp));
    }

    #[test]
    fn union_all_wraps_distinct_arms_with_select_subquery_scan() -> Result<()> {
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
        let mk_distinct = |rt: u32| {
            let mut lp = leaf_plan(&["q1", "q2"], &[TypeId::INT8, TypeId::INT8]);
            lp.vars = vec![
                BoundExpr::column(0, rt, 1, TypeId::INT8),
                BoundExpr::column(0, rt, 2, TypeId::INT8),
            ];
            let vars = lp.vars.clone();
            let out = lp.out.clone();
            LogicalPlan {
                node: LogicalNode::Distinct(Box::new(LogicalDistinct { input: lp, key_slots: vec![0, 1], on: false })),
                vars,
                out,
                rels: Vec::new(),
                level: 0,
            }
        };
        let left = mk_distinct(1);
        let right = mk_distinct(1);
        assert!(is_distinct_arm(&left));
        let union = wrap_setop(SetOpKind::Union, true, &[TypeId::INT8, TypeId::INT8], &[0, 0], left, right)?;
        let node = crate::planner::plan_logical(&mut st, &union)?;
        let NodeKind::Append(app) = &node.kind else { panic!("expected Append") };
        assert_eq!(app.children.len(), 2);
        for (idx, child) in app.children.iter().enumerate() {
            let NodeKind::Project(p) = &child.kind else { panic!("expected SubqueryScan Project wrapper") };
            let scan = p.scan.as_ref().expect("missing SubqueryScan metadata");
            assert!(!scan.merged);
            assert_eq!(scan.width, 2);
            let alias = &st.range_names[scan.level as usize][(scan.rt_index - 1) as usize].0;
            assert_eq!(alias, &format!("*SELECT* {}", idx + 1));
        }
        Ok(())
    }

    #[test]
    fn union_all_gather_path_replaces_append_of_gathers_on_row_tie() -> Result<()> {
        let (_kv, env) = testing::bootstrapped()?;
        let mut options = PlanOptions::default();
        options.parallel.append = true;
        options.parallel.workers_per_gather = 2;
        options.parallel.leader_participation = true;
        options.parallel.setup_cost = 0.0;
        options.parallel.tuple_cost = 0.0;
        let ctx = PlanContext {
            env: &env,
            param_types: Vec::new(),
            param_values: None,
            options,
            rows_written: None,
            notices: Default::default(),
            functions: Default::default(),
        };
        let mut st = PlannerState::new(&ctx);
        st.parallel_mode_ok = true;

        let mk_partial = |st: &PlannerState| {
            let mut p = Path::new(st, Cost { startup: 0.0, total: 70.68 }, 11.0, 4.0, |_st| Ok(phys_leaf(&["a"], &[TypeId::INT4], 11.0)));
            p.safe = true;
            p.workers = 2;
            Rc::new(p)
        };
        let pa1 = mk_partial(&st);
        let pa2 = mk_partial(&st);
        let g1 = crate::append::gather_path(&st, &pa1).ok_or_else(|| PgError::internal("expected g1"))?;
        let g2 = crate::append::gather_path(&st, &pa2).ok_or_else(|| PgError::internal("expected g2"))?;

        let mut r1 = Rel::new(false, Rc::new(Equal::default()));
        r1.consider_parallel = true;
        r1.add(Path { rows: 26.0, ..g1 });
        r1.add_partial(Path::clone(&pa1));
        let mut r2 = Rel::new(false, Rc::new(Equal::default()));
        r2.consider_parallel = true;
        r2.add(Path { rows: 26.0, ..g2 });
        r2.add_partial(Path::clone(&pa2));

        let shape = crate::append::Shape {
            vars: vec![konst(TypeId::INT4)],
            out: vec![OutCol { name: "a".into(), ty: TypeId::INT4 }],
            ..crate::append::Shape::default()
        };
        let mut rel = crate::append::paths(&st, &[Input { rel: r1, keys: Vec::new() }, Input { rel: r2, keys: Vec::new() }], &Goal::default(), shape)?;
        let papath = rel.partial.first().cloned().ok_or_else(|| PgError::internal("expected partial append"))?;
        let mut gpath = crate::append::gather_path(&st, &papath).ok_or_else(|| PgError::internal("expected gather path"))?;
        if let Some(best) = rel.paths.first() {
            let old_rows = gpath.rows;
            gpath.rows = best.rows;
            gpath.cost.total += st.ctx.options.parallel.tuple_cost * (best.rows - old_rows);
        }
        rel.add(gpath);
        let best = rel.cheapest()?;
        let built = best.build(&mut st)?;
        assert_eq!(best.rows, 52.0);
        assert!(built.props.iter().any(|p| p.key == crate::parallel::DEFERRED_GATHER_PROP));
        Ok(())
    }

    #[test]
    fn setop_input_flattens_expr_over_union_all_but_keeps_implicit_coercion_wrapper() -> Result<()> {
        use pgarbor_sql::ir::{AccessNeeded, BoundSelect, RangeColumn, RangeEntry, TargetEntry};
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
        let mk_wrapped = |target: BoundExpr, written_alias: bool, alias: &str| {
            let sub_q = BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::SetOp(SetOpBody {
                    op: SetOpKind::Union,
                    all: true,
                    left: Box::new(BoundQuery {
                        ctes: Vec::new(),
                        body: QueryBody::Select(Box::new(BoundSelect {
                            target_list: vec![TargetEntry {
                                expr: BoundExpr::constant(Datum::Int4(1), TypeId::INT4),
                                name: "x".into(),
                                junk: false,
                                origin: None,
                            }],
                            ..BoundSelect::empty()
                        })),
                        output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
                        order_by: Vec::new(),
                        limit: None,
                        offset: None,
                        limit_with_ties: false,
                        limit_all: false,
                        locking: Vec::new(),
                    }),
                    right: Box::new(BoundQuery {
                        ctes: Vec::new(),
                        body: QueryBody::Select(Box::new(BoundSelect {
                            target_list: vec![TargetEntry {
                                expr: BoundExpr::constant(Datum::Int4(2), TypeId::INT4),
                                name: "x".into(),
                                junk: false,
                                origin: None,
                            }],
                            ..BoundSelect::empty()
                        })),
                        output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
                        order_by: Vec::new(),
                        limit: None,
                        offset: None,
                        limit_with_ties: false,
                        limit_all: false,
                        locking: Vec::new(),
                    }),
                    types: vec![TypeId::INT4],
                    collations: vec![0],
                }),
                output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: TypeId::INT4, origin: None }],
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_with_ties: false,
                limit_all: false,
                locking: Vec::new(),
            };
            let mut sel = BoundSelect::empty();
            sel.range_table.push(RangeEntry {
                alias: alias.into(),
                written_alias,
                visible: true,
                kind: RangeKind::Subquery { query: Box::new(sub_q) },
                columns: vec![RangeColumn { name: "x".into(), ty: TypeId::INT4, dropped: false, mark: Default::default() }],
                lateral: false,
                access: AccessNeeded::default(),
            });
            sel.from.push(FromItem::Range(1));
            let out_ty = target.ty;
            sel.target_list.push(TargetEntry { expr: target, name: "x".into(), junk: false, origin: None });
            BoundQuery {
                ctes: Vec::new(),
                body: QueryBody::Select(Box::new(sel)),
                output: vec![pgarbor_sql::ir::OutputColumn { name: "x".into(), ty: out_ty, origin: None }],
                order_by: Vec::new(),
                limit: None,
                offset: None,
                limit_with_ties: false,
                limit_all: false,
                locking: Vec::new(),
            }
        };

        let mut st = PlannerState::new(&ctx);
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let explicit_cast = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: col.clone(),
                plan: pgarbor_types::cast::plan_cast(&env, TypeId::INT4, TypeId::INT8, CastContext::Explicit)?,
                form: CoercionForm::Explicit,
            })),
            TypeId::INT8,
        );
        let implicit_cast = BoundExpr::new(
            ExprKind::Cast(Box::new(CastExpr {
                arg: col,
                plan: pgarbor_types::cast::plan_cast(&env, TypeId::INT4, TypeId::INT8, CastContext::Implicit)?,
                form: CoercionForm::Implicit,
            })),
            TypeId::INT8,
        );
        let p_flat = input(&mut st, &mk_wrapped(explicit_cast, true, "ss0"))?;
        let p_keep = input(&mut st, &mk_wrapped(implicit_cast, false, "unnamed_subquery"))?;
        assert_eq!(st.setop_inputs.get(&p_flat.level), Some(&true));
        assert_eq!(st.setop_inputs.get(&p_keep.level), Some(&false));
        Ok(())
    }

    #[test]
    fn flatten_projected_union_all_pushes_outer_expr_into_inner_branches() -> Result<()> {
        use crate::logical::{LogicalProject, LogicalScan, ScanSource};
        use pgarbor_sql::ir::{OpExpr, OpRef};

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
        let op_ref = crate::index::op_ref(&env, 684, 0).ok_or_else(|| PgError::internal("missing int8pl"))?;
        let add = |l: BoundExpr, r: i64| {
            let op: OpRef = op_ref.clone();
            BoundExpr::new(
                ExprKind::Op(Box::new(OpExpr { op, args: vec![l, BoundExpr::constant(Datum::Int8(r), TypeId::INT8)] })),
                TypeId::INT8,
            )
        };
        let scan_branch = |level: u32, delta: i64| {
            let scan = LogicalPlan {
                node: LogicalNode::Scan(Box::new(LogicalScan {
                    rt_index: 1,
                    source: ScanSource::OneRow,
                    quals: Vec::new(),
                    policies: Vec::new(),
                    with_rowid: false,
                    system: Vec::new(),
                    reads: None,
                })),
                vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT8)],
                out: vec![OutCol { name: "ff".into(), ty: TypeId::INT8 }],
                rels: vec![1],
                level,
            };
            let expr = add(BoundExpr::column(0, 1, 1, TypeId::INT8), delta);
            LogicalPlan {
                node: LogicalNode::Project(Box::new(LogicalProject { input: scan, exprs: vec![expr.clone()], n_visible: 1, has_srf: false })),
                vars: vec![expr],
                out: vec![OutCol { name: "ff".into(), ty: TypeId::INT8 }],
                rels: vec![1],
                level,
            }
        };
        let inner = wrap_setop(SetOpKind::Union, true, &[TypeId::INT8], &[0], scan_branch(1, 2), scan_branch(2, 3))?;
        let sub_scan = LogicalPlan {
            node: LogicalNode::Scan(Box::new(LogicalScan {
                rt_index: 1,
                source: ScanSource::Subquery(inner),
                quals: Vec::new(),
                policies: Vec::new(),
                with_rowid: false,
                system: Vec::new(),
                reads: None,
            })),
            vars: vec![BoundExpr::column(0, 1, 1, TypeId::INT8)],
            out: vec![OutCol { name: "ff".into(), ty: TypeId::INT8 }],
            rels: vec![1],
            level: 3,
        };
        let outer_expr = add(BoundExpr::column(0, 1, 1, TypeId::INT8), 1);
        let projected = LogicalPlan {
            node: LogicalNode::Project(Box::new(LogicalProject { input: sub_scan, exprs: vec![outer_expr.clone()], n_visible: 1, has_srf: false })),
            vars: vec![outer_expr],
            out: vec![OutCol { name: "x".into(), ty: TypeId::INT8 }],
            rels: vec![1],
            level: 3,
        };
        st.setop_inputs.insert(3, true);
        let mut flat = Vec::new();
        flatten_projected_union(&st, &projected, &mut flat);
        assert_eq!(flat.len(), 2);
        let expected_0 = add(add(BoundExpr::column(0, 1, 1, TypeId::INT8), 2), 1);
        let expected_1 = add(add(BoundExpr::column(0, 1, 1, TypeId::INT8), 3), 1);
        assert_eq!(flat[0].vars, vec![expected_0]);
        assert_eq!(flat[1].vars, vec![expected_1]);
        assert_eq!(flat[0].level, 1);
        assert_eq!(flat[1].level, 2);

        // When marked non-flattenable (e.g. implicit coercion wrapper), keep unflattened.
        st.setop_inputs.insert(3, false);
        let mut kept = Vec::new();
        flatten_projected_union(&st, &projected, &mut kept);
        assert_eq!(kept.len(), 1);
        Ok(())
    }

    #[test]
    fn union_all_wraps_window_arms_with_select_subquery_scan() -> Result<()> {
        use crate::logical::LogicalWindow;
        use pgarbor_sql::ir::{FrameBound, FrameExclusion, FrameUnits};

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
        let mk_window = || {
            let input = leaf_plan(&["a"], &[TypeId::INT4]);
            let vars = vec![BoundExpr::constant(Datum::Int4(1), TypeId::INT4)];
            let out = vec![OutCol { name: "min".into(), ty: TypeId::INT4 }];
            LogicalPlan {
                node: LogicalNode::Window(Box::new(LogicalWindow {
                    input,
                    name: "w1".into(),
                    partition_by: Vec::new(),
                    order_by: Vec::new(),
                    units: FrameUnits::Range,
                    start: FrameBound::UnboundedPreceding,
                    end: FrameBound::CurrentRow,
                    exclusion: FrameExclusion::NoOthers,
                    frame_is_default: true,
                    between: false,
                    funcs: Vec::new(),
                    run_condition: Vec::new(),
                    top: true,
                })),
                vars,
                out,
                rels: Vec::new(),
                level: 0,
            }
        };
        let left = mk_window();
        let right = mk_window();
        assert!(is_window_arm(&left));
        let union = wrap_setop(SetOpKind::Union, true, &[TypeId::INT4], &[0], left, right)?;
        let node = crate::planner::plan_logical(&mut st, &union)?;
        let NodeKind::Append(app) = &node.kind else { panic!("expected Append") };
        assert_eq!(app.children.len(), 2);
        for (idx, child) in app.children.iter().enumerate() {
            let NodeKind::Project(p) = &child.kind else { panic!("expected SubqueryScan Project wrapper") };
            let scan = p.scan.as_ref().expect("missing SubqueryScan metadata");
            assert!(!scan.merged);
            assert!(scan.copied);
            let alias = &st.range_names[scan.level as usize][(scan.rt_index - 1) as usize].0;
            assert_eq!(alias, &format!("*SELECT* {}", idx + 1));
        }
        Ok(())
    }
}
