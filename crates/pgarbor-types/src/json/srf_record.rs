//! JSON `populate_record*` and `to_record*` helpers for `json::srf`.

use super::{arg, bad_arg, decode_json_string, into_set, parse_root, source_text, Node, Src};
use crate::array::MAXDIM;
use crate::context::{CompositeField, FuncCtx};
use crate::datum::{Datum, TypeId};
use crate::func::SetIter;
use crate::io;
use crate::json::parse::escape_json;
use crate::oids;
use crate::registry;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::sync::Arc;

// ---------------------------------------------------------------------------------------------
// populate_record / populate_recordset / to_record / to_recordset
// ---------------------------------------------------------------------------------------------

/// Composite fields of the row type. A `populate_*` base argument of another type is 42804; a bare
/// `record` that names no columns is PG's `could not determine row type` error.
fn row_fields(ctx: &FuncCtx, row_ty: TypeId, name: &str) -> Result<Arc<[CompositeField]>> {
    let oid = registry::base_type(ctx.env, row_ty.oid);
    if let Some(fields) = ctx.env.composite_fields(oid) {
        return Ok(fields);
    }
    if let Some(columns) = ctx.env.record_shapes().named_fields(row_ty) {
        let field = |(name, type_id)| CompositeField { name, type_id, dropped: false, collation: 0 };
        return Ok(columns.into_iter().map(field).collect());
    }
    if oid != oids::RECORD {
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, format!("first argument of {name} must be a row type")));
    }
    Err(PgError::new(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("could not determine row type for result of {name}"),
    )
    .with_hint("Provide a non-null record argument, or call the function in the FROM clause using a column definition list."))
}

/// The type of a field of an anonymous record, where its value alone tells (not for NULL).
fn value_type(ctx: &FuncCtx, value: &Datum) -> Option<TypeId> {
    match value {
        Datum::Array(a) => registry::array_type_of(ctx.env, a.elem).map(TypeId::of),
        other => crate::record::natural_type(other),
    }
}

/// The row type of a function call. A non-null anonymous record passed as the base brings its
/// own columns (`f1`, `f2`, ... for `ROW(...)`), which a column definition list has to agree with.
fn target_fields(
    ctx: &FuncCtx,
    base: Option<&Datum>,
    row_ty: TypeId,
    name: &str,
) -> Result<Arc<[CompositeField]>> {
    let shapes = ctx.env.record_shapes();
    let base_ty = ctx.arg_type(0);
    let numbered = |types: &[TypeId]| -> Vec<(String, TypeId)> {
        types.iter().enumerate().map(|(i, ty)| (format!("f{}", i + 1), *ty)).collect()
    };
    let own: Option<Vec<(String, TypeId)>> = match (base, shapes.field_types(base_ty)) {
        (Some(Datum::Record(_)), Some(types)) => Some(shapes.named_fields(base_ty).unwrap_or_else(|| numbered(&types))),
        // A column of type `record` can hold a different shape in each row, which only the value tells.
        (Some(Datum::Record(values)), None) if base_ty.oid == oids::RECORD => {
            values.iter().map(|v| value_type(ctx, v)).collect::<Option<Vec<_>>>().map(|types| numbered(&types))
        }
        _ => None,
    };
    let Some(own) = own else { return row_fields(ctx, row_ty, name) };
    if let Some(wanted) = shapes.named_fields(row_ty).filter(|_| row_ty != base_ty) {
        let mismatch = |detail: String| {
            PgError::new(SqlState::DATATYPE_MISMATCH, "function return row and query-specified return row do not match")
                .with_detail(detail)
        };
        if own.len() != wanted.len() {
            let plural = if own.len() == 1 { "attribute" } else { "attributes" };
            return Err(mismatch(format!(
                "Returned row contains {} {plural}, but query expects {}.",
                own.len(),
                wanted.len()
            )));
        }
        for (i, ((_, returned), (_, expected))) in own.iter().zip(&wanted).enumerate() {
            if returned.oid != expected.oid {
                return Err(mismatch(format!(
                    "Returned type {} at ordinal position {}, but query expects {}.",
                    crate::names::format_type(ctx.env, returned.oid, -1)?,
                    i + 1,
                    crate::names::format_type(ctx.env, expected.oid, -1)?,
                )));
            }
        }
    }
    let field = |(name, type_id)| CompositeField { name, type_id, dropped: false, collation: 0 };
    Ok(own.into_iter().map(field).collect())
}

/// `populate_record_worker` for one object: a row of type `ty` with a value for each of `fields`.
fn populate_row(
    ctx: &FuncCtx,
    ty: TypeId,
    fields: &[CompositeField],
    base: Option<&Datum>,
    obj: &[(String, Node<'_>)],
) -> Result<crate::datum::Record> {
    let base = match base {
        Some(Datum::Record(base)) => {
            Some(crate::record_version::readable(ctx.env, ctx.io.composite_mismatch, ty.oid, base)?)
        }
        _ => None,
    };
    if let Some(b) = &base
        && obj.is_empty() {
            return Ok(b.clone().into_owned());
        }
    let mut out = Vec::with_capacity(fields.len());
    for (i, f) in fields.iter().enumerate() {
        if f.dropped {
            out.push(Datum::Null);
            continue;
        }
        let bval = base.as_ref().and_then(|b| b.get(i));
        let found = obj.iter().rev().find(|(k, _)| k.as_str() == f.name.as_str()).map(|(_, v)| v);
        match found {
            Some(node) => out.push(populate_field(ctx, f.type_id, node, bval, Some(f.name.as_str()), false)?),
            None => out.push(bval.cloned().unwrap_or(Datum::Null)),
        }
    }
    Ok(crate::record_version::stamped(ctx.env, ty.oid, out))
}

fn is_json_type(oid: Oid) -> bool {
    oid == oids::JSON || oid == oids::JSONB
}

fn expected_json_array(colname: Option<&str>) -> PgError {
    let e = PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "expected JSON array");
    match colname {
        Some(c) => e.with_hint(format!("See the value of key \"{c}\".")),
        None => e,
    }
}

/// An element where a sub-array should be, after `sizes` elements of each enclosing array.
fn expected_sub_array(colname: Option<&str>, sizes: &[usize]) -> PgError {
    let mut indices = String::new();
    for n in sizes {
        let _ = std::fmt::Write::write_fmt(&mut indices, format_args!("[{n}]"));
    }
    let hint = match colname {
        Some(c) => format!("See the array element {indices} of key \"{c}\"."),
        None => format!("See the array element {indices}."),
    };
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "expected JSON array").with_hint(hint)
}

/// `populate_record_field`: one JSON value into a column of type `ty`.
fn populate_field(
    ctx: &FuncCtx,
    ty: TypeId,
    node: &Node<'_>,
    base: Option<&Datum>,
    colname: Option<&str>,
    top: bool,
) -> Result<Datum> {
    if node.is_null() {
        return Ok(Datum::Null);
    }
    let env = ctx.env;
    let base_oid = registry::base_type(env, ty.oid);
    // A JSON string goes through the column type's input function instead of the structural path
    // (PG `populate_record_field`: a string for an array or composite column is a scalar there).
    // A top-level value (PG `json_populate_type`) is read structurally, a string too.
    // A number or boolean for an array column is not an array (PG `populate_array`).
    if top || !matches!(node, Node::Str(_)) {
        if let Some(fields) = env.composite_fields(base_oid) {
            return match node {
                Node::Object { members, .. } => {
                    Ok(Datum::Record(populate_row(ctx, TypeId::of(base_oid), &fields, base, members)?))
                }
                Node::Array { .. } => Err(bad_arg("cannot call populate_composite on an array")),
                _ => Err(bad_arg("cannot call populate_composite on a scalar")),
            };
        }
        if registry::is_array_type(env, base_oid) {
            return match node {
                Node::Array { items, .. } => {
                    let elem = registry::element_type_of(env, base_oid)
                        .ok_or_else(|| PgError::internal("array type without an element type"))?;
                    let literal = array_literal(ctx, TypeId::of(elem), items, colname)?;
                    io::input(&ctx.io_ctx(), ty, &literal)
                }
                _ => Err(expected_json_array(colname)),
            };
        }
    }
    let text: String = match node {
        Node::Str(raw) => {
            let s = decode_json_string(raw)?;
            if is_json_type(base_oid) {
                escape_json(&s)
            } else {
                s
            }
        }
        other => other.raw().into_owned(),
    };
    io::input(&ctx.io_ctx(), ty, &text)
}

/// Convert one JSON value (given as text) into `ty` the way `json_populate_record` converts a
/// column; SQL/JSON uses it for composite and array `RETURNING` types.
pub fn populate_value(ctx: &FuncCtx, ty: TypeId, json: &str) -> Result<Datum> {
    populate_field(ctx, ty, &parse_root(json)?, None, None, true)
}

/// What `populate_array` knows about the array it is reading.
#[derive(Default)]
struct ArrayShape {
    /// The number of dimensions, fixed by the first item that is not an array.
    ndims: Option<usize>,
    /// The length of each dimension, once one sub-array of it has ended.
    dims: Vec<Option<usize>>,
    /// Elements read so far in the current sub-array of each dimension.
    sizes: Vec<usize>,
}

impl ArrayShape {
    fn assign(&mut self, ndims: usize) -> usize {
        *self.ndims.get_or_insert_with(|| {
            self.dims = vec![None; ndims];
            self.sizes = vec![0; ndims];
            ndims
        })
    }
}

/// PG array literal for a JSON array whose elements have element type `elem` (PG
/// `populate_array`). Arrays deeper than the dimensions are element values, as for `json[]`.
fn array_literal(ctx: &FuncCtx, elem: TypeId, items: &[Node<'_>], colname: Option<&str>) -> Result<String> {
    let mut shape = ArrayShape::default();
    let mut out = String::new();
    sub_array(ctx, elem, items, 0, &mut shape, colname, &mut out)?;
    // A dimension of length zero leaves no elements at all.
    Ok(if shape.dims.contains(&Some(0)) { "{}".to_string() } else { out })
}

/// The array nested `level` deep.
fn sub_array(
    ctx: &FuncCtx,
    elem: TypeId,
    items: &[Node<'_>],
    level: usize,
    shape: &mut ArrayShape,
    colname: Option<&str>,
    out: &mut String,
) -> Result<()> {
    if level >= MAXDIM {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("number of array dimensions exceeds the maximum allowed ({MAXDIM})"),
        ));
    }
    let depth = level + 1;
    out.push('{');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match item {
            Node::Array { items, .. } if shape.ndims.is_none_or(|n| depth < n) => {
                sub_array(ctx, elem, items, depth, shape, colname, out)?;
            }
            _ => {
                let ndims = shape.assign(depth);
                if depth < ndims {
                    return Err(expected_sub_array(colname, shape.sizes.get(..depth).unwrap_or_default()));
                }
                let value = populate_field(ctx, elem, item, None, colname, false)?;
                if value.is_null() {
                    out.push_str("NULL");
                } else {
                    push_quoted(out, &io::output(&ctx.io_ctx(), elem, &value)?);
                }
                if let Some(n) = shape.sizes.get_mut(level) {
                    *n += 1;
                }
            }
        }
    }
    out.push('}');
    // The end of the array.
    if level < shape.assign(depth) {
        let size = shape.sizes.get(level).copied().unwrap_or(0);
        if shape.dims.get(level).copied().flatten().is_some_and(|dim| dim != size) {
            return Err(PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, "malformed JSON array")
                .with_detail("Multidimensional arrays must have sub-arrays with matching dimensions."));
        }
        if let Some(dim) = shape.dims.get_mut(level) {
            *dim = Some(size);
        }
        if let Some(n) = shape.sizes.get_mut(level) {
            *n = 0;
        }
        if let Some(parent) = level.checked_sub(1).and_then(|p| shape.sizes.get_mut(p)) {
            *parent += 1;
        }
    }
    Ok(())
}

fn push_quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
}

/// `populate_record_worker`: `base` is None for `*_to_record`; `row_ty` is the row type.
fn populate_one(
    base: Option<&Datum>,
    json: &Datum,
    ctx: &FuncCtx,
    row_ty: TypeId,
    src: Src,
    name: &str,
) -> Result<Datum> {
    let fields = target_fields(ctx, base, row_ty, name)?;
    if json.is_null() {
        return Ok(base.cloned().unwrap_or(Datum::Null));
    }
    let text = source_text(json, src)?;
    match parse_root(&text)? {
        Node::Object { members, .. } => {
            Ok(Datum::Record(populate_row(ctx, row_ty, &fields, base, &members)?))
        }
        Node::Array { .. } => Err(bad_arg("cannot call populate_composite on an array")),
        _ => Err(bad_arg("cannot call populate_composite on a scalar")),
    }
}

/// `populate_recordset_worker`: one row per element of the top-level array.
fn populate_recordset_one(
    base: Option<&Datum>,
    json: &Datum,
    ctx: &FuncCtx,
    row_ty: TypeId,
    src: Src,
    name: &str,
) -> Result<SetIter> {
    let fields = target_fields(ctx, base, row_ty, name)?;
    if json.is_null() {
        return into_set(Vec::new());
    }
    let text = source_text(json, src)?;
    let items = match parse_root(&text)? {
        Node::Array { items, .. } => items,
        Node::Object { .. } => {
            return Err(bad_arg(match src {
                Src::Json => format!("cannot call {name} on an object"),
                Src::Jsonb => format!("cannot call {name} on a non-array"),
            }))
        }
        _ => {
            return Err(bad_arg(match src {
                Src::Json => format!("cannot call {name} on a scalar"),
                Src::Jsonb => format!("cannot call {name} on a non-array"),
            }))
        }
    };
    let mut rows = Vec::with_capacity(items.len());
    for item in &items {
        match item {
            Node::Object { members, .. } => {
                rows.push(Datum::Record(populate_row(ctx, row_ty, &fields, base, members)?));
            }
            _ => return Err(bad_arg(format!("argument of {name} must be an array of objects"))),
        }
    }
    into_set(rows)
}

pub(super) fn json_populate_record(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    populate_one(Some(arg(args, 0)?), arg(args, 1)?, ctx, ctx.result_type, Src::Json, "json_populate_record")
}

pub(super) fn jsonb_populate_record(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    populate_one(Some(arg(args, 0)?), arg(args, 1)?, ctx, ctx.result_type, Src::Jsonb, "jsonb_populate_record")
}

/// Returns false when populating the record would raise a data error (soft-error context in PG).
pub(super) fn jsonb_populate_record_valid(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let row_ty = ctx.arg_type(0);
    match populate_one(Some(arg(args, 0)?), arg(args, 1)?, ctx, row_ty, Src::Jsonb, "jsonb_populate_record") {
        Ok(_) => Ok(Datum::Bool(true)),
        Err(e) if e.sqlstate.0[0] == b'2' && e.sqlstate.0[1] == b'2' => Ok(Datum::Bool(false)),
        Err(e) => Err(e),
    }
}

pub(super) fn json_populate_recordset(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    populate_recordset_one(
        Some(arg(args, 0)?),
        arg(args, 1)?,
        ctx,
        ctx.result_type,
        Src::Json,
        "json_populate_recordset",
    )
}

pub(super) fn jsonb_populate_recordset(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    populate_recordset_one(
        Some(arg(args, 0)?),
        arg(args, 1)?,
        ctx,
        ctx.result_type,
        Src::Jsonb,
        "jsonb_populate_recordset",
    )
}

pub(super) fn json_to_record(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    populate_one(None, arg(args, 0)?, ctx, ctx.result_type, Src::Json, "json_to_record")
}

pub(super) fn jsonb_to_record(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    populate_one(None, arg(args, 0)?, ctx, ctx.result_type, Src::Jsonb, "jsonb_to_record")
}

pub(super) fn json_to_recordset(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    populate_recordset_one(None, arg(args, 0)?, ctx, ctx.result_type, Src::Json, "json_to_recordset")
}

pub(super) fn jsonb_to_recordset(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    populate_recordset_one(None, arg(args, 0)?, ctx, ctx.result_type, Src::Jsonb, "jsonb_to_recordset")
}
