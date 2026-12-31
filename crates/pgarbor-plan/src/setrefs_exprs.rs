use super::*;
use crate::plan::{AggSplit, ConflictPlanAction, KeyEq};

/// Visit every expression field of `kind` (exhaustive over `NodeKind`), tagged with the row it is
/// evaluated over. Children nodes are not entered.
pub(crate) fn for_each_expr_mut(kind: &mut NodeKind, f: &mut ExprFn<'_>) -> Result<()> {
    match kind {
        NodeKind::Gather(n) => {
            for k in n.merge.iter_mut() {
                f(&mut k.expr, Scope::Own)?;
            }
        }
        NodeKind::Result(n) => {
            each_vec(&mut n.exprs, Scope::NoRow, f)?;
            each_opt(&mut n.one_time_filter, Scope::NoRow, f)?;
        }
        NodeKind::SeqScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e, Scope::NoRow)?;
            }
            if let Some(tid) = &mut n.tid {
                for v in tid.values_mut() {
                    f(v, Scope::NoRow)?;
                }
                each_vec(&mut tid.conds, Scope::Own, f)?;
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::IndexScan(n) => {
            for k in n.bounds.eq.iter_mut() {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => f(e, Scope::NoRow)?,
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = n.bounds.lower.as_mut() {
                f(&mut r.value, Scope::NoRow)?;
            }
            if let Some(r) = n.bounds.upper.as_mut() {
                f(&mut r.value, Scope::NoRow)?;
            }
            if let Some(m) = &mut n.method {
                for value in m.values_mut() {
                    f(value, Scope::NoRow)?;
                }
                each_vec(&mut m.order_by, Scope::Own, f)?;
            }
            each_vec(&mut n.index_cond, Scope::Own, f)?;
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::BitmapHeapScan(n) => {
            each_vec(&mut n.recheck, Scope::Own, f)?;
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::BitmapIndexScan(n) => {
            let bounds = n.bounds.iter_mut().flat_map(|b| b.values_mut());
            for value in n.probes.iter_mut().filter_map(|p| p.test.value_mut()).chain(bounds) {
                f(value, Scope::NoRow)?;
            }
            each_vec(&mut n.index_cond, Scope::Own, f)?;
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::VirtualScan(n) => {
            for e in n.sample.iter_mut().flat_map(|s| s.exprs_mut()) {
                f(e, Scope::NoRow)?;
            }
            for (_, e) in n.eq_filters.iter_mut() {
                f(e, Scope::NoRow)?;
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in n.rows.iter_mut() {
                    each_vec(row, Scope::NoRow, f)?;
                }
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::FunctionScan(n) => {
            for item in n.funcs.iter_mut() {
                f(&mut item.expr, Scope::NoRow)?;
            }
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::CteScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::WorkTableScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::TransitionScan(n) => each_opt(&mut n.filter, Scope::Own, f)?,
        NodeKind::Filter(n) => f(&mut n.predicate, Scope::Input)?,
        NodeKind::Project(n) => each_vec(&mut n.exprs, Scope::Input, f)?,
        NodeKind::ProjectSet(n) => each_vec(&mut n.exprs, Scope::Input, f)?,
        // Its parameters are read before there is an input row, and are values from around the level.
        NodeKind::BindCtes(_) => {}
        NodeKind::NestedLoop(n) => {
            each_opt(&mut n.qual, Scope::Input, f)?;
            each_vec(&mut n.inner_params, Scope::Outer, f)?;
        }
        NodeKind::HashJoin(n) => {
            each_vec(&mut n.outer_keys, Scope::Outer, f)?;
            each_vec(&mut n.inner_keys, Scope::Inner, f)?;
            each_opt(&mut n.qual, Scope::Input, f)?;
        }
        NodeKind::MergeJoin(n) => {
            for k in n.left_keys.iter_mut() {
                f(&mut k.expr, Scope::Outer)?;
            }
            for k in n.right_keys.iter_mut() {
                f(&mut k.expr, Scope::Inner)?;
            }
            each_opt(&mut n.qual, Scope::Input, f)?;
        }
        NodeKind::Aggregate(n) => {
            each_vec(&mut n.group_keys, Scope::Input, f)?;
            for a in n.aggs.iter_mut() {
                each_vec(&mut a.args, Scope::Input, f)?;
                each_vec(&mut a.direct_args, Scope::Input, f)?;
                each_opt(&mut a.filter, Scope::Input, f)?;
                for k in a.order_by.iter_mut() {
                    f(&mut k.expr, Scope::Input)?;
                }
            }
            each_opt(&mut n.having, Scope::Own, f)?;
        }
        NodeKind::WindowAgg(n) => {
            each_vec(&mut n.partition_by, Scope::Input, f)?;
            for k in n.order_by.iter_mut() {
                f(&mut k.expr, Scope::Input)?;
            }
            frame_bound_mut(&mut n.frame.start, f)?;
            frame_bound_mut(&mut n.frame.end, f)?;
            for w in n.funcs.iter_mut() {
                each_vec(&mut w.args, Scope::Input, f)?;
                each_opt(&mut w.filter, Scope::Input, f)?;
            }
            each_opt(&mut n.run_condition, Scope::Own, f)?;
            each_opt(&mut n.filter, Scope::Own, f)?;
        }
        NodeKind::Sort(n) => {
            for k in n.keys.iter_mut() {
                f(&mut k.expr, Scope::Input)?;
            }
        }
        NodeKind::Limit(n) => {
            each_opt(&mut n.count, Scope::NoRow, f)?;
            each_opt(&mut n.offset, Scope::NoRow, f)?;
            for k in n.ties_keys.iter_mut() {
                f(&mut k.expr, Scope::Input)?;
            }
        }
        NodeKind::Memoize(n) => each_vec(&mut n.keys, Scope::NoRow, f)?,
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => {
            for k in n.merge.iter_mut() {
                f(&mut k.expr, Scope::Own)?;
            }
            if let Some(prune) = &mut n.prune {
                prune.each_expr_mut(&mut |e| f(e, Scope::NoRow))?;
            }
        }
        NodeKind::ModifyTable(n) => {
            // INSERT defaults/generated/ON CONFLICT and CHECK/RETURNING are pre-rewritten by the planner
            // to `InputRef` over the new row (build_dml.rs), so they are translated with no input row.
            if let Some(ins) = n.insert.as_mut() {
                for (_, e) in ins.defaults.iter_mut() {
                    f(e, Scope::NoRow)?;
                }
                for (_, e) in ins.generated.iter_mut() {
                    f(e, Scope::NoRow)?;
                }
                if let Some(conflict) = ins.on_conflict.as_mut()
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &mut conflict.action {
                        for (_, e) in assignments.iter_mut() {
                            f(e, Scope::NoRow)?;
                        }
                        each_opt(where_, Scope::NoRow, f)?;
                    }
            }
            if let Some(upd) = n.update.as_mut() {
                for (_, e) in upd.assignments.iter_mut() {
                    f(e, Scope::Input)?;
                }
                for (_, e) in upd.generated.iter_mut() {
                    f(e, Scope::NoRow)?;
                }
            }
            for (_, _, e) in n.target.checks.iter_mut() {
                f(e, Scope::NoRow)?;
            }
            for w in n.target.wco.iter_mut() {
                f(&mut w.expr, Scope::NoRow)?;
            }
            if let Some(mg) = n.merge.as_mut() {
                for a in mg.actions.iter_mut() {
                    each_opt(&mut a.condition, Scope::NoRow, f)?;
                    match &mut a.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter_mut().chain(u.generated.iter_mut()) {
                                f(e, Scope::NoRow)?;
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            each_vec(values, Scope::NoRow, f)?;
                            for (_, e) in spec.defaults.iter_mut().chain(spec.generated.iter_mut()) {
                                f(e, Scope::NoRow)?;
                            }
                        }
                        _ => {}
                    }
                }
            }
            each_vec(&mut n.returning, Scope::NoRow, f)?;
        }
    }
    Ok(())
}

/// Record every function any expression of `plan` calls in its dependencies, wherever the planner put it.
/// Invalidation needs them, and so does the executor to know that a statement may write while it runs.
pub(crate) fn note_function_deps(plan: &mut Plan) {
    let mut nodes: Vec<&PlanNode> = vec![&plan.root];
    nodes.extend(plan.subplans.iter().map(|sp| &sp.plan));
    for cte in &plan.ctes {
        match &cte.body {
            CteBodyPlan::Query(n) | CteBodyPlan::Modify(n) => nodes.push(n),
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => nodes.extend([non_recursive, recursive]),
        }
    }
    let mut called = Vec::new();
    // A `regclass` constant names its relation: `nextval('s')` must look the name up again once
    // that relation is gone.
    let mut named = Vec::new();
    while let Some(node) = nodes.pop() {
        let mut exprs = Vec::new();
        collect_exprs(&node.kind, &mut exprs);
        for e in exprs {
            e.walk(&mut |x: &BoundExpr| {
                match &x.kind {
                    ExprKind::FuncCall(f) => called.push(f.func),
                    ExprKind::Const(Datum::Oid(relation)) if x.ty.oid == pgarbor_types::oids::REGCLASS => {
                        named.push(*relation);
                    }
                    _ => {}
                }
                true
            });
        }
        nodes.extend(node.children());
    }
    for f in called {
        if !plan.deps.functions.contains(&f) {
            plan.deps.functions.push(f);
        }
    }
    // PG also depends on the views a query names, whose definitions the plan has in place.
    for relation in named.into_iter().chain(plan.view_access.iter().map(|v| v.view)) {
        if !plan.deps.relations.contains(&relation) {
            plan.deps.relations.push(relation);
        }
    }
}

/// Read-only mirror of [`for_each_expr_mut`] used by `verify_executable`.
pub(crate) fn collect_exprs<'a>(kind: &'a NodeKind, out: &mut Vec<&'a BoundExpr>) {
    match kind {
        NodeKind::Gather(n) => {
            out.extend(n.merge.iter().map(|k| &k.expr));
        }
        NodeKind::Result(n) => {
            out.extend(n.exprs.iter());
            out.extend(n.one_time_filter.iter());
        }
        NodeKind::SeqScan(n) => {
            out.extend(n.sample.iter().flat_map(|s| s.exprs()));
            out.extend(n.tid.iter().flat_map(|t| t.values().chain(&t.conds)));
            out.extend(n.filter.iter());
        }
        NodeKind::IndexScan(n) => {
            for k in &n.bounds.eq {
                match k {
                    KeyEq::Value(e) | KeyEq::AnyOf(e) => out.push(e),
                    KeyEq::IsNull => {}
                }
            }
            if let Some(r) = &n.bounds.lower {
                out.push(&r.value);
            }
            if let Some(r) = &n.bounds.upper {
                out.push(&r.value);
            }
            out.extend(n.method.iter().flat_map(|m| m.values().chain(&m.order_by)));
            out.extend(n.index_cond.iter());
            out.extend(n.filter.iter());
        }
        NodeKind::BitmapHeapScan(n) => {
            out.extend(n.recheck.iter());
            out.extend(n.filter.iter());
        }
        NodeKind::BitmapIndexScan(n) => {
            out.extend(n.probes.iter().filter_map(|p| p.test.value()));
            out.extend(n.bounds.iter().flat_map(|b| b.values()));
            out.extend(n.index_cond.iter());
        }
        NodeKind::BitmapAnd(_) | NodeKind::BitmapOr(_) => {}
        NodeKind::ForeignScan(n) => out.extend(n.filter.iter()),
        NodeKind::VirtualScan(n) => {
            out.extend(n.sample.iter().flat_map(|s| s.exprs()));
            for (_, e) in &n.eq_filters {
                out.push(e);
            }
            out.extend(n.filter.iter());
        }
        NodeKind::ValuesScan(n) => {
            if !n.all_const {
                for row in &n.rows {
                    out.extend(row.iter());
                }
            }
            out.extend(n.filter.iter());
        }
        NodeKind::FunctionScan(n) => {
            for item in &n.funcs {
                out.push(&item.expr);
            }
            out.extend(n.filter.iter());
        }
        NodeKind::CteScan(n) => out.extend(n.filter.iter()),
        NodeKind::WorkTableScan(n) => out.extend(n.filter.iter()),
        NodeKind::TransitionScan(n) => out.extend(n.filter.iter()),
        NodeKind::Filter(n) => out.push(&n.predicate),
        NodeKind::Project(n) => out.extend(n.exprs.iter()),
        NodeKind::ProjectSet(n) => out.extend(n.exprs.iter()),
        NodeKind::BindCtes(n) => out.extend(n.binds.iter().flat_map(|b| &b.params)),
        NodeKind::NestedLoop(n) => {
            out.extend(n.qual.iter());
            out.extend(n.inner_params.iter());
        }
        NodeKind::HashJoin(n) => {
            out.extend(n.outer_keys.iter());
            out.extend(n.inner_keys.iter());
            out.extend(n.qual.iter());
        }
        NodeKind::MergeJoin(n) => {
            for k in &n.left_keys {
                out.push(&k.expr);
            }
            for k in &n.right_keys {
                out.push(&k.expr);
            }
            out.extend(n.qual.iter());
        }
        NodeKind::Aggregate(n) => {
            out.extend(n.group_keys.iter());
            for a in &n.aggs {
                out.extend(a.args.iter());
                out.extend(a.direct_args.iter());
                out.extend(a.filter.iter());
                for k in &a.order_by {
                    out.push(&k.expr);
                }
            }
            out.extend(n.having.iter());
        }
        NodeKind::WindowAgg(n) => {
            out.extend(n.partition_by.iter());
            for k in &n.order_by {
                out.push(&k.expr);
            }
            frame_bound_ref(&n.frame.start, out);
            frame_bound_ref(&n.frame.end, out);
            for w in &n.funcs {
                out.extend(w.args.iter());
                out.extend(w.filter.iter());
            }
            out.extend(n.run_condition.iter());
            out.extend(n.filter.iter());
        }
        NodeKind::Sort(n) => {
            for k in &n.keys {
                out.push(&k.expr);
            }
        }
        NodeKind::Limit(n) => {
            out.extend(n.count.iter());
            out.extend(n.offset.iter());
            for k in &n.ties_keys {
                out.push(&k.expr);
            }
        }
        NodeKind::Memoize(n) => out.extend(n.keys.iter()),
        NodeKind::Distinct(_)
        | NodeKind::SetOp(_)
        | NodeKind::Materialize(_)
        | NodeKind::LockRows(_) => {}
        NodeKind::Append(n) => {
            out.extend(n.merge.iter().map(|k| &k.expr));
            if let Some(prune) = &n.prune {
                prune.exprs(out);
            }
        }
        NodeKind::ModifyTable(n) => {
            if let Some(ins) = &n.insert {
                for (_, e) in &ins.defaults {
                    out.push(e);
                }
                for (_, e) in &ins.generated {
                    out.push(e);
                }
                if let Some(conflict) = &ins.on_conflict
                    && let ConflictPlanAction::DoUpdate { assignments, where_ } = &conflict.action {
                        for (_, e) in assignments {
                            out.push(e);
                        }
                        out.extend(where_.iter());
                    }
            }
            if let Some(upd) = &n.update {
                for (_, e) in &upd.assignments {
                    out.push(e);
                }
                for (_, e) in &upd.generated {
                    out.push(e);
                }
            }
            for (_, _, e) in &n.target.checks {
                out.push(e);
            }
            for w in &n.target.wco {
                out.push(&w.expr);
            }
            if let Some(mg) = &n.merge {
                for a in &mg.actions {
                    out.extend(a.condition.iter());
                    match &a.kind {
                        crate::plan::MergePlanActionKind::Update(u) => {
                            for (_, e) in u.assignments.iter().chain(u.generated.iter()) {
                                out.push(e);
                            }
                        }
                        crate::plan::MergePlanActionKind::Insert { values, spec } => {
                            out.extend(values.iter());
                            for (_, e) in spec.defaults.iter().chain(spec.generated.iter()) {
                                out.push(e);
                            }
                        }
                        _ => {}
                    }
                }
            }
            out.extend(n.returning.iter());
        }
    }
}

fn frame_bound_ref<'a>(b: &'a FrameBound, out: &mut Vec<&'a BoundExpr>) {
    match b {
        FrameBound::Preceding(e) | FrameBound::Following(e) => out.push(e),
        FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => {}
    }
}

// ---------------------------------------------------------------------------------------------
// Node traversal
// ---------------------------------------------------------------------------------------------

/// Derive the output slots of a node the planner left without them (PG `set_upper_references` builds
/// the target list types from the expressions). Idempotent; recurses into the input only where the
/// output of a WindowAgg is the input row followed by the window results.
pub(crate) fn ensure_out(node: &mut PlanNode) -> Result<()> {
    if !node.out.is_empty() {
        return Ok(());
    }
    match &mut node.kind {
        NodeKind::Project(p) => {
            if !p.exprs.is_empty() {
                node.out = p.exprs.iter().map(|e| OutCol { name: "?column?".to_string(), ty: e.ty }).collect();
            }
        }
        NodeKind::Aggregate(a) => {
            let mut out: Vec<OutCol> =
                a.group_keys.iter().map(|e| OutCol { name: "?column?".to_string(), ty: e.ty }).collect();
            out.extend(a.aggs.iter().map(|g| OutCol { name: g.name.clone(), ty: g.result_type }));
            if a.grouping_sets.is_some() {
                out.push(OutCol { name: "grouping".to_string(), ty: TypeId::INT8 });
            }
            node.out = out;
        }
        NodeKind::WindowAgg(w) => {
            ensure_out(&mut w.input)?;
            let mut out = w.input.out.clone();
            out.extend(w.funcs.iter().map(|f| OutCol { name: f.name.clone(), ty: f.result_type }));
            node.out = out;
        }
        _ => {}
    }
    Ok(())
}

/// Translate every expression of `node` (against its children's `vars`), then recurse into the
/// children, drop identity projections among them and clear the planner scratch fields.
fn combines_states(kind: &NodeKind) -> bool {
    let input = match kind {
        NodeKind::Aggregate(n) if n.split == AggSplit::Final => &n.input.kind,
        _ => return false,
    };
    let source = match input {
        NodeKind::Sort(s) if s.limit.is_none() => &s.input.kind,
        other => other,
    };
    matches!(source, NodeKind::Append(_) | NodeKind::Gather(_))
}

pub(super) fn fix_node(node: &mut PlanNode) -> Result<()> {
    pgarbor_common::stack::check()?;
    ensure_out(node)?;
    let own_vars: Vec<BoundExpr> = std::mem::take(&mut node.vars);
    let own_mode = match &node.kind {
        NodeKind::Aggregate(a) => mode_of(&own_vars, aggregate_mode(a)),
        _ => GroupingMode::Absent,
    };
    let scan = match &node.kind {
        NodeKind::SeqScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::IndexScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::BitmapHeapScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::BitmapIndexScan(s) => Some(scan_info(&s.table, &[])),
        NodeKind::ForeignScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::VirtualScan(s) => Some(scan_info(&s.table, &node.out)),
        NodeKind::TransitionScan(s) => Some(ScanInfo {
            oid: s.table.relation,
            cols: node.out.iter().map(|o| ScanCol { ty: o.ty, name: o.name.clone() }).collect(),
        }),
        _ => None,
    };

    // Children's vars are moved out so the expressions of this node can be rewritten while the
    // contexts borrow them; they are put back before the children are processed.
    let mut child_vars: Vec<Vec<BoundExpr>> = Vec::new();
    let mut child_widths: Vec<u32> = Vec::new();
    let mut child_modes: Vec<GroupingMode> = Vec::new();
    for child in node.children_mut() {
        ensure_out(child)?;
        child_modes.push(mode_of(&child.vars, grouping_mode(child)));
        child_widths.push(child.width() as u32);
        child_vars.push(std::mem::take(&mut child.vars));
    }
    let mut offsets: Vec<u32> = Vec::with_capacity(child_widths.len());
    let mut acc: u32 = 0;
    for w in &child_widths {
        offsets.push(acc);
        acc = acc.saturating_add(*w);
    }
    let single_mode = if child_modes.len() == 1 {
        child_modes.first().copied().unwrap_or(GroupingMode::Absent)
    } else {
        GroupingMode::Absent
    };

    {
        let input_sides: Vec<Side<'_>> = child_vars
            .iter()
            .zip(offsets.iter())
            .map(|(vars, off)| Side { vars: vars.as_slice(), offset: *off })
            .collect();
        let outer_sides: Vec<Side<'_>> =
            child_vars.first().map(|vars| vec![Side { vars: vars.as_slice(), offset: 0 }]).unwrap_or_default();
        let inner_sides: Vec<Side<'_>> =
            child_vars.get(1).map(|vars| vec![Side { vars: vars.as_slice(), offset: 0 }]).unwrap_or_default();
        let scopes = Scopes {
            own: Ctx { sides: vec![Side { vars: own_vars.as_slice(), offset: 0 }], grouping: own_mode, scan: scan.as_ref() },
            input: Ctx { sides: input_sides, grouping: single_mode, scan: None },
            outer: Ctx { sides: outer_sides, grouping: GroupingMode::Absent, scan: None },
            inner: Ctx { sides: inner_sides, grouping: GroupingMode::Absent, scan: None },
            no_row: Ctx::empty(),
        };
        let mut visit = |e: &mut BoundExpr, scope: Scope| -> Result<()> {
            let taken = std::mem::replace(e, BoundExpr::bool_const(false));
            *e = translate(taken, scopes.get(scope))?;
            Ok(())
        };
        // A final step over partitions or gathered partial states computes nothing from their rows: its
        // keys and calls are those of the partial step below, which are resolved below.
        if combines_states(&node.kind)
            && let NodeKind::Aggregate(n) = &mut node.kind {
                n.group_keys.clear();
                n.aggs.clear();
            }
        match &mut node.kind {
            // A projection that hands its input on column by column, as a sub-query scan does, reads them by
            // position: two of them may be written the same way (`SELECT random() x, random() y`).
            NodeKind::Project(n) if child_vars.first().is_some_and(|vars| *vars == n.exprs) => {
                for (slot, e) in (0u32..).zip(n.exprs.iter_mut()) {
                    *e = BoundExpr::input_ref(slot, e.ty);
                }
            }
            kind => for_each_expr_mut(kind, &mut visit)?,
        }
    }

    for (child, vars) in node.children_mut().into_iter().zip(child_vars) {
        child.vars = vars;
    }
    for child in node.children_mut() {
        fix_node(child)?;
    }
    for child in node.children_mut() {
        elide_identity_project(child);
    }
    if combines_states(&node.kind)
        && let NodeKind::Aggregate(n) = &mut node.kind {
            let source = match &mut n.input.kind {
                NodeKind::Sort(s) if s.limit.is_none() => &mut s.input.kind,
                other => other,
            };
            let part = match source {
                NodeKind::Append(append) => append.children.first().and_then(|c| match &c.kind {
                    NodeKind::Aggregate(p) => Some(p),
                    _ => None,
                }),
                NodeKind::Gather(gather) => {
                    let below = match &gather.input.kind {
                        NodeKind::Sort(s) if s.limit.is_none() => &s.input.kind,
                        other => other,
                    };
                    match below {
                        NodeKind::Aggregate(p) => Some(p),
                        NodeKind::Append(append) => append.children.first().and_then(|c| match &c.kind {
                            NodeKind::Aggregate(p) => Some(p),
                            _ => None,
                        }),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(part) = part {
                let part_keys = part.group_keys.clone();
                let part_aggs = part.aggs.clone();
                n.group_keys = part_keys.clone();
                n.aggs = part_aggs;
                // node_agg.rs matches GatherNode::merge against Final's group_keys by expr equality.
                if let NodeKind::Gather(gather) = source {
                    for spec in &mut gather.merge {
                        if let ExprKind::InputRef(slot) = spec.expr.kind
                            && let Some(key) = part_keys.get(slot as usize) {
                                spec.expr = key.clone();
                            }
                    }
                }
            }
        }
    node.vars.clear();
    node.ordering.clear();
    node.level = 0;
    Ok(())
}
