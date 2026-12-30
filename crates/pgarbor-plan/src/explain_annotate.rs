//! Annotation traversal drivers: root, CTE bodies, subplans, and hidden-node folding.

use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_sql::ir::{BoundExpr, ExprKind, SubPlanRef};

use super::ann_shown_mod::ann_shown;
use super::dml_output::{both_texts, computed_columns, drops_junk, is_plain_scan, map_expr_to_member, values_of};
use super::each_node;
use super::expr::{render_all, Given, Known, Scope};
use super::labels::{note_unshown, reads_a_relation};
use super::props::{
    owned_subplan_refs, HiddenScan, Pending, ATTACH_CTES_PROP, DUMMY_SINGLE_REL, INSERTS_ROWS,
    WRITES_THROUGH_VIEW,
};
use crate::context::PlannerState;
use crate::explain_scan::{over_input, over_row, terms_level};
use crate::plan::{
    AppendNode, ConflictPlanAction, CteBodyPlan, ModifyOp, NodeKind, PlanNode, ProjectNode, Prop, PropValue,
};

/// Annotate the whole plan: the root, the sub-plans it references, every CTE body, and any sub-plan no
/// node references. Each sub-plan is annotated once, with the parameter values of its first reference.
pub(super) fn annotate_all(st: &mut PlannerState<'_>, root: &mut PlanNode) -> Result<()> {
    note_unshown(st, root)?;
    // PG `set_rtable_names` takes an empty `rels_used` for no restriction: a plan that reads nothing names all.
    if !reads_a_relation(root) && !st.subplans.iter().any(|s| reads_a_relation(&s.plan)) {
        st.unshown.clear();
        let mut cur = &*root;
        while let NodeKind::Project(p) = &cur.kind {
            cur = &p.input;
        }
        if matches!(&cur.kind, NodeKind::Result(r) if r.one_time_filter.as_ref().is_some_and(BoundExpr::is_false_const))
            && st.range_names.len() == 2
            && st.range_names[0].len() == 1
            && st.range_names[1].is_empty()
        {
            st.scratch.insert(DUMMY_SINGLE_REL, 1);
        }
    }
    if matches!(&root.kind, NodeKind::ModifyTable(m) if m.op == ModifyOp::Insert && matches!(m.input.kind, NodeKind::ValuesScan(_))) {
        st.scratch.insert(INSERTS_ROWS, 1);
    }
    if let NodeKind::ModifyTable(m) = &root.kind
        && m.target.meta.requires.iter().any(|r| r.table != m.target.meta.oid)
    {
        st.scratch.insert(WRITES_THROUGH_VIEW, 1);
    }
    let n = st.subplans.len();
    let mut visited = vec![false; n];
    let mut outer: Vec<Vec<String>> = Vec::new();
    // The bodies that read outer columns are annotated where they are given them.
    let mut bound: Vec<usize> = Vec::new();
    each_node(st, root, &mut |node| {
        if let NodeKind::BindCtes(b) = &node.kind {
            bound.extend(b.binds.iter().map(|b| b.cte_id as usize));
        }
    });
    ann(st, root, Pending::default(), &mut outer, &mut visited)?;
    for i in (0..st.ctes.len()).filter(|i| !bound.contains(i)) {
        ann_cte_body(st, i, &mut outer, &mut visited)?;
    }
    for i in 0..n {
        // Dead correlated subplans pushed by discarded candidate paths (e.g. a rejected minmax
        // InitPlan or replanned subquery) are unreachable from the final plan and have no outer
        // parameter frame to render their OuterRefs against.
        if !visited.get(i).copied().unwrap_or(true)
            && st.subplans.get(i).is_some_and(|sp| sp.n_params == 0)
        {
            ann_subplan_body(st, i, None, &mut outer, &mut visited)?;
        }
    }
    attach_unowned_ctes(st, root, &bound);
    Ok(())
}

/// Attach CTEs that are not owned by a `BindCtes` node to the topmost shown node of their defining
/// query scope (using `PlannerState::level_cte_scopes`), matching PG `SS_process_ctes` placement.
fn attach_unowned_ctes(st: &mut PlannerState<'_>, root: &mut PlanNode, bound: &[usize]) {
    if st.ctes.is_empty() {
        return;
    }
    let mut scope_bases: Vec<u32> = st
        .level_cte_scopes
        .iter()
        .flat_map(|scopes| scopes.iter().map(|s| s.base))
        .collect();
    scope_bases.sort_unstable();
    scope_bases.dedup();
    if scope_bases.is_empty() {
        return;
    }
    let mut cte_owner_base: Vec<Option<u32>> = Vec::with_capacity(st.ctes.len());
    for id in 0..st.ctes.len() {
        cte_owner_base.push(scope_bases.iter().copied().rfind(|&b| b <= id as u32));
    }
    let mut attached = vec![false; st.ctes.len()];
    for &id in bound {
        if let Some(slot) = attached.get_mut(id) {
            *slot = true;
        }
    }
    fn walk(
        node: &mut PlanNode,
        level_cte_scopes: &[Vec<std::sync::Arc<crate::context::CteScope>>],
        cte_owner_base: &[Option<u32>],
        attached: &mut [bool],
        parent_bases: &[u32],
    ) {
        let is_shown = !matches!(&node.kind, NodeKind::Project(p) if p.shown.is_none())
            && !matches!(&node.kind, NodeKind::Filter(f) if !f.gate)
            && !matches!(&node.kind, NodeKind::BindCtes(_))
            && !matches!(&node.kind, NodeKind::Gather(g) if g.hidden);
        if !is_shown {
            for child in node.children_mut() {
                walk(child, level_cte_scopes, cte_owner_base, attached, parent_bases);
            }
            return;
        }
        let node_level = match &node.kind {
            NodeKind::Project(p) if p.shown.is_some() => p.scan.as_ref().map_or(node.level, |s| s.level),
            _ => node.level,
        };
        let node_bases: Vec<u32> = level_cte_scopes
            .get(node_level as usize)
            .map(|scopes| scopes.iter().map(|s| s.base).collect())
            .unwrap_or_default();
        let mut to_attach = Vec::new();
        for (id, done) in attached.iter_mut().enumerate() {
            if *done {
                continue;
            }
            if matches!(&node.kind, NodeKind::CteScan(c) if c.cte_id as usize == id) {
                continue;
            }
            if let Some(base) = cte_owner_base.get(id).copied().flatten()
                && node_bases.contains(&base)
                && !parent_bases.contains(&base)
            {
                *done = true;
                to_attach.push(id.to_string());
            }
        }
        if !to_attach.is_empty() {
            node.props.push(Prop {
                key: ATTACH_CTES_PROP.to_string(),
                value: PropValue::List(to_attach),
            });
        }
        let mut child_bases = parent_bases.to_vec();
        for base in node_bases {
            if !child_bases.contains(&base) {
                child_bases.push(base);
            }
        }
        for child in node.children_mut() {
            walk(child, level_cte_scopes, cte_owner_base, attached, &child_bases);
        }
    }
    walk(root, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
    if attached.iter().all(|&d| d) {
        return;
    }
    for i in 0..st.ctes.len() {
        let placeholder = CteBodyPlan::Query(PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
        let mut body = std::mem::replace(&mut st.ctes[i].body, placeholder);
        match &mut body {
            CteBodyPlan::Query(p) | CteBodyPlan::Modify(p) => {
                walk(p, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
            }
            CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
                walk(non_recursive, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
                walk(recursive, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
            }
        }
        st.ctes[i].body = body;
    }
    if attached.iter().all(|&d| d) {
        return;
    }
    for sp in &mut st.subplans {
        walk(&mut sp.plan, &st.level_cte_scopes, &cte_owner_base, &mut attached, &[]);
    }
}

/// Annotate one sub-plan body. `args` are the rendered correlation values pushed for its `OuterRef`s.
fn ann_subplan_body(
    st: &mut PlannerState<'_>,
    idx: usize,
    args: Option<Vec<String>>,
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<()> {
    if let Some(v) = visited.get_mut(idx) {
        *v = true;
    }
    let placeholder = PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new());
    // The body is swapped out while it is annotated so that nested references can reach the vector.
    let mut plan = match st.subplans.get_mut(idx) {
        Some(def) => std::mem::replace(&mut def.plan, placeholder),
        None => return Err(PgError::new(SqlState::INTERNAL_ERROR, "sub-plan reference out of range")),
    };
    let pushed = args.is_some();
    if let Some(a) = args {
        outer.push(a);
    }
    let res = ann(st, &mut plan, Pending::default(), outer, visited).map(|_| ());
    if pushed {
        outer.pop();
    }
    if let Some(def) = st.subplans.get_mut(idx) {
        def.plan = plan;
    }
    res
}

/// Annotate the sub-plans referenced by the expressions of `node`, over inputs that computed `below`.
pub(super) fn ann_owned_subplans(
    st: &mut PlannerState<'_>,
    node: &PlanNode,
    below: &[Known],
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<()> {
    let level = match &node.kind {
        NodeKind::Project(p) => terms_level(&p.input),
        _ => terms_level(node),
    };
    for mut sp in owned_subplan_refs(node) {
        let row = row_read_by(st, node, level, sp.plan_id);
        sp.args = sp.args.iter().map(|arg| over_row(arg, &row)).collect();
        // PG attaches correlated UPDATE assignment subplans to the first child scan of an
        // inherited `Append` (`inherit:2088`), so its args name `i_1.f1` rather than parent `i.f1`.
        if let NodeKind::ModifyTable(m) = &node.kind
            && m.op == ModifyOp::Update
            && m.update.as_ref().is_some_and(|u| {
                u.assignments.iter().any(|(_, e)| {
                    e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(s) if s.plan_id == sp.plan_id))
                })
            })
        {
            let mut cur = &m.input;
            while let NodeKind::Project(p) = &cur.kind
                && p.shown.is_none()
            {
                cur = &p.input;
            }
            if let NodeKind::Append(a) = &cur.kind
                && let Some(first) = a.children.first()
            {
                sp.args = sp
                    .args
                    .iter()
                    .map(|arg| map_expr_to_member(first, arg).unwrap_or_else(|| arg.clone()))
                    .collect();
            }
        }
        ann_owned_subplan(st, &sp, level, below, outer, visited)?;
    }
    Ok(())
}

/// The row that the arguments of the sub-plan `plan_id` of `node` read by position.
fn row_read_by(st: &PlannerState<'_>, node: &PlanNode, level: u32, plan_id: u32) -> Vec<BoundExpr> {
    let NodeKind::ModifyTable(m) = &node.kind else {
        return node.children().into_iter().flat_map(|child| child.vars.iter().cloned()).collect();
    };
    let calls = |e: &BoundExpr| e.any(&mut |x| matches!(&x.kind, ExprKind::SubPlan(sp) if sp.plan_id == plan_id));
    let rows = st.dml_rows.get(&level).cloned().unwrap_or_default();
    if m.target.wco.iter().any(|w| calls(&w.expr)) {
        return rows.new_row(&m.target);
    }
    if m.returning.iter().any(calls) {
        return rows.returning_row(&m.target);
    }
    match m.insert.as_ref().and_then(|ins| ins.on_conflict.as_ref()).map(|c| &c.action) {
        Some(ConflictPlanAction::DoUpdate { assignments, where_ })
            if assignments.iter().map(|(_, e)| e).chain(where_).any(calls) =>
        {
            rows.conflict_row(&m.target)
        }
        _ => m.input.vars.clone(),
    }
}

/// Annotate a sub-plan referenced by a node's expression, rendering its correlation arguments first.
fn ann_owned_subplan(
    st: &mut PlannerState<'_>,
    sp: &SubPlanRef,
    level: u32,
    below: &[Known],
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<()> {
    let idx = sp.plan_id as usize;
    let seen = match visited.get(idx) {
        Some(v) => *v,
        None => return Err(PgError::new(SqlState::INTERNAL_ERROR, "sub-plan reference out of range")),
    };
    if seen {
        return Ok(());
    }
    let args = render_all(st, &sp.args, Scope { level, qualify: true, outer: outer.as_slice(), below, reads: false })?;
    ann_subplan_body(st, idx, Some(args), outer, visited)
}

/// Annotate CTE body `i` (its nodes only; the CTE is swapped out while it is walked).
fn ann_cte_body(st: &mut PlannerState<'_>, i: usize, outer: &mut Vec<Vec<String>>, visited: &mut [bool]) -> Result<()> {
    let placeholder = CteBodyPlan::Query(PlanNode::new(NodeKind::Append(AppendNode::default()), Vec::new()));
    let mut body = match st.ctes.get_mut(i) {
        Some(cte) => std::mem::replace(&mut cte.body, placeholder),
        None => return Ok(()),
    };
    let res = match &mut body {
        CteBodyPlan::Query(p) | CteBodyPlan::Modify(p) => ann(st, p, Pending::default(), outer, visited).map(|_| ()),
        CteBodyPlan::Recursive { non_recursive, recursive, .. } => {
            match ann(st, non_recursive, Pending::default(), outer, visited) {
                Ok(_) => ann(st, recursive, Pending::default(), outer, visited).map(|_| ()),
                Err(e) => Err(e),
            }
        }
    };
    if let Some(cte) = st.ctes.get_mut(i) {
        cte.body = body;
    }
    res
}

/// Annotate `node` and everything below it, which comes first: a node is written in terms of what is below it. `Filter`
/// and `Project` nodes are not shown unless marked so: their predicate and output are passed down to the shown node they
/// sit on.
pub(super) fn ann(
    st: &mut PlannerState<'_>,
    node: &mut PlanNode,
    mut pend: Pending,
    outer: &mut Vec<Vec<String>>,
    visited: &mut [bool],
) -> Result<Given> {
    pgarbor_common::stack::check()?;
    let drops_junk = drops_junk(node);
    let given = match &mut node.kind {
        NodeKind::Filter(f) if !f.gate => {
            pend.filters.push((f.predicate.clone(), terms_level(&f.input)));
            ann(st, &mut f.input, pend, outer, visited)?
        }
        NodeKind::BindCtes(b) => {
            let level = terms_level(&b.input);
            for bind in &b.binds {
                let scope = Scope { level, qualify: true, outer: outer.as_slice(), below: &[], reads: false };
                let args = render_all(st, &bind.params, scope)?;
                outer.push(args);
                let res = ann_cte_body(st, bind.cte_id as usize, outer, visited);
                outer.pop();
                res?;
            }
            ann(st, &mut b.input, pend, outer, visited)?
        }
        NodeKind::Project(p) if p.shown.is_none() => {
            let within = terms_level(&p.input);
            let ProjectNode { input, exprs, scan, .. } = p.as_mut();
            let exprs: Vec<BoundExpr> = exprs.iter().map(|e| over_input(e, input)).collect();
            if let Some(scan) = scan {
                match (scan.merged, &pend.output) {
                    (true, None) => pend.output = Some((exprs.clone(), within)),
                    (true, Some(_)) => {}
                    // It returns what the node below does.
                    (false, _) => pend.output = None,
                }
                let (level, rt_index, merged) = (scan.level, scan.rt_index, scan.merged);
                pend.merged = merged;
                let in_merge = pend.merge_cols.is_some();
                if !in_merge || merged {
                    pend.scans.push(HiddenScan { level, rt_index, merged, vars: node.vars.clone(), exprs: exprs.clone(), within });
                }
                let mut given = ann(st, input, pend, outer, visited)?;
                if in_merge && !merged {
                    given.out = Vec::new();
                } else {
                    let value = |(v, e): (&BoundExpr, &BoundExpr)| {
                        let known = given.out.iter().find(|k| k.level == within && k.expr == *e)?;
                        Some(Known { level, expr: v.clone(), ..known.clone() })
                    };
                    given.out = node.vars.iter().zip(&exprs).filter_map(value).collect();
                }
                given
            } else {
                let named = computed_columns(st, within, &node.vars, &exprs);
                let grouping_planned: Vec<(BoundExpr, BoundExpr)> = node
                    .vars
                    .iter()
                    .zip(&exprs)
                    .filter(|(v, e)| {
                        v != e
                            && v.any(&mut |x| matches!(&x.kind, ExprKind::Grouping(g) if g.exprs.iter().any(crate::subplan::has_sublink)))
                    })
                    .map(|(v, e)| (v.clone(), e.clone()))
                    .collect();
                if !drops_junk && pend.output.is_none() {
                    let output = if is_plain_scan(input) {
                        exprs
                            .iter()
                            .enumerate()
                            .map(|(i, e)| match (node.vars.get(i).map(|v| &v.kind), &e.kind) {
                                (Some(ExprKind::Column(c)), ExprKind::Const(pgarbor_types::Datum::Oid(_))) if c.levels_up == 0 && c.attnum == -6 => {
                                    node.vars[i].clone()
                                }
                                _ => e.clone(),
                            })
                            .collect()
                    } else {
                        exprs
                    };
                    pend.output = Some((output, within));
                } else if let Some((existing, _)) = &mut pend.output {
                    // Preserve planned SubPlan IDs inside `GroupingExpr::exprs` when an upper
                    // junk-dropping `Project` passed `Project #1`'s unresolved `vars` (`groupingsets:599`).
                    for o in existing.iter_mut() {
                        if let ExprKind::Grouping(og) = &o.kind
                            && og.exprs.iter().any(crate::subplan::has_sublink)
                            && let Some(planned) = exprs.iter().find(|e| {
                                matches!(&e.kind, ExprKind::Grouping(eg)
                                    if eg.args == og.args
                                        && !eg.exprs.is_empty()
                                        && eg.exprs.iter().any(|x| x.any(&mut |p| matches!(p.kind, ExprKind::SubPlan(_)))))
                            })
                        {
                            *o = planned.clone();
                        }
                    }
                }
                let merged = std::mem::take(&mut pend.merged);
                let mut given = ann(st, input, pend, outer, visited)?;
                let scope = Scope {
                    level: within,
                    qualify: true,
                    outer: outer.as_slice(),
                    below: &given.under,
                    reads: given.reads,
                };
                given.out = if merged {
                    let mut out = Vec::new();
                    for v in &node.vars {
                        if let Some(known) = given.out.iter().find(|k| k.level == within && k.expr == *v) {
                            out.push(known.clone());
                        } else if !matches!(v.kind, ExprKind::Column(_) | ExprKind::InputRef(_)) {
                            // A hidden `Project` under a merged `SubqueryScan` may compute a
                            // `Const`, `OuterRef`, or compound expression (`join:9631, 10620, 10671`).
                            let (bare, qualified) = both_texts(st, v, scope, &given.windows)?;
                            out.push(Known {
                                level: within,
                                expr: v.clone(),
                                bare: format!("({bare})"),
                                qualified: format!("({qualified})"),
                            });
                        }
                    }
                    out
                } else {
                    let mut out = Vec::new();
                    for (v, e) in named {
                        let (bare, qualified) = both_texts(st, &e, scope, &given.windows)?;
                        let texts = if matches!(e.kind, ExprKind::Column(_)) { (bare, qualified) } else { (format!("({bare})"), format!("({qualified})")) };
                        out.push(Known { level: within, expr: v, bare: texts.0, qualified: texts.1 });
                    }
                    for (v, e) in grouping_planned {
                        let (bare, qualified) = both_texts(st, &e, scope, &given.windows)?;
                        out.push(Known { level: within, expr: v, bare: format!("({bare})"), qualified: format!("({qualified})") });
                    }
                    out.extend(values_of(st, &node.vars, &given.out, scope, &given.windows, &|_| true)?);
                    out
                };
                given
            }
        }
        _ => {
            let level = node.level;
            // GROUPING names its arguments as the planned keys, whose sub-selects are sub-plans by now.
            if let NodeKind::Aggregate(a) = &node.kind
                && st.group_keys.get(&level).is_some_and(|keys| keys.iter().any(BoundExpr::contains_sublink))
            {
                st.group_keys.insert(level, a.group_keys.iter().map(|key| over_input(key, &a.input)).collect());
            }
            return ann_shown(st, node, pend, outer, visited);
        }
    };
    node.props.clear();
    ann_owned_subplans(st, node, &given.under, outer, visited)?;
    Ok(given)
}
