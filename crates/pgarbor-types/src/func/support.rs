//! Internal support functions that PostgreSQL also lets a query call by name: type input, output and
//! typmod routines, and the transition and final functions of the integer aggregates.

use super::{FuncImpl, ScalarFn};
use crate::array::Array;
use crate::catalog_data::{BuiltinProc, TYPES};
use crate::context::FuncCtx;
use crate::datum::{Datum, TypeId};
use crate::numeric::{Numeric, arith};
use crate::{agg, io, oids, typmod};
use pgarbor_common::{Oid, PgError, Result, SqlState};

pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    by_name(proc.prosrc)
        .or_else(|| agg::stats::support_lookup(proc.prosrc))
        .or_else(|| type_io(proc))
        .map(FuncImpl::Scalar)
}

/// `btvarstrequalimage(opcintype oid)`: whether the call's collation is deterministic, so equal
/// strings are equal bytes and the btree opclass may use deduplication. A call with no collation
/// (`'100'::oid` has none) is refused, as PG's `check_collation_set` refuses it.
fn btvarstrequalimage(_args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    if ctx.collation == 0 || ctx.collation == oids::INDETERMINATE_COLLATION {
        return Err(crate::text::collate::indeterminate("comparison"));
    }
    let deterministic = match ctx.env.open_collation(ctx.collation)? {
        Some(collation) => collation.deterministic,
        None => true,
    };
    Ok(Datum::Bool(deterministic))
}

/// `gin_compare_jsonb(text, text)`: `bttextcmp` under the C collation, the order of jsonb keys in a GIN index.
fn gin_compare_jsonb(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (Some(Datum::Text(a)), Some(Datum::Text(b))) = (args.first(), args.get(1)) else {
        return Err(PgError::internal("gin_compare_jsonb expected two text arguments"));
    };
    Ok(Datum::Int4(crate::text::funcs::str_cmp(a.as_bytes(), b.as_bytes())))
}

/// `gin_cmp_tslexeme(text, text)`: PG `tsCompareString` without the prefix rule. The empty string
/// sorts first, then the bytes of the common length, then the shorter string.
fn gin_cmp_tslexeme(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let (Some(Datum::Text(a)), Some(Datum::Text(b))) = (args.first(), args.get(1)) else {
        return Err(PgError::internal("gin_cmp_tslexeme expected two text arguments"));
    };
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let cmp = match (a.is_empty(), b.is_empty()) {
        (true, _) => {
            if b.is_empty() {
                0
            } else {
                -1
            }
        }
        (false, true) => 1,
        (false, false) => match crate::compare::pg_memcmp(a, b) {
            0 if a.len() != b.len() => {
                if a.len() < b.len() {
                    -1
                } else {
                    1
                }
            }
            other => other,
        },
    };
    Ok(Datum::Int4(cmp))
}

/// `gist_translate_cmptype_common(int4)`: the GiST strategy number of a compare type (PG `cmptype.h`
/// numbering); 0 (InvalidStrategy) for a compare type with no GiST strategy.
fn gist_translate_cmptype_common(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let Some(Datum::Int4(cmptype)) = args.first() else {
        return Err(PgError::internal("gist_translate_cmptype_common expected an int4 argument"));
    };
    let strategy: i16 = match cmptype {
        1 => 20,
        2 => 21,
        3 => 18,
        4 => 23,
        5 => 22,
        7 => 3,
        8 => 8,
        _ => 0,
    };
    Ok(Datum::Int2(strategy))
}

fn by_name(prosrc: &str) -> Option<ScalarFn> {
    Some(match prosrc {
        "btvarstrequalimage" => btvarstrequalimage,
        "gin_compare_jsonb" => gin_compare_jsonb,
        "gin_cmp_tslexeme" => gin_cmp_tslexeme,
        "gist_translate_cmptype_common" => gist_translate_cmptype_common,
        "int2_avg_accum" | "int4_avg_accum" => |a, _| avg_accum(a, 1),
        "int2_avg_accum_inv" | "int4_avg_accum_inv" => |a, _| avg_accum(a, -1),
        "int4_avg_combine" => avg_combine,
        "int8_avg" => int_avg,
        "int2int4_sum" => int_sum,
        "int2_sum" | "int4_sum" => bigint_sum,
        "int8_sum" => numeric_sum,
        "int4_avg_combine" => |_, _| Err(PgError::internal("aggregate function called in non-aggregate context")),
        // The `xml`/`text` casts called by name.
        "texttoxml" => |a, c| cast_to(a, c, oids::XML),
        "xmltotext" => |a, c| cast_to(a, c, oids::TEXT),
        "btequalimage" => |_, _| Ok(Datum::Bool(true)),
        "any_value_transfn" => |a, _| Ok(a[0].clone()),
        "anyelement_out" => |_, _| no_display("anyelement"),
        "anynonarray_out" => |_, _| no_display("anynonarray"),
        "anyelement_in" => |_, _| no_value("anyelement"),
        "anynonarray_in" => |_, _| no_value("anynonarray"),
        "anyarray_in" => |_, _| no_value("anyarray"),
        "anyenum_in" => |_, _| no_value("anyenum"),
        "any_in" => |_, _| no_value("any"),
        "trigger_in" => |_, _| no_value("trigger"),
        "event_trigger_in" => |_, _| no_value("event_trigger"),
        "language_handler_in" => |_, _| no_value("language_handler"),
        "fdw_handler_in" => |_, _| no_value("fdw_handler"),
        "index_am_handler_in" => |_, _| no_value("index_am_handler"),
        "tsm_handler_in" => |_, _| no_value("tsm_handler"),
        "shell_in" => |_, _| no_value("a shell type"),
        "varchartypmodin" => |a, c| typmod_input(a, c, oids::VARCHAR),
        "bpchartypmodin" => |a, c| typmod_input(a, c, oids::BPCHAR),
        "bittypmodin" => |a, c| typmod_input(a, c, oids::BIT),
        "varbittypmodin" => |a, c| typmod_input(a, c, oids::VARBIT),
        "numerictypmodin" => |a, c| typmod_input(a, c, oids::NUMERIC),
        "timetypmodin" => |a, c| typmod_input(a, c, oids::TIME),
        "timetztypmodin" => |a, c| typmod_input(a, c, oids::TIMETZ),
        "timestamptypmodin" => |a, c| typmod_input(a, c, oids::TIMESTAMP),
        "timestamptztypmodin" => |a, c| typmod_input(a, c, oids::TIMESTAMPTZ),
        "intervaltypmodin" => |a, c| typmod_input(a, c, oids::INTERVAL),
        "varchartypmodout" => |a, _| typmod_output(a, oids::VARCHAR),
        "bpchartypmodout" => |a, _| typmod_output(a, oids::BPCHAR),
        "bittypmodout" => |a, _| typmod_output(a, oids::BIT),
        "varbittypmodout" => |a, _| typmod_output(a, oids::VARBIT),
        "numerictypmodout" => |a, _| typmod_output(a, oids::NUMERIC),
        "timetypmodout" => |a, _| typmod_output(a, oids::TIME),
        "timetztypmodout" => |a, _| typmod_output(a, oids::TIMETZ),
        "timestamptypmodout" => |a, _| typmod_output(a, oids::TIMESTAMP),
        "timestamptztypmodout" => |a, _| typmod_output(a, oids::TIMESTAMPTZ),
        "intervaltypmodout" => |a, _| typmod_output(a, oids::INTERVAL),
        _ => return None,
    })
}

fn no_value(what: &str) -> Result<Datum> {
    let of = if what == "a shell type" { what.to_string() } else { format!("type {what}") };
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot accept a value of {of}")))
}

fn no_display(what: &str) -> Result<Datum> {
    Err(PgError::new(SqlState::FEATURE_NOT_SUPPORTED, format!("cannot display a value of type {what}")))
}

fn cast_to(args: &[Datum], ctx: &FuncCtx, target: Oid) -> Result<Datum> {
    let Some(text) = args[0].as_str() else {
        return Ok(match &args[0] {
            Datum::Null => Datum::Null,
            other => other.clone(),
        });
    };
    io::input(&ctx.io_ctx(), TypeId::of(target), text)
}

fn numeric_sum(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let state = match &args[0] {
        Datum::Null => None,
        Datum::Numeric(v) => Some(v.clone()),
        _ => return Err(PgError::internal("sum state is not a numeric")),
    };
    let value = match &args[1] {
        Datum::Null => None,
        Datum::Int8(v) => Some(Numeric::from_i64(*v)),
        _ => return Err(PgError::internal("sum input is not a bigint")),
    };
    let total = match (state, value) {
        (Some(s), Some(v)) => Some(arith::add(&s, &v)?),
        (s, v) => s.or(v),
    };
    Ok(total.map_or(Datum::Null, Datum::Numeric))
}

/// The type whose `typinput` or `typoutput` routine `proc` is.
fn type_io(proc: &BuiltinProc) -> Option<ScalarFn> {
    let first = *proc.arg_types.first()?;
    if proc.ret == oids::CSTRING && proc.nargs == 1 && TYPES.iter().any(|t| t.output == proc.prosrc) {
        let output: ScalarFn = type_output;
        return Some(output);
    }
    // A pseudo-type has no values to read, except `cstring` itself.
    let target = TYPES.iter().find(|t| t.oid == proc.ret && t.input == proc.prosrc)?;
    if first != oids::CSTRING || (target.typtype == b'p' && target.oid != oids::CSTRING) {
        return None;
    }
    let input: ScalarFn = type_input;
    Some(input)
}

fn type_output(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let (Some(d), Some(ty)) = (args.first(), ctx.arg_types.first()) else {
        return Err(PgError::internal("output function called without an argument"));
    };
    if d.is_null() {
        return Ok(Datum::Null);
    }
    Ok(Datum::Text(io::output(&ctx.io_ctx(), *ty, d)?.into()))
}

fn type_input(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let Some(text) = args.first().and_then(Datum::as_str) else { return Ok(Datum::Null) };
    if ctx.result_type.oid == oids::CSTRING {
        return Ok(args[0].clone());
    }
    let modifier = match args.get(2) {
        Some(Datum::Int4(m)) => *m,
        _ => -1,
    };
    let ty = TypeId::new(ctx.result_type.oid, modifier);
    let value = io::input(&ctx.io_ctx(), ty, text)?;
    if modifier >= 0 { typmod::enforce_typmod(ctx, ty, value, false) } else { Ok(value) }
}

/// PG `ArrayGetIntegerTypmods`, then the type's own check of the modifiers.
fn typmod_input(args: &[Datum], ctx: &FuncCtx, oid: Oid) -> Result<Datum> {
    let Some(Datum::Array(list)) = args.first() else {
        return Err(PgError::internal("typmod input called without an array"));
    };
    if list.dims.len() > 1 {
        return Err(PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "typmod array must be one-dimensional"));
    }
    let mut mods = Vec::with_capacity(list.items.len());
    for item in &list.items {
        if item.is_null() {
            return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "typmod array must not contain nulls"));
        }
        let text = item.as_str().ok_or_else(|| PgError::internal("typmod element is not a cstring"))?;
        let Datum::Int4(v) = io::input(&ctx.io_ctx(), TypeId::of(oids::INT4), text)? else {
            return Err(PgError::internal("integer input returned another type"));
        };
        mods.push(v);
    }
    Ok(Datum::Int4(typmod::typmod_in(oid, &mods)?.0))
}

fn typmod_output(args: &[Datum], oid: Oid) -> Result<Datum> {
    let Some(Datum::Int4(modifier)) = args.first() else { return Ok(Datum::Null) };
    let text = if *modifier < 0 { String::new() } else { typmod::typmod_out(oid, *modifier)? };
    Ok(Datum::Text(text.into()))
}

/// The `[count, sum]` state of `avg(int2)` and `avg(int4)`.
fn avg_state(d: &Datum) -> Result<(i64, i64)> {
    match d {
        Datum::Array(a) if a.dims.len() == 1 => match a.items.as_slice() {
            [Datum::Int8(count), Datum::Int8(sum)] => Some((*count, *sum)),
            _ => None,
        },
        _ => None,
    }
    .ok_or_else(|| PgError::internal("expected 2-element int8 array"))
}

fn avg_array(count: i64, sum: i64) -> Datum {
    Datum::array(Array::from_vec(oids::INT8, vec![Datum::Int8(count), Datum::Int8(sum)]))
}

fn small_int(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int2(v) => Ok(i64::from(*v)),
        Datum::Int4(v) => Ok(i64::from(*v)),
        _ => Err(PgError::internal("integer support function called with another type")),
    }
}

fn avg_accum(args: &[Datum], step: i64) -> Result<Datum> {
    let (count, sum) = avg_state(&args[0])?;
    let value = small_int(&args[1])?;
    Ok(avg_array(count.wrapping_add(step), sum.wrapping_add(value.wrapping_mul(step))))
}

fn avg_combine(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let (first, second) = (avg_state(&args[0])?, avg_state(&args[1])?);
    Ok(avg_array(first.0.wrapping_add(second.0), first.1.wrapping_add(second.1)))
}

fn int_avg(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let (count, sum) = avg_state(&args[0])?;
    if count == 0 {
        return Ok(Datum::Null);
    }
    let quotient = arith::div(&Numeric::from_i64(sum), &Numeric::from_i64(count))?;
    Ok(Datum::Numeric(quotient))
}

fn int_sum(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let (count, sum) = avg_state(&args[0])?;
    Ok(if count == 0 { Datum::Null } else { Datum::Int8(sum) })
}

/// `int2_sum` and `int4_sum` are not strict: a NULL state starts the sum, a NULL input leaves it.
fn bigint_sum(args: &[Datum], _: &FuncCtx) -> Result<Datum> {
    let state = match &args[0] {
        Datum::Null => None,
        Datum::Int8(v) => Some(*v),
        _ => return Err(PgError::internal("sum state is not a bigint")),
    };
    let value = if args[1].is_null() { None } else { Some(small_int(&args[1])?) };
    let total = match (state, value) {
        (Some(s), Some(v)) => Some(s.wrapping_add(v)),
        (s, v) => s.or(v),
    };
    Ok(total.map_or(Datum::Null, Datum::Int8))
}

#[cfg(test)]
mod tests {
    use crate::catalog_data::PROCS;
    use crate::func::{FuncImpl, implementation_for};

    #[test]
    fn support_functions_resolve_by_name() {
        for name in ["float8_accum", "int4_avg_accum", "int8_sum", "numerictypmodin", "int4in", "int4out", "xmltotext"] {
            let proc = PROCS.iter().find(|p| p.prosrc == name);
            assert!(proc.is_some_and(|p| matches!(implementation_for(p).map(|h| h.imp), Ok(FuncImpl::Scalar(_)))), "{name}");
        }
    }
}
