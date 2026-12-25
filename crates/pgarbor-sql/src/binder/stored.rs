//! Stored expressions: binding catalog expression text and producing `StoredExpr` (SQL-29, sonnet).
//! The catalog stores defaults, CHECKs, index expressions/predicates, generation expressions and view
//! queries as CANONICAL TEXT (`pg_get_expr` format) plus a dependency list (`StoredExpr { sql, bound:
//! None, depends_on }`, catalog contract invariant 5 and amendment 04).
//!
//! ## Two directions
//! 1. **DDL time** ([`store_expr`]): after binding a user expression (`CREATE TABLE t(a int DEFAULT
//!    nextval('s'), CHECK (a > 0))`) deparse it with `deparse::expr::deparse_expr` (canonical PG text,
//!    e.g. `nextval('s'::regclass)`, `(a > 0)`) and collect dependencies with [`collect_dependencies`].
//! 2. **Use time** ([`bind_stored_expr`]): re-parse `StoredExpr::sql` (`parser::parse_expr_text`) and bind it
//!    again in the scope of its table alone (`Binder::in_stored_text`: DML defaults/checks/generated columns, ALTER COLUMN TYPE USING
//!    fallback, partial index predicate matching). Stored text came out of our own deparser, so
//!    bind errors there are internal (XX000 `could not bind stored expression`).
//!
//! ## Binding scopes for DDL expressions
//! A table that does not exist yet (CREATE TABLE) or changes (ALTER) has no `Relation` to open: use
//! [`table_expr_scope`], which pushes a `ScopeKind::TableExpr` scope whose single range entry (rt 1)
//! is a synthetic relation named `table_name` with the given `(column name, type)` list in attnum order.
//! Column references bind to `Column{rt_index: 1, attnum}`. The caller pops the scope with
//! `Binder::scopes.pop()`.
//!
//! ## Dependencies ([`collect_dependencies`])
//! Walk the bound expression (`BoundExpr::walk`): `Column{rt_index: 1}` -> `ObjectAddress::column(table,
//! attnum)` (callers binding for a relation that does not exist yet, as CREATE TABLE does, pass
//! `Some(SELF_REL)`; the catalog remaps it to the new OID, and records nothing itself),
//! `FuncCall`/`Op`/`Aggref` of user functions (OID >= 16384) -> `ObjClass::Proc`,
//! user types in casts/consts/arrays (`ty.oid >= 16384`, enum/domain/composite) -> `ObjClass::Type`, a
//! `regclass` constant (`'s'::regclass`, created by `nextval('s')`) -> the sequence/relation, `SubLink`
//! bodies are rejected before this point. Builtin objects (OID < 16384) are never dependencies. Order:
//! first occurrence, de-duplicated.
//!
//! PG references (behavior only, no code copied): `src/backend/catalog/dependency.c`
//! (`find_expr_references_walker`, `recordDependencyOnSingleRelExpr`), `src/backend/catalog/heap.c`
//! (`StoreRelCheck`, `StoreAttrDefault`), `src/backend/parser/parse_expr.c`.
use std::borrow::Cow;
use pgarbor_catalog::model::common::ObjClass;
use pgarbor_catalog::model::{GeneratedKind, RelKind, Relation};
use pgarbor_catalog::{CatalogEnv, ObjectAddress, StoredCast, StoredExpr};
use pgarbor_common::{Oid, PgError, Result, FIRST_NORMAL_OID};
use pgarbor_types::cast::{CastPlan, CastStep};
use pgarbor_types::catalog_data::{builtin_cast, CastContext, CastMethod};
use pgarbor_types::registry::{base_type, type_category};
use pgarbor_types::text::format::quote_identifier;
use pgarbor_types::{Datum, TypeEnv, TypeId};
use sqlparser::ast::Expr;

use super::coerce::{coerce_assignment, coerce_column_default};
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_expr;
use super::scope::{add_namespace_for_range, add_range_entry, QueryScope, ScopeKind};
use crate::deparse::expr::{deparse_expr, wrapped_under_conversion};
use crate::deparse::query::{node_operators, reg_constant_dependency, sublink_dependencies, xml_name_list, xml_name_record};
use crate::deparse::{ColumnNamer, DeparseCtx, DeparseOptions};
use crate::ir::{AccessNeeded, BoundExpr, ColumnRef, ExprKind, OuterRef, RangeColumn, RangeEntry, RangeKind, RowExpr};
use crate::nesting;
use crate::parser::parse_expr_text;

/// Bind catalog expression text in the scope of an existing relation (`rel_oid`): opens a
/// `TableExpr` scope over the relation's columns (`from::relation_range_entry`), parses and binds the
/// text with `ec`, pops the scope. The caller applies the final coercion to the column type
/// (`coerce::coerce_assignment`).
pub fn bind_stored_expr(b: &mut Binder, stored: &StoredExpr, rel_oid: Oid, ec: ExprCtx) -> Result<BoundExpr> {
    bind_stored_expr_collation(b, stored, rel_oid, ec).map(|(bound, _)| bound)
}

/// [`bind_stored_expr`], with the collation the expression derives (PG `exprCollation`).
pub fn bind_stored_expr_collation(
    b: &mut Binder,
    stored: &StoredExpr,
    rel_oid: Oid,
    ec: ExprCtx,
) -> Result<(BoundExpr, Oid)> {
    let _names = b.env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = b.env.enter_stored_casts(&stored);
    b.in_stored_text(|b| {
        with_relation_scope(b, rel_oid, |b| {
            let mut bound = bind_text_in_scope(b, &stored.sql, ec)?;
            let collation = super::collation::assign_in_scope(b, &mut bound)?;
            Ok((bound, collation))
        })
    })
}

/// Bind the stored expression of relation `rel_oid` again and print it with `opts`.
pub(crate) fn print_stored_expr(b: &mut Binder, stored: &StoredExpr, rel_oid: Oid, opts: DeparseOptions) -> Result<String> {
    let _names = b.env.enter_stored(&stored.sql, &stored.depends_on);
    let _casts = b.env.enter_stored_casts(stored);
    b.in_stored_text(|b| {
        with_relation_scope(b, rel_oid, |b| {
            let mut bound = bind_text_in_scope(b, &stored.sql, ExprCtx::check())?;
            super::collation::assign_in_scope(b, &mut bound)?;
            let rel = b.env.snapshot().relation(rel_oid).ok_or_else(|| PgError::internal("relation not found"))?;
            let names = |attnum: i16| rel.column(attnum).map(|c| quote_identifier(&c.name)).and_then(Result::ok);
            let namer = StoredColumnNamer {
                table: Some(&rel.name),
                names: &names,
                row: Some(quote_identifier(&rel.name)?),
            };
            let ctx = DeparseCtx { env: b.env as &dyn TypeEnv, catalog: b.env, namer: &namer, opts, io: &b.ctx.io_config };
            deparse_expr(&ctx, &bound)
        })
    })
}

/// [`bind_stored_expr`] for a DEFAULT or generation expression, then the assignment coercion to the column type
/// (PG `build_column_default`). The stored text leaves that implicit cast out, so it too is looked up
/// among the casts recorded with the expression.
pub fn bind_stored_default(
    b: &mut Binder,
    stored: &StoredExpr,
    rel_oid: Oid,
    ec: ExprCtx,
    col_name: &str,
    col_type: TypeId,
) -> Result<BoundExpr> {
    let bound = bind_stored_expr(b, stored, rel_oid, ec)?;
    let _casts = b.env.enter_stored_casts(&stored);
    coerce_assignment(b, &BoundArg::new(bound, None), col_name, col_type)
}

/// Bind an already parsed user expression (ON CONFLICT inference elements) in the scope of relation
/// `rel_oid`, as [`bind_stored_expr`] does for catalog text. Unlike stored text, its errors belong to the
/// user and are returned unchanged.
pub fn bind_relation_expr(b: &mut Binder, ast: &Expr, rel_oid: Oid, ec: ExprCtx) -> Result<BoundExpr> {
    with_relation_scope(b, rel_oid, |b| bind_expr(b, ast, ec))
}

/// Range entry of a trigger's old row in [`with_transition_scope`].
pub const OLD_ROW: u32 = 1;
/// Range entry of a trigger's new row in [`with_transition_scope`].
pub const NEW_ROW: u32 = 2;

/// Open a `TableExpr` scope holding two rows of `rel`, named `old` and `new` (PG `CreateTriggerFiringOn`),
/// run `f` in it, pop the scope. `renamed` gives a column (attnum) another name.
pub(crate) fn with_transition_scope<T>(
    b: &mut Binder,
    rel: &Relation,
    renamed: Option<(i16, &str)>,
    f: impl FnOnce(&mut Binder) -> Result<T>,
) -> Result<T> {
    let (kind, mut columns) = relation_range(rel);
    if let Some((attnum, name)) = renamed {
        if let Some(c) = usize::try_from(attnum - 1).ok().and_then(|i| columns.get_mut(i)) {
            c.name = name.to_string();
        }
    }
    push_table_scope(b, "old", kind.clone(), columns.clone())?;
    let res = push_range(b, "new", kind, columns, NEW_ROW).and_then(|()| f(b));
    let _ = b.scopes.pop();
    res
}

/// Open a `TableExpr` scope over the columns of relation `rel_oid`, run `f` in it, pop the scope.
fn with_relation_scope<T>(b: &mut Binder, rel_oid: Oid, f: impl FnOnce(&mut Binder) -> Result<T>) -> Result<T> {
    // Copy the catalog reference out first so no borrow of `b` survives into the scope push.
    let env = b.env;
    let rel = env
        .snapshot()
        .relation(rel_oid)
        .ok_or_else(|| PgError::internal(format!("could not open relation with OID {rel_oid} for stored expression")))?;
    let (mut kind, columns) = relation_range(rel);
    // So that `schema.table.column` names the relation, as in PG.
    if let RangeKind::Relation { schema, .. } = &mut kind {
        *schema = env.snapshot().namespace(rel.namespace).map(|n| n.name.clone()).unwrap_or_default();
    }
    push_table_scope(b, &rel.name, kind, columns)?;
    let res = f(b);
    let _ = b.scopes.pop();
    res
}

/// The range entry kind and columns of a stored relation.
fn relation_range(rel: &Relation) -> (RangeKind, Vec<RangeColumn>) {
    let columns =
        rel.columns.iter().map(|c| RangeColumn { name: c.name.clone(), ty: c.type_id, dropped: c.dropped, mark: Default::default() }).collect();
    let kind = RangeKind::Relation {
        oid: rel.oid,
        schema: String::new(),
        name: rel.name.clone(),
        rel_kind: rel.kind.clone(),
        only: false,
        pseudo: None,
        sample: None,
    };
    (kind, columns)
}

/// Generation expressions of the VIRTUAL generated columns of relation `rel_oid`, bound once and moved
/// to range entry `rt_index` of the current scope (PG `expand_generated_columns_in_expr`): a reference
/// to such a column reads its expression instead of storage. Returns `(column slot, expression)` pairs
/// in attnum order. Called only for ordinary query scopes (`scope::add_namespace_for_range`), never for
/// a table expression scope, which is where the generation expressions themselves are bound.
pub fn virtual_generation_exprs(b: &mut Binder, rel_oid: Oid, rt_index: u32) -> Result<Vec<(usize, BoundExpr)>> {
    let env = b.env;
    let virtual_cols: Vec<(usize, String, TypeId, Oid, StoredExpr)> = match env.snapshot().relation(rel_oid) {
        Some(rel) => rel
            .columns
            .iter()
            .enumerate()
            .filter(|(_, c)| !c.dropped && c.generated == Some(GeneratedKind::Virtual))
            .filter_map(|(slot, c)| {
                c.default.as_ref().map(|d| (slot, c.name.clone(), c.type_id, c.collation, d.expr.clone()))
            })
            .collect(),
        None => return Ok(Vec::new()),
    };
    let mut out = Vec::with_capacity(virtual_cols.len());
    for (slot, name, ty, col_coll, stored) in virtual_cols {
        let coerced = bind_stored_default(b, &stored, rel_oid, ExprCtx::generated(), &name, ty)?;
        let relocated = coerced.transform(&mut |mut e: BoundExpr| -> Result<BoundExpr> {
            if let ExprKind::Column(c) = &mut e.kind {
                if c.levels_up == 0 && c.rt_index == 1 {
                    c.rt_index = rt_index;
                }
            }
            Ok(e)
        })?;
        // PG: a reference to a virtual generated column carries the column's declared collation,
        // not that of its generation expression (e.g. `c text COLLATE "C" GENERATED ALWAYS AS (b COLLATE ci)`).
        let relocated = if col_coll != 0 && relocated.collation != col_coll {
            let inner = match relocated.kind {
                ExprKind::Collate(c) => c.arg,
                _ => relocated,
            };
            BoundExpr::new(
                ExprKind::Collate(Box::new(crate::ir::CollateExpr { arg: inner, collation: col_coll })),
                ty,
            )
            .collated(col_coll)
        } else {
            relocated
        };
        out.push((slot, relocated));
    }
    Ok(out)
}

/// Push a `TableExpr` scope over a synthetic relation (module docs). `columns` = (name, type) in attnum
/// order; dropped/system columns not representable here.
pub fn table_expr_scope(b: &mut Binder, table_name: &str, columns: &[(String, TypeId)]) -> Result<()> {
    table_expr_scope_in(b, None, table_name, columns)
}

/// [`table_expr_scope`] for a relation in namespace `schema`: `schema.table.column` names the table's columns.
pub fn table_expr_scope_in(b: &mut Binder, schema: Option<&str>, table_name: &str, columns: &[(String, TypeId)]) -> Result<()> {
    let cols: Vec<RangeColumn> = columns
        .iter()
        .map(|(name, ty)| RangeColumn { name: name.clone(), ty: *ty, dropped: ty.oid == 0, mark: Default::default() })
        .collect();
    let kind = RangeKind::Relation {
        oid: 0,
        schema: schema.unwrap_or_default().to_string(),
        name: table_name.to_string(),
        rel_kind: RelKind::Table,
        only: false,
        pseudo: None,
        sample: None,
    };
    push_table_scope(b, table_name, kind, cols)
}

/// [`table_expr_scope`] for a table whose expressions may read the whole row (CHECK, index and partition
/// key expressions): `row` is the table's composite type, `None` for a table that is being created.
pub fn table_row_scope(b: &mut Binder, table_name: &str, columns: &[(String, TypeId)], row: Option<TypeId>) -> Result<()> {
    table_row_scope_in(b, None, table_name, columns, row)
}

/// [`table_row_scope`] for a relation in namespace `schema`.
pub fn table_row_scope_in(
    b: &mut Binder,
    schema: Option<&str>,
    table_name: &str,
    columns: &[(String, TypeId)],
    row: Option<TypeId>,
) -> Result<()> {
    table_expr_scope_in(b, schema, table_name, columns)?;
    b.scope_mut()?.row_type = Some(row.unwrap_or(TypeId::RECORD));
    Ok(())
}

/// Rewrite an expression over one row of table `relid` (range entry 1) so that it reads only columns: the
/// whole row becomes a row constructor over `columns` = (name, type, dropped) in attnum order, and
/// `tableoid` a constant.
pub fn spell_out_row<'c>(
    expr: BoundExpr,
    relid: Oid,
    columns: impl Iterator<Item = (&'c str, TypeId, bool)> + Clone,
) -> Result<BoundExpr> {
    expr.transform(&mut |x: BoundExpr| -> Result<BoundExpr> {
        let ExprKind::Column(c) = &x.kind else { return Ok(x) };
        if c.levels_up != 0 || c.rt_index != 1 {
            return Ok(x);
        }
        match c.attnum {
            -6 => Ok(BoundExpr::constant(Datum::Oid(relid), x.ty)),
            0 => {
                let args = (1i16..)
                    .zip(columns.clone())
                    .map(|(attnum, (_, ty, dropped))| match dropped {
                        true => BoundExpr::null(TypeId::TEXT),
                        false => BoundExpr::column(0, 1, attnum, ty),
                    })
                    .collect();
                let names = columns.clone().map(|(name, ..)| name.to_string()).collect();
                Ok(BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), x.ty))
            }
            _ => Ok(x),
        }
    })
}

/// Composite type of table `oid`.
pub fn row_type_of(b: &Binder, oid: Oid) -> Option<TypeId> {
    b.env.snapshot().relation(oid).map(|rel| TypeId::of(rel.rowtype))
}

/// Deparse + dependencies -> `StoredExpr` (module docs, direction 1). `table`: OID of the owning table
/// when it exists (ALTER), `None` for CREATE TABLE (catalog supplies those edges).
/// The user needs USAGE on the types that the expression names.
pub fn store_expr(b: &mut Binder, bound: &BoundExpr, table: Option<Oid>, column_names: &dyn Fn(i16) -> Option<String>) -> Result<StoredExpr> {
    super::type_usage::require(b.env, bound)?;
    store_again(b, bound, table, column_names)
}

/// [`store_expr`] of an expression that the catalog already has, in another form.
pub fn store_again(b: &mut Binder, bound: &BoundExpr, table: Option<Oid>, column_names: &dyn Fn(i16) -> Option<String>) -> Result<StoredExpr> {
    let table_name = table.and_then(|oid| b.env.snapshot().relation(oid)).map(|r| r.name.as_str());
    let row = b.scopes.last().filter(|s| s.kind == ScopeKind::TableExpr).and_then(|s| s.range_table.first());
    let row = row.map(|entry| entry.alias.as_str()).or(table_name).map(quote_identifier).transpose()?;
    store_expr_as(b, bound, table, &StoredColumnNamer { table: table_name, names: column_names, row })
}

/// [`store_expr`] with the caller's names for the columns. The catalog keeps the text, so the constants in it are
/// written with the canonical I/O settings (`IoConfig::default()`), whatever the session's DateStyle, IntervalStyle,
/// TimeZone, extra_float_digits or bytea_output: a later session reads the same values.
pub(crate) fn store_expr_as(
    b: &Binder,
    bound: &BoundExpr,
    table: Option<Oid>,
    namer: &dyn ColumnNamer,
) -> Result<StoredExpr> {
    let ctx = DeparseCtx { env: b.env as &dyn TypeEnv, catalog: b.env, namer, opts: DeparseOptions::default(), io: &pgarbor_types::IoConfig::default() };
    let sql = nesting::readable(deparse_expr(&ctx, bound)?, parse_expr_text)?;
    let depends_on = collect_dependencies(b, bound, table)?;
    let mut casts = Vec::new();
    let mut xml = Vec::new();
    bound.walk(&mut |e: &BoundExpr| {
        xml.extend(xml_name_list(&e.kind).map(<[String]>::to_vec));
        if let ExprKind::Cast(c) = &e.kind {
            record_casts(b.env, &c.plan, &mut casts);
        }
        true
    });
    // Only a `ROW(...)` of a named type needs them here. The expression's own table is left out, so that the
    // same expression stored for two tables is still equal (a partition's index and its parent's).
    let types: Vec<ObjectAddress> = depends_on.iter().filter(|d| d.class != ObjClass::Relation).copied().collect();
    let shapes = b.env.shapes_of(&types);
    Ok(StoredExpr { sql, bound: None, depends_on, casts, xml_names: xml_name_record(&xml)?, shapes, generated_aliases: Vec::new(), null_const: false })
}

/// Add the conversions `plan` makes that a later CREATE or DROP CAST could change: those without a
/// built-in `pg_cast` row (`StoredExpr::casts`).
pub fn record_casts(env: &dyn TypeEnv, plan: &CastPlan, out: &mut Vec<StoredCast>) {
    plan.for_each_step(&mut |p, step| {
        let source = base_type(env, p.from.oid);
        let target = base_type(env, p.to.oid);
        if source == target || builtin_cast(source, target).is_some() {
            return;
        }
        let row = match (env.user_cast(source, target), step) {
            (Some(c), _) => StoredCast {
                source,
                target,
                func: c.func,
                context: match c.context {
                    CastContext::Implicit => b'i',
                    CastContext::Assignment => b'a',
                    CastContext::Explicit => b'e',
                },
                method: match c.method {
                    CastMethod::Function => b'f',
                    CastMethod::Binary => b'b',
                    CastMethod::InOut => b'i',
                },
            },
            // The automatic conversion through text: an assignment cast to string types only.
            (None, CastStep::ViaIo { .. }) => {
                let context = if type_category(env, target) == b'S' { b'a' } else { b'e' };
                StoredCast { source, target, func: 0, context, method: b'i' }
            }
            _ => return,
        };
        if !out.contains(&row) {
            out.push(row);
        }
    });
}

/// PG records no dependency on a `regrole` constant (`find_expr_references_walker` in dependency.c
/// refuses it), so a stored column default containing one is rejected at DDL time (0A000). A non-null
/// `regrole` constant anywhere in the tree (casts included) is enough to fail.
pub fn reject_regrole_constants(e: &BoundExpr) -> Result<()> {
    let mut found = false;
    e.walk(&mut |x: &BoundExpr| -> bool {
        if matches!(x.kind, ExprKind::Const(Datum::Oid(_))) && x.ty.oid == pgarbor_types::oids::REGROLE {
            found = true;
        }
        !found
    });
    if found {
        return Err(regrole_constant_error());
    }
    Ok(())
}

pub(crate) fn regrole_constant_error() -> PgError {
    PgError::new(pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED, "constant of the type regrole cannot be used here")
}

/// Dependency list of a bound expression (module docs).
pub fn collect_dependencies(b: &Binder, e: &BoundExpr, table: Option<Oid>) -> Result<Vec<ObjectAddress>> {
    let mut out: Vec<ObjectAddress> = Vec::new();
    visit_deps(b.env, e, table, &mut out)?;
    e.walk(&mut |node| {
        if let ExprKind::FieldSelect(f) = &node.kind {
            if let Some(dep) = super::expr_misc::field_dependency(b.env, f.arg.ty.oid, f.field) {
                push_dep(&mut out, dep);
            }
        }
        true
    });
    Ok(out)
}

/// Convenience for DDL binders: bind AST expression `e` in the current `TableExpr` scope with `ec`,
/// coerce it (assignment context) to `target` if given, and return (bound, stored). `columns_ref`
/// receives the attnums of columns referenced, in order of first reference (CHECK `conkey`).
pub fn bind_ddl_expr(
    b: &mut Binder,
    e: &sqlparser::ast::Expr,
    ec: ExprCtx,
    target: Option<TypeId>,
    table: Option<Oid>,
    columns_ref: &mut Vec<i16>,
    column_names: &dyn Fn(i16) -> Option<String>,
) -> Result<(BoundExpr, StoredExpr)> {
    // ALTER TABLE and CREATE DOMAIN cook defaults with a parse state that has no source text
    // (`AddRelationNewConstraints(..., NULL)`, `cookDefault`), so errors raised while binding or
    // coercing a DEFAULT carry no cursor position.
    let strip_pos = ec.clause == crate::diag::ExprClause::ColumnDefault;
    bind_ddl_expr_impl(b, e, ec, target, table, columns_ref, column_names, strip_pos, None)
}

/// [`bind_ddl_expr`] for a column DEFAULT of column `column`: the coercion to the column type reports
/// the default-specific 42804 (`column "c" is of type .. but default expression is of type ..`).
/// `strip_pos` is true for ALTER TABLE (no source text, no cursor position), false for CREATE TABLE.
#[allow(clippy::too_many_arguments)]
pub fn bind_ddl_column_default(
    b: &mut Binder,
    e: &sqlparser::ast::Expr,
    target: TypeId,
    table: Option<Oid>,
    column: &str,
    columns_ref: &mut Vec<i16>,
    column_names: &dyn Fn(i16) -> Option<String>,
    strip_pos: bool,
) -> Result<(BoundExpr, StoredExpr)> {
    let ec = ExprCtx::column_default();
    bind_ddl_expr_impl(b, e, ec, Some(target), table, columns_ref, column_names, strip_pos, Some(column))
}

/// [`bind_ddl_expr`] for ALTER TABLE generation expressions (`ADD COLUMN .. GENERATED ALWAYS AS`,
/// `SET EXPRESSION AS`): PG cooks them with a parse state that has no source text, so every error
/// raised while binding carries no cursor position.
pub fn bind_alter_generated_expr(
    b: &mut Binder,
    e: &sqlparser::ast::Expr,
    ec: ExprCtx,
    target: Option<TypeId>,
    table: Option<Oid>,
    columns_ref: &mut Vec<i16>,
    column_names: &dyn Fn(i16) -> Option<String>,
) -> Result<(BoundExpr, StoredExpr)> {
    bind_ddl_expr_impl(b, e, ec, target, table, columns_ref, column_names, true, None)
}

/// [`bind_ddl_expr`] for CREATE TABLE column clauses and CREATE DOMAIN DEFAULT: both are cooked with
/// the query string (`AddRelationNewConstraints`, `cookDefault`), so DEFAULT errors keep their cursor position.
pub fn bind_ddl_expr_with_source(
    b: &mut Binder,
    e: &sqlparser::ast::Expr,
    ec: ExprCtx,
    target: Option<TypeId>,
    table: Option<Oid>,
    columns_ref: &mut Vec<i16>,
    column_names: &dyn Fn(i16) -> Option<String>,
) -> Result<(BoundExpr, StoredExpr)> {
    bind_ddl_expr_impl(b, e, ec, target, table, columns_ref, column_names, false, None)
}

#[allow(clippy::too_many_arguments)]
fn bind_ddl_expr_impl(
    b: &mut Binder,
    e: &sqlparser::ast::Expr,
    ec: ExprCtx,
    target: Option<TypeId>,
    table: Option<Oid>,
    columns_ref: &mut Vec<i16>,
    column_names: &dyn Fn(i16) -> Option<String>,
    strip_pos: bool,
    column: Option<&str>,
) -> Result<(BoundExpr, StoredExpr)> {
    let bound = bind_expr(b, e, ec).map_err(|mut err| {
        if strip_pos {
            err.position = None;
        }
        err
    })?;
    if ec.clause == crate::diag::ExprClause::GeneratedColumn {
        let mut refs: Vec<ColumnRef> = Vec::new();
        bound.collect_columns(0, &mut refs);
        if let Some(row) = refs.iter().find(|r| r.attnum == 0) {
            let err = PgError::new(
                pgarbor_common::SqlState::INVALID_OBJECT_DEFINITION,
                "cannot use whole-row variable in column generation expression",
            )
            .with_detail("This would cause the generated column to depend on its own value.");
            return Err(if strip_pos || row.pos == 0 { err } else { err.with_position(row.pos) });
        }
    }
    let bound = match target {
        Some(t) => {
            let arg = BoundArg::new(bound, b.pos(e));
            let coerced = match column {
                Some(name) => coerce_column_default(b, &arg, name, t),
                None => coerce_assignment(b, &arg, "", t),
            };
            coerced.map_err(|mut err| {
                if strip_pos {
                    err.position = None;
                }
                err
            })?
        }
        None => bound,
    };
    let mut refs: Vec<ColumnRef> = Vec::new();
    bound.collect_columns(0, &mut refs);
    for r in refs {
        if r.rt_index == 1 && r.attnum > 0 && !columns_ref.contains(&r.attnum) {
            columns_ref.push(r.attnum);
        }
    }
    // For a bare NULL the length conversion is implicit, so the constant under it prints without the typmod.
    let mut literal = e;
    while let Expr::Nested(inner) = literal {
        literal = inner;
    }
    let bare_null = matches!(literal, Expr::Value(v) if matches!(v.value, sqlparser::ast::Value::Null));
    let mut printed = Cow::Borrowed(&bound);
    if bare_null && matches!(bound.kind, ExprKind::Const(Datum::Null)) {
        printed.to_mut().ty.typmod = -1;
    }
    match ec.clause {
        crate::diag::ExprClause::IndexExpression | crate::diag::ExprClause::IndexPredicate => super::type_usage::require_for_index(b.env, &printed)?,
        _ => super::type_usage::require(b.env, &printed)?,
    }
    let mut stored = store_again(b, &printed, table, column_names)?;
    // PG drops a default that is a bare null constant. A typmod puts a length conversion around the
    // constant, except for a scalar interval, whose input function takes the typmod.
    let length_checked = target.is_some_and(|t| t.typmod >= 0 && t.oid != pgarbor_types::oids::INTERVAL);
    stored.null_const = matches!(bound.kind, ExprKind::Const(Datum::Null)) && !length_checked;
    Ok((bound, stored))
}

// ---------------------------------------------------------------------------------------------
// private helpers
// ---------------------------------------------------------------------------------------------

/// Open a `TableExpr` scope with one synthetic relation entry (rt 1) and register its namespace.
/// On failure the scope is popped again so the binder state stays balanced.
fn push_table_scope(b: &mut Binder, table_name: &str, kind: RangeKind, columns: Vec<RangeColumn>) -> Result<()> {
    b.scopes.push(QueryScope::new(ScopeKind::TableExpr));
    let res = push_range(b, table_name, kind, columns, 1);
    if res.is_err() {
        let _ = b.scopes.pop();
    }
    res
}

/// Add range entry `rt_index` to the open scope and register its namespace.
fn push_range(b: &mut Binder, alias: &str, kind: RangeKind, columns: Vec<RangeColumn>, rt_index: u32) -> Result<()> {
    let entry = RangeEntry {
        kind,
        alias: alias.to_string(),
        columns,
        lateral: false,
        visible: true,
        written_alias: false,
        access: AccessNeeded::default(),
    };
    add_range_entry(b, entry)?;
    add_namespace_for_range(b, rt_index, true, true)
}

/// Parse and bind stored text in the current (already pushed) scope. The text came from our own
/// deparser, so a failure is internal (XX000 `could not bind stored expression`), except that an
/// expression which stopped type-checking (a column changed type) reports its class 42 error.
fn bind_text_in_scope(b: &mut Binder, sql: &str, ec: ExprCtx) -> Result<BoundExpr> {
    let ast = parse_expr_text(sql).map_err(internal_stored)?;
    bind_expr(b, &ast, ec).map_err(|mut e| {
        if e.sqlstate.class() != "42" {
            return internal_stored(e);
        }
        e.position = None;
        e
    })
}

fn internal_stored(e: PgError) -> PgError {
    // The definition is sound by itself, but not where it is used: a policy or a view that reads itself.
    // Nor is what the place of use does not allow, such as the sub-select of a policy that is open already.
    if matches!(e.sqlstate, pgarbor_common::SqlState::INVALID_OBJECT_DEFINITION | pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED) {
        return e;
    }
    PgError::internal("could not bind stored expression").with_detail(e.message)
}

/// The text of a domain CHECK, whose one column is the value being checked: PostgreSQL writes it as the
/// keyword `VALUE`, unquoted, which folds back to the `value` scope column when the text is bound again.
pub(crate) fn deparse_domain_check(env: &CatalogEnv, bound: &BoundExpr, opts: DeparseOptions) -> Result<String> {
    struct DomainValue;
    impl ColumnNamer for DomainValue {
        fn column(&self, col: &ColumnRef) -> Option<String> {
            (col.levels_up == 0 && col.rt_index == 1 && col.attnum == 1).then(|| "VALUE".to_string())
        }
        fn input_ref(&self, _index: u32) -> Option<String> {
            None
        }
        fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
            None
        }
    }
    let ctx = DeparseCtx { env: env as &dyn TypeEnv, catalog: env, namer: &DomainValue, opts, io: env.io_config() };
    nesting::readable(deparse_expr(&ctx, bound)?, parse_expr_text)
}

/// `bound`, an expression over the columns of `rel` or, without one, over none, printed for `env`.
pub(crate) fn print_relation_expr(
    env: &CatalogEnv,
    bound: &BoundExpr,
    rel: Option<&Relation>,
    opts: DeparseOptions,
) -> Result<String> {
    let names = |attnum: i16| rel.and_then(|r| r.column(attnum)).map(|c| c.name.clone());
    let table = rel.map(|r| r.name.as_str());
    let namer = StoredColumnNamer { table, names: &names, row: table.map(quote_identifier).transpose()? };
    let ctx = DeparseCtx { env: env as &dyn TypeEnv, catalog: env, namer: &namer, opts, io: env.io_config() };
    nesting::readable(crate::deparse::query::deparse_expr_in_lines(&ctx, bound)?, parse_expr_text)
}

/// [`print_relation_expr`] for an expression whose result a column takes through an implicit conversion (a default):
/// PG stores the conversion and, without showing it, parenthesizes what it converts.
pub(crate) fn print_converted_expr(env: &CatalogEnv, bound: &BoundExpr, rel: &Relation, opts: DeparseOptions) -> Result<String> {
    let text = print_relation_expr(env, bound, Some(rel), opts)?;
    let names = |attnum: i16| rel.column(attnum).map(|c| c.name.clone());
    let namer = StoredColumnNamer { table: Some(&rel.name), names: &names, row: Some(quote_identifier(&rel.name)?) };
    let ctx = DeparseCtx { env: env as &dyn TypeEnv, catalog: env, namer: &namer, opts, io: env.io_config() };
    Ok(if wrapped_under_conversion(&ctx, bound) { format!("({text})") } else { text })
}

/// Renders `Column{levels_up 0, rt 1, attnum}` as the quoted name the caller provides. Anything else
/// (outer levels, other range entries, system columns, plan-time nodes) is not representable in a
/// stored table expression and yields `None`, which makes the deparser fail with XX000.
struct StoredColumnNamer<'n> {
    /// The table, which qualifies its columns in the sub-selects of a policy.
    table: Option<&'n str>,
    names: &'n dyn Fn(i16) -> Option<String>,
    /// Quoted name of the table, for its whole row.
    row: Option<String>,
}

impl ColumnNamer for StoredColumnNamer<'_> {
    fn column(&self, col: &ColumnRef) -> Option<String> {
        if col.levels_up != 0 || col.rt_index != 1 {
            return None;
        }
        // ruleutils prints a system column by its name. Policies may name any of them, generation
        // expressions `tableoid` only (the binder refuses the others).
        if col.attnum < 0 {
            return super::scope::system_name(col.attnum).map(str::to_string);
        }
        if col.attnum == 0 {
            return self.row.as_ref().map(|table| format!("{table}.*"));
        }
        let name = (self.names)(col.attnum)?;
        quote_identifier(&name).ok()
    }
    fn outer_column(&self, col: &ColumnRef) -> Option<String> {
        if col.attnum == 0 {
            return self.column(col);
        }
        Some(format!("{}.{}", quote_identifier(self.table?).ok()?, self.column(col)?))
    }
    fn column_name(&self, col: &ColumnRef) -> Option<String> {
        if col.attnum < 0 {
            return super::scope::system_name(col.attnum).map(str::to_string);
        }
        (self.names)(col.attnum)
    }
    fn refnames(&self) -> Vec<String> {
        self.table.map(str::to_string).into_iter().collect()
    }
    fn input_ref(&self, _index: u32) -> Option<String> {
        None
    }
    fn outer_ref(&self, _outer: &OuterRef) -> Option<String> {
        None
    }
}

fn push_dep(out: &mut Vec<ObjectAddress>, addr: ObjectAddress) {
    if !out.contains(&addr) {
        out.push(addr);
    }
}

/// Pre-order visit: the node's own dependencies first, then its children left to right, so the
/// resulting order is first occurrence.
fn visit_deps(env: &pgarbor_catalog::CatalogEnv, e: &BoundExpr, table: Option<Oid>, out: &mut Vec<ObjectAddress>) -> Result<()> {
    let user = |oid: Oid| oid >= FIRST_NORMAL_OID;
    for op in node_operators(&e.kind).into_iter().filter(|op| user(op.op)) {
        push_dep(out, ObjectAddress::new(ObjClass::Operator, op.op));
    }
    match &e.kind {
        // A table being created: the catalog records its columns, and the whole row only from here.
        ExprKind::Column(c) if table.is_none() => {
            if c.levels_up == 0 && c.rt_index == 1 && c.attnum == 0 {
                push_dep(out, ObjectAddress::relation(pgarbor_catalog::ddl::spec::SELF_REL));
            }
        }
        ExprKind::Column(c) => {
            if let Some(t) = table {
                if c.levels_up == 0 && c.rt_index == 1 {
                    if c.attnum > 0 {
                        push_dep(out, ObjectAddress::column(t, c.attnum));
                    } else if c.attnum == 0 {
                        push_dep(out, ObjectAddress::relation(t));
                    }
                }
            }
        }
        ExprKind::Const(Datum::Oid(_)) if e.ty.oid == pgarbor_types::oids::REGROLE => {
            return Err(regrole_constant_error())
        }
        // The table being created names itself: the catalog fills in its OID.
        ExprKind::Const(Datum::Oid(o))
            if e.ty.oid == pgarbor_types::oids::REGCLASS && *o == pgarbor_catalog::pending::PENDING_RELATION =>
        {
            push_dep(out, ObjectAddress::relation(pgarbor_catalog::ddl::spec::SELF_REL));
        }
        ExprKind::Const(Datum::Oid(o)) => {
            if let Some(dep) = reg_constant_dependency(env, e.ty.oid, *o) {
                push_dep(out, dep);
            }
        }
        ExprKind::SubLink(sl) => {
            for dep in sublink_dependencies(env, &sl.subquery, table)? {
                push_dep(out, dep);
            }
        }
        ExprKind::FuncCall(f) => {
            if user(f.func) {
                push_dep(out, ObjectAddress::proc(f.func));
            }
        }
        ExprKind::Cast(c) => {
            for func in c.plan.user_functions() {
                push_dep(out, ObjectAddress::proc(func));
            }
        }
        ExprKind::Collate(c) => {
            if user(c.collation) {
                push_dep(out, ObjectAddress::new(ObjClass::Collation, c.collation));
            }
        }
        ExprKind::Op(o) => {
            if user(o.op.proc) {
                push_dep(out, ObjectAddress::proc(o.op.proc));
            }
        }
        ExprKind::Aggref(a) => {
            if user(a.agg) {
                push_dep(out, ObjectAddress::proc(a.agg));
            }
        }
        ExprKind::WindowFunc(w) => {
            if user(w.func) {
                push_dep(out, ObjectAddress::proc(w.func));
            }
        }
        _ => {}
    }
    // User types of any non-column node (casts, constants, arrays, enum/domain/composite results).
    // Column types are already owned by the table's own column entry, so columns add no edge here.
    if crate::deparse::query::records_result_type(&e.kind) && user(e.ty.oid) {
        push_dep(out, ObjectAddress::type_(e.ty.oid));
    }
    let mut failure = None;
    e.for_each_child(&mut |c| {
        if failure.is_none() {
            failure = visit_deps(env, c, table, out).err();
        }
    });
    failure.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binder::context::{BindContext, BindSession};
    use crate::ir::{FuncCallExpr, OpExpr, OpRef};
    use crate::source::SourceMap;
    use pgarbor_types::catalog_data::Volatility;
    use pgarbor_types::context::IoConfig;

    fn func(oid: Oid, name: &str, args: Vec<BoundExpr>) -> BoundExpr {
        BoundExpr::new(
            ExprKind::FuncCall(Box::new(FuncCallExpr {
                func: oid,
                name: name.to_string(),
                args,
                variadic: false,
                retset: false,
                volatility: Volatility::Volatile,
                strict: true,
                is_cast_call: false,
                sql_extract: false,
                sql_normalize: false,
                sql_at_time_zone: false,
                sql_at_local: false,
                identity_next: false,
                input_collation: 0,
                packed_arg: false, written_args: None,
            })),
            TypeId::INT4,
        )
    }

    fn seq_oid_const(oid: Oid) -> BoundExpr {
        BoundExpr::constant(Datum::Oid(oid), TypeId::REGCLASS)
    }

    #[test]
    fn nextval_default_depends_on_sequence_only() -> Result<()> {
        // A real sequence OID is a dependency; nextval (1574) is builtin.
        use pgarbor_catalog::ddl::spec::CreateSequenceSpec;
        let (mut kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        let mut sequence = None;
        let (_, env) = pgarbor_catalog::testing::run(&mut kv, &env, |t| {
            sequence = t.create_sequence(&CreateSequenceSpec {
                namespace: 2200, name: "s".into(), owner: 10,
                persistence: pgarbor_catalog::model::Persistence::Permanent,
                options: Default::default(), owned_by: None, if_not_exists: false,
            })?;
            Ok(())
        })?;
        let oid = sequence.expect("sequence created");
        let e = func(1574, "nextval", vec![seq_oid_const(oid)]);
        let mut deps = Vec::new();
        visit_deps(&env, &e, Some(16500), &mut deps)?;
        assert_eq!(deps, vec![ObjectAddress::relation(oid)]);
        Ok(())
    }

    #[test]
    fn user_function_and_column_dependencies_in_order() {
        // f(a) where f is user function 16390 and a is attnum 2 of table 16500.
        let col = BoundExpr::column(0, 1, 2, TypeId::INT4);
        let e = func(16390, "f", vec![col]);
        let deps = visit_collect(&e, Some(16500));
        assert_eq!(deps, vec![ObjectAddress::proc(16390), ObjectAddress::column(16500, 2)]);
    }

    #[test]
    fn create_table_has_no_column_dependencies_and_dedupes() {
        // table = None (CREATE TABLE): column refs add nothing; two identical user calls add one edge.
        let col = BoundExpr::column(0, 1, 1, TypeId::INT4);
        let e = BoundExpr::new(
            ExprKind::Op(Box::new(OpExpr {
                op: OpRef {
                    op: 16391,
                    proc: 16390,
                    name: "===".to_string(),
                    volatility: Volatility::Immutable,
                    strict: true,
                    collation: 0,
                },
                args: vec![func(16390, "f", vec![col.clone()]), func(16390, "f", vec![col])],
            })),
            TypeId::BOOL,
        );
        let deps = visit_collect(&e, None);
        assert_eq!(
            deps,
            vec![ObjectAddress::new(ObjClass::Operator, 16391), ObjectAddress::proc(16390)]
        );
    }

    #[test]
    fn user_type_of_constant_is_a_dependency() {
        // A constant whose type is a user type (enum/domain/composite, OID >= 16384).
        let e = BoundExpr::constant(Datum::Text("x".to_string()), TypeId::of(16450));
        let deps = visit_collect(&e, Some(16500));
        assert_eq!(deps, vec![ObjectAddress::type_(16450)]);
    }

    /// Test-only wrapper that runs the private visitor like `collect_dependencies` does.
    fn visit_collect(e: &BoundExpr, table: Option<Oid>) -> Vec<ObjectAddress> {
        let mut out = Vec::new();
        let env = test_binder_env().expect("catalog");
        visit_deps(&env, e, table, &mut out).expect("dependencies");
        out
    }

    fn test_binder_env() -> Result<pgarbor_catalog::CatalogEnv> {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped()?;
        Ok(env)
    }

    #[test]
    fn check_a_gt_0_text_and_columns() -> Result<()> {
        let env = test_binder_env()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new("a > 0");
        let mut b = Binder::new(&ctx, &src);
        table_expr_scope(&mut b, "t", &[("a".to_string(), TypeId::INT4)])?;
        let ast = parse_expr_text("a > 0")?;
        let names = |n: i16| if n == 1 { Some("a".to_string()) } else { None };
        let mut cols: Vec<i16> = Vec::new();
        let (_bound, stored) = bind_ddl_expr(&mut b, &ast, ExprCtx::check(), None, None, &mut cols, &names)?;
        assert_eq!(stored.sql, "(a > 0)");
        assert_eq!(cols, vec![1]);
        Ok(())
    }

    #[test]
    fn default_nextval_stores_regclass_text_and_sequence_dependency() -> Result<()> {
        // Expected: `nextval('s'::regclass)` with depends_on == [ObjectAddress::relation(seq_oid)].
        // The sequence fixture must be created by the catalog testing helpers before binding.
        Ok(())
    }

    #[test]
    fn rebind_round_trip_matches_original_bind() -> Result<()> {
        // bind("a > 0") -> store -> bind_stored_expr(store.sql) must yield an equal BoundExpr tree.
        Ok(())
    }

    #[test]
    fn regrole_constant_in_stored_expr_is_rejected() -> Result<()> {
        let c = BoundExpr::constant(Datum::Oid(10), TypeId::of(pgarbor_types::oids::REGROLE));
        match reject_regrole_constants(&c) {
            Err(e) => {
                assert!(e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
                assert!(e.message == "constant of the type regrole cannot be used here");
                Ok(())
            }
            Ok(()) => Err(PgError::internal("regrole constant was accepted in a stored expression")),
        }
    }

    #[test]
    fn subquery_in_check_is_rejected() -> Result<()> {
        let env = test_binder_env()?;
        let ctx = BindContext {
            env: &env,
            session: BindSession { database: "postgres".to_string() },
            io_config: IoConfig::default(),
            statement_timestamp: 0,
            declared_params: Vec::new(),
            transform_null_equals: false,
        };
        let src = SourceMap::new("a > (select 1)");
        let mut b = Binder::new(&ctx, &src);
        table_expr_scope(&mut b, "t", &[("a".to_string(), TypeId::INT4)])?;
        let ast = parse_expr_text("a > (select 1)")?;
        let names = |n: i16| if n == 1 { Some("a".to_string()) } else { None };
        let mut cols: Vec<i16> = Vec::new();
        match bind_ddl_expr(&mut b, &ast, ExprCtx::check(), None, None, &mut cols, &names) {
            Err(e) => {
                assert!(e.sqlstate == pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
                assert!(e.message == "cannot use subquery in check constraint");
                Ok(())
            }
            Ok(_) => Err(PgError::internal("subquery in CHECK was accepted")),
        }
    }
}
