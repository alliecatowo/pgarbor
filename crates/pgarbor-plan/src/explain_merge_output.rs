//! `MERGE` join output derivation helpers for [`super`].
use super::*;

/// Columns PostgreSQL outputs from a `MERGE` input join: for non-partitioned targets, target rowid,
/// source columns, and source rowid (`merge.out:1829`, `merge-join.out:46`); for partitioned
/// targets, source columns, source rowid, target `tableoid` (when partitions exist), and target rowid
/// (`merge.out:2390`, `merge.out:2420`). Target non-system columns are read from the fetched tuple
/// via `ctid` and are not carried through the join output.
pub(in super::super) fn dml_merge_output(m: &crate::plan::ModifyTableNode) -> Option<(Vec<BoundExpr>, Vec<BoundExpr>, bool)> {
    let spec = m.merge.as_ref()?;
    if !m.returning.is_empty() {
        return None;
    }
    let vars = &m.input.vars;
    let marker_expr = vars.get(spec.source_marker_slot as usize)?;
    let has_table_marker = matches!(&marker_expr.kind, ExprKind::Column(c) if c.attnum == crate::planner::ROWID_ATTNUM);
    let has_members = !m.target.members.is_empty();
    let partitioned = has_members || m.target.meta.kind == pgarbor_catalog::model::RelKind::PartitionedTable;
    let rowid_rt = m.rowid_slot.and_then(|slot| vars.get(slot as usize)).and_then(|v| match &v.kind {
        ExprKind::Column(c) if c.levels_up == 0 => Some(c.rt_index),
        _ => None,
    });
    let is_target_data_col = |v: &BoundExpr| {
        matches!(&v.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum > 0 && (c.rt_index == m.target.rt || Some(c.rt_index) == rowid_rt))
    };
    let mut output: Vec<BoundExpr> = Vec::new();
    let push_unique = |list: &mut Vec<BoundExpr>, e: &BoundExpr| {
        if !list.contains(e) {
            list.push(e.clone());
        }
    };
    if !partitioned
        && let Some(slot) = m.rowid_slot
        && let Some(rowid) = vars.get(slot as usize)
    {
        push_unique(&mut output, rowid);
    }
    if !has_table_marker {
        // Non-table MERGE source (`SubqueryScan`, `CteScan`, ...): PG emits source columns followed
        // by whole-row `src.*` (`with:3241, 3290, 3334`).
        let mut src_rts: Vec<u32> = Vec::new();
        for v in vars {
            if let ExprKind::Column(c) = &v.kind
                && c.levels_up == 0
                && c.attnum > 0
                && c.rt_index != m.target.rt
                && Some(c.rt_index) != rowid_rt
            {
                push_unique(&mut output, v);
                if !src_rts.contains(&c.rt_index) {
                    src_rts.push(c.rt_index);
                }
            }
        }
        for rt in src_rts {
            push_unique(&mut output, &BoundExpr::column(0, rt, 0, TypeId::of(pgarbor_types::oids::RECORD)));
        }
        let mut join_cols: Vec<BoundExpr> = Vec::new();
        if let Some(on) = &spec.on_condition {
            on.walk(&mut |x: &BoundExpr| {
                if let ExprKind::InputRef(slot) = &x.kind
                    && let Some(v) = vars.get(*slot as usize)
                {
                    push_unique(&mut join_cols, v);
                }
                true
            });
        }
        return (!output.is_empty()).then_some((output, join_cols, partitioned));
    }
    let collect_expr = |e: &BoundExpr, dst: &mut Vec<BoundExpr>, skip_target_data: bool| {
        e.walk(&mut |x: &BoundExpr| {
            if let ExprKind::InputRef(slot) = &x.kind
                && let Some(v) = vars.get(*slot as usize)
                && !(skip_target_data && is_target_data_col(v))
            {
                push_unique(dst, v);
            }
            true
        });
    };
    for action in &spec.actions {
        if let Some(cond) = &action.condition {
            collect_expr(cond, &mut output, true);
        }
        match &action.kind {
            crate::plan::MergePlanActionKind::Update(u) => {
                for (_, expr) in &u.assignments {
                    collect_expr(expr, &mut output, true);
                }
            }
            crate::plan::MergePlanActionKind::Insert { values, .. } => {
                for expr in values {
                    collect_expr(expr, &mut output, true);
                }
            }
            crate::plan::MergePlanActionKind::Delete | crate::plan::MergePlanActionKind::DoNothing => {}
        }
    }
    push_unique(&mut output, marker_expr);
    if partitioned
        && let Some(slot) = m.rowid_slot
        && let Some(rowid) = vars.get(slot as usize)
    {
        // PG `add_row_identity_columns`: partitioned MERGE targets with live partitions also carry `tableoid`.
        if has_members
            && let ExprKind::Column(c) = &rowid.kind
        {
            push_unique(&mut output, &BoundExpr::column(0, c.rt_index, crate::build_dml::TABLEOID_ATTNUM, TypeId::OID));
        }
        push_unique(&mut output, rowid);
    }
    let mut join_cols: Vec<BoundExpr> = Vec::new();
    if let Some(on) = &spec.on_condition {
        collect_expr(on, &mut join_cols, false);
    }
    Some((output, join_cols, partitioned))
}

/// Filter `merge_out` / `join_cols` to columns exposed by `child.vars`. Partitioned targets place
/// join key columns before row-identity columns (`tableoid`, `ctid`); non-partitioned targets keep
/// `merge_out` order (target `ctid` first).
pub(in super::super) fn merge_child_output(child: &PlanNode, merge_out: &[BoundExpr], join_cols: &[BoundExpr], partitioned: bool) -> Vec<BoundExpr> {
    let mut out = Vec::new();
    let child_has = |e: &BoundExpr| {
        child.vars.contains(e)
            || matches!(&e.kind, ExprKind::Column(c) if c.levels_up == 0 && c.attnum == 0
                && child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum > 0)))
            || matches!(&e.kind, ExprKind::Column(c) if c.attnum == crate::build_dml::TABLEOID_ATTNUM
                && child.vars.iter().any(|v| matches!(&v.kind, ExprKind::Column(vc) if vc.levels_up == 0 && vc.rt_index == c.rt_index && vc.attnum == crate::planner::ROWID_ATTNUM)))
    };
    let ordered: Vec<&BoundExpr> = if partitioned {
        join_cols.iter().chain(merge_out).collect()
    } else {
        merge_out.iter().chain(join_cols).collect()
    };
    for e in ordered {
        if child_has(e) && !out.contains(e) {
            out.push(e.clone());
        }
    }
    out
}
