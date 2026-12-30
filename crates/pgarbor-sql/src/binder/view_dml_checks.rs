//! Updatability checks, WITH CHECK OPTION / view qual collection, and privilege retargeting for view DML.
use pgarbor_catalog::model::{acl_mode, RelKind};
use pgarbor_common::{PgError, Result, SqlState};

use super::insert_base_mod;
use super::super::context::Binder;
use super::super::target_table::{build_target_table, DmlKind};
use super::{shift_rt, view_relation, ViewInfo};
use crate::ir::{BoolExpr, BoolOp, BoundExpr, ExprKind, RangeEntry, RangeKind, RulePrivilege, TargetTable, TargetWco, WcoKind};

/// SQLSTATE 55000 `object_not_in_prerequisite_state`.
const NOT_IN_PREREQUISITE_STATE: SqlState = SqlState(*b"55000");

/// PG `error_view_not_updatable` for a view whose only INSTEAD rules are conditional.
pub fn conditional_rule_error(kind: DmlKind, view: &str) -> PgError {
    view_error(kind, false, view, "Views with conditional DO INSTEAD rules are not automatically updatable.")
}

/// PG `error_view_not_updatable`.
pub(super) fn view_error(kind: DmlKind, merge: bool, view: &str, detail: &str) -> PgError {
    let (msg, hint) = match (kind, merge) {
        (DmlKind::Insert | DmlKind::Copy, false) => (
            format!("cannot insert into view \"{view}\""),
            "To enable inserting into the view, provide an INSTEAD OF INSERT trigger or an unconditional ON INSERT DO INSTEAD rule.",
        ),
        (DmlKind::Update, false) => (
            format!("cannot update view \"{view}\""),
            "To enable updating the view, provide an INSTEAD OF UPDATE trigger or an unconditional ON UPDATE DO INSTEAD rule.",
        ),
        (DmlKind::Delete, false) => (
            format!("cannot delete from view \"{view}\""),
            "To enable deleting from the view, provide an INSTEAD OF DELETE trigger or an unconditional ON DELETE DO INSTEAD rule.",
        ),
        (DmlKind::Insert | DmlKind::Copy, true) => (
            format!("cannot insert into view \"{view}\""),
            "To enable inserting into the view using MERGE, provide an INSTEAD OF INSERT trigger.",
        ),
        (DmlKind::Update, true) => (
            format!("cannot update view \"{view}\""),
            "To enable updating the view using MERGE, provide an INSTEAD OF UPDATE trigger.",
        ),
        (DmlKind::Delete, true) => (
            format!("cannot delete from view \"{view}\""),
            "To enable deleting from the view using MERGE, provide an INSTEAD OF DELETE trigger.",
        ),
    };
    PgError::new(NOT_IN_PREREQUISITE_STATE, msg).with_detail(detail).with_hint(hint)
}

fn column_error(kind: DmlKind, col: &str, view: &str, detail: &str) -> PgError {
    let msg = match kind {
        DmlKind::Insert | DmlKind::Copy => format!("cannot insert into column \"{col}\" of view \"{view}\""),
        DmlKind::Update => format!("cannot update column \"{col}\" of view \"{view}\""),
        DmlKind::Delete => format!("cannot delete from column \"{col}\" of view \"{view}\""),
    };
    PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg).with_detail(detail)
}

/// The rewriter's checks for a statement of `kind` modifying the OUTER view attnums `modified`.
/// `merge`: the statement is a MERGE (hint wording); then `kinds` lists every action kind.
pub fn check_updatable(info: &ViewInfo, kinds: &[DmlKind], merge: bool, modified: &[i16]) -> Result<()> {
    let check_cols = kinds.iter().any(|k| matches!(k, DmlKind::Insert | DmlKind::Update | DmlKind::Copy));
    let mut cols: Vec<i16> = modified.to_vec();
    for (depth, level) in info.levels.iter().enumerate() {
        if let Some(d) = level.stmt_detail {
            let k = kinds.first().copied().unwrap_or(DmlKind::Update);
            return Err(view_error(k, merge, &level.view_name, d));
        }
        if check_cols && !level.has_updatable_col {
            let k = kinds.iter().copied().find(|k| *k != DmlKind::Delete).unwrap_or(DmlKind::Update);
            return Err(view_error(k, merge, &level.view_name, "Views that have no updatable columns are not automatically updatable."));
        }
        // An INSERT also writes the columns that a view underneath has a default for.
        if depth > 0 && kinds.contains(&DmlKind::Insert) {
            for a in &level.default_cols {
                if !cols.contains(a) {
                    cols.push(*a);
                }
            }
        }
        let mut next: Vec<i16> = Vec::with_capacity(cols.len());
        for a in &cols {
            let idx = usize::try_from(*a).ok().and_then(|x| x.checked_sub(1)).unwrap_or(usize::MAX);
            if let Some(Some(d)) = level.col_details.get(idx) {
                let name = level.col_names.get(idx).cloned().unwrap_or_default();
                let k = kinds.iter().copied().find(|k| *k != DmlKind::Delete).unwrap_or(DmlKind::Update);
                if merge {
                    return Err(PgError::new(
                        SqlState::FEATURE_NOT_SUPPORTED,
                        format!("cannot merge into column \"{name}\" of view \"{}\"", level.view_name),
                    )
                    .with_detail(*d));
                }
                return Err(column_error(k, &name, &level.view_name, d));
            }
            if let Some(Some(m)) = level.col_map.get(idx) {
                next.push(*m);
            }
        }
        cols = next;
    }
    Ok(())
}

/// The WITH CHECK OPTIONs of the view chain (PG `rewriteTargetView`: innermost first), over rt 1.
pub fn view_wcos(info: &ViewInfo) -> Vec<TargetWco> {
    let mut out: Vec<TargetWco> = Vec::new();
    let mut cascaded = false;
    for level in &info.levels {
        let has = level.check_option.is_some() || cascaded;
        if level.check_option.as_deref() == Some("cascaded") {
            cascaded = true;
        }
        if has && (cascaded || level.qual.is_some()) {
            let expr = level.qual.clone().unwrap_or_else(|| BoundExpr::bool_const(true));
            out.insert(0, TargetWco { kind: WcoKind::ViewCheck, relname: level.view_name.clone(), polname: None, expr });
        }
    }
    out
}

/// What the existing row of an `ON CONFLICT DO UPDATE` must satisfy: every view's condition, innermost
/// first, with or without a check option.
pub(super) fn view_conflict_wcos(info: &ViewInfo) -> impl Iterator<Item = TargetWco> + '_ {
    info.levels.iter().rev().filter_map(|level| {
        let expr = level.qual.clone()?;
        Some(TargetWco { kind: WcoKind::ViewConflict, relname: level.view_name.clone(), polname: None, expr })
    })
}

/// The conditions of the views, over rt `rt`.
#[derive(Default)]
pub(super) struct ViewQuals {
    /// Those of `security_barrier` views, one for each security level: that of an outer view comes after
    /// those of the views underneath.
    pub(super) barrier: Vec<BoundExpr>,
    /// Those of the other views, outermost first. They belong to the WHERE clause of the statement.
    pub(super) plain: Vec<BoundExpr>,
}

pub(super) fn view_quals(info: &ViewInfo, rt: u32) -> Result<ViewQuals> {
    let mut out = ViewQuals::default();
    for level in &info.levels {
        let Some(q) = &level.qual else { continue };
        let q = shift_rt(q.clone(), rt)?;
        if level.barrier {
            out.barrier.insert(0, q);
        } else {
            out.plain.push(q);
        }
    }
    Ok(out)
}

pub(super) fn and_all(mut parts: Vec<BoundExpr>) -> Option<BoundExpr> {
    match parts.len() {
        0 => None,
        1 => parts.pop(),
        _ => Some(BoundExpr::new(
            ExprKind::Bool(Box::new(BoolExpr { op: BoolOp::And, args: parts })),
            pgarbor_types::TypeId::BOOL,
        )),
    }
}

/// Base `TargetTable` with the column defaults of every view on the way moved onto the base columns.
pub(super) fn base_target(b: &mut Binder, info: &ViewInfo, view_tt: &TargetTable, bind_defaults: bool, skip_id: bool) -> Result<TargetTable> {
    // A view with no base table is not automatically updatable; modifying MERGE actions are rejected
    // with 55000 in `rewrite_merge` before reaching here. In PG 18.7 (`rewriteHandler.c:2581-2585,3219`),
    // a DO NOTHING-only MERGE skips `rewriteTargetView` and succeeds, which needs a non-triggered view
    // target that PGArbor's planner (`build_merge.rs`) cannot read yet.
    let base_oid = info.base.ok_or_else(|| PgError::unimplemented("SQL-25", "a MERGE into a view that has no base table"))?;
    let env = b.env;
    let base = env.snapshot().relation(base_oid).ok_or_else(|| PgError::internal("view base table vanished"))?;
    let mut tt = build_target_table(b, base, bind_defaults)?;
    if base.kind == RelKind::View {
        tt.check_as = info.levels.last().and_then(|l| l.runs_as);
    }
    // The outermost view that has a default for a column decides it.
    if bind_defaults {
        for (depth, level) in info.levels.iter().enumerate().skip(1).rev() {
            if !level.default_cols.is_empty() {
                let view = view_relation(b, level.view_oid)?;
                let inner = build_target_table(b, view, true)?;
                insert_base_mod::overlay_defaults(&mut tt, info, depth, &inner, skip_id);
            }
        }
    }
    insert_base_mod::overlay_defaults(&mut tt, info, 0, view_tt, skip_id);
    Ok(tt)
}

/// Privileges of a statement retargeted from a view to `tt` (PG `rewriteTargetView`): the role that runs
/// it needs them on that view, and the owner of each view (the caller for `security_invoker`) needs the
/// same ones on the relation below, where reading takes every column the view selects. `writes` holds the
/// privileges for writing with the view attnums they cover; `entry` is the target's range entry.
pub(super) fn require_levels(info: &ViewInfo, tt: &mut TargetTable, entry: Option<&mut RangeEntry>, mut writes: Vec<(u32, Vec<i16>)>) -> Result<()> {
    let entry = entry.ok_or_else(|| PgError::internal("view DML: target range entry missing"))?;
    if entry.access.select {
        writes.push((acl_mode::SELECT, std::mem::take(&mut entry.access.select_cols)));
    }
    // The base relation is read as the innermost view reads it, whatever the statement says of the view.
    if let (RangeKind::Relation { only, .. }, Some(level)) = (&mut entry.kind, info.levels.last()) {
        *only = level.from_only;
    }
    let mut check_as = entry.access.check_as;
    for level in &info.levels {
        for (mode, columns) in &mut writes {
            tt.requires.push(RulePrivilege { table: level.view_oid, mode: *mode, columns: columns.clone(), check_as });
            *columns = if *mode == acl_mode::SELECT {
                level.read_cols.clone()
            } else {
                let below = |a: &i16| usize::try_from(*a - 1).ok().and_then(|i| level.col_map.get(i).copied().flatten());
                columns.iter().filter_map(below).collect()
            };
        }
        check_as = level.runs_as;
    }
    // The target is now the relation of the innermost view's query, under the name it has there.
    if let Some(level) = info.levels.last() {
        entry.alias.clone_from(&level.from_alias);
    }
    entry.access.check_as = check_as;
    entry.access.select_cols = writes.pop().filter(|_| entry.access.select).map(|(_, read)| read).unwrap_or_default();
    tt.check_as = check_as;
    Ok(())
}

pub(super) fn range_entry(range_table: &mut [RangeEntry], rt: u32) -> Option<&mut RangeEntry> {
    range_table.get_mut((rt as usize).wrapping_sub(1))
}

pub(super) fn map_attnum(info: &ViewInfo, a: i16) -> Result<i16> {
    info.base_attnum(a).ok_or_else(|| PgError::internal("view column is not updatable"))
}

/// `SetToDefault{view attnum}` -> `SetToDefault{base attnum}` inside `e`.
pub(super) fn map_defaults(info: &ViewInfo, e: BoundExpr) -> Result<BoundExpr> {
    e.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        if let ExprKind::SetToDefault { attnum } = &x.kind {
            let a = map_attnum(info, *attnum)?;
            return Ok(BoundExpr::new(ExprKind::SetToDefault { attnum: a }, x.ty));
        }
        Ok(x)
    })
}
