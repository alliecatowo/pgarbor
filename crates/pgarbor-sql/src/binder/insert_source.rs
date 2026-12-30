//! INSERT row-source binding, folding, coercing projection, and identity/generated column checks.
use pgarbor_catalog::model::{IdentityKind, RelKind};
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::{registry, TypeId};
use sqlparser::ast::Query;

use super::super::coerce;
use super::super::context::{Binder, BoundArg};
use super::super::insert_target::{self, InsertCol};
use super::super::rule_rewrite;
use super::super::scope::{mark_access, AccessKind};
use super::super::select::{self, QueryCtx};
use super::super::setop;
use crate::diag;
use crate::ir::{
    AccessNeeded, BoundExpr, BoundQuery, BoundSelect, BoundValues, DistinctSpec, ExprKind, FromItem, GroupBy,
    InsertSource, OutputColumn, Overriding, QueryBody, RangeColumn, RangeEntry, RangeKind, TargetColumn, TargetEntry,
    TargetTable,
};

/// SQLSTATE 428C9 (`GENERATED_ALWAYS`): a non-DEFAULT value for an identity ALWAYS or generated column.
const GENERATED_ALWAYS: SqlState = SqlState(*b"428C9");

/// Whether another column is named between two parts of one column, as in `(a[1], b, a[2])`.
pub(super) fn parts_interleaved(used: &[InsertCol]) -> bool {
    used.iter().enumerate().any(|(i, entry)| {
        used[..i].iter().rposition(|p| p.attnum == entry.attnum).is_some_and(|prev| prev + 1 != i)
    })
}

/// VALUES lists as a derived table with one output per entry, under the folding projection: every
/// row's cells are then evaluated in list order before its columns are assembled (PG plans the
/// lists as a VALUES range table entry). For auto-updatable views, DEFAULT resolves through the
/// view chain down to the base table (falling back to coerced NULL).
pub(super) fn evaluate_then_fold(
    b: &mut Binder,
    target: &TargetTable,
    used: &[InsertCol],
    slots: &[Vec<BoundExpr>],
    overriding: Option<Overriding>,
    as_select: bool,
) -> Result<(InsertSource, Vec<i16>)> {
    let view_base = if target.kind == RelKind::View && !b.storing_definition {
        super::super::view_dml::insert_base(b, target)?
    } else {
        None
    };
    let resolve_col = |attnum: i16| -> Result<(&TargetColumn, bool, bool)> {
        let vc = col_of(target, attnum)?;
        match view_base.as_ref().and_then(|(info, tt, defs)| info.base_attnum(attnum).and_then(|ba| Some((tt.column(ba)?, defs.contains(&ba))))) {
            Some((bc, vdef)) => Ok((bc, true, vdef)),
            None => Ok((vc, false, false)),
        }
    };
    // Columns the write computes itself (their cells can only mean DEFAULT) stay out of the source.
    let mut kept: Vec<usize> = Vec::with_capacity(used.len());
    for (i, entry) in used.iter().enumerate() {
        let (col, is_base, has_vdef) = resolve_col(entry.attnum)?;
        let mut computed = true;
        for cells in slots {
            let is_def = matches!(cells[i].kind, ExprKind::SetToDefault { .. });
            if is_base && (!is_def || has_vdef) {
                computed &= matches!(supplied_fate(col, overriding)?, SuppliedFate::UseDefault) || matches!((col.identity, overriding), (Some(IdentityKind::ByDefault), Some(Overriding::User)));
            } else {
                computed &= is_def || matches!(col.identity, Some(IdentityKind::ByDefault)) && overriding == Some(Overriding::User);
            }
        }
        let auto_col = col.generated.is_some()
            || matches!(col.identity, Some(IdentityKind::Always) if overriding != Some(Overriding::System))
            || matches!(col.identity, Some(IdentityKind::ByDefault) if overriding == Some(Overriding::User));
        if !(computed && auto_col) {
            kept.push(i);
        }
    }
    let mut rows: Vec<Vec<BoundExpr>> = Vec::with_capacity(slots.len());
    for cells in slots {
        let mut row = Vec::with_capacity(kept.len());
        for &i in &kept {
            let mut cell = cells[i].clone();
            if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
                let (col, _, _) = resolve_col(used[i].attnum)?;
                cell = match &col.default {
                    Some(default) => default.clone(),
                    // A domain still checks the NULL.
                    None => {
                        let base = TypeId::of(registry::base_type(b.env, col.ty.oid));
                        coerce::coerce_assignment(b, &BoundArg::new(BoundExpr::null(base), None), &col.name, col.ty)?
                    }
                };
            }
            // Two levels down: under the projection, inside its derived table.
            row.push(rule_rewrite::deepen(cell, 2)?);
        }
        rows.push(row);
    }
    let types: Vec<TypeId> = rows.first().map(|r| r.iter().map(|c| c.ty).collect()).unwrap_or_default();
    let output = types.iter().map(|ty| OutputColumn { name: "column".into(), ty: *ty, origin: None }).collect();
    let body = if as_select {
        let mut sel = BoundSelect::empty();
        sel.has_target_srfs = rows.iter().flatten().any(BoundExpr::contains_srf);
        sel.target_list = rows.into_iter().flatten()
            .map(|expr| TargetEntry { expr, name: "column".into(), junk: false, origin: None }).collect();
        QueryBody::Select(Box::new(sel))
    } else {
        QueryBody::Values(BoundValues { rows, types })
    };
    let inner = rule_rewrite::query_of(body, output);
    let entries: Vec<InsertCol> = kept.iter().map(|&i| used[i].clone()).collect();
    let attnums = insert_target::distinct_attnums(&entries);
    let q = coercing_projection(b, inner, target, &entries, &attnums, &vec![None; entries.len()])?;
    Ok((InsertSource::Query(Box::new(q)), attnums))
}

/// One source cell of an entry. A whole column takes the usual identity and generated rules; a part
/// of a column cannot be DEFAULT (PG `transformAssignedExpr`).
pub(in crate::binder) fn bind_entry_cell(target: &TargetTable, entry: &InsertCol, cell: BoundExpr, overriding: Option<Overriding>) -> Result<BoundExpr> {
    if entry.path.is_empty() {
        return bind_value_cell(target, entry.attnum, cell, overriding);
    }
    if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
        return Err(insert_target::default_error(entry));
    }
    let bound = bind_value_cell(target, entry.attnum, cell, overriding)?;
    if matches!(bound.kind, ExprKind::SetToDefault { .. }) {
        return Err(PgError::internal("identity column cannot have subscript or field assignment"));
    }
    Ok(bound)
}

/// The cells of one row, one per distinct target column: the indirected entries of a column fold into
/// one value; a whole column keeps its cell.
pub(in crate::binder) fn fold_cells(
    b: &mut Binder,
    target: &TargetTable,
    used: &[InsertCol],
    attnums: &[i16],
    cells: &[BoundExpr],
) -> Result<Vec<BoundExpr>> {
    let mut out: Vec<BoundExpr> = Vec::with_capacity(attnums.len());
    for &attnum in attnums {
        let col = col_of(target, attnum)?;
        let group: Vec<usize> = (0..used.len()).filter(|&i| used[i].attnum == attnum).collect();
        if let [i] = group.as_slice()
            && used[*i].path.is_empty() {
                out.push(cells[*i].clone());
                continue;
            }
        let parts: Vec<(&InsertCol, BoundExpr)> = group.iter().map(|&i| (&used[i], cells[i].clone())).collect();
        out.push(insert_target::fold(b, col, parts)?);
    }
    Ok(out)
}

/// Query source (`INSERT .. SELECT`, VALUES with extra clauses): the target is hidden from the
/// sub-select; unknown literal outputs take the entry's type; other type differences are bridged by
/// a coercing projection, which also folds indirected entries into their columns.
pub(super) fn bind_query_source(
    b: &mut Binder,
    query: &Query,
    target: &TargetTable,
    target_rt: u32,
    cols: &[InsertCol],
    explicit: bool,
    overriding: Option<Overriding>,
) -> Result<(InsertSource, Vec<i16>, bool)> {
    set_entry_visible(b, target_rt, false)?;
    // PG adds the target to the namespace only after binding the source, so the source cannot see
    // its columns even as outer references.
    let namespace = std::mem::take(&mut b.scope_mut()?.namespace);
    let qctx = QueryCtx { keep_unknown_outputs: true, ..QueryCtx::default() };
    let bound = select::bind_query(b, query, &qctx);
    b.scope_mut()?.namespace = namespace;
    set_entry_visible(b, target_rt, true)?;
    let mut q: BoundQuery = bound?;

    let width = q.width();
    if width > cols.len() {
        return Err(diag::insert_too_many_expressions(None));
    }
    if width < cols.len() && explicit {
        return Err(diag::insert_too_many_columns(cols[width].pos));
    }
    let used: &[InsertCol] = &cols[..width];
    let attnums = insert_target::distinct_attnums(used);
    // Source positions of the output columns, for errors raised by the per-column coercions.
    let positions = setop::column_positions(b, &query.body, width);
    for entry in used {
        // Query rows cannot say DEFAULT: identity ALWAYS / generated columns are errors unless
        // overridden (with OVERRIDING USER VALUE the executor ignores the supplied value).
        let col = col_of(target, entry.attnum)?;
        let fate = supplied_fate(col, overriding)?;
        if matches!(fate, SuppliedFate::UseDefault) && !entry.path.is_empty() {
            return Err(PgError::internal("identity column cannot have subscript or field assignment"));
        }
    }

    {
        let BoundQuery { body, output, .. } = &mut q;
        if let QueryBody::Select(sel) = body {
            let mut k: usize = 0;
            for te in sel.target_list.iter_mut() {
                if te.junk {
                    continue;
                }
                let Some(entry) = used.get(k) else { break };
                if te.expr.ty.oid == pgarbor_types::oids::UNKNOWN {
                    let col = col_of(target, entry.attnum)?;
                    let arg = BoundArg::new(te.expr.clone(), positions.get(k).copied().flatten());
                    te.expr = coerce::coerce_assignment(b, &arg, &col.name, entry.value_ty(col.ty))?;
                    if let Some(o) = output.get_mut(k) {
                        o.ty = te.expr.ty;
                    }
                }
                k += 1;
            }
        }
    }

    let mut needs_wrap = used.iter().any(|e| !e.path.is_empty());
    for (i, entry) in used.iter().enumerate() {
        if !entry.path.is_empty() {
            continue;
        }
        let col = col_of(target, entry.attnum)?;
        if q.output.get(i).map(|o| o.ty) != Some(col.ty) {
            needs_wrap = true;
        }
    }
    let q = if needs_wrap { coercing_projection(b, q, target, used, &attnums, &positions)? } else { q };
    Ok((InsertSource::Query(Box::new(q)), attnums, needs_wrap))
}

/// Projection over a query source with one output per target column (`attnums`). Each source output
/// is coerced to its entry's type and the entries of one column fold into its value.
fn coercing_projection(
    b: &mut Binder,
    inner: BoundQuery,
    target: &TargetTable,
    used: &[InsertCol],
    attnums: &[i16],
    positions: &[Option<u32>],
) -> Result<BoundQuery> {
    let mut range_columns: Vec<RangeColumn> = Vec::with_capacity(inner.output.len());
    for o in &inner.output {
        range_columns.push(RangeColumn { name: o.name.clone(), ty: o.ty, dropped: false, mark: Default::default() });
    }
    let mut target_list: Vec<TargetEntry> = Vec::with_capacity(attnums.len());
    let mut output: Vec<OutputColumn> = Vec::with_capacity(attnums.len());
    for &attnum in attnums {
        let col = col_of(target, attnum)?;
        let group: Vec<usize> = (0..used.len()).filter(|&i| used[i].attnum == attnum).collect();
        let mut parts: Vec<(&InsertCol, BoundExpr)> = Vec::with_capacity(group.len());
        for &i in &group {
            let entry = &used[i];
            let src_out = inner.output.get(i).ok_or_else(|| PgError::internal("INSERT: projection width mismatch"))?;
            let src = BoundExpr::column(0, 1, (i + 1) as i16, src_out.ty);
            let value_ty = entry.value_ty(col.ty);
            let expr = if src_out.ty == value_ty {
                src
            } else {
                let arg = BoundArg::new(src, positions.get(i).copied().flatten());
                match entry.indirect() {
                    None => coerce::coerce_assignment(b, &arg, &col.name, col.ty)?,
                    Some(kind) => insert_target::coerce_indirect(b, &arg, &col.name, value_ty, &kind)?,
                }
            };
            parts.push((entry, expr));
        }
        let first = *group.first().ok_or_else(|| PgError::internal("INSERT: column without a source"))?;
        let name = inner.output.get(first).ok_or_else(|| PgError::internal("INSERT: projection width mismatch"))?.name.clone();
        let expr = insert_target::fold(b, col, parts)?;
        output.push(OutputColumn { name: name.clone(), ty: expr.ty, origin: None });
        target_list.push(TargetEntry { expr, name, junk: false, origin: None });
    }
    let entry = RangeEntry {
        kind: RangeKind::Subquery { query: Box::new(inner) },
        alias: crate::ir::COERCED_SOURCE_ALIAS.to_string(),
        columns: range_columns,
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    let sel = BoundSelect {
        range_table: vec![entry],
        from: vec![FromItem::Range(1)],
        where_: None,
        target_list,
        group_by: GroupBy::default(),
        having: None,
        distinct: DistinctSpec::None,
        windows: Vec::new(),
        has_aggs: false,
        has_windows: false,
        has_target_srfs: false,
        has_sublinks: false,
    };
    Ok(BoundQuery {
        ctes: Vec::new(),
        body: QueryBody::Select(Box::new(sel)),
        output,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        limit_with_ties: false,
        limit_all: false,
        locking: Vec::new(),
    })
}

/// What a supplied (non-DEFAULT) value means for a column.
pub(super) enum SuppliedFate {
    /// The value is stored as given.
    Keep,
    /// The value is ignored and the column default is used (OVERRIDING USER VALUE on an identity).
    UseDefault,
}

/// PG `rewriteTargetListIU` rules for a non-DEFAULT value.
pub(super) fn supplied_fate(col: &TargetColumn, overriding: Option<Overriding>) -> Result<SuppliedFate> {
    if matches!(col.identity, Some(IdentityKind::Always)) {
        return match overriding {
            Some(Overriding::System) => Ok(SuppliedFate::Keep),
            Some(Overriding::User) => Ok(SuppliedFate::UseDefault),
            None => Err(identity_always_error(&col.name)),
        };
    }
    if col.generated.is_some() {
        return Err(generated_column_error(&col.name));
    }
    Ok(SuppliedFate::Keep)
}

/// Apply [`supplied_fate`] to one bound VALUES cell.
pub(in crate::binder) fn bind_value_cell(target: &TargetTable, attnum: i16, cell: BoundExpr, overriding: Option<Overriding>) -> Result<BoundExpr> {
    if matches!(cell.kind, ExprKind::SetToDefault { .. }) {
        return Ok(cell);
    }
    let col = col_of(target, attnum)?;
    match supplied_fate(col, overriding)? {
        SuppliedFate::Keep => Ok(cell),
        SuppliedFate::UseDefault => Ok(BoundExpr::new(ExprKind::SetToDefault { attnum }, col.ty)),
    }
}

pub(super) fn identity_always_error(name: &str) -> PgError {
    PgError::new(GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{name}\""))
        .with_detail(format!("Column \"{name}\" is an identity column defined as GENERATED ALWAYS."))
        .with_hint("Use OVERRIDING SYSTEM VALUE to override.")
}

pub(super) fn generated_column_error(name: &str) -> PgError {
    PgError::new(GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{name}\""))
        .with_detail(format!("Column \"{name}\" is a generated column."))
}

pub(in crate::binder) fn col_of(target: &TargetTable, attnum: i16) -> Result<&TargetColumn> {
    target.column(attnum).ok_or_else(|| PgError::internal(format!("INSERT: no target column with attnum {attnum}")))
}

/// Range-table index (1-based) to vector index.
fn range_index(rt: u32) -> Result<usize> {
    (rt as usize).checked_sub(1).ok_or_else(|| PgError::internal("INSERT: range-table index 0"))
}

pub(in crate::binder) fn set_entry_visible(b: &mut Binder, rt: u32, visible: bool) -> Result<()> {
    let idx = range_index(rt)?;
    let scope = b.scope_mut()?;
    match scope.range_table.get_mut(idx) {
        Some(entry) => {
            entry.visible = visible;
            Ok(())
        }
        None => Err(PgError::internal(format!("INSERT: no range-table entry {rt}"))),
    }
}

pub(in crate::binder) fn mark_insert_columns(b: &mut Binder, target_rt: u32, columns: &[i16]) -> Result<()> {
    let idx = range_index(target_rt)?;
    let scope = b.scope_mut()?;
    let entry = scope.range_table.get_mut(idx).ok_or_else(|| PgError::internal("INSERT: missing target entry"))?;
    for &attnum in columns {
        mark_access(&mut entry.access, AccessKind::Insert, attnum);
    }
    Ok(())
}
