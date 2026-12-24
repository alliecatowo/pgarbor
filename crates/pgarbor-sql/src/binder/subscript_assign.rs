//! `UPDATE .. SET col[i] = value` and `SET col.field = value` (PG `transformAssignmentIndirection`).
//! For a subscripted target the parser hands the target and value over as one marker call (see
//! [`crate::parser::SUBSCRIPT_ASSIGN_MARKER`]); a field-only target is an ordinary qualified name.
//! The path is bound as for an INSERT column entry, and several assignments to one column nest, so
//! each reads the old row and keeps the others' results.
use pgarbor_common::{PgError, Result};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{registry, TypeId};
use sqlparser::ast::{AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::insert_target;
use super::update_delete::{check_default_only, claim, is_default_keyword, is_subscript_target, resolve_set_column, SetCol};
use crate::diag;
use crate::ir::{Assignment, BoundExpr, CoercionForm, TargetTable};

/// The `(target, value)` arguments of the marker call.
fn parts(call: &Expr) -> Option<(&Expr, &[AccessExpr], &Expr)> {
    let Expr::Function(f) = call else { return None };
    let FunctionArguments::List(list) = &f.args else { return None };
    match list.args.as_slice() {
        [FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::CompoundFieldAccess { root, access_chain })), FunctionArg::Unnamed(FunctionArgExpr::Expr(value))] => {
            Some((root, access_chain, value))
        }
        _ => None,
    }
}

fn field_access(id: &Ident) -> AccessExpr {
    AccessExpr::Dot(Expr::Identifier(id.clone()))
}

/// Bind one indirected target. `name` is either the marked form (`col.<marker>`, with the path and
/// value in `call`) or a plain `col.field..` whose value is `call` itself.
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
    let marked = is_subscript_target(name);
    let (root, chain, value): (Ident, Vec<AccessExpr>, &Expr) = if marked {
        let unsupported = || diag::unsupported_construct("this form of subscripted assignment in SET", pos);
        let (root, chain, value) = parts(call).ok_or_else(unsupported)?;
        match root {
            Expr::Identifier(id) => (id.clone(), chain.to_vec(), value),
            Expr::CompoundIdentifier(ids) => {
                let (first, rest) = ids.split_first().ok_or_else(unsupported)?;
                (first.clone(), rest.iter().map(field_access).chain(chain.iter().cloned()).collect(), value)
            }
            _ => return Err(unsupported()),
        }
    } else {
        let mut ids = name.0.iter().filter_map(ObjectNamePart::as_ident);
        let first = ids.next().ok_or_else(|| diag::syntax("syntax error", pos))?;
        (first.clone(), ids.map(field_access).collect(), call)
    };
    // The column is checked first: a name that is no column takes no indirection.
    let root_name = b.ident(&root);
    let col = if target.live_columns().any(|c| c.name == root_name) {
        resolve_set_column(b, target, target_rt, &ObjectName(vec![ObjectNamePart::Identifier(root.clone())]))?
    } else {
        // Keep the qualification (`t.col[1]`) for the error and its hint.
        let mut parts = vec![ObjectNamePart::Identifier(root.clone())];
        if let Some(AccessExpr::Dot(Expr::Identifier(id))) = chain.first() {
            parts.push(ObjectNamePart::Identifier(id.clone()));
        }
        resolve_set_column(b, target, target_rt, &ObjectName(parts))?
    };
    let entry = insert_target::bind_path(b, target, root, chain.into_iter(), pos, true)?;

    if is_default_keyword(value) {
        return Err(insert_target::default_error(&entry));
    }
    let required = entry.value_ty(col.ty);
    let kind = entry.indirect().ok_or_else(|| PgError::internal("indirected SET target without indirection"))?;
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    let value = insert_target::coerce_indirect(b, &arg, &col.name, required, &kind)?;

    let previous = subscripted.iter().find(|(attnum, _)| *attnum == col.attnum).map(|&(_, at)| at);
    let container = match previous.and_then(|at| out.get(at)) {
        Some(assignment) => assignment.value.clone(),
        None => {
            if !b.storing_definition {
                claim(seen, &col)?;
            }
            check_default_only(&col, false)?;
            let base = registry::base_type(b.env, col.ty.oid);
            container_column(b, &col, base, target_rt, pos)?
        }
    };
    let value = insert_target::compose(b, container, &entry.path, value)?;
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
