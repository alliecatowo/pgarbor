//! JSON constructors, SQL-value → JSON conversion, jsonb mutation and inspection (TYPE-08).
//! Lease TYP-35.
//!
//! PG18 reference: `utils/adt/json.c` (`datum_to_json_internal`, `json_build_object`, `to_json`,
//! `row_to_json`, `array_to_json`, `json_object`), `jsonb.c` (`datum_to_jsonb_internal`, `to_jsonb`,
//! `jsonb_build_*`, jsonb casts to scalar types), `jsonfuncs.c` (`jsonb_set`, `jsonb_set_lax`,
//! `jsonb_insert`, `jsonb_strip_nulls`, `json_strip_nulls`, `jsonb_pretty`, `json(b)_typeof`,
//! `json(b)_array_length`).
//! Owned procs (ImplModule::JsonBuild): `to_json to_jsonb json_build_object json_build_array
//! json_build_object_noargs json_build_array_noargs jsonb_build_object jsonb_build_array
//! jsonb_build_object_noargs jsonb_build_array_noargs json_object json_object_two_arg jsonb_object
//! jsonb_object_two_arg row_to_json row_to_json_pretty array_to_json array_to_json_pretty
//! json_strip_nulls jsonb_strip_nulls jsonb_set jsonb_set_lax jsonb_insert jsonb_pretty json_typeof
//! jsonb_typeof json_array_length jsonb_array_length jsonb_bool jsonb_int2 jsonb_int4 jsonb_int8
//! jsonb_float4 jsonb_float8 jsonb_numeric`.
//!
//! Value conversion (`datum_to_jsonb` / `datum_to_json_text`) by SQL type (`ctx.arg_types`):
//! NULL → null; bool → true/false; int/float/numeric → number, except NaN/±Infinity → STRING
//! (`to_jsonb('NaN'::float8)` = `"NaN"`, `"Infinity"`); date/timestamp/timestamptz/time → ISO 8601
//! strings with `T` and offsets as `+00:00` (`to_jsonb(timestamptz '2024-01-01 00:00+00')` =
//! `"2024-01-01T00:00:00+00:00"`, PG `JsonEncodeDateTime`); json/jsonb → embedded as-is; arrays →
//! JSON arrays (multi-dim nested); records/composites → objects with field names (anonymous ROW()
//! fields are `f1`, `f2`, ...); everything else → its text output as a JSON string.
//! Oracle: `to_json(row(1,'a'))` = `{"f1":1,"f2":"a"}` (json text: NO spaces); `json_build_object('a',1,'b',null)`
//! = `{"a" : 1, "b" : null}` (json_build_* use `" : "` and `", "`); `jsonb_build_array(1,'a',null,true)`
//! = `[1, "a", null, true]`; `json_object('{a,1,b,2}')` = `{"a" : "1", "b" : "2"}`.
//! Errors: `json_build_object` odd arg count → 22023 `argument list must have even number of elements`
//! with HINT `The arguments of json_build_object() must consist of alternating keys and values.`; null key →
//! 22023 `null value not allowed for object key` (oracle-verified); `json_array_length('{}')` → 22023
//! `cannot get array length of a non-array`.
//! jsonb → scalar casts: `('{"a":1}'::jsonb -> 'a')::int` = 1, `'1.5'::jsonb::int` = 2 (numeric rounding);
//! wrong kind → 22023 `cannot cast jsonb string to type integer` (kinds: string/numeric/boolean/object/array/null).
use super::io as jio;
use super::parse;
use super::Jsonb;
use crate::array::Array;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, TypeEnv};
use crate::datetime::calendar::{j2date, timestamp2tm};
use crate::datetime::tz::offset_at_utc;
use crate::datetime::{Tm, POSTGRES_EPOCH_JDATE};
use crate::datum::{
    type_mismatch, Datum, TypeId, DATE_INFINITY, DATE_NEG_INFINITY, TIMESTAMP_INFINITY,
    TIMESTAMP_NEG_INFINITY,
};
use crate::func::{FuncImpl, ScalarFn};
use crate::io as tio;
use crate::numeric::io::{format_numeric, parse_numeric};
use crate::numeric::Numeric;
use crate::oids;
use crate::registry;
use pgarbor_common::{PgError, Result, SqlState};

/// Convert a SQL value of type `ty` to jsonb (`to_jsonb`).
// CONTRACT
#[allow(unused_variables)]
pub fn datum_to_jsonb(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<Jsonb> {
    to_jsonb_value(d, ty, ctx)
}

/// Convert a SQL value of type `ty` to json text (`to_json`), compact form.
// CONTRACT
#[allow(unused_variables)]
pub fn datum_to_json_text(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<String> {
    let mut out = String::new();
    write_json(&mut out, d, ty, ctx, false)?;
    Ok(out)
}

/// Function registry hook (see `crate::func`).
#[allow(unused_variables)]
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    let f: ScalarFn = match proc.prosrc {
        "to_json" => to_json_fn,
        "to_jsonb" => to_jsonb_fn,
        "json_build_object" => json_build_object_fn,
        "json_build_object_noargs" => json_build_object_noargs_fn,
        "json_build_array" => json_build_array_fn,
        "json_build_array_noargs" => json_build_array_noargs_fn,
        "jsonb_build_object" => jsonb_build_object_fn,
        "jsonb_build_object_noargs" => jsonb_build_object_noargs_fn,
        "jsonb_build_array" => jsonb_build_array_fn,
        "jsonb_build_array_noargs" => jsonb_build_array_noargs_fn,
        "json_object" => json_object_fn,
        "json_object_two_arg" => json_object_two_arg_fn,
        "jsonb_object" => jsonb_object_fn,
        "jsonb_object_two_arg" => jsonb_object_two_arg_fn,
        "row_to_json" => row_to_json_fn,
        "row_to_json_pretty" => row_to_json_pretty_fn,
        "array_to_json" => array_to_json_fn,
        "array_to_json_pretty" => array_to_json_pretty_fn,
        "json_strip_nulls" => json_strip_nulls_fn,
        "jsonb_strip_nulls" => jsonb_strip_nulls_fn,
        "jsonb_set" => jsonb_set_fn,
        "jsonb_set_lax" => jsonb_set_lax_fn,
        "jsonb_insert" => jsonb_insert_fn,
        "jsonb_pretty" => jsonb_pretty_fn,
        "json_typeof" => json_typeof_fn,
        "jsonb_typeof" => jsonb_typeof_fn,
        "json_array_length" => json_array_length_fn,
        "jsonb_array_length" => jsonb_array_length_fn,
        "jsonb_bool" => jsonb_bool_fn,
        "jsonb_int2" => jsonb_int2_fn,
        "jsonb_int4" => jsonb_int4_fn,
        "jsonb_int8" => jsonb_int8_fn,
        "jsonb_float4" => jsonb_float4_fn,
        "jsonb_float8" => jsonb_float8_fn,
        "jsonb_numeric" => jsonb_numeric_fn,
        _ => return None,
    };
    Some(FuncImpl::Scalar(f))
}

/// 0A000 for a JsonBuild-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-35", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------------------------

/// Category of a scalar type for JSON conversion (PG `json_categorize_type`, domains looked through).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cat {
    Bool,
    Numeric,
    Date,
    Timestamp,
    TimestampTz,
    Other,
}

fn categorize(env: &dyn TypeEnv, ty: TypeId) -> Cat {
    match registry::base_type(env, ty.oid) {
        oids::BOOL => Cat::Bool,
        oids::INT2 | oids::INT4 | oids::INT8 | oids::FLOAT4 | oids::FLOAT8 | oids::NUMERIC => Cat::Numeric,
        oids::DATE => Cat::Date,
        oids::TIMESTAMP => Cat::Timestamp,
        oids::TIMESTAMPTZ => Cat::TimestampTz,
        _ => Cat::Other,
    }
}

/// Type used for a field whose declared type is unknown (anonymous `ROW(...)` values), derived
/// from the datum variant.
fn variant_type(d: &Datum) -> TypeId {
    match d {
        // Keep plain TEXT here even for aclitem-shaped strings, unlike `record::natural_type`.
        Datum::Text(_) => TypeId::TEXT,
        other => crate::record::natural_type(other).unwrap_or(TypeId::UNKNOWN),
    }
}

pub(super) fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal("function called with too few arguments"))
}

pub(super) fn jsonb_arg(d: &Datum) -> Result<&Jsonb> {
    d.as_jsonb().ok_or_else(|| type_mismatch("jsonb", d))
}

pub(super) fn array_arg(d: &Datum) -> Result<&Array> {
    d.as_array().ok_or_else(|| type_mismatch("array", d))
}

pub(super) fn text_of(d: &Datum) -> Result<&str> {
    d.as_str().ok_or_else(|| type_mismatch("text", d))
}

pub(super) fn bool_of(d: &Datum) -> Result<bool> {
    d.as_bool().ok_or_else(|| type_mismatch("bool", d))
}

/// A text[] element: NULL → None, text → Some.
pub(super) fn text_item(d: &Datum) -> Result<Option<&str>> {
    match d {
        Datum::Null => Ok(None),
        other => other.as_str().map(Some).ok_or_else(|| type_mismatch("text", other)),
    }
}

pub(super) fn wrong_subscripts() -> PgError {
    PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "wrong number of array subscripts")
}

pub(super) fn null_key_error() -> PgError {
    PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "null value not allowed for object key")
}

fn output_text(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<String> {
    tio::output(&ctx.io_ctx(), ty, d)
}

fn dim_len(a: &Array, dim: usize) -> Result<usize> {
    a.dims
        .get(dim)
        .map(|d| d.0.max(0) as usize)
        .ok_or_else(|| PgError::internal("array dimension out of range"))
}

fn next_item<'a>(a: &'a Array, idx: &mut usize) -> Result<&'a Datum> {
    let d = a.items.get(*idx).ok_or_else(|| PgError::internal("array item count mismatch"))?;
    *idx += 1;
    Ok(d)
}

/// JSON number grammar (PG `IsValidJsonNumber`): decides whether a numeric text is emitted raw.
pub(crate) fn is_valid_json_number(s: &str) -> bool {
    let b = s.as_bytes();
    let len = b.len();
    let mut i = 0usize;
    if i < len && b[i] == b'-' {
        i += 1;
    }
    if i >= len {
        return false;
    }
    if b[i] == b'0' {
        i += 1;
    } else if b[i].is_ascii_digit() {
        while i < len && b[i].is_ascii_digit() {
            i += 1;
        }
    } else {
        return false;
    }
    if i < len && b[i] == b'.' {
        i += 1;
        let start = i;
        while i < len && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    if i < len && (b[i] == b'e' || b[i] == b'E') {
        i += 1;
        if i < len && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let start = i;
        while i < len && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == len
}

// ---------------------------------------------------------------------------------------------
// Datetime encoding (PG JsonEncodeDateTime, USE_XSD_DATES)
// ---------------------------------------------------------------------------------------------

/// Appends `YYYY-MM-DD` (display year) and returns true when the date is BC.
pub(crate) fn push_date(out: &mut String, year: i32, mon: i32, mday: i32) -> bool {
    let (disp, bc) = if year > 0 { (year, false) } else { (1 - year, true) };
    out.push_str(&format!("{:04}-{:02}-{:02}", disp, mon, mday));
    bc
}

/// XSD zone suffix `+HH:MM` (`:SS` only when seconds are nonzero); `west` is seconds WEST of UTC.
pub(crate) fn push_xsd_zone(out: &mut String, west: i32) {
    let east = west.wrapping_neg();
    out.push(if east >= 0 { '+' } else { '-' });
    let a = east.unsigned_abs();
    let (hour, min, sec) = (a / 3600, (a % 3600) / 60, a % 60);
    out.push_str(&format!("{:02}:{:02}", hour, min));
    if sec != 0 {
        out.push_str(&format!(":{:02}", sec));
    }
}

pub(crate) fn xsd_tm(tm: &Tm, tz_west: Option<i32>) -> String {
    let mut s = String::with_capacity(32);
    let bc = push_date(&mut s, tm.year, tm.mon, tm.mday);
    s.push('T');
    s.push_str(&format!("{:02}:{:02}:{:02}", tm.hour, tm.min, tm.sec));
    if tm.fsec != 0 {
        let frac = format!("{:06}", tm.fsec);
        s.push('.');
        s.push_str(frac.trim_end_matches('0'));
    }
    if let Some(west) = tz_west {
        push_xsd_zone(&mut s, west);
    }
    if bc {
        s.push_str(" BC");
    }
    s
}

/// Unquoted XSD text of a date / timestamp / timestamptz datum ("infinity" for the infinities).
fn xsd_datetime(d: &Datum, ctx: &FuncCtx) -> Result<String> {
    match d {
        Datum::Date(v) => {
            if *v == DATE_INFINITY {
                return Ok("infinity".to_string());
            }
            if *v == DATE_NEG_INFINITY {
                return Ok("-infinity".to_string());
            }
            let jd = (*v)
                .checked_add(POSTGRES_EPOCH_JDATE)
                .ok_or_else(|| PgError::new(SqlState::DATETIME_VALUE_OUT_OF_RANGE, "date out of range"))?;
            let (y, m, dd) = j2date(jd);
            let mut s = String::with_capacity(16);
            let bc = push_date(&mut s, y, m, dd);
            if bc {
                s.push_str(" BC");
            }
            Ok(s)
        }
        Datum::Timestamp(t) => {
            if *t == TIMESTAMP_INFINITY {
                return Ok("infinity".to_string());
            }
            if *t == TIMESTAMP_NEG_INFINITY {
                return Ok("-infinity".to_string());
            }
            let tm = timestamp2tm(*t, None)?;
            Ok(xsd_tm(&tm, None))
        }
        Datum::TimestampTz(t) => {
            if *t == TIMESTAMP_INFINITY {
                return Ok("infinity".to_string());
            }
            if *t == TIMESTAMP_NEG_INFINITY {
                return Ok("-infinity".to_string());
            }
            let east = offset_at_utc(&ctx.io.time_zone, *t)?;
            let west = east.wrapping_neg();
            let tm = timestamp2tm(*t, Some(west))?;
            Ok(xsd_tm(&tm, Some(west)))
        }
        other => Err(type_mismatch("date/time", other)),
    }
}

// ---------------------------------------------------------------------------------------------
// json text output (PG datum_to_json_internal, compact unless `pretty`)
// ---------------------------------------------------------------------------------------------

/// Members of a record value as (field name, field type, value); dropped attributes are skipped.
fn record_members<'d>(ctx: &FuncCtx, ty: TypeId, vals: &'d crate::datum::Record) -> Result<Vec<(String, TypeId, &'d Datum)>> {
    // A domain over a composite type has the fields of that type.
    let own = registry::base_type(ctx.env, crate::record_version::own_type(ty.oid, vals));
    let fields = if own == oids::RECORD { None } else { ctx.env.composite_fields(own) };
    if vals.stamp().is_none() {
        if let Some(named) = ctx.env.record_shapes().named_fields(ty).filter(|named| named.len() == vals.len()) {
            return Ok(named.into_iter().zip(vals).map(|((name, ty), v)| (name, ty, v)).collect());
        }
        if let Some(shape) = ctx.env.record_shapes().field_types(ty).filter(|shape| shape.len() == vals.len()) {
            let fields = shape.iter().zip(vals).enumerate();
            return Ok(fields.map(|(i, (ty, v))| (format!("f{}", i + 1), *ty, v)).collect());
        }
    }
    match fields {
        Some(_) => {
            let attributes = crate::record_version::attributes(ctx.env, own, vals)?;
            Ok(attributes.into_iter().map(|(f, v)| (f.name, f.type_id, v)).collect())
        }
        None => Ok(vals
            .iter()
            .enumerate()
            .map(|(i, v)| (format!("f{}", i + 1), variant_type(v), v))
            .collect()),
    }
}

pub(super) fn write_json(out: &mut String, d: &Datum, ty: TypeId, ctx: &FuncCtx, pretty: bool) -> Result<()> {
    match d {
        Datum::Null => out.push_str("null"),
        Datum::Json(s) => out.push_str(s),
        Datum::Jsonb(j) => out.push_str(&jio::format_jsonb(j)?),
        Datum::Array(a) => write_array(out, a, ty, ctx, pretty)?,
        Datum::Record(vals) => {
            let vals = &*crate::record_version::readable(ctx.env, ctx.io.composite_mismatch, ty.oid, vals)?;
            let members = record_members(ctx, ty, vals)?;
            write_composite(out, &members, ctx, pretty)?;
        }
        _ => write_scalar_json(out, d, ty, ctx)?,
    }
    Ok(())
}

fn write_scalar_json(out: &mut String, d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<()> {
    match categorize(ctx.env, ty) {
        Cat::Bool => {
            out.push_str(if bool_of(d)? { "true" } else { "false" });
        }
        Cat::Numeric => {
            let t = output_text(d, ty, ctx)?;
            if is_valid_json_number(&t) {
                out.push_str(&t);
            } else {
                out.push_str(&parse::escape_json(&t));
            }
        }
        Cat::Date | Cat::Timestamp | Cat::TimestampTz => {
            out.push_str(&parse::escape_json(&xsd_datetime(d, ctx)?));
        }
        Cat::Other => {
            out.push_str(&parse::escape_json(&output_text(d, ty, ctx)?));
        }
    }
    Ok(())
}

fn write_composite(
    out: &mut String,
    members: &[(String, TypeId, &Datum)],
    ctx: &FuncCtx,
    pretty: bool,
) -> Result<()> {
    let sep = if pretty { ",\n " } else { "," };
    out.push('{');
    for (i, (name, ty, v)) in members.iter().enumerate() {
        if i > 0 {
            out.push_str(sep);
        }
        out.push_str(&parse::escape_json(name));
        out.push(':');
        write_json(out, v, *ty, ctx, false)?;
    }
    out.push('}');
    Ok(())
}

fn write_array(out: &mut String, a: &Array, ty: TypeId, ctx: &FuncCtx, pretty: bool) -> Result<()> {
    if a.items.is_empty() {
        out.push_str("[]");
        return Ok(());
    }
    let mut idx = 0usize;
    write_dim(out, a, array_elem(a, ty), 0, &mut idx, ctx, pretty)
}

/// The element type of array `a` of type `ty`. An array of anonymous records carries the shape of
/// its elements in its typmod.
fn array_elem(a: &Array, ty: TypeId) -> TypeId {
    if ty.oid == oids::RECORD_ARRAY { TypeId::new(oids::RECORD, ty.typmod) } else { TypeId::of(a.elem) }
}

/// PG `array_dim_to_json`: nested brackets per dimension; line feeds only between outer elements.
fn write_dim(out: &mut String, a: &Array, elem: TypeId, dim: usize, idx: &mut usize, ctx: &FuncCtx, pretty: bool) -> Result<()> {
    let n = dim_len(a, dim)?;
    let sep = if pretty { ",\n " } else { "," };
    out.push('[');
    for i in 0..n {
        if i > 0 {
            out.push_str(sep);
        }
        if dim + 1 == a.dims.len() {
            let d = next_item(a, idx)?;
            write_json(out, d, elem, ctx, false)?;
        } else {
            write_dim(out, a, elem, dim + 1, idx, ctx, false)?;
        }
    }
    out.push(']');
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// jsonb value conversion (PG datum_to_jsonb_internal)
// ---------------------------------------------------------------------------------------------

pub(super) fn to_jsonb_value(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<Jsonb> {
    Ok(match d {
        Datum::Null => Jsonb::Null,
        Datum::Json(s) => parse::parse_jsonb_in(ctx.env.database_text().encoding, ctx.io.max_stack_depth_kb, s)?,
        Datum::Jsonb(j) => j.clone(),
        Datum::Array(a) => array_to_jsonb(a, ty, ctx)?,
        Datum::Record(vals) => {
            let vals = &*crate::record_version::readable(ctx.env, ctx.io.composite_mismatch, ty.oid, vals)?;
            let members = record_members(ctx, ty, vals)?;
            let mut pairs = Vec::with_capacity(members.len());
            for (name, t, v) in members {
                pairs.push((name, to_jsonb_value(v, t, ctx)?));
            }
            Jsonb::object_from_pairs_in(ctx.env.database_text().encoding, pairs)
        }
        _ => scalar_to_jsonb(d, ty, ctx)?,
    })
}

fn scalar_to_jsonb(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<Jsonb> {
    match categorize(ctx.env, ty) {
        Cat::Bool => Ok(Jsonb::Bool(bool_of(d)?)),
        Cat::Numeric => numeric_to_jsonb(d, ty, ctx),
        Cat::Date | Cat::Timestamp | Cat::TimestampTz => Ok(Jsonb::String(xsd_datetime(d, ctx)?)),
        Cat::Other => Ok(Jsonb::String(output_text(d, ty, ctx)?)),
    }
}

fn numeric_to_jsonb(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<Jsonb> {
    match d {
        Datum::Numeric(n) => {
            if n.is_finite() {
                Ok(Jsonb::Number(n.clone()))
            } else {
                Ok(Jsonb::String(format_numeric(n)?))
            }
        }
        Datum::Int2(v) => Ok(Jsonb::Number(Numeric::from_i64(i64::from(*v)))),
        Datum::Int4(v) => Ok(Jsonb::Number(Numeric::from_i64(i64::from(*v)))),
        Datum::Int8(v) => Ok(Jsonb::Number(Numeric::from_i64(*v))),
        Datum::Float4(_) | Datum::Float8(_) => {
            let t = output_text(d, ty, ctx)?;
            if is_valid_json_number(&t) {
                Ok(Jsonb::Number(parse_numeric(&t)?))
            } else {
                Ok(Jsonb::String(t))
            }
        }
        other => Err(type_mismatch("numeric", other)),
    }
}

fn array_to_jsonb(a: &Array, ty: TypeId, ctx: &FuncCtx) -> Result<Jsonb> {
    if a.items.is_empty() {
        return Ok(Jsonb::Array(Vec::new()));
    }
    let mut idx = 0usize;
    jsonb_dim(a, array_elem(a, ty), 0, &mut idx, ctx)
}

fn jsonb_dim(a: &Array, elem: TypeId, dim: usize, idx: &mut usize, ctx: &FuncCtx) -> Result<Jsonb> {
    let n = dim_len(a, dim)?;
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        if dim + 1 == a.dims.len() {
            let d = next_item(a, idx)?;
            out.push(to_jsonb_value(d, elem, ctx)?);
        } else {
            out.push(jsonb_dim(a, elem, dim + 1, idx, ctx)?);
        }
    }
    Ok(Jsonb::Array(out))
}

/// PG `json_categorize_type` for a key: an array, a composite (or record), json/jsonb, or a user-defined
/// type with a cast to json (JSONTYPE_CAST) cannot be a key. Domains are looked through.
fn is_non_scalar_key_type(env: &dyn TypeEnv, ty: TypeId) -> bool {
    let base = registry::base_type(env, ty.oid);
    if matches!(base, oids::JSON | oids::JSONB | oids::RECORD) {
        return true;
    }
    if registry::is_array_type(env, base) || env.type_info(base).is_some_and(|t| t.is_composite()) {
        return true;
    }
    base >= pgarbor_common::ids::FIRST_NORMAL_OID
        && env.user_cast(base, oids::JSON).is_some_and(|c| c.method == crate::catalog_data::CastMethod::Function)
}

/// Object key text (PG key handling: scalars only; booleans and datetimes as plain text).
pub(super) fn key_text(d: &Datum, ty: TypeId, ctx: &FuncCtx) -> Result<String> {
    if !matches!(d, Datum::Null) && is_non_scalar_key_type(ctx.env, ty) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "key value must be scalar, not array, composite, or json",
        ));
    }
    match d {
        Datum::Json(_) | Datum::Jsonb(_) | Datum::Array(_) | Datum::Record(_) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "key value must be scalar, not array, composite, or json",
        )),
        _ => match categorize(ctx.env, ty) {
            Cat::Bool => Ok(if bool_of(d)? { "true".to_string() } else { "false".to_string() }),
            Cat::Date | Cat::Timestamp | Cat::TimestampTz => xsd_datetime(d, ctx),
            _ => output_text(d, ty, ctx),
        },
    }
}

pub(super) fn check_even(n: usize, func: &str) -> Result<()> {
    if !n.is_multiple_of(2) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "argument list must have even number of elements")
            .with_hint(format!("The arguments of {func} must consist of alternating keys and values.")));
    }
    Ok(())
}

#[path = "build_construct.rs"]
mod build_construct;
pub use self::build_construct::sql_json_constructor;
use self::build_construct::{
    array_to_json_fn, array_to_json_pretty_fn, json_build_array_fn, json_build_array_noargs_fn,
    json_build_object_fn, json_build_object_noargs_fn, json_object_fn, json_object_two_arg_fn,
    jsonb_build_array_fn, jsonb_build_array_noargs_fn, jsonb_build_object_fn,
    jsonb_build_object_noargs_fn, jsonb_object_fn, jsonb_object_two_arg_fn, row_to_json_fn,
    row_to_json_pretty_fn, to_json_fn, to_jsonb_fn,
};

#[path = "build_mutate.rs"]
mod build_mutate;
pub use self::build_mutate::jsonb_set_element;
use self::build_mutate::{
    json_array_length_fn, json_strip_nulls_fn, json_typeof_fn, jsonb_array_length_fn,
    jsonb_bool_fn, jsonb_float4_fn, jsonb_float8_fn, jsonb_insert_fn, jsonb_int2_fn,
    jsonb_int4_fn, jsonb_int8_fn, jsonb_numeric_fn, jsonb_pretty_fn, jsonb_set_fn,
    jsonb_set_lax_fn, jsonb_strip_nulls_fn, jsonb_typeof_fn,
};

#[cfg(test)]
#[path = "build_tests.rs"]
mod tests;
