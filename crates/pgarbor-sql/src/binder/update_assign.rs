//! `SET` assignment helpers shared by `UPDATE`, `ON CONFLICT DO UPDATE`, and `MERGE`.
//!
//! Extracted from `update_delete.rs` to keep both modules concise.
use pgarbor_catalog::model::IdentityKind;
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::{oids, TypeId};
use sqlparser::ast::helpers::attached_token::AttachedToken;
use sqlparser::ast::{
    Assignment, Expr, Function, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart, Query,
};

use super::target_alias;
use super::super::coerce::{coerce_assignment, record_to_composite_error};
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::bind_arg;
use super::super::expr_sublink::bind_nested_query;
use super::super::insert_target;
use super::super::values::Indirect;
use crate::diag;
use crate::ir::{
    AssignTarget, BoundExpr, DistinctSpec, ExprKind, QueryBody, RowExpr, SubLink, SubLinkKind, TargetColumn, TargetTable,
};

/// SQLSTATE 428C9 `generated_always` (PG `ERRCODE_GENERATED_ALWAYS`).
const GENERATED_ALWAYS: SqlState = SqlState(*b"428C9");

/// A resolved SET target column (non-dropped column of the DML target).
#[derive(Clone, Debug)]
pub(in crate::binder) struct SetCol {
    pub(in crate::binder) attnum: i16,
    pub(in crate::binder) name: String,
    pub(in crate::binder) ty: TypeId,
    /// `GENERATED ALWAYS AS (..) STORED` column: only DEFAULT may be assigned.
    pub(super) generated: bool,
    /// `GENERATED ALWAYS AS IDENTITY` column: only DEFAULT may be assigned.
    pub(super) identity_always: bool,
}

impl SetCol {
    fn from_target(c: &TargetColumn) -> SetCol {
        SetCol {
            attnum: c.attnum,
            name: c.name.clone(),
            ty: c.ty,
            generated: c.generated.is_some(),
            identity_always: matches!(c.identity, Some(IdentityKind::Always)),
        }
    }

    pub(in crate::binder) fn assign_target(&self) -> AssignTarget {
        AssignTarget { attnum: self.attnum, name: self.name.clone(), ty: self.ty }
    }
}

pub(in crate::binder) fn is_subscript_target(b: &Binder, name: &ObjectName) -> bool {
    matches!(
        name.0.last(),
        Some(ObjectNamePart::Identifier(id))
            if b.syntax_marker(id.span) == Some(&crate::table_layout::SyntaxMarker::SubscriptTarget)
    )
}

/// A marked subscripted target, or `SET col.field = ..` on a column of the target.
pub(in crate::binder) fn is_indirected_target(b: &mut Binder, name: &ObjectName, target: &TargetTable) -> bool {
    is_subscript_target(b, name)
        || (name.0.len() > 1
            && name.0.first().and_then(ObjectNamePart::as_ident).is_some_and(|first| {
                let col = b.ident(first);
                target.live_columns().any(|c| c.name == col)
            }))
}

/// Resolve one SET target name against the DML target (PG `transformUpdateTargetList`).
/// The first identifier is the column; further identifiers are indirection (`SET t.c = 1` names
/// column `t`, which does not exist: 42703 with the qualified-name HINT when `t` is the target alias).
pub(in crate::binder) fn resolve_set_column(b: &mut Binder, target: &TargetTable, target_rt: u32, name: &ObjectName) -> Result<SetCol> {
    let pos = b.pos(name);
    let mut idents: Vec<&Ident> = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            ObjectNamePart::Identifier(id) => idents.push(id),
            ObjectNamePart::Function(_) => return Err(diag::syntax("syntax error", pos)),
        }
    }
    let first: &Ident = match idents.first().copied() {
        Some(first) => first,
        None => return Err(diag::syntax("syntax error", pos)),
    };
    let col = b.ident(first);
    let has_indirection = idents.len() > 1;
    if !has_indirection {
        return match target.live_columns().find(|c| c.name == col) {
            Some(c) => Ok(SetCol::from_target(c)),
            // A system column is a real attribute of the relation, so PG reports it as unassignable
            // (`transformAssignedExpr`) rather than as a missing column.
            None if pgarbor_catalog::ddl::common::is_system_column_name(&col) => Err(diag::with_position(
                PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot assign to system column \"{col}\"")),
                pos,
            )),
            None => Err(diag::column_of_relation_missing(&col, &target.name, pos)),
        };
    }
    // Qualified target: a single assignment to a field of a column went to `subscript_assign`, so an
    // existing column here is part of a multiple-column item, which is not executed yet.
    if target.live_columns().any(|c| c.name == col) {
        return Err(diag::unsupported_construct("field or subscript assignment in SET", pos));
    }
    let alias = target_alias(b, target_rt)?;
    let mut err = diag::column_of_relation_missing(&col, &target.name, pos);
    if col == alias {
        err = err.with_hint("SET target columns cannot be qualified with the relation name.");
    }
    Err(err)
}

/// Record that `col` is assigned by this statement; a second assignment is 42601.
pub(in crate::binder) fn claim(seen: &mut Vec<i16>, col: &SetCol) -> Result<()> {
    if seen.contains(&col.attnum) {
        return Err(diag::multiple_assignments(&col.name, None));
    }
    seen.push(col.attnum);
    Ok(())
}

/// `DEFAULT` as the whole source expression. sqlparser yields an unquoted `default` identifier.
pub(in crate::binder) fn is_default_keyword(e: &Expr) -> bool {
    matches!(e, Expr::Identifier(id) if id.quote_style.is_none() && id.value.eq_ignore_ascii_case("default"))
}

/// Generated and identity-ALWAYS columns accept only DEFAULT (PG `rewriteTargetListIU`; identity
/// is checked first, as in PG). These errors carry no position.
pub(in crate::binder) fn check_default_only(col: &SetCol, is_default: bool) -> Result<()> {
    if is_default {
        return Ok(());
    }
    if col.identity_always {
        return Err(PgError::new(GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name))
            .with_detail(format!("Column \"{}\" is an identity column defined as GENERATED ALWAYS.", col.name)));
    }
    if col.generated {
        return Err(PgError::new(GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name))
            .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
    }
    Ok(())
}

/// Bind the value of a single-column assignment (`DEFAULT` or an assignment-coerced expression).
pub(in crate::binder) fn bind_set_value(b: &mut Binder, value: &Expr, col: &SetCol) -> Result<BoundExpr> {
    if is_default_keyword(value) {
        return Ok(BoundExpr::new(ExprKind::SetToDefault { attnum: col.attnum }, col.ty));
    }
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    coerce_assignment(b, &arg, &col.name, col.ty)
}

/// Source of a multi-column assignment `SET (a, b) = <source>`: a parenthesized row, `ROW(..)`, or
/// a sub-SELECT (PG `transformMultiAssignRef`).
pub(super) fn bind_multi_source(b: &mut Binder, a: &Assignment, cols: &[SetCol]) -> Result<BoundExpr> {
    let pos = b.pos(&a.value);
    if let Expr::Subquery(q) = &a.value {
        return bind_subquery_source(b, q, cols, &[], pos);
    }
    match row_source_items(b, a, cols.len())? {
        Some(items) => {
            let refs: Vec<&Expr> = items.iter().collect();
            bind_row_items(b, &refs, cols, pos)
        }
        None => Err(multi_source_error(pos)),
    }
}

/// The expressions of a row source, `t.*` items expanded; `None` for any other source.
pub(in crate::binder) fn row_source_items(b: &mut Binder, a: &Assignment, targets: usize) -> Result<Option<Vec<Expr>>> {
    let items: Option<Vec<Expr>> = match &a.value {
        Expr::Tuple(items) => Some(items.clone()),
        Expr::Nested(e) if targets == 1 => Some(vec![e.as_ref().clone()]),
        Expr::Function(f) => row_function_args(f),
        _ => None,
    };
    items.map(|items| expand_row_stars(b, items)).transpose()
}

pub(in crate::binder) fn multi_source_error(pos: Option<u32>) -> PgError {
    diag::with_position(
        PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression"),
        pos,
    )
}

/// Each `t.*` item of a row source becomes the columns of `t` (PG `transformExpressionList`). A name that is
/// no FROM item stays a whole-row value.
fn expand_row_stars(b: &mut Binder, items: Vec<Expr>) -> Result<Vec<Expr>> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Expr::QualifiedWildcard(name, _) = &item else {
            out.push(item);
            continue;
        };
        let qualifier = b.qual(name)?;
        if super::super::scope::find_rel_item(b, qualifier.schema_str(), &qualifier.name, qualifier.pos)?.is_none() {
            out.push(item);
            continue;
        }
        let written: Vec<Ident> = name.0.iter().filter_map(|part| part.as_ident().cloned()).collect();
        let span = written.first().map_or_else(sqlparser::tokenizer::Span::empty, |id| id.span);
        for (column, _) in super::super::scope::expand_star(b, Some(&qualifier), qualifier.pos)? {
            let mut path = written.clone();
            let mut field = Ident::with_quote('"', column);
            field.span = span;
            path.push(field);
            out.push(Expr::CompoundIdentifier(path));
        }
    }
    Ok(out)
}

/// `ROW(e1, e2, ..)` arguments when `f` is the unquoted function `row`.
fn row_function_args(f: &Function) -> Option<Vec<Expr>> {
    if !super::super::expr_func::is_row_keyword(f) {
        return None;
    }
    match &f.args {
        FunctionArguments::None => Some(Vec::new()),
        FunctionArguments::List(list) => {
            let mut out: Vec<Expr> = Vec::with_capacity(list.args.len());
            for arg in &list.args {
                match arg {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(e.clone()),
                    FunctionArg::Unnamed(FunctionArgExpr::QualifiedWildcard(name)) => {
                        out.push(Expr::QualifiedWildcard(name.clone(), AttachedToken::empty()));
                    }
                    _ => return None,
                }
            }
            Some(out)
        }
        FunctionArguments::Subquery(_) => None,
    }
}

/// Row source: one expression per target column (`DEFAULT` allowed per item). A single target
/// yields its scalar value; several targets yield a `Row` of coerced values.
fn bind_row_items(b: &mut Binder, items: &[&Expr], cols: &[SetCol], pos: Option<u32>) -> Result<BoundExpr> {
    if items.len() != cols.len() {
        return Err(diag::syntax("number of columns does not match number of values", pos));
    }
    let mut args: Vec<BoundExpr> = Vec::with_capacity(cols.len());
    for (&e, col) in items.iter().zip(cols.iter()) {
        let is_default = is_default_keyword(e);
        let v = bind_set_value(b, e, col)?;
        check_default_only(col, is_default)?;
        args.push(v);
    }
    if args.len() == 1
        && let Some(v) = args.pop() {
            return Ok(v);
        }
    let names: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
    Ok(BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), TypeId::of(oids::RECORD)))
}

/// Sub-SELECT source: `SubLink{kind: Row}`. An output that is not of its column's type is
/// assignment-coerced in the projection of a plain sub-SELECT. Under DISTINCT, ORDER BY or a set
/// operation the coercion would change the rows chosen, which is 0A000.
/// `parts` says, by output, which values go into a part of their column, for the wording of a mismatch.
pub(in crate::binder) fn bind_subquery_source(
    b: &mut Binder,
    q: &Query,
    cols: &[SetCol],
    parts: &[Option<&Indirect>],
    pos: Option<u32>,
) -> Result<BoundExpr> {
    let mut bq = bind_nested_query(b, q, ExprCtx::update_set())?;
    if bq.output.len() != cols.len() {
        return Err(diag::syntax("number of columns does not match number of values", pos));
    }
    for (n, col) in cols.iter().enumerate() {
        check_default_only(col, false)?;
        let Some(ty) = bq.output.get(n).map(|out| out.ty) else { continue };
        if ty.oid == col.ty.oid && (col.ty.typmod == -1 || ty.typmod == col.ty.typmod) {
            continue;
        }
        // The sub-select's column is a record by the time it is assigned, however it is written.
        if let Some(output) = bq.output.get(n) {
            let value = BoundArg { expr: BoundExpr::null(output.ty), pos };
            if let Some(error) = record_to_composite_error(b, &value, col.ty) {
                return Err(error);
            }
        }
        let unsupported = || diag::unsupported_construct("type coercion of a multiple-column UPDATE sub-SELECT", pos);
        let plain = bq.order_by.is_empty();
        let QueryBody::Select(select) = &mut bq.body else { return Err(unsupported()) };
        if !plain || !matches!(select.distinct, DistinctSpec::None) {
            return Err(unsupported());
        }
        let target = select.target_list.iter_mut().filter(|t| !t.junk).nth(n).ok_or_else(unsupported)?;
        let arg = BoundArg { expr: target.expr.clone(), pos };
        let coerced = match parts.get(n).copied().flatten() {
            Some(part) => insert_target::coerce_indirect(b, &arg, &col.name, col.ty, part)?,
            None => coerce_assignment(b, &arg, &col.name, col.ty)?,
        };
        target.expr = coerced;
        if let Some(out) = bq.output.get_mut(n) {
            out.ty = col.ty;
        }
    }
    b.scope_mut()?.has_sublinks = true;
    Ok(BoundExpr::new(
        ExprKind::SubLink(Box::new(SubLink {
            kind: SubLinkKind::Row,
            test: None,
            ops: Vec::new(),
            eq_ops: Vec::new(),
            subquery: std::sync::Arc::new(bq),
        })),
        TypeId::of(oids::RECORD),
    ))
}
