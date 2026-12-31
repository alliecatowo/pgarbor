use super::super::*;
use super::for_each_expr_mut;
use crate::plan::AggSplit;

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

pub(in crate::setrefs) fn fix_node(node: &mut PlanNode) -> Result<()> {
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
