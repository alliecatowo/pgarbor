//! FOREIGN KEY and CHECK constraint binding, split from `ddl_constraint.rs`.
use pgarbor_catalog::ddl::inherit::reads_whole_row;
use pgarbor_catalog::ddl::spec::{ChildCheck, ConstraintSpec, ConstraintSpecKind, SELF_REL};
use pgarbor_catalog::model::{FkAction, FkMatch};
use pgarbor_catalog::StoredExpr;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use sqlparser::ast::{ConstraintReferenceMatchKind, Expr, ForeignKeyConstraint, ReferentialAction};

use super::super::coerce;
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::stored;
use super::{column_name_of, ident_list, key_deferrability, ConstraintTableCtx};
use crate::diag;
use crate::ir::ColumnRef;
use crate::temporal_keys::PERIOD;

/// The names of a foreign key's columns, and whether the last one was written with `PERIOD`.
fn period_columns(mut columns: Vec<String>) -> (Vec<String>, bool) {
    let name = columns.last().and_then(|c| c.strip_prefix(PERIOD)).map(str::to_string);
    let period = name.is_some();
    if let (Some(name), Some(last)) = (name, columns.last_mut()) {
        *last = name;
    }
    (columns, period)
}

/// `ON DELETE` / `ON UPDATE` action (absent = NO ACTION).
pub(super) fn fk_action(a: Option<&ReferentialAction>) -> FkAction {
    match a {
        None | Some(ReferentialAction::NoAction) => FkAction::NoAction,
        Some(ReferentialAction::Restrict) => FkAction::Restrict,
        Some(ReferentialAction::Cascade) => FkAction::Cascade,
        Some(ReferentialAction::SetNull) => FkAction::SetNull,
        Some(ReferentialAction::SetDefault) => FkAction::SetDefault,
    }
}

/// Column list of a foreign key's `ON DELETE SET NULL|SET DEFAULT` action (`Binder::fk_set_groups`, from
/// `fk_set_opts`). The first unused group that names the same referenced table and action belongs to this
/// key; groups are in source order. An action without a list has a group with no columns.
fn take_delete_set_columns(b: &mut Binder, ref_name: &str, on_delete: Option<&ReferentialAction>) -> Vec<String> {
    let set_default = match on_delete {
        Some(ReferentialAction::SetNull) => false,
        Some(ReferentialAction::SetDefault) => true,
        _ => return Vec::new(),
    };
    match b.fk_set_groups.iter().position(|g| g.ref_table == ref_name && g.set_default == set_default) {
        Some(i) => b.fk_set_groups.remove(i).columns,
        None => Vec::new(),
    }
}

/// `MATCH SIMPLE|FULL|PARTIAL` (absent = SIMPLE). PARTIAL is rejected exactly as gram.y does.
pub(super) fn fk_match(kind: Option<&ConstraintReferenceMatchKind>) -> Result<FkMatch> {
    match kind {
        None | Some(ConstraintReferenceMatchKind::Simple) => Ok(FkMatch::Simple),
        Some(ConstraintReferenceMatchKind::Full) => Ok(FkMatch::Full),
        Some(ConstraintReferenceMatchKind::Partial) => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "MATCH PARTIAL not yet implemented",
        )),
    }
}

/// FOREIGN KEY (table-level, or column-level REFERENCES with `columns = [column]`).
pub(super) fn fk_spec(
    b: &mut Binder,
    name: Option<String>,
    columns: Vec<String>,
    fk: &ForeignKeyConstraint,
    tctx: &ConstraintTableCtx,
) -> Result<ConstraintSpec> {
    let qn = b.qual(&fk.foreign_table)?;
    if let Some(cat) = qn.catalog.as_deref()
        && cat != b.ctx.session.database.as_str() {
            let qualified = match &qn.schema {
                Some(s) => format!("{cat}.{s}.{}", qn.name),
                None => format!("{cat}.{}", qn.name),
            };
            return Err(diag::cross_database_relation(&qualified, qn.pos));
        }

    // A reference to the table being created is the catalog's SELF_REL sentinel.
    let same_schema = qn.schema.is_none() || qn.schema == tctx.schema;
    let is_self = tctx.table_oid.is_none() && same_schema && qn.name == tctx.table_name;
    let ref_table: Oid = if is_self {
        SELF_REL
    } else {
        // PG looks the referenced table up with no parser position (`RangeVarGetRelid`), and a
        // missing or forbidden schema is reported before the relation.
        if let Some(schema) = qn.schema.as_deref()
            && !matches!(schema, "pg_catalog" | "information_schema" | "pg_temp") {
                b.env.namespace_for_use(schema)?;
            }
        b.env.resolve_relation(qn.schema.as_deref(), &qn.name)?.oid
    };

    let (columns, period) = period_columns(columns);
    let (ref_columns, ref_period) = period_columns(ident_list(b, &fk.referred_columns));
    let one_sided = match (period, ref_period) {
        (false, true) => Some("foreign key uses PERIOD on the referenced table but not the referencing table"),
        (true, false) if !ref_columns.is_empty() => {
            Some("foreign key uses PERIOD on the referencing table but not the referenced table")
        }
        _ => None,
    };
    if let Some(message) = one_sided {
        return Err(PgError::new(SqlState::INVALID_FOREIGN_KEY, message));
    }
    if !ref_columns.is_empty() && ref_columns.len() != columns.len() {
        return Err(PgError::new(
            SqlState::INVALID_FOREIGN_KEY,
            "number of referencing and referenced columns for foreign key disagree",
        ));
    }

    let match_type = fk_match(fk.match_kind.as_ref())?;
    let (deferrable, initially_deferred) = key_deferrability(fk.characteristics.as_ref())?;
    let enforced = fk.characteristics.as_ref().and_then(|c| c.enforced).unwrap_or(true);

    // `ON DELETE SET NULL (a, b)` lists are removed before sqlparser runs (`fk_set_opts`); the binder takes
    // the list that belongs to this key.
    let delete_set_columns = take_delete_set_columns(b, &qn.name, fk.on_delete.as_ref());
    let kind = ConstraintSpecKind::ForeignKey {
        columns,
        ref_table,
        ref_columns,
        on_update: fk_action(fk.on_update.as_ref()),
        on_delete: fk_action(fk.on_delete.as_ref()),
        match_type,
        delete_set_columns,
    };
    let mut spec = ConstraintSpec::new(kind);
    spec.name = name;
    spec.deferrable = deferrable;
    spec.initially_deferred = initially_deferred;
    spec.enforced = enforced;
    spec.period = period;
    // PG: NOT ENFORCED constraints are always created NOT VALID (parse_utilcmd.c `transformConstraintAttrs`).
    spec.not_valid = !enforced;
    Ok(spec)
}

/// CHECK constraint. The expression is bound in a synthetic table scope over the table's columns.
pub(super) fn check_spec(
    b: &mut Binder,
    name: Option<String>,
    expr: &Expr,
    no_inherit: bool,
    enforced: Option<bool>,
    tctx: &ConstraintTableCtx,
) -> Result<ConstraintSpec> {
    if let Expr::BinaryOp { left, right, .. } = expr
        && let (Expr::Identifier(marker), Expr::Identifier(column)) = (left.as_ref(), right.as_ref())
            && b.syntax_marker(marker.span) == Some(&crate::table_layout::SyntaxMarker::TableNotNull) {
                let column = b.ident(column);
                let mut spec = ConstraintSpec::new(ConstraintSpecKind::NotNull { column, no_inherit });
                spec.name = name;
                spec.enforced = enforced.unwrap_or(true);
                return Ok(spec);
            }
    let (stored_expr, columns, system_columns) = bind_check_in(b, expr, tctx)?;
    let child_checks = match tctx.table_oid {
        Some(oid) if reads_whole_row(&stored_expr, oid) => bind_check_below(b, expr, oid, tctx),
        _ => Vec::new(),
    };

    let enforced = enforced.unwrap_or(true);
    let kind = ConstraintSpecKind::Check { expr: stored_expr, columns, no_inherit };
    let mut spec = ConstraintSpec::new(kind);
    spec.name = name;
    spec.child_checks = child_checks;
    spec.check_system_vars = system_columns;
    spec.enforced = enforced;
    // PG: NOT ENFORCED constraints are always created NOT VALID.
    spec.not_valid = !enforced;
    Ok(spec)
}

/// Binds a CHECK expression over the table `tctx` describes.
fn bind_check_in(b: &mut Binder, expr: &Expr, tctx: &ConstraintTableCtx) -> Result<(StoredExpr, Vec<String>, bool)> {
    let row = tctx.table_oid.and_then(|oid| stored::row_type_of(b, oid));
    stored::table_row_scope_in(b, tctx.schema.as_deref(), &tctx.table_name, &tctx.columns, row)?;
    let bound = bind_check_body(b, expr, tctx);
    b.scopes.pop();
    bound
}

/// The CHECK as written, bound in every descendant of `table`, as PG `ATAddCheckNNConstraint` parses it again in
/// each: a column of a child that is named like the parent hides the whole row the parent reads.
fn bind_check_below(b: &mut Binder, expr: &Expr, table: Oid, tctx: &ConstraintTableCtx) -> Vec<ChildCheck> {
    let snap = b.ctx.env.snapshot().clone();
    let mut todo = snap.inheritance_children(table);
    let mut out: Vec<ChildCheck> = Vec::new();
    while let Some(oid) = todo.pop() {
        let Some(rel) = snap.relation(oid) else { continue };
        if out.iter().any(|(done, _)| *done == oid) {
            continue;
        }
        todo.extend(snap.inheritance_children(oid));
        let mut columns: Vec<(String, pgarbor_types::TypeId)> = rel.columns.iter().map(|c| (c.name.clone(), c.type_id)).collect();
        // Columns an earlier action of this statement adds reach the child too.
        let parent = snap.relation(table);
        for (name, ty) in &tctx.columns {
            let added = parent.is_some_and(|p| !p.columns.iter().any(|c| &c.name == name));
            if added && !columns.iter().any(|(n, _)| n == name) {
                columns.push((name.clone(), *ty));
            }
        }
        let child = ConstraintTableCtx { table_name: rel.name.clone(), table_oid: Some(oid), columns, schema: None };
        let bound = bind_check_in(b, expr, &child).map(|(stored, columns, _)| (stored, columns)).map_err(|mut e| {
            e.position = None;
            e
        });
        out.push((oid, bound));
    }
    out
}

/// Binds the CHECK expression (the caller has pushed the table scope) and returns the stored text and the
/// referenced column names in order of first reference.
fn bind_check_body(b: &mut Binder, expr: &Expr, tctx: &ConstraintTableCtx) -> Result<(StoredExpr, Vec<String>, bool)> {
    let names = |attnum: i16| -> Option<String> { column_name_of(tctx, attnum) };
    let mut attnums: Vec<i16> = Vec::new();
    let pos = b.pos(expr);
    let (bound, stored_expr) =
        stored::bind_ddl_expr(b, expr, ExprCtx::check(), None, Some(tctx.table_oid.unwrap_or(SELF_REL)), &mut attnums, &names)?;
    // PG names an unnamed CHECK after its one referenced column only when that is the only Var of the
    // expression: a system column or a whole-row reference counts as another one.
    let mut refs: Vec<ColumnRef> = Vec::new();
    bound.collect_columns(0, &mut refs);
    let system_columns = refs.iter().any(|r| r.rt_index == 1 && r.attnum <= 0);
    // A CHECK body must be boolean: 42804 `argument of CHECK must be type boolean, not type X`.
    let _checked = coerce::coerce_to_boolean(b, &BoundArg::new(bound, pos), "CHECK")?;

    let mut columns: Vec<String> = Vec::with_capacity(attnums.len());
    for attnum in attnums {
        let name = column_name_of(tctx, attnum)
            .ok_or_else(|| PgError::internal(format!("CHECK references unknown attribute number {attnum}")))?;
        if !columns.contains(&name) {
            columns.push(name);
        }
    }
    Ok((stored_expr, columns, system_columns))
}
