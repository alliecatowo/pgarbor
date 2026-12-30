//! JSON/jsonb mutation, inspection, and scalar casts (split from `json/build.rs`).
use super::parse::{self, JsonValue};
use super::{arg, array_arg, bool_of, jsonb_arg, text_of, wrong_subscripts};
use crate::json::io as jio;
use crate::json::{jsonb_key_cmp_in, key_position, Jsonb};
use crate::array::Array;
use crate::context::FuncCtx;
use crate::datum::{type_mismatch, Datum};
use crate::numeric::funcs::{to_f64, to_i16, to_i32, to_i64};
use crate::numeric::Numeric;
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// json_strip_nulls / jsonb_strip_nulls / jsonb_pretty
// ---------------------------------------------------------------------------------------------

fn strip_json_value(v: JsonValue, in_arrays: bool) -> JsonValue {
    match v {
        JsonValue::Object(pairs) => JsonValue::Object(
            pairs
                .into_iter()
                .filter(|(_, v)| !matches!(v, JsonValue::Null))
                .map(|(k, v)| (k, strip_json_value(v, in_arrays)))
                .collect(),
        ),
        JsonValue::Array(items) => JsonValue::Array(
            items
                .into_iter()
                .filter(|v| !(in_arrays && matches!(v, JsonValue::Null)))
                .map(|v| strip_json_value(v, in_arrays))
                .collect(),
        ),
        other => other,
    }
}

fn write_json_value_tree(out: &mut String, v: &JsonValue) {
    match v {
        JsonValue::Null => out.push_str("null"),
        JsonValue::Bool(true) => out.push_str("true"),
        JsonValue::Bool(false) => out.push_str("false"),
        JsonValue::Number(lit) => out.push_str(lit),
        JsonValue::String(s) => out.push_str(&parse::escape_json(s)),
        JsonValue::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json_value_tree(out, item);
            }
            out.push(']');
        }
        JsonValue::Object(pairs) => {
            out.push('{');
            for (i, (k, value)) in pairs.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                out.push_str(&parse::escape_json(k));
                out.push(':');
                write_json_value_tree(out, value);
            }
            out.push('}');
        }
    }
}

pub(super) fn json_strip_nulls_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_of(arg(args, 0)?)?;
    let strip_in_arrays = bool_of(arg(args, 1)?)?;
    let v = strip_json_value(parse::parse_json_value(s)?, strip_in_arrays);
    let mut out = String::with_capacity(s.len());
    write_json_value_tree(&mut out, &v);
    Ok(Datum::Json(out))
}

fn strip_jsonb(j: Jsonb, in_arrays: bool) -> Jsonb {
    match j {
        Jsonb::Object(pairs) => Jsonb::Object(
            pairs
                .into_iter()
                .filter(|(_, v)| !matches!(v, Jsonb::Null))
                .map(|(k, v)| (k, strip_jsonb(v, in_arrays)))
                .collect(),
        ),
        Jsonb::Array(items) => Jsonb::Array(
            items
                .into_iter()
                .filter(|v| !(in_arrays && matches!(v, Jsonb::Null)))
                .map(|v| strip_jsonb(v, in_arrays))
                .collect(),
        ),
        other => other,
    }
}

pub(super) fn jsonb_strip_nulls_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let j = jsonb_arg(arg(args, 0)?)?.clone();
    let strip_in_arrays = bool_of(arg(args, 1)?)?;
    Ok(Datum::Jsonb(strip_jsonb(j, strip_in_arrays)))
}

pub(super) fn jsonb_pretty_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(jio::format_jsonb_pretty(jsonb_arg(arg(args, 0)?)?)?))
}

// ---------------------------------------------------------------------------------------------
// jsonb_set / jsonb_set_lax / jsonb_insert (PG jsonfuncs.c setPath)
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum PathOp {
    Create,
    Replace,
    Delete,
    InsertBefore,
    InsertAfter,
    /// Subscript assignment: creates missing containers, pads arrays with nulls and refuses to
    /// walk into a scalar.
    Assign,
}

impl PathOp {
    /// PG `JB_PATH_CREATE_OR_INSERT`.
    fn creates(self) -> bool {
        matches!(self, PathOp::Create | PathOp::InsertBefore | PathOp::InsertAfter | PathOp::Assign)
    }
}

/// PG `strtoint(s, base 10)` acceptance: optional leading whitespace and sign, then digits, nothing after.
fn parse_path_index(s: &str, level: usize) -> Result<i64> {
    let t = s.trim_start_matches([' ', '\t', '\n', '\r', '\u{0b}', '\u{0c}']);
    let (neg, digits) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let not_int = || {
        PgError::new(
            SqlState::INVALID_TEXT_REPRESENTATION,
            format!("path element at position {} is not an integer: \"{}\"", level + 1, s),
        )
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(not_int());
    }
    let magnitude: i64 = digits.parse::<i64>().map_err(|_| not_int())?;
    let v = if neg { -magnitude } else { magnitude };
    if v < i64::from(i32::MIN) || v > i64::from(i32::MAX) {
        return Err(not_int());
    }
    Ok(v)
}

fn null_path_error(level: usize) -> PgError {
    PgError::new(
        SqlState::NULL_VALUE_NOT_ALLOWED,
        format!("path element at position {} is null", level + 1),
    )
}

fn path_elems(path: &Array) -> Result<Vec<Option<&str>>> {
    path.items
        .iter()
        .map(|d| match d {
            Datum::Null => Ok(None),
            other => other.as_str().map(Some).ok_or_else(|| type_mismatch("text", other)),
        })
        .collect()
}

fn container_len(j: &Jsonb) -> usize {
    match j {
        Jsonb::Object(p) => p.len(),
        Jsonb::Array(a) => a.len(),
        _ => 0,
    }
}

/// PG `setPath`: applies `op` at `level` of `path` below `node`. Scalars are returned unchanged;
/// a missing object key or out-of-range index is a no-op unless the operation creates it.
fn set_path(encoding: i32, node: Jsonb, path: &[Option<&str>], level: usize, newval: &Jsonb, op: PathOp) -> Result<Jsonb> {
    let elem = match path.get(level) {
        Some(Some(s)) => *s,
        Some(None) => return Err(null_path_error(level)),
        None => return Err(PgError::internal("path level out of range")),
    };
    let last = level + 1 == path.len();
    match node {
        Jsonb::Object(mut pairs) => {
            match key_position(encoding, &pairs, elem) {
                Some(i) => {
                    if last {
                        match op {
                            PathOp::Create | PathOp::Replace | PathOp::Assign => pairs[i].1 = newval.clone(),
                            PathOp::Delete => {
                                pairs.remove(i);
                            }
                            PathOp::InsertBefore | PathOp::InsertAfter => {
                                return Err(PgError::new(
                                    SqlState::INVALID_PARAMETER_VALUE,
                                    "cannot replace existing key",
                                )
                                .with_hint("Try using the function jsonb_set to replace key value."));
                            }
                        }
                    } else {
                        let child = std::mem::replace(&mut pairs[i].1, Jsonb::Null);
                        pairs[i].1 = set_path(encoding, child, path, level + 1, newval, op)?;
                    }
                }
                None => {
                    let i = pairs.partition_point(|(k, _)| jsonb_key_cmp_in(encoding, k, elem).is_lt());
                    if last && op.creates() {
                        pairs.insert(i, (elem.to_string(), newval.clone()));
                    } else if op == PathOp::Assign {
                        pairs.insert(i, (elem.to_string(), build_path(path, level + 1, newval)?));
                    }
                }
            }
            Ok(Jsonb::Object(pairs))
        }
        Jsonb::Array(items) => {
            let nelems = items.len() as i64;
            let mut idx = parse_path_index(elem, level)?;
            let mut front = false;
            if idx < 0 {
                if -idx > nelems {
                    if op == PathOp::Assign {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            format!("path element at position {} is out of range: {}", level + 1, idx),
                        ));
                    }
                    // PG INT_MIN sentinel: out-of-range negative index inserts at the front.
                    front = true;
                } else {
                    idx += nelems;
                }
            }
            if !front && idx > nelems && op != PathOp::Assign {
                idx = nelems;
            }
            let mut out: Vec<Jsonb> = Vec::with_capacity(items.len() + 1);
            let mut done = false;
            if (front || nelems == 0) && last && op.creates() && op != PathOp::Assign {
                out.push(newval.clone());
                done = true;
            }
            for (i, item) in items.into_iter().enumerate() {
                if !front && i as i64 == idx {
                    done = true;
                    if last {
                        match op {
                            PathOp::Create | PathOp::Replace | PathOp::Assign => out.push(newval.clone()),
                            PathOp::InsertBefore => {
                                out.push(newval.clone());
                                out.push(item);
                            }
                            PathOp::InsertAfter => {
                                out.push(item);
                                out.push(newval.clone());
                            }
                            PathOp::Delete => {}
                        }
                    } else {
                        out.push(set_path(encoding, item, path, level + 1, newval, op)?);
                    }
                } else {
                    out.push(item);
                }
            }
            if op == PathOp::Assign && !done {
                pad_nulls(&mut out, idx)?;
                out.push(build_path(path, level + 1, newval)?);
            } else if op.creates() && !done && last {
                out.push(newval.clone());
            }
            Ok(Jsonb::Array(out))
        }
        _ if op == PathOp::Assign => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot replace existing key")
            .with_detail("The path assumes key is a composite object, but it is a scalar value.")),
        scalar => Ok(scalar),
    }
}

/// PG `JSONB_MAX_ELEMS`.
const MAX_ELEMS: i64 = 0x3FFF_FFFF / 32;

/// Appends JSON nulls until `items` has `len` elements.
fn pad_nulls(items: &mut Vec<Jsonb>, len: i64) -> Result<()> {
    if len >= MAX_ELEMS {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("number of jsonb array elements exceeds the maximum allowed ({MAX_ELEMS})"),
        ));
    }
    let len = usize::try_from(len).unwrap_or(0);
    if len > items.len() {
        items.resize(len, Jsonb::Null);
    }
    Ok(())
}

/// PG `push_path`: the containers below a missing element, one per remaining path element (an array
/// for an integer, else an object), with `newval` at the bottom.
fn build_path(path: &[Option<&str>], level: usize, newval: &Jsonb) -> Result<Jsonb> {
    let Some(elem) = path.get(level) else { return Ok(newval.clone()) };
    let elem = elem.ok_or_else(|| null_path_error(level))?;
    let child = build_path(path, level + 1, newval)?;
    match parse_path_index(elem, level) {
        Ok(index) => {
            let mut items = Vec::new();
            pad_nulls(&mut items, index)?;
            items.push(child);
            Ok(Jsonb::Array(items))
        }
        Err(_) => Ok(Jsonb::Object(vec![(elem.to_string(), child)])),
    }
}

/// `container[k1][k2].. = newval` (PG `jsonb_set_element`). A SQL NULL container starts as an empty
/// array when the first subscript is an integer, else as an empty object.
pub fn jsonb_set_element(encoding: i32, container: Option<&Jsonb>, path: &[String], first_is_integer: bool, newval: &Jsonb) -> Result<Jsonb> {
    let start = match container {
        Some(j) => j.clone(),
        None if first_is_integer => Jsonb::Array(Vec::new()),
        None => Jsonb::Object(Vec::new()),
    };
    let elems: Vec<Option<&str>> = path.iter().map(|s| Some(s.as_str())).collect();
    set_path(encoding, start, &elems, 0, newval, PathOp::Assign)
}

pub(super) fn jsonb_set_core(encoding: i32, target: &Jsonb, path: &Array, newval: &Jsonb, create: bool) -> Result<Jsonb> {
    if path.dims.len() > 1 {
        return Err(wrong_subscripts());
    }
    if target.is_scalar() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot set path in scalar"));
    }
    if container_len(target) == 0 && !create {
        return Ok(target.clone());
    }
    let elems = path_elems(path)?;
    if elems.is_empty() {
        return Ok(target.clone());
    }
    let op = if create { PathOp::Create } else { PathOp::Replace };
    set_path(encoding, target.clone(), &elems, 0, newval, op)
}

fn jsonb_delete_core(encoding: i32, target: &Jsonb, path: &Array) -> Result<Jsonb> {
    if path.dims.len() > 1 {
        return Err(wrong_subscripts());
    }
    if target.is_scalar() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot delete path in scalar"));
    }
    if container_len(target) == 0 {
        return Ok(target.clone());
    }
    let elems = path_elems(path)?;
    if elems.is_empty() {
        return Ok(target.clone());
    }
    set_path(encoding, target.clone(), &elems, 0, &Jsonb::Null, PathOp::Delete)
}

pub(super) fn jsonb_insert_core(encoding: i32, target: &Jsonb, path: &Array, newval: &Jsonb, after: bool) -> Result<Jsonb> {
    if path.dims.len() > 1 {
        return Err(wrong_subscripts());
    }
    if target.is_scalar() {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot set path in scalar"));
    }
    let elems = path_elems(path)?;
    if elems.is_empty() {
        return Ok(target.clone());
    }
    let op = if after { PathOp::InsertAfter } else { PathOp::InsertBefore };
    set_path(encoding, target.clone(), &elems, 0, newval, op)
}

pub(super) fn jsonb_set_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let target = jsonb_arg(arg(args, 0)?)?;
    let path = array_arg(arg(args, 1)?)?;
    let newval = jsonb_arg(arg(args, 2)?)?;
    let create = bool_of(arg(args, 3)?)?;
    Ok(Datum::Jsonb(jsonb_set_core(ctx.env.database_text().encoding, target, path, newval, create)?))
}

pub(super) fn jsonb_set_lax_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (target_d, path_d, new_d, create_d, treat_d) =
        (arg(args, 0)?, arg(args, 1)?, arg(args, 2)?, arg(args, 3)?, arg(args, 4)?);
    if target_d.is_null() || path_d.is_null() || create_d.is_null() {
        return Ok(Datum::Null);
    }
    let bad_treatment = || {
        PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "null_value_treatment must be \"delete_key\", \"return_target\", \"use_json_null\", or \"raise_exception\"",
        )
    };
    let treatment = match treat_d.as_str() {
        Some(s) => s,
        None => return Err(bad_treatment()),
    };
    if !new_d.is_null() {
        return jsonb_set_fn(args, ctx);
    }
    let target = jsonb_arg(target_d)?;
    let path = array_arg(path_d)?;
    let create = bool_of(create_d)?;
    match treatment {
        "raise_exception" => Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "JSON value must not be null")
            .with_detail("Exception was raised because null_value_treatment is \"raise_exception\".")
            .with_hint("To avoid, either change the null_value_treatment argument or ensure that an SQL NULL is not passed.")),
        "use_json_null" => Ok(Datum::Jsonb(jsonb_set_core(ctx.env.database_text().encoding, target, path, &Jsonb::Null, create)?)),
        "delete_key" => Ok(Datum::Jsonb(jsonb_delete_core(ctx.env.database_text().encoding, target, path)?)),
        "return_target" => Ok(Datum::Jsonb(target.clone())),
        _ => Err(bad_treatment()),
    }
}

pub(super) fn jsonb_insert_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let target = jsonb_arg(arg(args, 0)?)?;
    let path = array_arg(arg(args, 1)?)?;
    let newval = jsonb_arg(arg(args, 2)?)?;
    let after = bool_of(arg(args, 3)?)?;
    Ok(Datum::Jsonb(jsonb_insert_core(ctx.env.database_text().encoding, target, path, newval, after)?))
}

// ---------------------------------------------------------------------------------------------
// json_typeof / jsonb_typeof / array lengths
// ---------------------------------------------------------------------------------------------

fn json_value_type_name(v: &JsonValue) -> &'static str {
    match v {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "boolean",
        JsonValue::Number(_) => "number",
        JsonValue::String(_) => "string",
        JsonValue::Array(_) => "array",
        JsonValue::Object(_) => "object",
    }
}

pub(super) fn json_typeof_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_of(arg(args, 0)?)?;
    let v = parse::parse_json_value(s)?;
    Ok(Datum::Text(json_value_type_name(&v).to_string()))
}

pub(super) fn jsonb_typeof_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Text(jsonb_arg(arg(args, 0)?)?.type_name().to_string()))
}

fn array_length_result(n: usize) -> Result<Datum> {
    i32::try_from(n)
        .map(Datum::Int4)
        .map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "array length out of range"))
}

pub(super) fn json_array_length_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = text_of(arg(args, 0)?)?;
    match parse::parse_json_value(s)? {
        JsonValue::Array(items) => array_length_result(items.len()),
        JsonValue::Object(_) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "cannot get array length of a non-array",
        )),
        _ => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot get array length of a scalar")),
    }
}

pub(super) fn jsonb_array_length_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_arg(arg(args, 0)?)? {
        Jsonb::Array(items) => array_length_result(items.len()),
        Jsonb::Object(_) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "cannot get array length of a non-array",
        )),
        _ => Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "cannot get array length of a scalar")),
    }
}

// ---------------------------------------------------------------------------------------------
// jsonb → scalar casts (PG jsonb.c / numeric.c); a jsonb null casts to SQL NULL
// ---------------------------------------------------------------------------------------------

fn cannot_cast(j: &Jsonb, target: &str) -> PgError {
    let kind = match j {
        Jsonb::Null => "null",
        Jsonb::Bool(_) => "boolean",
        Jsonb::Number(_) => "numeric",
        Jsonb::String(_) => "string",
        Jsonb::Array(_) => "array",
        Jsonb::Object(_) => "object",
    };
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("cannot cast jsonb {kind} to type {target}"))
}

/// `Ok(None)` for a jsonb null (SQL NULL result).
fn jsonb_numeric_of(d: &Datum, target: &str) -> Result<Option<Numeric>> {
    match jsonb_arg(d)? {
        Jsonb::Null => Ok(None),
        Jsonb::Number(n) => Ok(Some(n.clone())),
        other => Err(cannot_cast(other, target)),
    }
}

pub(super) fn jsonb_bool_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_arg(arg(args, 0)?)? {
        Jsonb::Null => Ok(Datum::Null),
        Jsonb::Bool(b) => Ok(Datum::Bool(*b)),
        other => Err(cannot_cast(other, "boolean")),
    }
}

pub(super) fn jsonb_int2_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_numeric_of(arg(args, 0)?, "smallint")? {
        None => Ok(Datum::Null),
        Some(n) => Ok(Datum::Int2(to_i16(&n)?)),
    }
}

pub(super) fn jsonb_int4_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_numeric_of(arg(args, 0)?, "integer")? {
        None => Ok(Datum::Null),
        Some(n) => Ok(Datum::Int4(to_i32(&n)?)),
    }
}

pub(super) fn jsonb_int8_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_numeric_of(arg(args, 0)?, "bigint")? {
        None => Ok(Datum::Null),
        Some(n) => Ok(Datum::Int8(to_i64(&n)?)),
    }
}

pub(super) fn jsonb_float4_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_numeric_of(arg(args, 0)?, "real")? {
        None => Ok(Datum::Null),
        Some(n) => {
            let v = to_f64(&n)?;
            let f = v as f32;
            if f.is_infinite() && v.is_finite() {
                return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
            }
            Ok(Datum::Float4(f))
        }
    }
}

pub(super) fn jsonb_float8_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_numeric_of(arg(args, 0)?, "double precision")? {
        None => Ok(Datum::Null),
        Some(n) => Ok(Datum::Float8(to_f64(&n)?)),
    }
}

pub(super) fn jsonb_numeric_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match jsonb_numeric_of(arg(args, 0)?, "numeric")? {
        None => Ok(Datum::Null),
        Some(n) => Ok(Datum::Numeric(n)),
    }
}
