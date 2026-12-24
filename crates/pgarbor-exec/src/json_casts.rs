//! User casts to `json` for the JSON builders (PG `json_categorize_type`, `JSONTYPE_CAST`).
//!
//! The builders in `pgarbor-types` cannot call user functions, so before one runs, every value
//! whose type has a cast function to `json` (at any depth of arrays and composites) is replaced by
//! the cast's result, which the builders emit as JSON. `to_jsonb` and friends use the cast to
//! `json` too. Arrays and composites never use a cast of their own, and `WITH INOUT` casts are
//! ignored.

use crate::context::ExecContext;
use pgarbor_common::{ids::FIRST_NORMAL_OID, Oid, PgError, Result};
use pgarbor_types::catalog_data::CastMethod;
use pgarbor_types::context::TypeEnv;
use pgarbor_types::array::Array;
use pgarbor_types::datum::{Datum, Record, TypeId};
use pgarbor_types::{cast::CastContext, oids, registry};
use std::borrow::Cow;

/// Which arguments of a builder are values (and not object keys).
#[derive(Clone, Copy)]
pub(crate) enum JsonArgs {
    /// Every argument.
    Values,
    /// Keys and values alternate. A key with a cast is an error the builder reports uncalled.
    Pairs,
}

/// The argument layout of the builtin function or aggregate `name`, if it builds JSON from
/// arbitrary values.
pub(crate) fn builder(name: &str) -> Option<JsonArgs> {
    match name {
        "to_json" | "to_jsonb" | "row_to_json" | "array_to_json" | "json_build_array" | "jsonb_build_array"
        | "json_agg" | "json_agg_strict" | "jsonb_agg" | "jsonb_agg_strict" => Some(JsonArgs::Values),
        "json_build_object" | "jsonb_build_object" => Some(JsonArgs::Pairs),
        name if name.starts_with("json_object_agg") || name.starts_with("jsonb_object_agg") => Some(JsonArgs::Pairs),
        _ => None,
    }
}

/// `args` of types `types` with every cast value replaced.
pub(crate) fn convert_args<'a>(
    cx: &mut ExecContext,
    layout: JsonArgs,
    args: &'a [Datum],
    types: &[TypeId],
) -> Result<Cow<'a, [Datum]>> {
    let mut out = Cow::Borrowed(args);
    for (i, (value, ty)) in args.iter().zip(types).enumerate() {
        if matches!(layout, JsonArgs::Pairs) && i % 2 == 0 {
            continue;
        }
        if let Some(converted) = convert(cx, value, *ty)? {
            out.to_mut()[i] = converted;
        }
    }
    Ok(out)
}

/// The cast function to `json` of the scalar type `base`.
fn json_cast(env: &dyn TypeEnv, base: Oid) -> Option<Oid> {
    if base < FIRST_NORMAL_OID {
        return None;
    }
    env.user_cast(base, oids::JSON).filter(|c| c.method == CastMethod::Function).map(|c| c.func)
}

/// `value` of type `ty` with every cast value in it replaced, or `None` when nothing is.
fn convert(cx: &mut ExecContext, value: &Datum, ty: TypeId) -> Result<Option<Datum>> {
    match value {
        Datum::Null | Datum::Json(_) | Datum::Jsonb(_) => Ok(None),
        Datum::Array(array) => {
            // The element type of an array of anonymous records has its shape in the typmod.
            let elem = match ty.oid {
                oids::RECORD_ARRAY => TypeId::new(oids::RECORD, ty.typmod),
                _ => TypeId::of(array.elem),
            };
            // A builtin scalar element cannot have a cast.
            let base = registry::base_type(&cx.se.env, elem.oid);
            if base < FIRST_NORMAL_OID && base != oids::RECORD && !registry::is_array_type(&cx.se.env, base) {
                return Ok(None);
            }
            let types = std::iter::repeat(elem);
            Ok(convert_all(cx, &array.items, types)?.map(|items| {
                Datum::array(Array { elem: array.elem, dims: array.dims.clone(), items })
            }))
        }
        Datum::Record(values) => {
            let own = TypeId::new(pgarbor_types::record_version::own_type(ty.oid, values), ty.typmod);
            let types = field_types(&cx.se.env, if own.oid == ty.oid { ty } else { own }, values.len());
            let stamp = values.stamp();
            Ok(convert_all(cx, values, types.into_iter())?.map(|fields| Datum::Record(Record::with_stamp(fields, stamp))))
        }
        _ => {
            let base = registry::base_type(&cx.se.env, ty.oid);
            let Some(func) = json_cast(&cx.se.env, base) else { return Ok(None) };
            let json = crate::eval_cast::cast_value(cx, value.clone(), TypeId::of(base), TypeId::JSON, CastContext::Explicit)?;
            if json.is_null() {
                return Err(PgError::internal(format!("function {func} returned NULL")));
            }
            Ok(Some(json))
        }
    }
}

fn convert_all(
    cx: &mut ExecContext,
    values: &[Datum],
    types: impl Iterator<Item = TypeId>,
) -> Result<Option<Vec<Datum>>> {
    let mut out: Option<Vec<Datum>> = None;
    for (i, (value, ty)) in values.iter().zip(types).enumerate() {
        if let Some(converted) = convert(cx, value, ty)? {
            out.get_or_insert_with(|| values.to_vec())[i] = converted;
        }
    }
    Ok(out)
}

/// The type of every field of a record value of type `ty`; a dropped attribute reads as `unknown`.
fn field_types(env: &dyn TypeEnv, ty: TypeId, len: usize) -> Vec<TypeId> {
    if let Some(named) = env.record_shapes().named_fields(ty).filter(|named| named.len() == len) {
        return named.into_iter().map(|(_, ty)| ty).collect();
    }
    if let Some(shape) = env.record_shapes().field_types(ty).filter(|shape| shape.len() == len) {
        return shape.to_vec();
    }
    let fields = if ty.oid == oids::RECORD { None } else { env.composite_fields(registry::base_type(env, ty.oid)) };
    match fields {
        Some(fields) => fields.iter().map(|f| if f.dropped { TypeId::UNKNOWN } else { f.type_id }).collect(),
        None => vec![TypeId::UNKNOWN; len],
    }
}
