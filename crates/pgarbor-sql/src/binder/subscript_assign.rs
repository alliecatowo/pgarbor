//! `UPDATE .. SET col[i] = value` and `SET col.field = value` (PG `transformAssignmentIndirection`).
//! For a subscripted target the parser hands the target and value over as one exact-`Span` marker
//! call ([`crate::table_layout::SyntaxMarker::SubscriptAssign`]); a field-only target is an ordinary
//! qualified name.
//! The path is bound as for an INSERT column entry, and several assignments to one column nest, so
//! each reads the old row and keeps the others' results.
use pgarbor_common::{PgError, Result};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{registry, TypeId};
use sqlparser::ast::{AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, ObjectName, ObjectNamePart};

use super::coerce;
use super::context::{Binder, BoundArg, ExprCtx};
use super::expr::bind_arg;
use super::insert_target::{self, InsertCol};
use super::update_delete::{
    bind_set_value, bind_subquery_source, check_default_only, claim, is_default_keyword, is_indirected_target, is_subscript_target,
    multi_source_error, resolve_set_column, row_source_items, SetCol,
};
use crate::diag;
use crate::ir::{Assignment, BoundExpr, CoercionForm, ExprKind, FieldSelect, RowExpr, TargetTable};

/// The `(target, value)` arguments of the marker call.
fn parts<'a>(b: &Binder, call: &'a Expr) -> Option<(&'a Expr, &'a [AccessExpr], &'a Expr)> {
    let Expr::Function(f) = call else { return None };
    let marked = matches!(
        f.name.0.as_slice(),
        [ObjectNamePart::Identifier(id)]
            if b.syntax_marker(id.span) == Some(&crate::table_layout::SyntaxMarker::SubscriptAssign)
    );
    if !marked {
        return None;
    }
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

pub(super) struct AssignState<'a> {
    pub target: &'a TargetTable,
    pub target_rt: u32,
    pub seen: &'a mut Vec<i16>,
    pub subscripted: &'a mut Vec<(i16, usize)>,
    pub out: &'a mut Vec<Assignment>,
}

/// Bind one indirected target. `name` is either the marked form (`col.<marker>`, with the path and
/// value in `call`) or a plain `col.field..` whose value is `call` itself.
pub(super) fn bind(b: &mut Binder, name: &ObjectName, call: &Expr, st: &mut AssignState<'_>) -> Result<()> {
    let pos = b.pos(name);
    let marked = is_subscript_target(b, name);
    let (root, chain, value): (Ident, Vec<AccessExpr>, &Expr) = if marked {
        let unsupported = || diag::unsupported_construct("this form of subscripted assignment in SET", pos);
        let (root, chain, value) = parts(b, call).ok_or_else(unsupported)?;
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
    let col = resolve_root(b, st.target, st.target_rt, &root, &chain)?;
    let entry = insert_target::bind_path(b, st.target, root, chain.into_iter(), pos, true)?;

    if is_default_keyword(value) {
        return Err(insert_target::default_error(&entry));
    }
    let required = entry.value_ty(col.ty);
    let kind = entry.indirect().ok_or_else(|| PgError::internal("indirected SET target without indirection"))?;
    let arg = bind_arg(b, value, ExprCtx::update_set())?;
    let value = insert_target::coerce_indirect(b, &arg, &col.name, required, &kind)?;
    place(b, &col, &entry, value, pos, st)
}

/// The column of an indirected target. It is checked first: a name that is no column takes no indirection.
fn resolve_root(b: &mut Binder, target: &TargetTable, target_rt: u32, root: &Ident, chain: &[AccessExpr]) -> Result<SetCol> {
    let root_name = b.ident(root);
    let mut parts = vec![ObjectNamePart::Identifier(root.clone())];
    if !target.live_columns().any(|c| c.name == root_name) {
        // Keep the qualification (`t.col[1]`) for the error and its hint.
        if let Some(AccessExpr::Dot(Expr::Identifier(id))) = chain.first() {
            parts.push(ObjectNamePart::Identifier(id.clone()));
        }
    }
    resolve_set_column(b, target, target_rt, &ObjectName(parts))
}

/// Put `value` at `entry`'s path into the value that column `col` already has in this statement.
fn place(
    b: &mut Binder,
    col: &SetCol,
    entry: &InsertCol,
    value: BoundExpr,
    pos: Option<u32>,
    st: &mut AssignState<'_>,
) -> Result<()> {
    let previous = st.subscripted.iter().find(|(attnum, _)| *attnum == col.attnum).map(|&(_, at)| at);
    let existing = previous.and_then(|at| {
        let a = st.out.get(at)?;
        let n = a.targets.iter().position(|t| t.attnum == col.attnum)?;
        match &a.value.kind {
            ExprKind::Row(row) if a.targets.len() > 1 => row.args.get(n).map(|v| (at, n, v.clone())),
            _ => Some((at, n, a.value.clone())),
        }
    });
    let container = match &existing {
        Some((_, _, value)) => value.clone(),
        None => {
            if !b.storing_definition {
                claim(st.seen, col)?;
            }
            check_default_only(col, false)?;
            let base = registry::base_type(b.env, col.ty.oid);
            container_column(b, col, base, st.target_rt, pos)?
        }
    };
    let value = insert_target::compose(b, container, &entry.path, value)?;
    match existing {
        Some((at, n, _)) => {
            if let Some(a) = st.out.get_mut(at) {
                match &mut a.value.kind {
                    ExprKind::Row(row) if a.targets.len() > 1 => {
                        if let Some(slot) = row.args.get_mut(n) {
                            *slot = value;
                        }
                    }
                    _ => a.value = value,
                }
            }
        }
        None => {
            st.subscripted.push((col.attnum, st.out.len()));
            st.out.push(Assignment { targets: vec![col.assign_target()], value });
        }
    }
    Ok(())
}

/// One target of a multiple-column item: its column, and the path below it if one is written.
struct Item {
    col: SetCol,
    entry: Option<InsertCol>,
}

fn item(b: &mut Binder, name: &ObjectName, target: &TargetTable, target_rt: u32) -> Result<Item> {
    let pos = b.pos(name);
    let written = match insert_target::written_entry(b, name)? {
        Some(written) => Some(written),
        None if is_indirected_target(b, name, target) => {
            let mut ids = name.0.iter().filter_map(ObjectNamePart::as_ident);
            let first = ids.next().ok_or_else(|| diag::syntax("syntax error", pos))?;
            Some((first.clone(), ids.map(field_access).collect()))
        }
        None => None,
    };
    let Some((root, chain)) = written else {
        return Ok(Item { col: resolve_set_column(b, target, target_rt, name)?, entry: None });
    };
    let col = resolve_root(b, target, target_rt, &root, &chain)?;
    let entry = insert_target::bind_path(b, target, root, chain.into_iter(), pos, true)?;
    Ok(Item { col, entry: Some(entry) })
}

/// `SET (a[1], b, c.f) = source` (PG `transformMultiAssignRef` under `transformAssignmentIndirection`).
/// A row source becomes one assignment for each target. A sub-SELECT stays one item: its value is a
/// `Row` of the new column values, each of which selects its field of the one sub-SELECT.
pub(super) fn bind_tuple(
    b: &mut Binder,
    names: &[ObjectName],
    a: &sqlparser::ast::Assignment,
    st: &mut AssignState<'_>,
) -> Result<()> {
    let pos = b.pos(&a.value);
    let items = names.iter().map(|n| item(b, n, st.target, st.target_rt)).collect::<Result<Vec<Item>>>()?;
    if let Some(values) = row_source_items(b, a, items.len())? {
        if values.len() != items.len() {
            return Err(diag::syntax("number of columns does not match number of values", pos));
        }
        for (it, value) in items.iter().zip(&values) {
            let Some(entry) = &it.entry else {
                if !b.storing_definition {
                    claim(st.seen, &it.col)?;
                }
                let is_default = is_default_keyword(value);
                let bound = bind_set_value(b, value, &it.col)?;
                check_default_only(&it.col, is_default)?;
                st.out.push(Assignment { targets: vec![it.col.assign_target()], value: bound });
                continue;
            };
            if is_default_keyword(value) {
                return Err(insert_target::default_error(entry));
            }
            let kind = entry.indirect().ok_or_else(|| PgError::internal("indirected SET target without indirection"))?;
            let arg = bind_arg(b, value, ExprCtx::update_set())?;
            let bound = insert_target::coerce_indirect(b, &arg, &it.col.name, entry.value_ty(it.col.ty), &kind)?;
            place(b, &it.col, entry, bound, pos, st)?;
        }
        return Ok(());
    }
    let Expr::Subquery(query) = &a.value else { return Err(multi_source_error(pos)) };
    // Each field of the sub-SELECT is coerced to the type of what it is assigned to.
    let fields: Vec<SetCol> = items
        .iter()
        .map(|it| {
            let mut field = it.col.clone();
            if let Some(entry) = &it.entry {
                field.ty = entry.value_ty(it.col.ty);
            }
            field
        })
        .collect();
    let parts: Vec<_> = items.iter().map(|it| it.entry.as_ref().and_then(InsertCol::indirect)).collect();
    let parts: Vec<_> = parts.iter().map(Option::as_ref).collect();
    let whole = bind_subquery_source(b, query, &fields, &parts, pos)?;
    let mut targets: Vec<SetCol> = Vec::new();
    let mut values: Vec<BoundExpr> = Vec::new();
    for ((it, field), number) in items.iter().zip(&fields).zip(1i16..) {
        let select = FieldSelect { arg: whole.clone(), field: number, field_name: it.col.name.clone() };
        let selected = BoundExpr::new(ExprKind::FieldSelect(Box::new(select)), field.ty);
        let at = targets.iter().position(|c| c.attnum == it.col.attnum);
        let Some(entry) = &it.entry else {
            if !b.storing_definition {
                claim(st.seen, &it.col)?;
            }
            targets.push(it.col.clone());
            values.push(selected);
            continue;
        };
        let container = match at.and_then(|at| values.get(at)) {
            Some(value) => value.clone(),
            // An earlier item of the list assigned into the column: this one goes on top of what it made.
            None => match take_previous(st.out, st.subscripted, it.col.attnum) {
                Some(value) => value,
                None => {
                    if !b.storing_definition {
                        claim(st.seen, &it.col)?;
                    }
                    let base = registry::base_type(b.env, it.col.ty.oid);
                    if base != it.col.ty.oid {
                        return Err(diag::unsupported_construct("a sub-SELECT assigned into part of a domain column", pos));
                    }
                    container_column(b, &it.col, base, st.target_rt, pos)?
                }
            },
        };
        let value = insert_target::compose(b, container, &entry.path, selected)?;
        match at.and_then(|at| values.get_mut(at)) {
            Some(slot) => *slot = value,
            None => {
                targets.push(it.col.clone());
                values.push(value);
            }
        }
    }
    let value = match values.len() {
        1 => values.pop().ok_or_else(|| PgError::internal("empty multiple-column item"))?,
        _ => {
            let names: Vec<String> = targets.iter().map(|c| c.name.clone()).collect();
            let row = RowExpr { args: values, names, explicit_cast: false, join_alias: None, version: None };
            BoundExpr::new(ExprKind::Row(Box::new(row)), TypeId::of(pgarbor_types::oids::RECORD))
        }
    };
    // A later item that assigns into one of these columns goes on top of it.
    for (it, _) in items.iter().zip(&fields).filter(|(it, _)| it.entry.is_some()) {
        if !st.subscripted.iter().any(|(attnum, _)| *attnum == it.col.attnum) {
            st.subscripted.push((it.col.attnum, st.out.len()));
        }
    }
    st.out.push(Assignment { targets: targets.iter().map(SetCol::assign_target).collect(), value });
    Ok(())
}

/// Remove what an earlier item assigns to column `attnum` through a subscript or field, and return it.
fn take_previous(out: &mut Vec<Assignment>, subscripted: &mut Vec<(i16, usize)>, attnum: i16) -> Option<BoundExpr> {
    let entry = subscripted.iter().position(|(a, _)| *a == attnum)?;
    let at = subscripted[entry].1;
    let assignment = out.get_mut(at)?;
    let n = assignment.targets.iter().position(|t| t.attnum == attnum)?;
    subscripted.remove(entry);
    if assignment.targets.len() > 1 {
        let ExprKind::Row(row) = &mut assignment.value.kind else { return None };
        assignment.targets.remove(n);
        row.names.remove(n);
        let value = row.args.remove(n);
        if let ([only], 1) = (row.args.as_slice(), assignment.targets.len()) {
            assignment.value = only.clone();
        }
        return Some(value);
    }
    let value = out.remove(at).value;
    for (_, later) in subscripted.iter_mut().filter(|(_, later)| *later > at) {
        *later -= 1;
    }
    Some(value)
}

/// The old value of the column, as its base type.
fn container_column(b: &mut Binder, col: &SetCol, base: pgarbor_common::Oid, target_rt: u32, pos: Option<u32>) -> Result<BoundExpr> {
    // Behind an auto-updatable view the target range entry is the base table: the namespace knows which of
    // its columns the view column reads.
    let through_view = b.scope()?.namespace.iter().find(|item| item.view.is_some() && item.rt_index == Some(target_rt));
    let column = usize::try_from(col.attnum - 1).ok().and_then(|i| through_view?.columns.get(i)).map(|c| c.expr.clone());
    let column = column.unwrap_or_else(|| BoundExpr::column(0, target_rt, col.attnum, col.ty));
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
        // The row of a multiple-column item holds columns that are of their type already.
        if assignment.targets.len() == 1 && assignment.value.ty != column.ty {
            let arg = BoundArg::new(assignment.value.clone(), None);
            assignment.value = coerce::coerce_assignment(b, &arg, &column.name, column.ty)?;
        }
    }
    Ok(())
}
