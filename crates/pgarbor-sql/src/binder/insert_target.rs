//! Indirected INSERT column targets: `INSERT INTO t (a[1:2], c.f.g[3]) VALUES ..` (PG
//! `checkInsertTargets`, `transformInsertRow` and `transformAssignmentIndirection` with a NULL base).
//!
//! Each list entry is one source column of the row. An entry with indirection carries a [`Step`]
//! path (field and subscript steps, bound in order with their types). The entries of one target
//! column fold into one value in source order: the column's old value is NULL (an all-NULL row for
//! a composite), and each entry replaces its part through `SubscriptAssign` / `FieldAssign`. The
//! folded value is then assignment-coerced to the column type, which runs domain checks.
use pgarbor_common::{PgError, Result, SqlState};
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::{oids, registry, Datum, TypeEnv, TypeId};
use sqlparser::ast::{AccessExpr, Expr, Ident, ObjectName, ObjectNamePart, Subscript};

use super::context::{Binder, BoundArg, ExprCtx};
use super::expr_misc::{bind_jsonb_assign_subscripts, bind_subscripts};
use super::coerce;
use super::values::{Indirect, IndirectKind};
use crate::diag;
use crate::ir::{
    BoundExpr, CoerceToDomain, CoercionForm, ExprKind, FieldAssignExpr, FieldSelect, SubscriptAssignExpr, SubscriptExpr, SubscriptItem,
    TargetColumn, TargetTable,
};
use crate::parser::{parse_expr_text, INSERT_TARGET_MARKER};

/// One indirection step of an INSERT column target. `ty` is the type the step reads or writes: the
/// field's type, the element type, or the array type itself for a slice.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Step {
    Field { number: i16, name: String, ty: TypeId },
    Subscript { items: Vec<SubscriptItem>, is_slice: bool, ty: TypeId },
    /// The value so far has a domain type and a later step assigns into its base type. Never last.
    Domain { domain: TypeId, base: TypeId },
}

impl Step {
    fn ty(&self) -> TypeId {
        match self {
            Step::Field { ty, .. } | Step::Subscript { ty, .. } => *ty,
            Step::Domain { base, .. } => *base,
        }
    }
}

/// One entry of an INSERT column list: the target attnum, the position of the entry, and its
/// indirection path (empty for a whole column).
#[derive(Clone, Debug, PartialEq)]
pub(super) struct InsertCol {
    pub attnum: i16,
    pub pos: Option<u32>,
    pub path: Vec<Step>,
}

impl InsertCol {
    /// A whole-column entry (no indirection).
    pub(super) fn whole(attnum: i16) -> InsertCol {
        InsertCol { attnum, pos: None, path: Vec::new() }
    }

    /// The type the entry's source value must have: the step's type, or the column type when whole.
    pub(super) fn value_ty(&self, column_ty: TypeId) -> TypeId {
        self.path.last().map(Step::ty).unwrap_or(column_ty)
    }

    /// How the source value is checked against the entry's type (`None` for a whole column).
    pub(super) fn indirect(&self) -> Option<Indirect> {
        let kind = match self.path.last()? {
            Step::Field { name, .. } => IndirectKind::Field(name.clone()),
            Step::Subscript { .. } => IndirectKind::Element,
            Step::Domain { .. } => return None,
        };
        Some(Indirect { kind, pos: self.pos })
    }
}

/// Distinct target attnums of `entries`, in first-appearance order.
pub(super) fn distinct_attnums(entries: &[InsertCol]) -> Vec<i16> {
    let mut out: Vec<i16> = Vec::with_capacity(entries.len());
    for e in entries {
        if !out.contains(&e.attnum) {
            out.push(e.attnum);
        }
    }
    out
}

/// One piece of a column target after the column name: a field or a run-able subscript.
enum Piece {
    Field(Ident),
    Sub(AccessExpr),
}

/// Bind one INSERT column-list entry: a plain column name, or an indirected entry whose identifier
/// carries its source text (`name`, then `.field` and `[subs]` accesses).
pub(super) fn bind_entry(b: &mut Binder, target: &TargetTable, obj: &ObjectName) -> Result<InsertCol> {
    let pos = b.pos(obj);
    let text = match obj.0.as_slice() {
        [ObjectNamePart::Identifier(id)] => match id.value.strip_prefix(INSERT_TARGET_MARKER) {
            Some(text) => text,
            None => return bind_path(b, target, id.clone(), std::iter::empty(), pos, false),
        },
        _ => return Err(diag::unsupported_construct("this form of INSERT column target", pos)),
    };
    let expr = parse_expr_text(text)?;
    let (root, chain): (Ident, Vec<AccessExpr>) = match expr {
        Expr::Identifier(id) => (id, Vec::new()),
        Expr::CompoundIdentifier(ids) => {
            let mut it = ids.into_iter();
            let root = it.next().ok_or_else(|| PgError::internal("empty INSERT column entry"))?;
            (root, it.map(|id| AccessExpr::Dot(Expr::Identifier(id))).collect())
        }
        Expr::CompoundFieldAccess { root, access_chain } => {
            let root = match *root {
                Expr::Identifier(id) => id,
                Expr::CompoundIdentifier(ids) => {
                    let mut it = ids.into_iter();
                    let first = it.next().ok_or_else(|| PgError::internal("empty INSERT column entry"))?;
                    let rest: Vec<AccessExpr> = it.map(|id| AccessExpr::Dot(Expr::Identifier(id))).collect();
                    return bind_path(b, target, first, rest.into_iter().chain(access_chain), pos, false);
                }
                _ => return Err(diag::unsupported_construct("this form of INSERT column target", pos)),
            };
            return bind_path(b, target, root, access_chain.into_iter(), pos, false);
        }
        _ => return Err(diag::unsupported_construct("this form of INSERT column target", pos)),
    };
    bind_path(b, target, root, chain.into_iter(), pos, false)
}

/// Bind an indirection path below column `root`, for an INSERT column entry or an UPDATE `SET` target.
pub(super) fn bind_path(
    b: &mut Binder,
    target: &TargetTable,
    root: Ident,
    chain: impl Iterator<Item = AccessExpr>,
    pos: Option<u32>,
    update: bool,
) -> Result<InsertCol> {
    let name = b.ident(&root);
    let col = match target.live_columns().find(|c| c.name == name) {
        Some(c) => c,
        None => return Err(diag::column_of_relation_missing(&name, &target.name, pos)),
    };
    let mut pieces: Vec<Piece> = Vec::new();
    for access in chain {
        match access {
            AccessExpr::Dot(Expr::Identifier(id)) => pieces.push(Piece::Field(id)),
            other => pieces.push(Piece::Sub(other)),
        }
    }
    let mut path: Vec<Step> = Vec::new();
    let mut cur = col.ty;
    // PG names the innermost field reached so far as the "column" of the next field step.
    let mut target_name = col.name.to_string();
    let mut i = 0usize;
    while i < pieces.len() {
        match &pieces[i] {
            Piece::Field(id) => {
                unwrap_nested_domain(b, cur, &mut path);
                let step = field_step(b, cur, id, &target_name, pos)?;
                target_name = b.ident(id);
                cur = step.ty();
                path.push(step);
                i += 1;
            }
            Piece::Sub(_) => {
                let start = i;
                while i < pieces.len() && matches!(pieces[i], Piece::Sub(_)) {
                    i += 1;
                }
                let run: Vec<AccessExpr> = pieces[start..i]
                    .iter()
                    .filter_map(|p| match p {
                        Piece::Sub(a) => Some(a.clone()),
                        Piece::Field(_) => None,
                    })
                    .collect();
                unwrap_nested_domain(b, cur, &mut path);
                let step = subscript_step(b, cur, &run, pos, update)?;
                cur = step.ty();
                path.push(step);
            }
        }
    }
    Ok(InsertCol { attnum: col.attnum, pos, path })
}

/// A part of a domain-typed field or element is assigned in the base type, and the rebuilt value is
/// checked against the domain again. The column's own domain is checked on the finished value.
fn unwrap_nested_domain(b: &Binder, cur: TypeId, path: &mut Vec<Step>) {
    let base = registry::base_type(b.env, cur.oid);
    if !path.is_empty() && base != cur.oid {
        path.push(Step::Domain { domain: cur, base: TypeId::of(base) });
    }
}

/// A `.field` step on a value of type `cur` (PG `transformAssignmentIndirection`, the field case).
fn field_step(b: &mut Binder, cur: TypeId, id: &Ident, column: &str, pos: Option<u32>) -> Result<Step> {
    let name = b.ident(id);
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, cur.oid);
    let is_composite = env.type_info(base).map(|t| t.is_composite()).unwrap_or(false);
    if !is_composite {
        let msg = format!(
            "cannot assign to field \"{name}\" of column \"{column}\" because its type {} is not a composite type",
            b.type_name(cur)
        );
        return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
    }
    let Some(fields) = env.composite_fields(base) else {
        return Err(PgError::internal(format!("cache lookup failed for composite type {base}")));
    };
    match fields.iter().enumerate().find(|(_, f)| !f.dropped && f.name == name) {
        Some((i, f)) => {
            let number = i16::try_from(i + 1).map_err(|_| PgError::internal("composite attribute number out of range"))?;
            Ok(Step::Field { number, name, ty: f.type_id })
        }
        None => {
            let msg = format!(
                "cannot assign to field \"{name}\" of column \"{column}\" because there is no such column in data type {}",
                b.type_name(TypeId::of(base))
            );
            Err(diag::with_position(PgError::new(SqlState::UNDEFINED_COLUMN, msg), pos))
        }
    }
}

/// A run of subscripts on a value of type `cur`. The subscripts bind as in a read (`bind_subscripts`),
/// so a slice anywhere makes every subscript a slice and an index then reads `[1:idx]`.
fn subscript_step(b: &mut Binder, cur: TypeId, run: &[AccessExpr], pos: Option<u32>, update: bool) -> Result<Step> {
    let base = registry::base_type(b.env, cur.oid);
    let fixed_length = matches!(base, oids::POINT | oids::LINE | oids::LSEG | oids::BOX);
    if fixed_length && !update {
        return Err(PgError::unimplemented("SQL-28", "subscript assignment into a fixed-length geometric column in INSERT"));
    }
    if !fixed_length && base != oids::JSONB && registry::element_type_of(b.env, base).is_none() {
        let msg = format!("cannot subscript type {} because it does not support subscripting", b.type_name(TypeId::of(base)));
        return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
    }
    if fixed_length && run.iter().any(|a| matches!(a, AccessExpr::Subscript(Subscript::Slice { .. }))) {
        let msg = "updates on slices of fixed-length arrays not implemented";
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
    }
    if base == oids::JSONB {
        // Each subscript is one key or index of the path; the assigned value is jsonb.
        let items = bind_jsonb_assign_subscripts(b, run, ExprCtx::update_set())?;
        return Ok(Step::Subscript { items, is_slice: false, ty: TypeId::of(oids::JSONB) });
    }
    let arg = BoundArg::new(BoundExpr::constant(Datum::Null, cur), pos);
    let bound = bind_subscripts(b, arg, run, ExprCtx::update_set())?;
    let ty = bound.expr.ty;
    match bound.expr.kind {
        ExprKind::Subscript(s) => {
            let SubscriptExpr { subscripts, is_slice, .. } = *s;
            Ok(Step::Subscript { items: subscripts, is_slice, ty })
        }
        _ => Err(PgError::internal("subscript binding did not produce a subscript expression")),
    }
}

/// The NULL value a column's indirected entries start from: a NULL array, or a NULL composite that
/// reads as a row of NULL fields. Typed as the column's base type.
fn null_container(b: &Binder, column_ty: TypeId) -> BoundExpr {
    let base = registry::base_type(b.env, column_ty.oid);
    BoundExpr::constant(Datum::Null, TypeId::of(base))
}

/// `container` with the part at `path` replaced by `value` (PG `transformAssignmentIndirection`).
/// Each step's old part is read back with `FieldSelect` / `SubscriptExpr` only when more steps follow.
pub(super) fn compose(container: BoundExpr, path: &[Step], value: BoundExpr) -> BoundExpr {
    let Some((step, rest)) = path.split_first() else { return value };
    let container_ty = container.ty;
    match step {
        Step::Domain { domain, base } => {
            let mut inner = container;
            inner.ty = *base;
            let arg = compose(inner, rest, value);
            BoundExpr::new(
                ExprKind::CoerceToDomain(Box::new(CoerceToDomain {
                    arg,
                    domain: domain.oid,
                    form: CoercionForm::Implicit,
                    pos: None,
                })),
                *domain,
            )
        }
        Step::Field { number, name, ty } => {
            let inner = if rest.is_empty() {
                value
            } else {
                let old = BoundExpr::new(
                    ExprKind::FieldSelect(Box::new(FieldSelect {
                        arg: container.clone(),
                        field: *number,
                        field_name: name.clone(),
                    })),
                    *ty,
                );
                compose(old, rest, value)
            };
            BoundExpr::new(
                ExprKind::FieldAssign(Box::new(FieldAssignExpr {
                    container,
                    field: *number,
                    field_name: name.clone(),
                    value: inner,
                })),
                container_ty,
            )
        }
        Step::Subscript { items, is_slice, ty } => {
            let inner = if rest.is_empty() {
                value
            } else {
                let old = BoundExpr::new(
                    ExprKind::Subscript(Box::new(SubscriptExpr {
                        array: container.clone(),
                        subscripts: items.clone(),
                        is_slice: *is_slice,
                    })),
                    *ty,
                );
                compose(old, rest, value)
            };
            BoundExpr::new(
                ExprKind::SubscriptAssign(Box::new(SubscriptAssignExpr {
                    container,
                    subscripts: items.clone(),
                    is_slice: *is_slice,
                    value: inner,
                })),
                container_ty,
            )
        }
    }
}

/// The value of target column `column` from its source entries (all for the same column, in source
/// order). A whole-column entry is its value as it is; indirected entries fold into the NULL base.
pub(super) fn fold(b: &mut Binder, column: &TargetColumn, parts: Vec<(&InsertCol, BoundExpr)>) -> Result<BoundExpr> {
    if let [(entry, value)] = parts.as_slice() {
        if entry.path.is_empty() {
            return Ok(value.clone());
        }
    }
    let mut acc = null_container(b, column.ty);
    for (entry, value) in parts {
        acc = compose(acc, &entry.path, value);
    }
    if acc.ty == column.ty {
        return Ok(acc);
    }
    coerce::coerce_assignment(b, &BoundArg::new(acc, None), &column.name, column.ty)
}

/// Assignment-coerce a source value to an indirected entry's type (PG `transformAssignmentIndirection`).
/// The error wording names the innermost step, as PG does.
pub(super) fn coerce_indirect(
    b: &mut Binder,
    arg: &BoundArg,
    column: &str,
    required: TypeId,
    kind: &Indirect,
) -> Result<BoundExpr> {
    match coerce::try_coerce(b, arg, required, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(value) => Ok(value),
        None => {
            let msg = match &kind.kind {
                IndirectKind::Element => format!(
                    "subscripted assignment to \"{column}\" requires type {} but expression is of type {}",
                    b.type_name(required),
                    b.type_name(arg.ty())
                ),
                IndirectKind::Field(name) => format!(
                    "subfield \"{name}\" is of type {} but expression is of type {}",
                    b.type_name(required),
                    b.type_name(arg.ty())
                ),
            };
            let err = PgError::new(SqlState::DATATYPE_MISMATCH, msg).with_hint("You will need to rewrite or cast the expression.");
            Err(diag::with_position(err, kind.pos))
        }
    }
}

/// `DEFAULT` cannot be assigned into a part of a column (PG `transformAssignedExpr`): the wording
/// follows the first indirection step.
pub(super) fn default_error(entry: &InsertCol) -> PgError {
    let what = match entry.path.first() {
        Some(Step::Subscript { .. }) => "an array element",
        _ => "a subfield",
    };
    diag::with_position(
        PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot set {what} to DEFAULT")),
        entry.pos,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::ExprKind;
    use pgarbor_types::oids;

    fn int_const(v: i32) -> BoundExpr {
        BoundExpr::constant(Datum::Int4(v), TypeId::INT4)
    }

    fn whole(attnum: i16) -> InsertCol {
        InsertCol { attnum, pos: None, path: Vec::new() }
    }

    #[test]
    fn distinct_attnums_keep_first_appearance_order() {
        let cols = vec![whole(2), whole(1), whole(2)];
        assert_eq!(distinct_attnums(&cols), vec![2, 1]);
    }

    #[test]
    fn default_error_names_the_first_step() {
        let element = InsertCol {
            attnum: 1,
            pos: Some(17),
            path: vec![Step::Subscript { items: Vec::new(), is_slice: false, ty: TypeId::INT4 }],
        };
        let e = default_error(&element);
        assert_eq!(e.sqlstate.code(), "0A000");
        assert_eq!(e.message, "cannot set an array element to DEFAULT");
        let field = InsertCol {
            attnum: 1,
            pos: Some(17),
            path: vec![Step::Field { number: 1, name: "a".to_string(), ty: TypeId::INT4 }],
        };
        assert_eq!(default_error(&field).message, "cannot set a subfield to DEFAULT");
    }

    #[test]
    fn indirect_descriptor_uses_the_entry_position_and_last_step() {
        let entry = InsertCol {
            attnum: 1,
            pos: Some(25),
            path: vec![
                Step::Field { number: 2, name: "f".to_string(), ty: TypeId::INT4 },
                Step::Subscript { items: Vec::new(), is_slice: false, ty: TypeId::INT4 },
            ],
        };
        let kind = entry.indirect().expect("indirected entry");
        assert_eq!(kind.pos, Some(25));
        assert_eq!(kind.kind, IndirectKind::Element);
        assert!(whole(1).indirect().is_none());
    }

    /// `INSERT (c.f[2]) VALUES (v)` into a NULL composite: the field store wraps an element store whose
    /// old value reads the NULL field (PG `transformAssignmentIndirection`, nested steps).
    #[test]
    fn nested_field_then_element_composes_outside_in() {
        let path = vec![
            Step::Field { number: 2, name: "f".to_string(), ty: TypeId::INT4 },
            Step::Subscript {
                items: vec![SubscriptItem { lower: Some(int_const(2)), upper: None }],
                is_slice: false,
                ty: TypeId::INT4,
            },
        ];
        let container = BoundExpr::constant(Datum::Null, TypeId::of(oids::RECORD));
        let out = compose(container, &path, int_const(9));
        let ExprKind::FieldAssign(field) = out.kind else {
            panic!("expected a field store at the outside")
        };
        assert_eq!(field.field, 2);
        let ExprKind::SubscriptAssign(elem) = field.value.kind else {
            panic!("expected an element store inside the field store")
        };
        assert!(!elem.is_slice);
        assert_eq!(elem.subscripts.len(), 1);
        assert!(matches!(elem.container.kind, ExprKind::FieldSelect(_)));
        assert!(matches!(elem.value.kind, ExprKind::Const(_)));
    }
}
