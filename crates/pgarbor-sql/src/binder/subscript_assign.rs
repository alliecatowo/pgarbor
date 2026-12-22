//! `UPDATE .. SET col[i] = value` (PG `transformAssignmentSubscripts`). The parser hands the target and
//! value over as one marker call (see [`crate::parser::SUBSCRIPT_ASSIGN_MARKER`]). Several element
//! assignments to one column nest, so each reads the old row and keeps the others' results.
//! Arrays (elements and slices) and `point`, `line`, `lseg` and `box` are executed; jsonb is 0A000.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{oids, registry, Datum, TypeEnv, TypeId};
use sqlparser::ast::{
    AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart, Subscript,
};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::insert_target;
use super::update_delete::{check_default_only, claim, is_default_keyword, resolve_set_column, SetCol};
use crate::diag;
use crate::ir::{Assignment, BoundExpr, CoercionForm, ExprKind, SubscriptAssignExpr, SubscriptExpr, TargetTable};

/// The `(target, value)` arguments of the marker call.
fn parts(call: &Expr) -> Option<(&[AccessExpr], &Expr)> {
    let Expr::Function(f) = call else { return None };
    let FunctionArguments::List(list) = &f.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::CompoundFieldAccess { access_chain, .. })), FunctionArg::Unnamed(FunctionArgExpr::Expr(value))] => {
            Some((access_chain, value))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bind(
    b: &mut Binder,
    name: &ObjectName,
    call: &Expr,
    target: &TargetTable,
    target_rt: u32,
    seen: &mut Vec<i16>,
    subscripted: &mut Vec<(i16, usize)>,
    out: &mut Vec<Assignment>,
) -> Result<()> {
    let pos = b.pos(name);
    // The last name part is the parser's marker.
    let column: Vec<ObjectNamePart> = name.0.iter().take(name.0.len().saturating_sub(1)).cloned().collect();
    let col = resolve_set_column(b, target, target_rt, &ObjectName(column))?;
    let Some((chain, value)) = parts(call) else {
        return Err(diag::unsupported_construct("this form of subscripted assignment in SET", pos));
    };
    if chain.iter().any(|a| matches!(a, AccessExpr::Dot(_))) {
        return bind_field(b, &col, chain, value, target, target_rt, pos, seen, subscripted, out);
    }
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, col.ty.oid);
    let fixed_length = matches!(base, oids::POINT | oids::LINE | oids::LSEG | oids::BOX);
    let elem = match base {
        oids::POINT | oids::LINE => oids::FLOAT8,
        oids::LSEG | oids::BOX => oids::POINT,
        oids::JSONB => return Err(PgError::unimplemented("SQL-28", "jsonb subscript assignment in UPDATE")),
        _ => match registry::element_type_of(env, base) {
            Some(elem) => elem,
            None => {
                let msg = format!(
                    "cannot subscript type {} because it does not support subscripting",
                    b.type_name(TypeId::of(base))
                );
                return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
            }
        },
    };

    if fixed_length && chain.iter().any(|a| matches!(a, AccessExpr::Subscript(Subscript::Slice { .. }))) {
        let msg = "updates on slices of fixed-length arrays not implemented";
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
    }
    // The subscripts bind as in a read: a slice anywhere makes every subscript a slice.
    let probe = BoundArg::new(BoundExpr::constant(Datum::Null, TypeId::of(base)), pos);
    let bound = super::expr_misc::bind_subscripts(b, probe, chain, ExprCtx::update_set())?;
    let ExprKind::Subscript(sub) = bound.expr.kind else {
        return Err(PgError::internal("subscript binding did not produce a subscript expression"));
    };
    let SubscriptExpr { subscripts, is_slice, .. } = *sub;

    if is_default_keyword(value) {
        let err = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "cannot set an array element to DEFAULT");
        return Err(diag::with_position(err, pos));
    }
    // A slice is assigned from a value of the container's own type.
    let required = TypeId::of(if is_slice { base } else { elem });
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    let coerced = coerce::try_coerce(b, &arg, required, CastContext::Assignment, CoercionForm::Implicit)?;
    let Some(value) = coerced else {
        let msg = format!(
            "subscripted assignment to \"{}\" requires type {} but expression is of type {}",
            col.name,
            b.type_name(required),
            b.type_name(arg.ty())
        );
        let err = PgError::new(SqlState::DATATYPE_MISMATCH, msg)
            .with_hint("You will need to rewrite or cast the expression.");
        return Err(diag::with_position(err, pos));
    };

    let (previous, container) = partial_container(b, &col, base, target_rt, pos, seen, subscripted, out)?;
    let node = SubscriptAssignExpr { container, subscripts, is_slice, value };
    let value = BoundExpr::new(ExprKind::SubscriptAssign(Box::new(node)), TypeId::of(base));
    store(&col, value, previous, subscripted, out);
    Ok(())
}

/// The value a partial assignment to `col` starts from: the result of an earlier one in the same SET
/// list (with its position in `out`), or else the old column.
#[allow(clippy::too_many_arguments)]
fn partial_container(
    b: &mut Binder,
    col: &SetCol,
    base: pgarbor_common::Oid,
    target_rt: u32,
    pos: Option<u32>,
    seen: &mut Vec<i16>,
    subscripted: &[(i16, usize)],
    out: &[Assignment],
) -> Result<(Option<usize>, BoundExpr)> {
    let previous = subscripted.iter().find(|(attnum, _)| *attnum == col.attnum).map(|&(_, at)| at);
    if let Some(assignment) = previous.and_then(|at| out.get(at)) {
        return Ok((previous, assignment.value.clone()));
    }
    claim(seen, col)?;
    check_default_only(col, false)?;
    Ok((None, container_column(b, col, base, target_rt, pos)?))
}

fn store(col: &SetCol, value: BoundExpr, previous: Option<usize>, subscripted: &mut Vec<(i16, usize)>, out: &mut Vec<Assignment>) {
    match previous.and_then(|at| out.get_mut(at)) {
        Some(assignment) => assignment.value = value,
        None => {
            subscripted.push((col.attnum, out.len()));
            out.push(Assignment { targets: vec![col.assign_target()], value });
        }
    }
}

/// `SET col.field = value`, and any longer path that goes through a field (PG
/// `transformAssignmentIndirection`).
#[allow(clippy::too_many_arguments)]
pub(super) fn bind_field(
    b: &mut Binder,
    col: &SetCol,
    chain: &[AccessExpr],
    value: &Expr,
    target: &TargetTable,
    target_rt: u32,
    pos: Option<u32>,
    seen: &mut Vec<i16>,
    subscripted: &mut Vec<(i16, usize)>,
    out: &mut Vec<Assignment>,
) -> Result<()> {
    let root = Ident::with_quote('"', col.name.clone());
    let entry = insert_target::bind_path(b, target, root, chain.iter().cloned(), pos)?;
    if is_default_keyword(value) {
        return Err(insert_target::default_error(&entry));
    }
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    let value = match entry.indirect() {
        Some(kind) => insert_target::coerce_indirect(b, &arg, &col.name, entry.value_ty(col.ty), &kind)?,
        None => return Err(PgError::internal("field assignment without a path")),
    };
    let base = registry::base_type(b.env, col.ty.oid);
    let (previous, container) = partial_container(b, col, base, target_rt, pos, seen, subscripted, out)?;
    store(col, insert_target::compose(container, &entry.path, value), previous, subscripted, out);
    Ok(())
}

/// `SET col.field = value` (PG `transformAssignmentIndirection`, the field case): a field store over
/// the old row, or over the store a previous assignment to the same column made.
#[allow(clippy::too_many_arguments)]
pub(super) fn bind_field(
    b: &mut Binder,
    idents: &[Ident],
    value: &Expr,
    pos: Option<u32>,
    target: &TargetTable,
    target_rt: u32,
    seen: &mut Vec<i16>,
    subscripted: &mut Vec<(i16, usize)>,
    out: &mut Vec<Assignment>,
) -> Result<()> {
    let Some((root, fields)) = idents.split_first() else {
        return Err(PgError::internal("field assignment without a column"));
    };
    let column = ObjectName(vec![ObjectNamePart::Identifier(root.clone())]);
    let col = resolve_set_column(b, target, target_rt, &column)?;
    let chain = fields.iter().map(|id| AccessExpr::Dot(Expr::Identifier(id.clone())));
    let entry = insert_target::bind_path(b, target, root.clone(), chain, pos)?;
    if is_default_keyword(value) {
        return Err(insert_target::default_error(&entry));
    }
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    let required = entry.value_ty(col.ty);
    let value = match entry.indirect() {
        Some(kind) => insert_target::coerce_indirect(b, &arg, &col.name, required, &kind)?,
        None => return Err(PgError::internal("field assignment without a field")),
    };
    let base = registry::base_type(b.env, col.ty.oid);
    let previous = subscripted.iter().find(|(attnum, _)| *attnum == col.attnum).map(|&(_, at)| at);
    let container = match previous.and_then(|at| out.get(at)) {
        Some(assignment) => assignment.value.clone(),
        None => {
            claim(seen, &col)?;
            check_default_only(&col, false)?;
            container_column(b, &col, base, target_rt, pos)?
        }
    };
    let value = insert_target::compose(container, &entry.path, value);
    match previous.and_then(|at| out.get_mut(at)) {
        Some(assignment) => assignment.value = value,
        None => {
            subscripted.push((col.attnum, out.len()));
            out.push(Assignment { targets: vec![col.assign_target()], value });
        }
    }
    Ok(())
}

/// The old value of the column, as its base type.
fn container_column(b: &mut Binder, col: &SetCol, base: pgarbor_common::Oid, target_rt: u32, pos: Option<u32>) -> Result<BoundExpr> {
    let column = BoundExpr::column(0, target_rt, col.attnum, col.ty);
    if col.ty.oid == base {
        return Ok(column);
    }
    let arg = BoundArg::new(column, pos);
    coerce::try_coerce(b, &arg, TypeId::of(base), CastContext::Implicit, CoercionForm::Implicit)?
        .ok_or_else(|| PgError::internal("subscript assignment: domain does not coerce to its base type"))
}

/// A domain column takes the finished value through its constraints.
pub(super) fn finish(
    b: &mut Binder,
    subscripted: &[(i16, usize)],
    target: &TargetTable,
    out: &mut [Assignment],
) -> Result<()> {
    for &(attnum, at) in subscripted {
        let Some(column) = target.live_columns().find(|c| c.attnum == attnum) else { continue };
        let Some(assignment) = out.get_mut(at) else { continue };
        if assignment.value.ty != column.ty {
            let arg = BoundArg::new(assignment.value.clone(), None);
            assignment.value = coerce::coerce_assignment(b, &arg, &column.name, column.ty)?;
        }
    }
    Ok(())
}
