//! `UPDATE .. SET col[i] = value` (PG `transformAssignmentSubscripts`). The parser hands the target and
//! value over as one marker call (see [`crate::parser::SUBSCRIPT_ASSIGN_MARKER`]). Several element
//! assignments to one column nest, so each reads the old row and keeps the others' results.
//! `point`, `line`, `lseg` and `box` are executed; array and jsonb element assignment is 0A000.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{oids, registry, TypeEnv, TypeId};
use sqlparser::ast::{
    AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, ObjectName, ObjectNamePart, Subscript,
};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::update_delete::{check_default_only, claim, is_default_keyword, resolve_set_column, SetCol};
use crate::diag;
use crate::ir::{Assignment, BoundExpr, CoercionForm, ExprKind, SubscriptAssignExpr, TargetTable};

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
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, col.ty.oid);
    let elem = match base {
        oids::POINT | oids::LINE => oids::FLOAT8,
        oids::LSEG | oids::BOX => oids::POINT,
        oids::JSONB => return Err(PgError::unimplemented("SQL-28", "jsonb subscript assignment in UPDATE")),
        _ if registry::element_type_of(env, base).is_some() => {
            return Err(PgError::unimplemented("SQL-28", "array element assignment in UPDATE"))
        }
        _ => {
            let msg = format!(
                "cannot subscript type {} because it does not support subscripting",
                b.type_name(TypeId::of(base))
            );
            return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
        }
    };

    let mut subscripts = Vec::with_capacity(chain.len());
    let mut is_slice = false;
    for access in chain {
        match access {
            AccessExpr::Subscript(Subscript::Index { index }) => {
                subscripts.push(super::expr_misc::bind_index(b, index, ExprCtx::update_set())?);
            }
            AccessExpr::Subscript(Subscript::Slice { .. }) => is_slice = true,
            AccessExpr::Dot(_) => {
                return Err(diag::unsupported_construct("field assignment into a subscript in SET", pos))
            }
        }
    }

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
    if is_slice {
        let msg = "updates on slices of fixed-length arrays not implemented";
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
    }

    let previous = subscripted.iter().find(|(attnum, _)| *attnum == col.attnum).map(|&(_, at)| at);
    let container = match previous.and_then(|at| out.get(at)) {
        Some(assignment) => assignment.value.clone(),
        None => {
            claim(seen, &col)?;
            check_default_only(&col, false)?;
            container_column(b, &col, base, target_rt, pos)?
        }
    };
    let node = SubscriptAssignExpr { container, subscripts, value };
    let value = BoundExpr::new(ExprKind::SubscriptAssign(Box::new(node)), TypeId::of(base));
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
