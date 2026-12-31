//! Enum-value rename data rewrites and domain constraint validation scans for [`super`].
use pgarbor_catalog::model::types::TypeDef;
use pgarbor_catalog::partition::{self, PartitionBound};
use pgarbor_catalog::{CatalogEnv, RelKind, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_sql::binder::expr::bind_expr;
use pgarbor_sql::binder::stored::table_expr_scope;
use pgarbor_sql::binder::{BindContext, BindSession, Binder, ExprCtx};
use pgarbor_sql::ir::BoundExpr;
use pgarbor_sql::{parse_expr_text, parse_expr_with_markers, SourceMap};
use pgarbor_types::context::IoCtx;
use pgarbor_types::{enum_type, io, Datum, TypeEnv, TypeId};

use super::run_plain;
use crate::context::ExecContext;
use crate::eval;
use crate::index_maint;
use crate::rowstore::{self, HeapCursor};
use crate::runtime::{Executor, Runtime};
use crate::tabledesc::{build_table_desc, columns_to_input_refs, table_desc, TableDesc};

// ---------------------------------------------------------------------------------------------
// Errors (oracle-verified wording; the shared `error` constructors use "of relation" instead)
// ---------------------------------------------------------------------------------------------

/// 23502 raised by `ALTER DOMAIN ... SET NOT NULL` over an existing NULL.
pub(super) fn not_null_error(schema: &str, table: &str, column: &str) -> PgError {
    PgError::new(SqlState::NOT_NULL_VIOLATION, format!("column \"{column}\" of table \"{table}\" contains null values"))
        .with_table(schema, table)
        .with_column(column)
}

/// 23514 raised by `ALTER DOMAIN ... ADD CONSTRAINT` / `VALIDATE CONSTRAINT` over a violating value.
pub(super) fn domain_check_error(schema: &str, table: &str, column: &str) -> PgError {
    PgError::new(
        SqlState::CHECK_VIOLATION,
        format!("column \"{column}\" of table \"{table}\" contains values that violate the new constraint"),
    )
    .with_table(schema, table)
    .with_column(column)
}

// ---------------------------------------------------------------------------------------------
// Catalog lookups
// ---------------------------------------------------------------------------------------------

/// Stored CHECK of constraint `con` (after the catalog call, so the new constraint is visible).
pub(super) fn check_of(cx: &ExecContext, con: Oid) -> Option<StoredExpr> {
    cx.se.env.snapshot().constraint(con).and_then(|c| c.check.clone())
}

/// Stored CHECK of the domain constraint named `name` on `domain`.
pub(super) fn check_by_name(cx: &ExecContext, domain: Oid, name: &str) -> Option<StoredExpr> {
    cx.se
        .env
        .snapshot()
        .domain_constraints(domain)
        .into_iter()
        .find(|c| c.name.as_str() == name)
        .and_then(|c| c.check.clone())
}

/// Base type of domain `domain` (the type of `VALUE`).
pub(super) fn domain_base(cx: &ExecContext, domain: Oid) -> Result<TypeId> {
    match cx.se.env.snapshot().type_obj(domain) {
        Some(t) => match &t.def {
            TypeDef::Domain { base, .. } => Ok(*base),
            _ => Err(PgError::internal(format!("type {domain} is not a domain"))),
        },
        None => Err(PgError::internal(format!("cache lookup failed for type {domain}"))),
    }
}

/// Column name of `attnum` in `td`.
fn column_name(td: &TableDesc, attnum: i16) -> Result<String> {
    match td.col(attnum) {
        Some(c) => Ok(c.name.clone()),
        None => Err(PgError::internal(format!("attribute {attnum} of relation {} not found", td.oid))),
    }
}

/// Index of attnum `attnum` in a completed row (attribute slots are 1-based).
pub(super) fn slot_index(attnum: i16) -> Result<usize> {
    usize::try_from(i32::from(attnum) - 1).map_err(|_| PgError::internal(format!("invalid attribute number {attnum}")))
}

/// Whether the value in `slot` is NULL. A slot beyond the row is NULL (`TableDesc::complete_row` pads rows).
pub(super) fn is_null_at(row: &[Datum], slot: usize) -> bool {
    match row.get(slot) {
        Some(d) => d.is_null(),
        None => true,
    }
}

/// Bind the CHECK text of a domain whose value has type `value_type` (module docs). The result is
/// executable over the one-slot row `[value]`.
fn bind_domain_check(cx: &ExecContext, value_type: TypeId, stored: &StoredExpr) -> Result<BoundExpr> {
    let sql = stored.sql.as_str();
    let env = cx.se.stored_text_env();
    let _names = env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = env.enter_stored_casts(stored);
    let bctx = BindContext {
        env: &env,
        session: BindSession { database: cx.se.services.database_name() },
        io_config: cx.se.io.clone(),
        statement_timestamp: cx.se.statement_ts,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let src = SourceMap::new(sql);
    let mut b = Binder::new(&bctx, &src);
    table_expr_scope(&mut b, "domain", &[("value".to_string(), value_type)])?;
    let (parsed, markers) = parse_expr_with_markers(sql)?;
    let bound = b.with_extra_markers(markers, |b| bind_expr(b, &parsed, ExprCtx::check()))?;
    columns_to_input_refs(bound)
}

// ---------------------------------------------------------------------------------------------
/// A partition bound holds its values as text too. `env` is the catalog from before the rename, `cx` has the one after.
fn rename_in_partition_bounds(cx: &mut ExecContext, env: &CatalogEnv, enum_oid: Oid, old: &str, new: &str) -> Result<()> {
    let snapshot = env.snapshot();
    let mut renamed: Vec<(Oid, String)> = Vec::new();
    for relation in snapshot.data().relations.values() {
        let Some((parent, text)) = &relation.partition_of else { continue };
        let Some(parent) = snapshot.relation(*parent) else { continue };
        let types = partition::key_types(parent);
        if !types.iter().any(|t| type_reaches_enum(env, t.oid, enum_oid)) {
            continue;
        }
        let config = partition::io_config();
        let (before, after) = (IoCtx::new(env, &config), IoCtx::new(&cx.se.env, &config));
        let mut bound = PartitionBound::parse(text)?;
        let changed = bound.change_values(|i, value| {
            let Some(&ty) = types.get(i).filter(|t| type_reaches_enum(env, t.oid, enum_oid)) else { return Ok(None) };
            let mut datum = io::input(&before, ty, value)?;
            if !enum_type::rename_stored_label(env, ty.oid, enum_oid, old, new, &mut datum)? {
                return Ok(None);
            }
            io::output(&after, ty, &datum).map(Some)
        })?;
        if changed {
            renamed.push((relation.oid, bound.to_sql(&types)));
        }
    }
    if renamed.is_empty() {
        return Ok(());
    }
    run_plain(cx, |ddl| {
        for (oid, text) in renamed {
            ddl.update_relation(oid, |relation| {
                if let Some((_, bound)) = &mut relation.partition_of {
                    *bound = text;
                }
                Ok(())
            })?;
        }
        Ok(())
    })
}

fn rename_enum_scalar_default(
    sql: &str,
    enum_name: &str,
    old: &str,
    new: &str,
) -> Result<Option<String>> {
    use sqlparser::ast::{DataType, Expr, Value};

    fn strip_nested(mut expr: &mut Expr) -> &mut Expr {
        loop {
            match expr {
                Expr::Nested(inner) => expr = inner,
                _ => return expr,
            }
        }
    }
    fn literal(expr: &mut Expr, old: &str, new: &str) -> bool {
        match expr {
            Expr::Value(value) if matches!(&value.value, Value::SingleQuotedString(s) if s == old) =>
            {
                value.value = Value::SingleQuotedString(new.to_owned());
                true
            }
            _ => false,
        }
    }

    let mut expr = parse_expr_text(sql)?;
    let mut changed = false;
    let _ = sqlparser::ast::visit_expressions_mut(&mut expr, |node| {
        if let Expr::Cast {
            expr,
            data_type: DataType::Custom(name, _),
            ..
        } = node {
            let matches = name.0.last().and_then(|part| part.as_ident()).is_some_and(|part| {
                if part.quote_style.is_some() {
                    part.value == enum_name
                } else {
                    part.value.eq_ignore_ascii_case(enum_name)
                }
            });
            if matches {
                changed |= literal(strip_nested(expr), old, new);
            }
        }
        std::ops::ControlFlow::<()>::Continue(())
    });
    Ok(changed.then(|| expr.to_string()))
}

// ALTER TYPE ... RENAME VALUE over stored rows
// ---------------------------------------------------------------------------------------------

/// Visit each reachable type once, including domains, arrays and composite fields.
fn type_reaches_enum(env: &dyn TypeEnv, ty: Oid, enum_oid: Oid) -> bool {
    let mut pending = vec![ty];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(current) = pending.pop() {
        if current == enum_oid {
            return true;
        }
        if current == 0 || !seen.insert(current) {
            continue;
        }
        if let Some(info) = env.type_info(current) {
            if info.typtype == b'd' {
                pending.push(info.basetype);
            }
            if info.elem != 0 {
                pending.push(info.elem);
            }
        }
        if let Some(fields) = env.composite_fields(current) {
            pending.extend(fields.iter().filter(|f| !f.dropped).map(|f| f.type_id.oid));
        }
    }
    false
}

/// `RENAME VALUE` data step. Stored enum values are label text (`pgarbor_types::enum_type` module
/// docs), unlike PG's pg_enum OIDs, so rows written before the rename would keep a label that no
/// longer exists and fail on output with 22P03. Rewrite every stored `old` of the enum to `new` in
/// each table column whose type reaches the enum, then rebuild the indexes of every changed table.
/// No constraint is re-checked: PG never revisits rows on a rename.
pub(super) fn rename_stored_enum_label(cx: &mut ExecContext, enum_oid: Oid, old: &str, new: &str) -> Result<()> {
    let env = cx.se.env.clone();
    let mut tables: Vec<(Oid, Vec<(usize, Oid)>)> = env
        .snapshot()
        .data()
        .relations
        .values()
        .filter(|r| matches!(r.kind, RelKind::Table | RelKind::MatView))
        .map(|r| {
            let slots: Vec<(usize, Oid)> = r
                .columns
                .iter()
                .filter(|c| !c.dropped && c.attnum >= 1 && type_reaches_enum(&env, c.type_id.oid, enum_oid))
                .map(|c| ((c.attnum - 1) as usize, c.type_id.oid))
                .collect();
            (r.oid, slots)
        })
        .filter(|(_, slots)| !slots.is_empty())
        .collect();

    // Keep the dependency set stable through the rewrite. Waiting for a writer
    // could leave this statement scanning a snapshot from before its commit.
    tables.sort_unstable_by_key(|(oid, _)| *oid);
    for (oid, _) in &tables {
        use pgarbor_core::{locks::LockMode, WaitPolicy};
        if !cx.txn.lock_relation(*oid, LockMode::ShareRowExclusive, WaitPolicy::Block)? {
            return Err(crate::error::relation_lock_not_available(&oid.to_string()));
        }
    }
    cx.txn.ensure_rewrite_snapshot(&tables.iter().map(|(oid, _)| *oid).collect::<Vec<_>>())?;
    run_plain(cx, |d| d.rename_enum_value(enum_oid, old, new))?;

    // Defaults and fast ADD COLUMN values are stored separately from row tuples. Keep their
    // typed scalar enum constants in sync too, so later INSERT DEFAULT VALUES and old short
    // tuples remain valid after the catalog label is renamed.
    let enum_name = env
        .type_info(enum_oid)
        .map(|info| info.name.to_string())
        .unwrap_or_default();
    let mut changed_relations = Vec::new();
    let snapshot = env.snapshot();
    for relation in snapshot.data().relations.values() {
        if !relation.columns.iter().any(|c| !c.dropped && c.type_id.oid == enum_oid) {
            continue;
        }
        let mut updated = relation.clone();
        let mut changed = false;
        for (column, next) in relation.columns.iter().zip(updated.columns.iter_mut()) {
            if column.dropped || column.type_id.oid != enum_oid {
                continue;
            }
            if let Some(default) = &mut next.default
                && let Some(sql) =
                    rename_enum_scalar_default(&default.expr.sql, &enum_name, old, new)?
                {
                    default.expr.sql = sql;
                    changed = true;
                }
            // missing_value is already the type's output representation, and only belongs to
            // this typed column. Compare the complete value, never substrings.
            if column.missing_value.as_deref() == Some(old) {
                next.missing_value = Some(new.to_owned());
                changed = true;
            }
        }
        if changed {
            changed_relations.push((relation.oid, updated));
        }
    }
    if !changed_relations.is_empty() {
        run_plain(cx, |ddl| {
            for (oid, updated) in changed_relations {
                ddl.update_relation(oid, |relation| {
                    *relation = updated;
                    Ok(())
                })?;
            }
            Ok(())
        })?;
    }

    rename_in_partition_bounds(cx, &env, enum_oid, old, new)?;

    for (table, slots) in tables {
        let td = build_table_desc(&cx.se, table)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut *cx);
        let mut cursor = HeapCursor::new(table);
        let mut counter: u32 = 0;
        let mut changed_any = false;
        while let Some((rowid, version, mut row)) = cursor.next_version(&mut ex, &td, None)? {
            ex.tick(&mut counter)?;
            let mut changed = false;
            for &(slot, col_ty) in &slots {
                if let Some(v) = row.get_mut(slot) {
                    changed |= enum_type::rename_stored_label(&env, col_ty, enum_oid, old, new, v)?;
                }
            }
            if changed {
                rowstore::store_version(&mut ex, &td, rowid, &version, &row)?;
                changed_any = true;
            }
        }
        if changed_any {
            index_maint::rebuild_unchecked(&mut ex, &td)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Validation scans (PG `validateDomainNotNullConstraint` / `validateDomainCheckConstraint`)
// ---------------------------------------------------------------------------------------------

/// The rows of `td` as committed now, and the transaction's own, whatever its isolation level (PG scans with
/// `GetLatestSnapshot`).
fn each_latest_row(
    ex: &mut Executor,
    td: &TableDesc,
    mut check: impl FnMut(&mut Executor, &[Datum]) -> Result<()>,
) -> Result<()> {
    let prior = ex.txn().begin_latest_read()?;
    let mut read = || {
        let mut cursor = HeapCursor::new(td.oid);
        let mut counter = 0;
        while let Some((_rowid, row)) = cursor.next(ex, td, None)? {
            ex.tick(&mut counter)?;
            check(ex, &row)?;
        }
        Ok(())
    };
    let out = read();
    if let Some(prior) = prior {
        ex.txn().end_latest_read(prior);
    }
    out
}

/// SET NOT NULL over existing rows: the first NULL in any listed column fails with 23502.
pub(super) fn validate_domain_not_null(cx: &mut ExecContext, cols: &[(Oid, i16)]) -> Result<()> {
    for &(table, attnum) in cols {
        let td = table_desc(cx, table)?;
        let column = column_name(&td, attnum)?;
        let slot = slot_index(attnum)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut *cx);
        each_latest_row(&mut ex, &td, |_, row| match is_null_at(row, slot) {
            true => Err(not_null_error(&td.schema, &td.name, &column)),
            false => Ok(()),
        })?;
    }
    Ok(())
}

/// Validate a domain CHECK over existing values: a NULL passes, a FALSE fails with 23514, TRUE passes.
pub(super) fn validate_domain_check(cx: &mut ExecContext, cols: &[(Oid, i16)], value_type: TypeId, stored: &StoredExpr) -> Result<()> {
    if cols.is_empty() {
        return Ok(());
    }
    let check = bind_domain_check(cx, value_type, stored)?;
    for &(table, attnum) in cols {
        let td = table_desc(cx, table)?;
        let column = column_name(&td, attnum)?;
        let slot = slot_index(attnum)?;
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut *cx);
        each_latest_row(&mut ex, &td, |ex, row| {
            if is_null_at(row, slot) {
                return Ok(());
            }
            let value = row[slot].clone();
            match eval::eval(ex, &check, &[value])? {
                Datum::Bool(false) => Err(domain_check_error(&td.schema, &td.name, &column)),
                _ => Ok(()),
            }
        })?;
    }
    Ok(())
}
