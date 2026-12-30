//! Rewriting INSERT / UPDATE / DELETE / MERGE statements from an updatable view onto its base table.
use pgarbor_catalog::model::{acl_mode, RelKind};
use pgarbor_common::{PgError, Result, SqlState};

use super::checks_mod::{
    and_all, base_target, check_updatable, map_attnum, map_defaults, range_entry, require_levels, view_conflict_wcos,
    view_error, view_quals, view_wcos,
};
use super::super::context::Binder;
use super::super::from::relation_range_entry;
use super::super::target_table::DmlKind;
use super::{analyze_view, nested_view_col_err, view_chain, view_relation, ViewInfo};
use crate::ir::{
    ArbiterSpec, Assignment, BoundDelete, BoundExpr, BoundInsert, BoundUpdate, ConflictAction, ExprKind, InsertSource,
    PseudoRelation, RangeKind, RowExpr, TargetTable,
};

/// What an `ON CONFLICT DO UPDATE` writes.
struct Arbitration {
    assigned: Vec<i16>,
}

fn arbitration(ins: &BoundInsert) -> Option<Arbitration> {
    match &ins.on_conflict.as_ref()?.action {
        ConflictAction::DoUpdate { assignments, .. } => Some(Arbitration {
            assigned: assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect(),
        }),
        ConflictAction::DoNothing => None,
    }
}

/// Expand whole-row refs to `rt` into a `Row` of the view's columns for [`substitute_view_columns`].
fn expand_whole_rows(info: &ViewInfo, cols: &[pgarbor_catalog::model::Column], expr: &mut BoundExpr, rt: u32) -> Result<()> {
    super::super::rule_walk::walk_expr(expr, 0, &mut |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        if !matches!(&e.kind, ExprKind::Column(c) if c.levels_up == depth && c.rt_index == rt && c.attnum == 0) {
            return Ok(false);
        }
        let mut args = Vec::with_capacity(info.col_exprs.len());
        let mut names = Vec::with_capacity(cols.len());
        for (i, (col_expr, col)) in info.col_exprs.iter().zip(cols).enumerate() {
            names.push(col.name.clone());
            match col_expr {
                Some(c) => args.push(BoundExpr::column(depth, rt, (i + 1) as i16, c.ty)),
                None if col.dropped => args.push(BoundExpr::null(col.type_id)),
                None => return Err(nested_view_col_err()),
            }
        }
        let row = RowExpr { args, names, explicit_cast: false, join_alias: None, version: None };
        *e = BoundExpr::new(ExprKind::Row(Box::new(row)), e.ty);
        Ok(true)
    })
}

/// Replace refs to view columns of `rt` at any depth with the underlying base-table expressions.
fn substitute_view_columns(info: &ViewInfo, cols: &[pgarbor_catalog::model::Column], expr: &mut BoundExpr, rt: u32) -> Result<()> {
    super::super::rule_walk::walk_expr(expr, 0, &mut |e: &mut BoundExpr, depth: u32| -> Result<bool> {
        let ExprKind::Column(c) = &e.kind else { return Ok(false) };
        if c.levels_up != depth || c.rt_index != rt || c.attnum < 1 { return Ok(false); }
        let idx = (c.attnum as usize).checked_sub(1);
        let Some(mut column) = idx.and_then(|i| info.col_exprs.get(i).cloned().flatten()) else {
            if idx.and_then(|i| cols.get(i)).is_some_and(|c| c.dropped) { *e = BoundExpr::null(e.ty); return Ok(true); }
            return Err(nested_view_col_err());
        };
        super::super::rule_walk::walk_expr(&mut column, 0, &mut |inner: &mut BoundExpr, sub_depth: u32| -> Result<bool> {
            if let ExprKind::Column(c) = &mut inner.kind && c.levels_up >= sub_depth {
                if c.levels_up == sub_depth && c.rt_index == 1 { c.rt_index = rt; }
                c.levels_up += depth;
            }
            Ok(false)
        })?;
        *e = column;
        Ok(true)
    })
}

/// Move `ON CONFLICT` of an INSERT through a view onto the base table (PG `rewriteTargetView`): the
/// inference columns, the SET targets and the `excluded` references name view columns. References to the
/// existing row are already bound to base columns.
fn rewrite_on_conflict(
    b: &mut Binder,
    info: &ViewInfo,
    view_columns: &[pgarbor_catalog::model::Column],
    base: &TargetTable,
    ins: &mut BoundInsert,
) -> Result<()> {
    let Some(oc) = ins.on_conflict.as_mut() else { return Ok(()) };
    if let ArbiterSpec::Inferred { elements, predicate, quals } = &mut oc.arbiter.spec {
        // The inference elements and predicate were bound over the view's columns (rt 1).
        let mut attnums: Vec<i16> = Vec::with_capacity(elements.len());
        let mut exprs: Vec<BoundExpr> = Vec::new();
        for element in elements.iter_mut() {
            substitute_view_columns(info, view_columns, element, 1)?;
            match &element.kind {
                ExprKind::Column(c) if c.levels_up == 0 && c.attnum >= 1 => {
                    if !attnums.contains(&c.attnum) {
                        attnums.push(c.attnum);
                    }
                }
                _ => {
                    if !exprs.contains(element) {
                        exprs.push(element.clone());
                    }
                }
            }
        }
        if let Some(predicate) = predicate.as_mut() {
            substitute_view_columns(info, view_columns, predicate, 1)?;
        }
        attnums.sort_unstable();
        oc.arbiter.indexes = super::super::on_conflict::match_arbiters(b, base, &attnums, &exprs, predicate.as_ref(), (elements, quals))?;
    }
    let excluded_rt = oc.excluded_rt;
    let ConflictAction::DoUpdate { assignments, where_ } = &mut oc.action else { return Ok(()) };
    let to_base = |mut e: BoundExpr| -> Result<BoundExpr> {
        expand_whole_rows(info, view_columns, &mut e, excluded_rt)?;
        substitute_view_columns(info, view_columns, &mut e, excluded_rt)?;
        Ok(e)
    };
    for a in assignments.iter_mut() {
        let v = std::mem::replace(&mut a.value, BoundExpr::bool_const(false));
        a.value = to_base(v)?;
    }
    map_assignments(info, assignments)?;
    if let Some(w) = where_.take() {
        *where_ = Some(to_base(w)?);
    }
    // `excluded` holds a proposed base-table row.
    let env = b.env;
    let rel = env.snapshot().relation(base.oid).ok_or_else(|| PgError::internal("view base table vanished"))?;
    let mut entry = relation_range_entry(b, rel, Some("excluded"), false)?;
    if let RangeKind::Relation { pseudo, .. } = &mut entry.kind {
        *pseudo = Some(PseudoRelation::Excluded);
    }
    let slot = (excluded_rt as usize).checked_sub(1).and_then(|i| ins.range_table.get_mut(i));
    *slot.ok_or_else(|| PgError::internal("binder: excluded range entry missing"))? = entry;
    Ok(())
}

/// INSERT into a view (module docs).
pub fn rewrite_insert(b: &mut Binder, ins: &mut BoundInsert) -> Result<()> {
    let view = view_relation(b, ins.target.oid)?.clone();
    let info = analyze_view(b, &view, Some(DmlKind::Insert))?;
    super::super::rule_rewrite::check_auto_update(b, &info, DmlKind::Insert)?;
    // Columns the statement writes: supplied ones and omitted ones that have a view default.
    let mut modified: Vec<i16> = ins.columns.clone();
    for c in ins.target.live_columns() {
        if !modified.contains(&c.attnum) && c.default.is_some() {
            modified.push(c.attnum);
        }
    }
    let mut kinds = vec![DmlKind::Insert];
    let do_update = arbitration(ins).is_some();
    if let Some(Arbitration { assigned, .. }) = arbitration(ins) {
        kinds.push(DmlKind::Update);
        modified.extend(assigned);
    }
    check_updatable(&info, &kinds, false, &modified)?;
    let mut tt = base_target(b, &info, &ins.target, true, ins.overriding == Some(crate::ir::Overriding::User))?;
    tt.wco = view_wcos(&info);
    if do_update {
        tt.wco.extend(view_conflict_wcos(&info));
    }
    let mut writes = vec![(acl_mode::INSERT, ins.columns.clone())];
    if let Some(Arbitration { assigned }) = arbitration(ins) {
        writes.push((acl_mode::UPDATE, assigned));
    }
    require_levels(&info, &mut tt, ins.range_table.first_mut(), writes)?;
    rewrite_on_conflict(b, &info, &view.columns, &tt, ins)?;
    let mut cols = Vec::with_capacity(ins.columns.len());
    // The view's own default of each written column: it is the value `DEFAULT` stands for.
    let mut view_defaults = Vec::with_capacity(ins.columns.len());
    for a in &ins.columns {
        cols.push(map_attnum(&info, *a)?);
        view_defaults.push(ins.target.column(*a).and_then(|c| c.default.clone()));
    }
    check_distinct_base_columns(b, &info, &cols)?;
    ins.columns = cols;
    if let InsertSource::Values(rows) = &mut ins.source {
        for row in rows.iter_mut() {
            for cell in row.iter_mut() {
                let e = std::mem::replace(cell, BoundExpr::bool_const(false));
                *cell = map_defaults(&info, e)?;
            }
            // The base table's identity / generated column rules apply to what the view passes down.
            if row.len() == ins.columns.len() {
                for ((cell, attnum), view_default) in row.iter_mut().zip(ins.columns.iter()).zip(&view_defaults) {
                    // A view default is a supplied value to the column underneath, which may refuse it.
                    if let (ExprKind::SetToDefault { .. }, Some(value)) = (&cell.kind, view_default) {
                        super::super::insert::bind_value_cell(&tt, *attnum, value.clone(), ins.overriding)?;
                    }
                    let e = std::mem::replace(cell, BoundExpr::bool_const(false));
                    *cell = super::super::insert::bind_value_cell(&tt, *attnum, e, ins.overriding)?;
                }
            }
        }
    }
    ins.target = tt;
    Ok(())
}

/// PG `rewriteTargetListIU`: view columns that write one base column are a repeated assignment, reported
/// under the base column's name (the target list is by then in terms of the base table).
fn check_distinct_base_columns(b: &Binder, info: &ViewInfo, base_attnums: &[i16]) -> Result<()> {
    for (i, attnum) in base_attnums.iter().enumerate() {
        if base_attnums[..i].contains(attnum) {
            let name = info
                .base
                .and_then(|oid| b.env.snapshot().relation(oid))
                .and_then(|r| r.columns.iter().find(|c| c.attnum == *attnum))
                .map(|c| c.name.clone())
                .unwrap_or_default();
            return Err(crate::diag::multiple_assignments(&name, None));
        }
    }
    Ok(())
}

fn map_assignments(info: &ViewInfo, assignments: &mut [Assignment]) -> Result<()> {
    for a in assignments.iter_mut() {
        for t in a.targets.iter_mut() {
            t.attnum = map_attnum(info, t.attnum)?;
        }
        let v = std::mem::replace(&mut a.value, BoundExpr::bool_const(false));
        a.value = map_defaults(info, v)?;
    }
    Ok(())
}

/// Resolve `SET column = DEFAULT` against the view itself: unlike an INSERT, which leaves an omitted column to
/// the relation underneath, an UPDATE sets a view column without a default of its own to NULL (PG
/// `rewriteTargetListIU`).
fn resolve_update_defaults(view_tt: &TargetTable, assignments: &mut [Assignment]) -> Result<()> {
    for a in assignments.iter_mut() {
        let v = std::mem::replace(&mut a.value, BoundExpr::bool_const(false));
        a.value = v.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
            let ExprKind::SetToDefault { attnum } = &x.kind else { return Ok(x) };
            let default = view_tt.column(*attnum).and_then(|c| c.default.clone());
            Ok(default.unwrap_or_else(|| BoundExpr::null(x.ty)))
        })?;
    }
    Ok(())
}

/// UPDATE of a view (module docs).
pub fn rewrite_update(b: &mut Binder, upd: &mut BoundUpdate) -> Result<()> {
    let view = view_relation(b, upd.target.oid)?.clone();
    let info = analyze_view(b, &view, Some(DmlKind::Update))?;
    super::super::rule_rewrite::check_auto_update(b, &info, DmlKind::Update)?;
    let modified: Vec<i16> = upd.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
    check_updatable(&info, &[DmlKind::Update], false, &modified)?;
    let mut tt = base_target(b, &info, &upd.target, true, false)?;
    tt.wco = view_wcos(&info);
    let entry = range_entry(&mut upd.range_table, upd.target_rt);
    require_levels(&info, &mut tt, entry, vec![(acl_mode::UPDATE, modified)])?;
    resolve_update_defaults(&upd.target, &mut upd.assignments)?;
    map_assignments(&info, &mut upd.assignments)?;
    let base_targets: Vec<i16> = upd.assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
    check_distinct_base_columns(b, &info, &base_targets)?;
    let quals = view_quals(&info, upd.target_rt)?;
    upd.where_ = and_all(quals.plain.into_iter().chain(upd.where_.take()).collect());
    upd.policies = quals.barrier;
    upd.target = tt;
    Ok(())
}

/// DELETE from a view (module docs).
pub fn rewrite_delete(b: &mut Binder, del: &mut BoundDelete) -> Result<()> {
    let view = view_relation(b, del.target.oid)?.clone();
    let info = analyze_view(b, &view, Some(DmlKind::Delete))?;
    super::super::rule_rewrite::check_auto_update(b, &info, DmlKind::Delete)?;
    check_updatable(&info, &[DmlKind::Delete], false, &[])?;
    let mut tt = base_target(b, &info, &del.target, false, false)?;
    let entry = range_entry(&mut del.range_table, del.target_rt);
    require_levels(&info, &mut tt, entry, vec![(acl_mode::DELETE, Vec::new())])?;
    let quals = view_quals(&info, del.target_rt)?;
    del.where_ = and_all(quals.plain.into_iter().chain(del.where_.take()).collect());
    del.policies = quals.barrier;
    del.target = tt;
    Ok(())
}

/// MERGE into a view (module docs): the view quals restrict the target rows.
pub fn rewrite_merge(b: &mut Binder, m: &mut crate::ir::BoundMerge) -> Result<()> {
    use crate::ir::MergeActionKind;
    let view = view_relation(b, m.target.oid)?.clone();
    // PG refuses a MERGE into a relation with rules before it looks at the view's columns, so the outer view
    // is checked before the chain is analysed; the relations below it are checked after.
    super::super::rule_rewrite::reject_merge(b, view.oid)?;
    // PG refuses a MERGE into any relation of the chain that has rules, the outer view first.
    for level in view_chain(b, &view, None)?.levels {
        super::super::rule_rewrite::reject_merge(b, level.view_oid)?;
    }
    // A view underneath whose triggers carry out every change of the statement takes it, so the chain
    // ends there.
    let changes: Vec<DmlKind> = m
        .whens
        .iter()
        .filter_map(|w| match w.action {
            MergeActionKind::Update { .. } => Some(DmlKind::Update),
            MergeActionKind::Insert { .. } => Some(DmlKind::Insert),
            MergeActionKind::Delete => Some(DmlKind::Delete),
            MergeActionKind::DoNothing => None,
        })
        .collect();
    let first = changes.first().copied();
    let saved = b.merge_kinds.replace(changes);
    let info = analyze_view(b, &view, first);
    b.merge_kinds = saved;
    let info = info?;
    let mut kinds: Vec<DmlKind> = Vec::new();
    let mut modified: Vec<i16> = Vec::new();
    let mut writes: Vec<(u32, Vec<i16>)> = Vec::new();
    for w in &m.whens {
        match &w.action {
            MergeActionKind::Update { assignments } => {
                kinds.push(DmlKind::Update);
                let assigned: Vec<i16> = assignments.iter().flat_map(|a| a.targets.iter().map(|t| t.attnum)).collect();
                modified.extend(&assigned);
                writes.push((acl_mode::UPDATE, assigned));
            }
            MergeActionKind::Insert { columns, .. } => {
                kinds.push(DmlKind::Insert);
                modified.extend(columns.iter().copied());
                writes.push((acl_mode::INSERT, columns.clone()));
            }
            MergeActionKind::Delete => {
                kinds.push(DmlKind::Delete);
                writes.push((acl_mode::DELETE, Vec::new()));
            }
            MergeActionKind::DoNothing => {}
        }
    }
    for level in &info.levels {
        let triggered = |k: &DmlKind| super::super::rule_rewrite::has_instead_of_trigger(b, level.view_oid, *k);
        if !kinds.iter().any(triggered) {
            continue;
        }
        // PG first asks whether the view is updatable at all, for the first action that no trigger takes.
        if let (Some(d), Some(k)) = (level.stmt_detail, kinds.iter().copied().find(|k| !triggered(k))) {
            return Err(view_error(k, true, &level.view_name, d));
        }
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot merge into view \"{}\"", level.view_name))
            .with_detail("MERGE is not supported for views with INSTEAD OF triggers for some actions but not all.")
            .with_hint("To enable merging into the view, either provide a full set of INSTEAD OF triggers or drop the existing INSTEAD OF triggers."));
    }
    // PG rewrites a MERGE once per action: DO NOTHING changes no view, so with only such actions no view
    // needs to be updatable. Otherwise PG reports the first action kind whose view support is missing;
    // DELETE needs no columns.
    if !kinds.is_empty() {
        for level in &info.levels {
            if let Some(d) = level.stmt_detail {
                let k = kinds.first().copied().unwrap_or(DmlKind::Update);
                return Err(view_error(k, true, &level.view_name, d));
            }
        }
        check_updatable(&info, &kinds, true, &modified)?;
    }
    let mut tt = base_target(b, &info, &m.target, true, false)?;
    tt.wco = view_wcos(&info);
    require_levels(&info, &mut tt, range_entry(&mut m.range_table, m.target_rt), writes)?;
    for w in m.whens.iter_mut() {
        match &mut w.action {
            MergeActionKind::Update { assignments } => {
                resolve_update_defaults(&m.target, assignments)?;
                map_assignments(&info, assignments)?;
            }
            MergeActionKind::Insert { columns, values, .. } => {
                for a in columns.iter_mut() {
                    *a = map_attnum(&info, *a)?;
                }
                for v in values.iter_mut() {
                    let e = std::mem::replace(v, BoundExpr::bool_const(false));
                    *v = map_defaults(&info, e)?;
                }
            }
            _ => {}
        }
    }
    let mut quals = view_quals(&info, m.target_rt)?;
    // The triggers of a view underneath take the rows that the other views' conditions leave: those of
    // `security_barrier` views get lost on the way, as in PostgreSQL 18.7 (`rewriteTargetView` hands them to the
    // target's range entry, and `ApplyRetrieveRule` drops them there).
    if view_relation(b, tt.oid)?.kind == RelKind::View {
        quals.barrier.clear();
    }
    quals.barrier.append(&mut quals.plain);
    m.target_quals = quals.barrier;
    // The pseudo `old`/`new` entries keep the VIEW's column numbering; RETURNING through them is not
    // remapped yet.
    m.target = tt;
    Ok(())
}
