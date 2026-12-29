//! Helpers for overlaying view column defaults onto the base target table during INSERT binding.

use super::*;

/// Move the column defaults of the view at `level` onto the base columns.
pub(super) fn overlay_defaults(tt: &mut TargetTable, info: &ViewInfo, level: usize, view_tt: &TargetTable, skip_id: bool) {
    for vc in view_tt.columns.iter().filter(|c| !c.dropped) {
        if let (Some(d), Some(ba)) = (&vc.default, info.base_attnum_from(level, vc.attnum))
            && let Some(bc) = tt.columns.iter_mut().find(|c| c.attnum == ba)
            && !(skip_id && bc.identity.is_some()) {
                bc.default = Some(d.clone());
            }
    }
}

/// For `evaluate_then_fold` on a view target: the view chain, its effective base `TargetTable`
/// (with defaults overlaid from innermost to outermost), and which base attnums have a non-NULL
/// default on any view level; `None` when the view takes the statement as written or is not auto-updatable.
pub(in super::super) fn insert_base(b: &mut Binder, view_tt: &TargetTable) -> Result<Option<(ViewInfo, TargetTable, Vec<i16>)>> {
    let view = view_relation(b, view_tt.oid)?.clone();
    if super::super::rule_rewrite::takes_view_as_written(b, &view, DmlKind::Insert) {
        return Ok(None);
    }
    let info = analyze_view(b, &view, Some(DmlKind::Insert))?;
    if info.base.is_none() {
        return Ok(None);
    }
    let role = b.env.replica_role();
    for level in &info.levels {
        if super::super::rule_rewrite::has_conditional_instead_rule(view_relation(b, level.view_oid)?, DmlKind::Insert, role) {
            return Ok(None);
        }
    }
    let base_oid = info.base.ok_or_else(|| PgError::internal("view base vanished"))?;
    let base = b.env.snapshot().relation(base_oid).ok_or_else(|| PgError::internal("view base table vanished"))?;
    let mut tt = build_target_table(b, base, true)?;
    let mut view_defs = Vec::new();
    let mark = |defs: &mut Vec<i16>, tt: &mut TargetTable, level: usize, vtt: &TargetTable| {
        for vc in vtt.columns.iter().filter(|c| !c.dropped) {
            if let (Some(d), Some(ba)) = (&vc.default, info.base_attnum_from(level, vc.attnum))
                && let Some(bc) = tt.columns.iter_mut().find(|c| c.attnum == ba)
            {
                bc.default = Some(d.clone());
                if !defs.contains(&ba) { defs.push(ba); }
            }
        }
    };
    if base.kind == RelKind::View { tt.check_as = info.levels.last().and_then(|l| l.runs_as); }
    for (depth, level) in info.levels.iter().enumerate().skip(1).rev() {
        if !level.default_cols.is_empty() {
            let v = view_relation(b, level.view_oid)?;
            let inner = build_target_table(b, v, true)?;
            mark(&mut view_defs, &mut tt, depth, &inner);
        }
    }
    mark(&mut view_defs, &mut tt, 0, view_tt);
    Ok(Some((info, tt, view_defs)))
}
