//! JSON object/array constructors (split from `json/build.rs`).
use super::parse;
use super::Jsonb;
use super::{
    arg, array_arg, bool_of, check_even, datum_to_json_text, datum_to_jsonb, key_text,
    null_key_error, text_item, to_jsonb_value, write_json, wrong_subscripts,
};
use crate::array::Array;
use crate::context::FuncCtx;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};

// ---------------------------------------------------------------------------------------------
// to_json / to_jsonb / row_to_json / array_to_json
// ---------------------------------------------------------------------------------------------

pub(super) fn to_json_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Json(datum_to_json_text(arg(args, 0)?, ctx.arg_type(0), ctx)?))
}

pub(super) fn to_jsonb_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Jsonb(datum_to_jsonb(arg(args, 0)?, ctx.arg_type(0), ctx)?))
}

pub(super) fn row_to_json_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let mut out = String::new();
    write_json(&mut out, arg(args, 0)?, ctx.arg_type(0), ctx, false)?;
    Ok(Datum::Json(out))
}

pub(super) fn row_to_json_pretty_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let pretty = bool_of(arg(args, 1)?)?;
    let mut out = String::new();
    write_json(&mut out, arg(args, 0)?, ctx.arg_type(0), ctx, pretty)?;
    Ok(Datum::Json(out))
}

pub(super) fn array_to_json_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let mut out = String::new();
    write_json(&mut out, arg(args, 0)?, ctx.arg_type(0), ctx, false)?;
    Ok(Datum::Json(out))
}

pub(super) fn array_to_json_pretty_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let pretty = bool_of(arg(args, 1)?)?;
    let mut out = String::new();
    write_json(&mut out, arg(args, 0)?, ctx.arg_type(0), ctx, pretty)?;
    Ok(Datum::Json(out))
}

// ---------------------------------------------------------------------------------------------
// SQL/JSON constructors (JSON_OBJECT, JSON_ARRAY)
// ---------------------------------------------------------------------------------------------

/// Options for [`sql_json_constructor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JsonCtorOptions {
    pub object: bool,
    pub absent: bool,
    pub unique: bool,
    pub jsonb: bool,
}

/// `JSON_OBJECT(k : v, ..)` (`object`, `args` alternate keys and values) or `JSON_ARRAY(v, ..)`.
/// `absent` drops NULL values; `unique` rejects duplicate keys, including those of dropped values.
pub fn sql_json_constructor(
    args: &[Datum],
    ctx: &FuncCtx,
    opts: JsonCtorOptions,
) -> Result<Datum> {
    let JsonCtorOptions { object, absent, unique, jsonb } = opts;
    let mut kept = Vec::with_capacity(args.len());
    let mut types = Vec::with_capacity(args.len());
    if object {
        let mut seen = std::collections::HashSet::new();
        for (p, kv) in args.chunks_exact(2).enumerate() {
            let [k, v] = kv else { continue };
            // `json_build_object_worker` drops an absent value before it looks at the key, unless keys
            // must be unique; the jsonb builder checks the key first.
            if absent && !unique && !jsonb && v.is_null() {
                continue;
            }
            if k.is_null() {
                return Err(if jsonb {
                    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("argument {}: key must not be null", 2 * p + 1))
                } else {
                    null_key_error()
                });
            }
            if unique {
                let key = key_text(k, ctx.arg_type(2 * p), ctx)?;
                if !seen.insert(key.clone()) {
                    // The jsonb builder does not name the key.
                    let message = match jsonb {
                        true => "duplicate JSON object key value".to_string(),
                        false => format!("duplicate JSON object key value: {}", parse::escape_json(&key)),
                    };
                    return Err(PgError::new(SqlState(*b"22030"), message));
                }
            }
            if !(absent && v.is_null()) {
                kept.extend([k.clone(), v.clone()]);
                types.extend([ctx.arg_type(2 * p), ctx.arg_type(2 * p + 1)]);
            }
        }
    } else {
        for (i, v) in args.iter().enumerate() {
            if !(absent && v.is_null()) {
                kept.push(v.clone());
                types.push(ctx.arg_type(i));
            }
        }
    }
    let inner = ctx.with_types(&types, ctx.result_type);
    match (object, jsonb) {
        (true, false) => json_build_object_fn(&kept, &inner),
        (true, true) => jsonb_build_object_fn(&kept, &inner),
        (false, false) => json_build_array_fn(&kept, &inner),
        (false, true) => jsonb_build_array_fn(&kept, &inner),
    }
}

// ---------------------------------------------------------------------------------------------
// json_build_* / jsonb_build_*
// ---------------------------------------------------------------------------------------------

pub(super) fn json_build_object_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_even(args.len(), "json_build_object()")?;
    let mut out = String::from("{");
    for (p, kv) in args.chunks(2).enumerate() {
        if p > 0 {
            out.push_str(", ");
        }
        if let [k, v] = kv {
            if k.is_null() {
                return Err(null_key_error());
            }
            let ktext = key_text(k, ctx.arg_type(2 * p), ctx)?;
            out.push_str(&parse::escape_json(&ktext));
            out.push_str(" : ");
            write_json(&mut out, v, ctx.arg_type(2 * p + 1), ctx, false)?;
        }
    }
    out.push('}');
    Ok(Datum::Json(out))
}

pub(super) fn json_build_object_noargs_fn(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Json("{}".to_string()))
}

pub(super) fn json_build_array_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let mut out = String::from("[");
    for (i, v) in args.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        write_json(&mut out, v, ctx.arg_type(i), ctx, false)?;
    }
    out.push(']');
    Ok(Datum::Json(out))
}

pub(super) fn json_build_array_noargs_fn(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Json("[]".to_string()))
}

pub(super) fn jsonb_build_object_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    check_even(args.len(), "jsonb_build_object()")?;
    let mut pairs = Vec::with_capacity(args.len() / 2);
    for (p, kv) in args.chunks(2).enumerate() {
        if let [k, v] = kv {
            if k.is_null() {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    format!("argument {}: key must not be null", 2 * p + 1),
                ));
            }
            let key = key_text(k, ctx.arg_type(2 * p), ctx)?;
            let val = to_jsonb_value(v, ctx.arg_type(2 * p + 1), ctx)?;
            pairs.push((key, val));
        }
    }
    Ok(Datum::Jsonb(Jsonb::object_from_pairs_in(ctx.env.database_text().encoding, pairs)))
}

pub(super) fn jsonb_build_object_noargs_fn(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Jsonb(Jsonb::Object(Vec::new())))
}

pub(super) fn jsonb_build_array_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let mut items = Vec::with_capacity(args.len());
    for (i, v) in args.iter().enumerate() {
        items.push(to_jsonb_value(v, ctx.arg_type(i), ctx)?);
    }
    Ok(Datum::Jsonb(Jsonb::Array(items)))
}

pub(super) fn jsonb_build_array_noargs_fn(_args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Jsonb(Jsonb::Array(Vec::new())))
}

// ---------------------------------------------------------------------------------------------
// json_object / jsonb_object (text[] forms)
// ---------------------------------------------------------------------------------------------

type KvPairs<'a> = Vec<(Option<&'a str>, Option<&'a str>)>;

/// Key/value pairs of a text[] in the `json_object(text[])` layout: 1-D with an even count, or
/// 2-D with two columns (PG `json_object`).
pub(super) fn kv_pairs(a: &Array) -> Result<KvPairs<'_>> {
    match a.dims.len() {
        0 => return Ok(Vec::new()),
        1 => {
            if a.dims[0].0 % 2 != 0 {
                return Err(PgError::new(
                    SqlState::ARRAY_SUBSCRIPT_ERROR,
                    "array must have even number of elements",
                ));
            }
        }
        2 => {
            if a.dims[1].0 != 2 {
                return Err(PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "array must have two columns"));
            }
        }
        _ => return Err(wrong_subscripts()),
    }
    let mut out = Vec::with_capacity(a.items.len() / 2);
    for pair in a.items.chunks(2) {
        if let [k, v] = pair {
            out.push((text_item(k)?, text_item(v)?));
        }
    }
    Ok(out)
}

pub(super) fn kv_json_text(pairs: &[(Option<&str>, Option<&str>)]) -> Result<String> {
    let mut out = String::from("{");
    for (i, &(k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let key = k.ok_or_else(null_key_error)?;
        out.push_str(&parse::escape_json(key));
        out.push_str(" : ");
        match v {
            Some(s) => out.push_str(&parse::escape_json(s)),
            None => out.push_str("null"),
        }
    }
    out.push('}');
    Ok(out)
}

fn kv_jsonb(encoding: i32, pairs: &[(Option<&str>, Option<&str>)]) -> Result<Jsonb> {
    let mut out = Vec::with_capacity(pairs.len());
    for &(k, v) in pairs {
        let key = k.ok_or_else(null_key_error)?;
        let val = match v {
            Some(s) => Jsonb::String(s.to_string()),
            None => Jsonb::Null,
        };
        out.push((key.to_string(), val));
    }
    Ok(Jsonb::object_from_pairs_in(encoding, out))
}

pub(super) fn json_object_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let pairs = kv_pairs(a)?;
    Ok(Datum::Json(kv_json_text(&pairs)?))
}

pub(super) fn json_object_two_arg_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    match two_arg_pairs(args)? {
        None => Ok(Datum::Json("{}".to_string())),
        Some(pairs) => Ok(Datum::Json(kv_json_text(&pairs)?)),
    }
}

pub(super) fn jsonb_object_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let pairs = kv_pairs(a)?;
    Ok(Datum::Jsonb(kv_jsonb(ctx.env.database_text().encoding, &pairs)?))
}

pub(super) fn jsonb_object_two_arg_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    match two_arg_pairs(args)? {
        None => Ok(Datum::Jsonb(Jsonb::Object(Vec::new()))),
        Some(pairs) => Ok(Datum::Jsonb(kv_jsonb(ctx.env.database_text().encoding, &pairs)?)),
    }
}

/// `(keys text[], values text[])` → pairs; `None` for the zero-dimensional (`{}`) case.
fn two_arg_pairs(args: &[Datum]) -> Result<Option<KvPairs<'_>>> {
    let ka = array_arg(arg(args, 0)?)?;
    let va = array_arg(arg(args, 1)?)?;
    let nk = ka.dims.len();
    let nv = va.dims.len();
    if nk > 1 || nk != nv {
        return Err(wrong_subscripts());
    }
    if nk == 0 {
        return Ok(None);
    }
    if ka.items.len() != va.items.len() {
        return Err(PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "mismatched array dimensions"));
    }
    let mut pairs = Vec::with_capacity(ka.items.len());
    for (k, v) in ka.items.iter().zip(va.items.iter()) {
        pairs.push((text_item(k)?, text_item(v)?));
    }
    Ok(Some(pairs))
}
