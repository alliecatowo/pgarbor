//! ROW constructors, compound field access, composite field selection, and subscripts.

use pgarbor_catalog::ObjectAddress;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::anon_record::record_type;
use pgarbor_types::catalog_data::CastContext;
use pgarbor_types::registry;
use pgarbor_types::{oids, Datum, TypeEnv, TypeId};
use sqlparser::ast::{AccessExpr, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Subscript};

use super::super::coerce;
use super::super::context::{Binder, BoundArg, ExprCtx};
use super::super::expr::{bind_arg, bind_column_ref};
use crate::diag;
use crate::ir::{BoundExpr, CoercionForm, ColumnRef, ExprKind, FieldSelect, RowExpr, SubscriptExpr, SubscriptItem};

/// `ROW(..)` / `Expr::Tuple`.
pub fn bind_row(b: &mut Binder, elems: &[Expr], ec: ExprCtx) -> Result<BoundExpr> {
    let mut bound: Vec<BoundArg> = Vec::with_capacity(elems.len());
    for e in elems {
        bound.push(bind_arg(b, e, ec)?);
    }
    row_from_args(b, bound)
}

/// A `ROW` constructor over bound fields, each kept as bound (no unknown-literal resolution).
pub fn row_keep_unknown(args: Vec<BoundExpr>) -> BoundExpr {
    let names: Vec<String> = (1..=args.len()).map(|i| format!("f{i}")).collect();
    BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), TypeId::of(oids::RECORD))
}

/// The members of a written row, `(a, b)` or `ROW(a, b)`. `None` for anything else, including a
/// `ROW` with a `t.*` member or decorations, which binds as an ordinary expression.
pub fn row_literal_elems(e: &Expr) -> Option<Vec<Expr>> {
    match e {
        Expr::Tuple(elems) => Some(elems.clone()),
        Expr::Function(f) if super::super::expr_func::is_row_keyword(f) && f.within_group.is_empty() => match &f.args {
            FunctionArguments::List(list) if list.duplicate_treatment.is_none() && list.clauses.is_empty() => list
                .args
                .iter()
                .map(|a| match a {
                    FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e.clone()),
                    _ => None,
                })
                .collect(),
            _ => None,
        },
        _ => None,
    }
}

/// A `ROW` literal assigned to a composite column (PG `transformRowExpr` as used by INSERT). Unknown
/// fields stay unknown, and nested `ROW` fields are bound the same way, so `coerce_record_to_complex`
/// can coerce each literal to its declared field type.
pub fn bind_composite_row_literal(b: &mut Binder, elems: &[Expr], ec: ExprCtx) -> Result<BoundExpr> {
    let mut args: Vec<BoundExpr> = Vec::with_capacity(elems.len());
    for e in elems {
        let arg = match row_literal_elems(e) {
            Some(inner) => bind_composite_row_literal(b, &inner, ec)?,
            None => bind_arg(b, e, ec)?.expr,
        };
        args.push(arg);
    }
    let ty = record_type(b.env, args.iter().map(|a| a.ty))?;
    let names: Vec<String> = (1..=args.len()).map(|i| format!("f{i}")).collect();
    Ok(BoundExpr::new(ExprKind::Row(Box::new(RowExpr { args, names, explicit_cast: false, join_alias: None, version: None })), ty))
}

/// [`bind_composite_row_literal`] under a cast to the composite type `target`. An unknown literal is
/// read as its field's type here, where its position is known, as that is where PostgreSQL reports it.
/// A row that does not have the type's width, or stored text written for other attributes, is left to
/// the coercion of the whole row.
pub fn bind_row_literal_as(b: &mut Binder, elems: &[Expr], target: TypeId, ec: ExprCtx) -> Result<BoundExpr> {
    let env: &dyn TypeEnv = b.env;
    let composite = if coerce::is_domain(env, target.oid) { coerce::domain_base(env, target) } else { target };
    let fields: Vec<TypeId> = env
        .composite_fields(composite.oid)
        .map(|fields| fields.iter().filter(|f| !f.dropped).map(|f| f.type_id).collect())
        .unwrap_or_default();
    let stored = env.type_info(composite.oid).is_some_and(|t| b.env.stored_shape(t.relid).is_some());
    if fields.len() != elems.len() || stored {
        return bind_composite_row_literal(b, elems, ec);
    }
    let mut args: Vec<BoundExpr> = Vec::with_capacity(elems.len());
    for (e, field) in elems.iter().zip(fields) {
        let arg = match row_literal_elems(e) {
            Some(inner) => bind_row_literal_as(b, &inner, field, ec)?,
            None => {
                let arg = bind_arg(b, e, ec)?;
                match arg.is_unknown() {
                    true => coerce::coerce_strict(b, &arg, field, CastContext::Explicit, CoercionForm::Explicit)?,
                    false => arg.expr,
                }
            }
        };
        args.push(arg);
    }
    let ty = record_type(b.env, args.iter().map(|a| a.ty))?;
    let mut row = row_keep_unknown(args);
    row.ty = ty;
    Ok(row)
}

/// A `ROW` constructor over already bound arguments. As in PostgreSQL an unknown literal stays
/// unknown until something gives the row, or the field, a type.
pub fn row_from_args(b: &mut Binder, bound: Vec<BoundArg>) -> Result<BoundExpr> {
    let ty = record_type(b.env, bound.iter().map(BoundArg::ty))?;
    let mut row = row_keep_unknown(bound.into_iter().map(|a| a.expr).collect());
    row.ty = ty;
    Ok(row)
}

/// `Expr::CompoundFieldAccess` (subscripts and `.field` chains) and `Expr::Subscript`-like forms.
///
/// The root of `t.col[1]` is an identifier followed by a `.col` access: PG reads `t.col` as a column
/// reference, so the first identifier access after a bare identifier root joins the column reference.
pub fn bind_field_access(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let Expr::CompoundFieldAccess { root, access_chain } = e else {
        return Err(PgError::internal("bind_field_access: not a compound field access"));
    };
    let root_pos = b.pos(&**root);
    let mut rest: &[AccessExpr] = access_chain.as_slice();
    // `(t).col` where `t` is not a column is a field of the whole row of `t`, which PG turns into the
    // plain column `t.col`, so `col` keeps its origin. A column named `t` wins (PG `transformColumnRef`).
    let ident_root = match &**root {
        Expr::Identifier(id) => Some((id, root_pos)),
        Expr::Nested(inner) => match (&**inner, rest.first()) {
            (Expr::Identifier(id), Some(AccessExpr::Dot(Expr::Identifier(_))))
                if super::super::expr::is_column_identifier(id) && !super::super::plhook::hook_active(b.src) => {
                let pos = b.pos(&**inner);
                let name = b.ident(id);
                (!super::super::scope::names_column(b, &name, pos)?).then_some((id, pos))
            }
            _ => None,
        },
        _ => None,
    };
    let mut cur: BoundArg = if let Some((id, pos)) = ident_root {
        let mut parts: Vec<Ident> = vec![id.clone()];
        if let Some(AccessExpr::Dot(Expr::Identifier(field))) = rest.first() {
            parts.push(field.clone());
            rest = &rest[1..];
        }
        let expr = bind_column_ref(b, &parts, pos, ec)?;
        if matches!(&**root, Expr::Nested(_)) {
            let table = b.ident(id);
            super::super::scope::mark_whole_row(b, &table)?;
        }
        BoundArg::new(expr, pos)
    } else {
        match &**root {
            Expr::CompoundIdentifier(ids) => {
                let expr = bind_column_ref(b, ids, root_pos, ec)?;
                BoundArg::new(expr, root_pos)
            }
            other => {
                // PG has no node for parentheses: the value is located inside them.
                let mut inner = other;
                while let Expr::Nested(e) = inner {
                    inner = e;
                }
                bind_arg(b, inner, ec)?
            }
        }
    };

    let mut idx = 0usize;
    while idx < rest.len() {
        if matches!(rest[idx], AccessExpr::Subscript(_)) {
            let start = idx;
            while idx < rest.len() && matches!(rest[idx], AccessExpr::Subscript(_)) {
                idx += 1;
            }
            cur = bind_subscripts(b, cur, &rest[start..idx], ec)?;
        } else {
            if let AccessExpr::Dot(field_expr) = &rest[idx] {
                cur = bind_dot(b, cur, field_expr, ec)?;
            }
            idx += 1;
        }
    }
    Ok(cur.expr)
}

/// `(composite_expr).field`.
pub fn select_field(b: &mut Binder, arg: BoundExpr, field: &Ident, pos: Option<u32>) -> Result<BoundExpr> {
    let name = b.ident(field);
    if b.syntax_marker(field.span) == Some(&crate::table_layout::SyntaxMarker::ParenStar) {
        let error = PgError::new(SqlState::FEATURE_NOT_SUPPORTED, "row expansion via \"*\" is not supported here");
        return Err(diag::with_position(error, pos));
    }
    let attrs = composite_attrs(b, &arg, &name, pos)?;
    match attrs.iter().position(|a| !a.dropped && a.name == name) {
        Some(i) => {
            let ty = attrs[i].ty;
            let number = field_number(i)?;
            record_field_dependency(b, arg.ty.oid, number);
            Ok(field_of(arg, number, name, ty))
        }
        None => {
            let msg = if arg.ty.oid == oids::RECORD {
                format!("could not identify column \"{}\" in record data type", name)
            } else {
                format!("column \"{}\" not found in data type {}", name, b.type_name(arg.ty))
            };
            Err(diag::with_position(PgError::new(SqlState::UNDEFINED_COLUMN, msg), pos))
        }
    }
}

/// A definition that selects a field depends on that column of the composite type, as PG records for
/// a `FieldSelect`: DROP ATTRIBUTE / DROP COLUMN must see it. Inside a view expansion the view's own
/// dependencies stand for it (from.rs).
fn record_field_dependency(b: &mut Binder, type_oid: Oid, field: i16) {
    if !b.expanding_views.is_empty() {
        return;
    }
    let Some(dep) = field_dependency(b.env, type_oid, field) else {
        return;
    };
    if !b.deps.contains(&dep) {
        b.deps.push(dep);
    }
}

/// The composite column that selecting field `field` of a `type_oid` value reads.
pub(crate) fn field_dependency(env: &dyn TypeEnv, type_oid: Oid, field: i16) -> Option<ObjectAddress> {
    let base = registry::base_type(env, type_oid);
    let relid = env.type_info(base).map(|t| t.relid).filter(|r| *r >= pgarbor_common::ids::FIRST_NORMAL_OID)?;
    Some(ObjectAddress::column(relid, field))
}

/// `(composite_expr).*` -> (field name, FieldSelect) pairs; used by `target`.
pub fn expand_composite(b: &mut Binder, arg: BoundExpr, pos: Option<u32>) -> Result<Vec<(String, BoundExpr)>> {
    let attrs = composite_attrs(b, &arg, "*", pos)?;
    let mut out: Vec<(String, BoundExpr)> = Vec::with_capacity(attrs.len());
    for (i, attr) in attrs.iter().enumerate() {
        if attr.dropped {
            continue;
        }
        let number = field_number(i)?;
        record_field_dependency(b, arg.ty.oid, number);
        let expr = field_of(arg.clone(), number, attr.name.clone(), attr.ty);
        out.push((attr.name.clone(), expr));
    }
    Ok(out)
}

/// Composite attribute as seen by field selection.
struct CompositeAttr {
    name: String,
    ty: TypeId,
    dropped: bool,
}

fn row_attrs(row: &RowExpr) -> Vec<CompositeAttr> {
    row.names
        .iter()
        .zip(row.args.iter())
        .map(|(name, a)| CompositeAttr { name: name.clone(), ty: a.ty, dropped: false })
        .collect()
}

/// Attributes of a composite-valued expression (`ROW(..)` values carry their own names).
fn composite_attrs(b: &Binder<'_>, arg: &BoundExpr, what: &str, pos: Option<u32>) -> Result<Vec<CompositeAttr>> {
    if let ExprKind::Row(row) = &arg.kind {
        return Ok(row_attrs(row));
    }
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, arg.ty.oid);
    if base == oids::RECORD {
        // A call of a function with several OUT parameters has their row type.
        if let ExprKind::FuncCall(call) = &arg.kind {
            let outs = super::super::from::function_out_columns(b, Some(call.func), arg);
            if !outs.is_empty() {
                return Ok(outs
                    .into_iter()
                    .map(|(name, ty)| CompositeAttr { name, ty: TypeId::of(ty), dropped: false })
                    .collect());
            }
        }
        if let Some(fields) = super::super::record_fields::fields_of(b, arg) {
            return Ok(fields.into_iter().map(|(name, ty)| CompositeAttr { name, ty, dropped: false }).collect());
        }
        // PG follows a column down to what makes it, and fails there if that has no row type. Of
        // any other expression it only asks for the row type.
        let shape = super::super::record_shape::record_fields(b, arg);
        let column = matches!(arg.kind, ExprKind::Column(_));
        let error = match shape {
            super::super::record_shape::Shape::Fields(fields) => {
                return Ok(fields
                    .into_iter()
                    .map(|(name, ty)| CompositeAttr { name, ty, dropped: false })
                    .collect());
            }
            super::super::record_shape::Shape::Unknown if column => {
                return Err(diag::unsupported_construct("field selection from a record of unknown structure", pos));
            }
            _ if column || what == "*" => {
                PgError::new(SqlState::WRONG_OBJECT_TYPE, "record type has not been registered")
            }
            _ => PgError::new(
                SqlState::UNDEFINED_COLUMN,
                format!("could not identify column \"{what}\" in record data type"),
            ),
        };
        // PG's "record type has not been registered" has no position.
        let pos = if error.sqlstate == SqlState::UNDEFINED_COLUMN { pos } else { None };
        return Err(diag::with_position(error, pos));
    }
    let is_composite = env.type_info(base).map(|t| t.is_composite()).unwrap_or(false);
    if !is_composite {
        let msg = format!(
            "column notation .{} applied to type {}, which is not a composite type",
            what,
            b.type_name(arg.ty)
        );
        return Err(diag::with_position(PgError::new(SqlState::WRONG_OBJECT_TYPE, msg), pos));
    }
    let Some(fields) = env.composite_fields(base) else {
        return Err(PgError::internal(format!("cache lookup failed for composite type {base}")));
    };
    Ok(fields
        .iter()
        .map(|f| CompositeAttr { name: f.name.clone(), ty: f.type_id, dropped: f.dropped })
        .collect())
}

/// The field called `name` of `arg`, when `arg` is of a composite type that has one.
pub(in super::super) fn named_field(b: &Binder<'_>, arg: BoundExpr, name: &str) -> Option<BoundExpr> {
    let env: &dyn TypeEnv = b.env;
    let fields = env.composite_fields(registry::base_type(env, arg.ty.oid))?;
    let (i, f) = fields.iter().enumerate().find(|(_, f)| !f.dropped && f.name == name)?;
    let attnum = i16::try_from(i + 1).ok()?;
    Some(field_of(arg, attnum, f.name.clone(), f.type_id))
}

/// Field `field` of a composite value. A field of a whole-row reference is the column itself (PG
/// `ParseComplexProjection`), so `(t.*).id` and `t.id` are one expression.
fn field_of(arg: BoundExpr, field: i16, field_name: String, ty: TypeId) -> BoundExpr {
    match arg.kind {
        ExprKind::Column(row) if row.attnum == 0 => {
            BoundExpr::new(ExprKind::Column(ColumnRef { attnum: field, ..row }), ty)
        }
        _ => BoundExpr::new(ExprKind::FieldSelect(Box::new(FieldSelect { arg, field, field_name })), ty),
    }
}

/// 1-based attribute number of the `i`-th (0-based) attribute, as `FieldSelect::field` stores it.
pub(super) fn field_number(i: usize) -> Result<i16> {
    i16::try_from(i + 1).map_err(|_| PgError::internal("composite attribute number out of range"))
}


/// `.name` / `.*` / `.1` after a value (one step of a field chain).
fn bind_dot(b: &mut Binder, cur: BoundArg, field_expr: &Expr, ec: ExprCtx) -> Result<BoundArg> {
    match field_expr {
        Expr::Identifier(id) => {
            let pos = b.pos_span(id.span);
            // PG points an unknown field at the value it was taken from.
            let found = select_field(b, cur.expr.clone(), id, cur.pos.or(pos));
            let expr = match found {
                Ok(expr) => expr,
                Err(missing) if missing.sqlstate == SqlState::UNDEFINED_COLUMN => {
                    // PG `ParseComplexProjection`: a name that is no field of the composite is a function
                    // of that composite (`(p.hobbies).equipment` is `equipment(p.hobbies)`). Without such a
                    // function the column error stands.
                    let name = b.ident(id);
                    let args = vec![BoundArg::new(cur.expr, cur.pos)];
                    let call = super::super::expr_func::CallSpec {
                        schema: None,
                        name: &name,
                        args,
                        arg_names: vec![None],
                        variadic_kw: false,
                        pos,
                    };
                    match super::super::expr_func::resolve_and_build_call(b, call, ec) {
                        Ok(call) => call,
                        Err(e) if e.sqlstate == SqlState::UNDEFINED_FUNCTION => return Err(missing),
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            };
            Ok(BoundArg::new(expr, pos))
        }
        Expr::Wildcard(_) => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "row expansion via \"*\" is not supported here",
        )),
        Expr::Value(v) => Err(diag::syntax_error_near(&v.value.to_string(), cur.pos)),
        other => {
            let text = other.to_string();
            Err(diag::syntax_error_near(&text, cur.pos))
        }
    }
}

/// One subscript position as an int4 expression (PG transformContainerSubscripts, COERCION_ASSIGNMENT).
pub(super) fn bind_index(b: &mut Binder, e: &Expr, ec: ExprCtx) -> Result<BoundExpr> {
    let arg = bind_arg(b, e, ec)?;
    match coerce::try_coerce(b, &arg, TypeId::INT4, CastContext::Assignment, CoercionForm::Implicit)? {
        Some(expr) => Ok(expr),
        None => Err(diag::with_position(
            PgError::new(SqlState::DATATYPE_MISMATCH, "array subscript must have type integer"),
            arg.pos,
        )),
    }
}

/// `jsonb[...]` read (PG `jsonbsubs.c`): the positions form one JSONB path, so the result is
/// always jsonb and a lookup of the wrong kind or out of range is NULL. Slices are rejected. An unknown-typed
/// subscript is text; any other subscript must coerce implicitly to exactly one of integer or text.
fn bind_jsonb_subscripts(b: &mut Binder, cur: BoundArg, chain: &[AccessExpr], ec: ExprCtx) -> Result<BoundArg> {
    let pos = cur.pos;
    let mut items = Vec::with_capacity(chain.len());
    for access in chain {
        let AccessExpr::Subscript(sub) = access else {
            return Err(PgError::internal("bind_subscripts: non-subscript access in a subscript run"));
        };
        let (key_expr, key_pos) = bind_jsonb_key(b, sub, ec)?;
        // A textual key is read according to each actual container: a key in an object or an
        // integer index in an array.
        let key = coerce::coerce_strict(b, &BoundArg::new(key_expr, key_pos), TypeId::TEXT, CastContext::Explicit, CoercionForm::Implicit)?;
        items.push(SubscriptItem { lower: Some(key), upper: None });
    }
    let jsonb = TypeId::of(oids::JSONB);
    let array = coerce::coerce_strict(b, &cur, jsonb, CastContext::Implicit, CoercionForm::Implicit)?;
    let node = SubscriptExpr { array, subscripts: items, is_slice: false };
    Ok(BoundArg::new(BoundExpr::new(ExprKind::Subscript(Box::new(node)), jsonb), pos))
}

/// One jsonb subscript as an integer or text expression, with its position.
fn bind_jsonb_key(b: &mut Binder, sub: &Subscript, ec: ExprCtx) -> Result<(BoundExpr, Option<u32>)> {
    let index = match sub {
        Subscript::Index { index } => index,
        Subscript::Slice { lower_bound, upper_bound, .. } => {
            let err = PgError::new(SqlState::DATATYPE_MISMATCH, "jsonb subscript does not support slices");
            return Err(match upper_bound.as_ref().or(lower_bound.as_ref()) {
                Some(bound) => diag::with_position(err, bind_arg(b, bound, ec)?.pos),
                None => err,
            });
        }
    };
    let key = bind_arg(b, index, ec)?;
    let key_pos = key.pos;
    let key_oid = registry::base_type(b.env, key.ty().oid);
    let as_int = if key_oid == oids::UNKNOWN {
        None
    } else {
        coerce::try_coerce(b, &key, TypeId::INT4, CastContext::Implicit, CoercionForm::Implicit)?
    };
    let as_text = coerce::try_coerce(b, &key, TypeId::TEXT, CastContext::Implicit, CoercionForm::Implicit)?;
    match (as_int, as_text) {
        (Some(expr), None) | (None, Some(expr)) => Ok((expr, key_pos)),
        (as_int, as_text) => {
            let msg = format!("subscript type {} is not supported", b.type_name(key.ty()));
            let hint = if as_int.is_some() && as_text.is_some() {
                "jsonb subscript must be coercible to only one type, integer or text."
            } else {
                "jsonb subscript must be coercible to either integer or text."
            };
            Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg).with_hint(hint), key_pos))
        }
    }
}

/// The subscripts of an assignment into jsonb.
pub(in super::super) fn bind_jsonb_assign_subscripts(
    b: &mut Binder,
    chain: &[AccessExpr],
    ec: ExprCtx,
) -> Result<Vec<SubscriptItem>> {
    let mut items = Vec::with_capacity(chain.len());
    for access in chain {
        let AccessExpr::Subscript(sub) = access else {
            return Err(PgError::internal("jsonb assignment: non-subscript access"));
        };
        let (key, _) = bind_jsonb_key(b, sub, ec)?;
        items.push(SubscriptItem { lower: Some(key), upper: None });
    }
    Ok(items)
}

/// Whether `ty` is a user type declared with ELEMENT, which PostgreSQL subscripts as raw memory.
pub(in super::super) fn is_raw_array(env: &dyn TypeEnv, ty: Oid) -> bool {
    ty >= pgarbor_common::FIRST_NORMAL_OID && env.type_info(ty).is_some_and(|t| t.typtype == b'b' && t.elem != 0 && t.input != "array_in")
}

pub(in super::super) fn raw_array_unsupported() -> PgError {
    PgError::unimplemented("CAT-18", "subscripting a user type declared with ELEMENT")
}

/// A run of consecutive `[..]` accesses applied to `cur` (PG groups them into one SubscriptingRef).
pub(in super::super) fn bind_subscripts(b: &mut Binder, cur: BoundArg, chain: &[AccessExpr], ec: ExprCtx) -> Result<BoundArg> {
    let pos = cur.pos;
    let env: &dyn TypeEnv = b.env;
    let base = registry::base_type(env, cur.ty().oid);
    if base == oids::JSONB {
        return bind_jsonb_subscripts(b, cur, chain, ec);
    }
    // `point`, `line`, `lseg` and `box` subscript like fixed-length arrays (pg_type.typelem).
    let fixed_length = match base {
        oids::POINT | oids::LINE => Some(oids::FLOAT8),
        oids::LSEG | oids::BOX => Some(oids::POINT),
        // `name` is 64 bytes of "char".
        oids::NAME => Some(oids::CHAR),
        _ => None,
    };
    let elem = match fixed_length.or_else(|| registry::element_type_of(env, base)) {
        Some(elem) => elem,
        None if is_raw_array(env, base) => return Err(raw_array_unsupported()),
        None => {
            let msg = format!(
                "cannot subscript type {} because it does not support subscripting",
                b.type_name(TypeId::of(base))
            );
            return Err(diag::with_position(PgError::new(SqlState::DATATYPE_MISMATCH, msg), pos));
        }
    };
    // A slice anywhere makes every subscript a slice; a plain index then becomes [1:idx].
    let is_slice = chain.iter().any(|a| matches!(a, AccessExpr::Subscript(Subscript::Slice { .. })));
    if is_slice && fixed_length.is_some() {
        let msg = "slices of fixed-length arrays not implemented";
        return Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, msg));
    }
    let mut items: Vec<SubscriptItem> = Vec::with_capacity(chain.len());
    for access in chain {
        let AccessExpr::Subscript(sub) = access else {
            return Err(PgError::internal("bind_subscripts: non-subscript access in a subscript run"));
        };
        match sub {
            Subscript::Index { index } => {
                let ix = bind_index(b, index, ec)?;
                if is_slice {
                    let one = BoundExpr::constant(Datum::Int4(1), TypeId::INT4);
                    items.push(SubscriptItem { lower: Some(one), upper: Some(ix) });
                } else {
                    items.push(SubscriptItem { lower: Some(ix), upper: None });
                }
            }
            Subscript::Slice { lower_bound, upper_bound, stride } => {
                if stride.is_some() {
                    return Err(diag::syntax_error_near(":", pos));
                }
                let lower = match lower_bound {
                    Some(x) => Some(bind_index(b, x, ec)?),
                    None => None,
                };
                let upper = match upper_bound {
                    Some(x) => Some(bind_index(b, x, ec)?),
                    None => None,
                };
                items.push(SubscriptItem { lower, upper });
            }
        }
    }
    // A domain over an array is read through its base array type.
    let array = if cur.ty().oid == base {
        cur.expr
    } else {
        match coerce::try_coerce(b, &cur, TypeId::of(base), CastContext::Implicit, CoercionForm::Implicit)? {
            Some(expr) => expr,
            None => return Err(PgError::internal("subscript: domain does not coerce to its base array type")),
        }
    };
    let ty = if is_slice { TypeId::of(base) } else { TypeId::of(elem) };
    let node = SubscriptExpr { array, subscripts: items, is_slice };
    Ok(BoundArg::new(BoundExpr::new(ExprKind::Subscript(Box::new(node)), ty), pos))
}
