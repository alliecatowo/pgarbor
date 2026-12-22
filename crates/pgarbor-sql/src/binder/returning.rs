//! RETURNING of INSERT, UPDATE, DELETE and MERGE. PG references: `analyze.c` (`transformReturningClause`,
//! `addNSItemForReturning`), `rewriteManip.c` (`ReplaceReturningVarsFromTargetList`: `ReturningExpr`).
//!
//! The list is bound in the statement's own scope, where a bare target column is the row as stored (the
//! deleted row for DELETE). The rows before and after the change are the pseudo relations `old` and `new`,
//! or the aliases of `RETURNING WITH (OLD AS o, NEW AS n)`: range entries that describe the target table
//! once more (`PseudoRelation::{Old, New}`, never scanned) with a namespace item for qualified references only.
//! A statement whose list does not read them gets no such entries.
//!
//! A row that does not exist (`old` of an INSERT, `new` of a DELETE) reads as NULL: its columns, its whole-row
//! value and also expressions behind it (columns of a view, virtual generated columns), which are therefore
//! guarded by the row's `tableoid`: that is NULL only for a missing row.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::TypeId;
use sqlparser::ast::{SelectItem, Spanned};

use super::context::{Binder, ExprCtx};
use super::rule_walk::walk_expr;
use super::scope::add_range_entry;
use super::target::bind_target_list;
use crate::diag::{self, ExprClause};
use crate::ir::{
    AccessNeeded, BoundExpr, CaseArm, CaseExpr, ColumnOrigin, ExprKind, NullTest, PseudoRelation, RangeKind, TargetEntry,
};
use crate::parser_returning::split_options;

/// `tableoid` system column attnum.
const TABLEOID_ATTNUM: i16 = -6;

/// A bound RETURNING list.
#[derive(Debug, Default)]
pub struct BoundReturning {
    pub items: Vec<TargetEntry>,
    /// Range-table indexes of the `old` and `new` rows; 0 when the list reads neither.
    pub old_rt: u32,
    pub new_rt: u32,
}

/// Bind a RETURNING list in the current (DML) scope; `target_rt` is the target's range entry.
pub fn bind_returning(b: &mut Binder, items: Option<&[SelectItem]>, target_rt: u32) -> Result<BoundReturning> {
    let Some(items) = items else { return Ok(BoundReturning::default()) };
    let (options, items) = split_options(items);
    let (mut old_rt, mut new_rt) = (0, 0);
    for option in &options {
        let pos = b.pos_span(option.keyword.span);
        let (rt, which, keyword) = if option.is_old() {
            (&mut old_rt, PseudoRelation::Old, "OLD")
        } else {
            (&mut new_rt, PseudoRelation::New, "NEW")
        };
        if *rt != 0 {
            let e = PgError::new(SqlState::SYNTAX_ERROR, format!("{keyword} cannot be specified multiple times"));
            return Err(diag::with_position(e, pos));
        }
        let alias = b.ident(option.alias);
        if names_relation(b, &alias)? {
            return Err(diag::duplicate_alias(&alias, pos));
        }
        *rt = add_row_version(b, target_rt, alias, which)?;
    }
    // Without an alias of its own a row version has its default name, unless a relation has it.
    if old_rt == 0 && !names_relation(b, "old")? {
        old_rt = add_row_version(b, target_rt, "old".to_string(), PseudoRelation::Old)?;
    }
    if new_rt == 0 && !names_relation(b, "new")? {
        new_rt = add_row_version(b, target_rt, "new".to_string(), PseudoRelation::New)?;
    }

    let first_pos = items.first().and_then(|item| b.pos_span(item.span()));
    let srf_before = b.scope()?.has_target_srfs;
    let items = bind_target_list(b, items, ExprCtx::returning(), false)?;
    if !srf_before && b.scope()?.has_target_srfs {
        return Err(diag::srf_not_allowed(ExprClause::Other("RETURNING"), None));
    }
    let mut items = items;
    // A list of only `*` over a relation without columns (PG `transformReturningClause`).
    if items.is_empty() {
        let e = PgError::new(SqlState::SYNTAX_ERROR, "RETURNING must have at least one column");
        return Err(diag::with_position(e, first_pos));
    }
    let read = version_reads(&mut items, &[old_rt, new_rt])?;
    // Aliases the statement declares stay in its stored definition even when nothing reads them.
    let renamed = options.iter().any(|o| b.ident(o.alias) != if o.is_old() { "old" } else { "new" });
    let used = close_row_versions(b, target_rt, &[old_rt, new_rt], read, renamed)?;
    Ok(if used { BoundReturning { items, old_rt, new_rt } } else { BoundReturning { items, old_rt: 0, new_rt: 0 } })
}

/// A relation of the statement (not of an enclosing query) can be referenced as `name`.
fn names_relation(b: &Binder, name: &str) -> Result<bool> {
    Ok(b.scope()?.namespace.iter().any(|item| item.rel_visible && item.alias.as_deref() == Some(name)))
}

/// Add the range entry and the namespace item of one row version of the target.
fn add_row_version(b: &mut Binder, target_rt: u32, alias: String, which: PseudoRelation) -> Result<u32> {
    let missing = || PgError::internal("binder: RETURNING without a target relation");
    let scope = b.scope()?;
    let mut entry = (target_rt as usize).checked_sub(1).and_then(|i| scope.range_table.get(i)).cloned().ok_or_else(missing)?;
    let mut item = scope.namespace.iter().find(|item| item.rt_index == Some(target_rt)).cloned().ok_or_else(missing)?;
    let table = match &mut entry.kind {
        RangeKind::Relation { oid, pseudo, .. } => {
            *pseudo = Some(which);
            *oid
        }
        _ => return Err(missing()),
    };
    entry.alias = alias.clone();
    entry.visible = false;
    entry.access = AccessNeeded::default();
    let rt = add_range_entry(b, entry)?;
    item.alias = Some(alias);
    item.schema = None;
    item.rt_index = Some(rt);
    item.rel_visible = true;
    item.cols_visible = false;
    for (i, col) in item.columns.iter_mut().enumerate() {
        if col.dropped {
            continue;
        }
        // Outer references inside a sub-query column are moved to the row version too.
        let mut expr = std::mem::replace(&mut col.expr, BoundExpr::bool_const(false));
        walk_expr(&mut expr, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == depth && c.rt_index == target_rt {
                    c.rt_index = rt;
                }
            }
            Ok(false)
        })?;
        col.expr = if matches!(expr.kind, ExprKind::Column(_)) {
            expr
        } else {
            let guarded = null_unless_row(expr, rt);
            if item.view.is_none() {
                let attnum = i16::try_from(i + 1).map_err(|_| PgError::internal("binder: too many columns"))?;
                b.scope_mut()?.virtual_origins.push((guarded.clone(), ColumnOrigin { table, attnum }));
            }
            guarded
        };
    }
    b.scope_mut()?.namespace.push(item);
    Ok(rt)
}

/// What the list reads of the row versions `rts`, sub-queries included.
fn version_reads(items: &mut [TargetEntry], rts: &[u32]) -> Result<AccessNeeded> {
    let mut read = AccessNeeded::default();
    for item in items {
        walk_expr(&mut item.expr, 0, &mut |e, depth| {
            if let ExprKind::Column(c) = &e.kind {
                if c.levels_up == depth && c.rt_index != 0 && rts.contains(&c.rt_index) {
                    read.select = true;
                    if c.attnum != 0 {
                        read.select_cols.push(c.attnum);
                    }
                }
            }
            Ok(false)
        })?;
    }
    Ok(read)
}

/// `expr` when row `rt` exists, else NULL.
pub(super) fn null_unless_row(expr: BoundExpr, rt: u32) -> BoundExpr {
    let ty = expr.ty;
    let identity = BoundExpr::column(0, rt, TABLEOID_ATTNUM, TypeId::OID);
    let missing = NullTest { arg: identity, is_null: true, row_semantics: false };
    let cond = BoundExpr::new(ExprKind::NullTest(Box::new(missing)), TypeId::BOOL);
    let case = CaseExpr {
        arg: None,
        arms: vec![CaseArm { cond, result: BoundExpr::null(ty) }],
        default: Some(Box::new(expr)),
    };
    BoundExpr::new(ExprKind::Case(Box::new(case)), ty)
}

/// Take the row versions out of the namespace once the list is bound, and out of the range table when nothing
/// reads them. What was read of them counts as read from the target. Returns whether they are kept: read, or `declared` under other names.
fn close_row_versions(
    b: &mut Binder,
    target_rt: u32,
    rts: &[u32],
    mut read: AccessNeeded,
    declared: bool,
) -> Result<bool> {
    let scope = b.scope_mut()?;
    scope.namespace.retain(|item| !item.rt_index.is_some_and(|rt| rts.contains(&rt)));
    let added = rts.iter().filter(|rt| **rt != 0).count();
    for rt in rts.iter().filter(|rt| **rt != 0) {
        let entry = scope
            .range_table
            .get_mut(*rt as usize - 1)
            .ok_or_else(|| PgError::internal("binder: RETURNING row version vanished"))?;
        let access = std::mem::take(&mut entry.access);
        read.select |= access.select;
        read.select_cols.extend(access.select_cols);
    }
    if !read.select {
        if declared {
            return Ok(true);
        }
        let keep = scope.range_table.len() - added;
        scope.range_table.truncate(keep);
        return Ok(false);
    }
    if let Some(target) = scope.range_table.get_mut((target_rt as usize).saturating_sub(1)) {
        target.access.select = true;
        for attnum in read.select_cols {
            if !target.access.select_cols.contains(&attnum) {
                target.access.select_cols.push(attnum);
            }
        }
        target.access.select_cols.sort_unstable();
    }
    Ok(true)
}
