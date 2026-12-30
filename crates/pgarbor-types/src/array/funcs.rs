//! Array functions and operators (TYPE-09). Lease TYP-38.
//!
//! PG18 reference: `utils/adt/arrayfuncs.c`, `array_userfuncs.c`, `arrayutils.c`, `varlena.c`
//! (`text_to_array`, `array_to_text`, `text_to_table`).
//! Owned procs (ImplModule::ArrayFuncs): `array_eq array_ne array_lt array_gt array_le array_ge btarraycmp
//! array_larger array_smaller hash_array(_extended)` (element-wise via `compare` on the element type; NULL
//! elements sort AFTER non-NULL and equal each other for ordering; then more elements is greater; then ndims;
//! then dims/lbounds. Oracle: `array[1,2] < array[1,2,0]` is true, `array[1,null] < array[1,2]` is false,
//! `array[1,null] = array[1,null]` is TRUE (array_eq treats NULL elements as equal)); `arraycontains
//! arraycontained arrayoverlap` (`@>` `<@` `&&`, NULL elements never match; duplicates irrelevant:
//! `'{a}' @> '{a,a}'` true); `array_append array_prepend array_cat` (`||`; dimension rules of `array_cat`:
//! concatenating N-dim with (N-1)-dim etc.; element type mismatch -> 42804, dimension mismatch -> 2202E, both
//! `cannot concatenate incompatible arrays` with PG's DETAIL); `array_length array_upper array_lower array_ndims
//! array_dims` (`[2:3]`, `[1:2][1:2]`) `array_cardinality` (cardinality); `array_position(_start)
//! array_positions` (IS NOT DISTINCT FROM semantics for NULL search; multi-dim -> 0A000 `searching for elements
//! in multidimensional arrays is not supported` — a genuine PG error, not a PGArbor gap);
//! `array_remove array_replace` (multi-dim remove -> 0A000 `removing elements from multidimensional arrays is not
//! supported`); `array_fill array_fill_with_lower_bounds`; `array_to_text array_to_text_null`
//! (`array_to_string(array[1,null,3], ',', '*')` = `1,*,3`; NULLs skipped when no null string);
//! `text_to_array text_to_array_null` (`string_to_array('a,b,,c', ',')` = `{a,b,"",c}`; NULL delimiter
//! splits into characters; empty input -> `{}`); `text_to_table text_to_table_null` (SRF);
//! `array_unnest` (SRF `unnest(anyarray)`, flattens all dims); `generate_subscripts(_nodir)` (SRF);
//! SQL-language `_pg_expandarray` (oid 13294; SRF of Record(x, n)); `trim_array`, `array_reverse`,
//! `array_sample`/`array_shuffle` (random via `ctx.session`), `array_sort`/`array_sort_order`/
//! `array_sort_order_nulls_first` (PG18), `width_bucket_array`.
//! Result element type for polymorphic functions: `ctx.result_type` (array OID) / `Array.elem`.
//!
//! Hash functions: `hash_array` combines element hashes with PG's `hashint*`/`hashtext`/`hashfloat*`
//! algorithms (`access/hash/hashfunc.c`) for the element types listed in `hash_kind`, `hashenum` for
//! enums, and the base type's algorithm for domains. Other element types (numeric, interval, records, ...)
//! are reported as 0A000 through `PgError::unimplemented`; json gives 42883
//! `could not identify a hash function for type json`.
use crate::array::{Array, MAXDIM};
use crate::compare;
use crate::catalog_data::BuiltinProc;
use crate::context::{FuncCtx, TypeEnv};
use crate::datum::{type_mismatch, Datum, TypeId};
use crate::func::{FuncImpl, SetIter};
use crate::io;
use crate::names::display_name;
use crate::text::collate::{nondeterministic, TextCollation};
use crate::oids;
use crate::registry;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use std::cmp::Ordering;

/// PostgreSQL `MaxArraySize` = `MaxAllocSize / sizeof(Datum)`.
const MAX_ARRAY_SIZE: usize = 134_217_727;

/// Function registry hook (see `crate::func`).
pub(crate) fn lookup(proc: &BuiltinProc) -> Option<FuncImpl> {
    if proc.prosrc.is_empty() {
        // SQL-language builtins carry no C symbol: dispatch on the OID.
        return match proc.oid {
            13294 => Some(FuncImpl::Set(pg_expandarray_fn)),
            _ => None,
        };
    }
    Some(match proc.prosrc {
        "array_eq" => FuncImpl::Scalar(array_eq_fn),
        "array_ne" => FuncImpl::Scalar(array_ne_fn),
        "array_lt" => FuncImpl::Scalar(array_lt_fn),
        "array_gt" => FuncImpl::Scalar(array_gt_fn),
        "array_le" => FuncImpl::Scalar(array_le_fn),
        "array_ge" => FuncImpl::Scalar(array_ge_fn),
        "btarraycmp" => FuncImpl::Scalar(btarraycmp_fn),
        "array_larger" => FuncImpl::Scalar(array_larger_fn),
        "array_smaller" => FuncImpl::Scalar(array_smaller_fn),
        "hash_array" => FuncImpl::Scalar(hash_array_fn),
        "hash_array_extended" => FuncImpl::Scalar(hash_array_extended_fn),
        "arrayoverlap" => FuncImpl::Scalar(arrayoverlap_fn),
        "arraycontains" => FuncImpl::Scalar(arraycontains_fn),
        "arraycontained" => FuncImpl::Scalar(arraycontained_fn),
        "array_append" => FuncImpl::Scalar(array_append_fn),
        "array_prepend" => FuncImpl::Scalar(array_prepend_fn),
        "array_cat" => FuncImpl::Scalar(array_cat_fn),
        "array_length" => FuncImpl::Scalar(array_length_fn),
        "array_upper" => FuncImpl::Scalar(array_upper_fn),
        "array_lower" => FuncImpl::Scalar(array_lower_fn),
        "array_ndims" => FuncImpl::Scalar(array_ndims_fn),
        "array_dims" => FuncImpl::Scalar(array_dims_fn),
        "array_cardinality" => FuncImpl::Scalar(array_cardinality_fn),
        "array_position" => FuncImpl::Scalar(array_position_fn),
        "array_position_start" => FuncImpl::Scalar(array_position_start_fn),
        "array_positions" => FuncImpl::Scalar(array_positions_fn),
        "array_remove" => FuncImpl::Scalar(array_remove_fn),
        "array_replace" => FuncImpl::Scalar(array_replace_fn),
        "array_fill" => FuncImpl::Scalar(array_fill_fn),
        "array_fill_with_lower_bounds" => FuncImpl::Scalar(array_fill_with_lower_bounds_fn),
        "array_to_text" | "array_to_text_null" => FuncImpl::Scalar(array_to_text_fn),
        "text_to_array" | "text_to_array_null" => FuncImpl::Scalar(text_to_array_fn),
        "text_to_table" | "text_to_table_null" => FuncImpl::Set(text_to_table_fn),
        "array_unnest" => FuncImpl::Set(array_unnest_fn),
        "generate_subscripts" | "generate_subscripts_nodir" => FuncImpl::Set(generate_subscripts_fn),
        "trim_array" => FuncImpl::Scalar(trim_array_fn),
        "array_reverse" => FuncImpl::Scalar(array_reverse_fn),
        "array_shuffle" => FuncImpl::Scalar(array_shuffle_fn),
        "array_sample" => FuncImpl::Scalar(array_sample_fn),
        "array_sort" => FuncImpl::Scalar(array_sort_fn),
        "array_sort_order" => FuncImpl::Scalar(array_sort_order_fn),
        "array_sort_order_nulls_first" => FuncImpl::Scalar(array_sort_order_nulls_first_fn),
        "width_bucket_array" => FuncImpl::Scalar(width_bucket_array_fn),
        _ => return None,
    })
}

/// 0A000 for an ArrayFuncs-module proc without implementation.
pub(crate) fn unsupported(proc: &BuiltinProc) -> PgError {
    PgError::unimplemented("TYP-38", format!("function {}", proc.name))
}

// ---------------------------------------------------------------------------------------------
// Argument and error helpers
// ---------------------------------------------------------------------------------------------

fn arg(args: &[Datum], i: usize) -> Result<&Datum> {
    args.get(i).ok_or_else(|| PgError::internal(format!("array function is missing argument {i}")))
}

fn array_arg(d: &Datum) -> Result<&Array> {
    match d {
        Datum::Array(a) => Ok(&**a),
        other => Err(type_mismatch("array", other)),
    }
}

/// `Null` -> None, array -> Some.
fn opt_array(d: &Datum) -> Result<Option<&Array>> {
    match d {
        Datum::Null => Ok(None),
        Datum::Array(a) => Ok(Some(&**a)),
        other => Err(type_mismatch("array", other)),
    }
}

fn int4_of(d: &Datum) -> Result<i32> {
    match d {
        Datum::Int4(v) => Ok(*v),
        other => Err(type_mismatch("int4", other)),
    }
}

fn int8_of(d: &Datum) -> Result<i64> {
    match d {
        Datum::Int8(v) => Ok(*v),
        other => Err(type_mismatch("int8", other)),
    }
}

fn bool_of(d: &Datum) -> Result<bool> {
    match d {
        Datum::Bool(v) => Ok(*v),
        other => Err(type_mismatch("bool", other)),
    }
}

fn text_of(d: &Datum) -> Result<&str> {
    match d {
        Datum::Text(s) => Ok(s.as_str()),
        other => Err(type_mismatch("text", other)),
    }
}

fn int_out_of_range() -> PgError {
    PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range")
}

fn too_big() -> PgError {
    PgError::new(
        SqlState::PROGRAM_LIMIT_EXCEEDED,
        format!("array size exceeds the maximum allowed ({MAX_ARRAY_SIZE})"),
    )
}

fn lower_too_large(lb: i32) -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, format!("array lower bound is too large: {lb}"))
}

fn one_dim_err() -> PgError {
    PgError::new(SqlState::DATA_EXCEPTION, "argument must be empty or one-dimensional array")
}

fn subscript_err(msg: &str) -> PgError {
    PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, msg)
}

fn incompatible(msg: &str) -> PgError {
    PgError::new(SqlState::ARRAY_SUBSCRIPT_ERROR, "cannot concatenate incompatible arrays").with_detail(msg)
}

fn different_elem_types() -> PgError {
    PgError::new(SqlState::DATATYPE_MISMATCH, "cannot compare arrays of different element types")
}

/// Element count check (`MaxArraySize`).
fn check_count(n: usize) -> Result<()> {
    if n > MAX_ARRAY_SIZE {
        return Err(too_big());
    }
    Ok(())
}

/// `ArrayGetNItems` + `ArrayCheckBounds`: element count of `dims`, rejecting negative lengths,
/// lower-bound overflow and totals above `MaxArraySize`. Empty `dims` gives 0.
fn n_items(dims: &[(i32, i32)]) -> Result<usize> {
    if dims.is_empty() {
        return Ok(0);
    }
    let mut total: usize = 1;
    for &(len, lb) in dims {
        if len < 0 {
            return Err(too_big());
        }
        if lb.checked_add(len).is_none() {
            return Err(lower_too_large(lb));
        }
        total = total.checked_mul(len as usize).ok_or_else(too_big)?;
        if total > MAX_ARRAY_SIZE {
            return Err(too_big());
        }
    }
    Ok(total)
}

/// Element type of a NULL array argument (PG `fetch_array_arg_replace_nulls`).
fn null_array_elem(ctx: &FuncCtx, argno: usize) -> Result<Oid> {
    let t = ctx.arg_type(argno).oid;
    if t == 0 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "could not determine input data type"));
    }
    registry::element_type_of(ctx.env, t)
        .ok_or_else(|| PgError::new(SqlState::DATATYPE_MISMATCH, "input data type is not an array"))
}

/// Iterator over already-computed rows (SRF results are owned: `SetIter` is 'static).
fn rows(v: Vec<Datum>) -> SetIter {
    Box::new(v.into_iter().map(|d| -> Result<Datum> { Ok(d) }))
}

fn int4_row(v: i64) -> Result<Datum> {
    Ok(Datum::Int4(v as i32))
}

/// Element ordering with NULLs greater than everything (PG `array_cmp` rule).
fn cmp_elem_nulls_last(env: &dyn TypeEnv, elem: TypeId, a: &Datum, b: &Datum) -> Result<Ordering> {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ok(Ordering::Equal),
        (true, false) => Ok(Ordering::Greater),
        (false, true) => Ok(Ordering::Less),
        (false, false) => compare::cmp_datums(env, elem, a, b),
    }
}

/// Element equality for `array_eq` (NULL = NULL is true; NULL vs non-NULL is false).
fn elem_eq_nulls_equal(env: &dyn TypeEnv, elem: TypeId, a: &Datum, b: &Datum) -> Result<bool> {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ok(true),
        (false, false) => Ok(compare::sql_eq(env, elem, a, b)? == Some(true)),
        _ => Ok(false),
    }
}

fn ordering_i32(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// Rows of the first dimension, each a slice of `row` items (row-major).
fn rows_of(a: &Array) -> Vec<&[Datum]> {
    let n = match a.dims.first() {
        Some(&(len, _)) if len > 0 => len as usize,
        _ => return Vec::new(),
    };
    if a.items.is_empty() {
        return Vec::new();
    }
    let row = a.items.len() / n;
    if row == 0 {
        return Vec::new();
    }
    a.items.chunks(row).collect()
}

/// Uniform index in `[0, span)` from the session PRNG. `span` must be at least 1.
fn random_index(ctx: &FuncCtx, span: usize) -> usize {
    let r = ctx.session.random_f64();
    let k = (r * span as f64) as usize;
    k.min(span - 1)
}

// ---------------------------------------------------------------------------------------------
// Comparison: array_eq / array_cmp
// ---------------------------------------------------------------------------------------------

/// The type the elements of two compared arrays are compared as. Anonymous records name their field types
/// in the typmod of the argument arrays.
fn compared_element(ctx: &FuncCtx, elem: pgarbor_common::Oid) -> TypeId {
    let shape = ctx.arg_types.first().map_or(-1, |t| t.typmod);
    if elem == oids::RECORD && ctx.arg_types.iter().all(|t| t.typmod == shape) {
        TypeId::new(elem, shape)
    } else {
        TypeId::of(elem)
    }
}

/// PG `array_eq`: same dims and lower bounds, then element-wise equality.
fn array_eq_impl(ctx: &FuncCtx, x: &Array, y: &Array) -> Result<bool> {
    let env = ctx.env;
    if x.elem != y.elem {
        return Err(different_elem_types());
    }
    compare::require_comparable(env, x.elem, true)?;
    if x.dims != y.dims {
        return Ok(false);
    }
    let elem = compared_element(ctx, x.elem);
    for (a, b) in x.items.iter().zip(y.items.iter()) {
        if !elem_eq_nulls_equal(env, elem, a, b)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// PG `array_cmp` (also `btarraycmp`): element-wise, then item count, ndims, dims, lbounds.
fn array_cmp_impl(ctx: &FuncCtx, x: &Array, y: &Array) -> Result<Ordering> {
    let env = ctx.env;
    if x.elem != y.elem {
        return Err(different_elem_types());
    }
    let elem = compared_element(ctx, x.elem);
    if !compare::is_orderable(env, elem)? || !compare::has_equality(env, x.elem) {
        return Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("could not identify a comparison function for type {}", display_name(env, x.elem)),
        ));
    }
    let n = x.items.len().min(y.items.len());
    for i in 0..n {
        let o = cmp_elem_nulls_last(env, elem, &x.items[i], &y.items[i])?;
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    if x.items.len() != y.items.len() {
        return Ok(x.items.len().cmp(&y.items.len()));
    }
    if x.dims.len() != y.dims.len() {
        return Ok(x.dims.len().cmp(&y.dims.len()));
    }
    for (dx, dy) in x.dims.iter().zip(y.dims.iter()) {
        if dx.0 != dy.0 {
            return Ok(dx.0.cmp(&dy.0));
        }
    }
    for (dx, dy) in x.dims.iter().zip(y.dims.iter()) {
        if dx.1 != dy.1 {
            return Ok(dx.1.cmp(&dy.1));
        }
    }
    Ok(Ordering::Equal)
}

fn array_eq_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(array_eq_impl(ctx, x, y)?))
}

fn array_ne_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(!array_eq_impl(ctx, x, y)?))
}

fn array_lt_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(array_cmp_impl(ctx, x, y)? == Ordering::Less))
}

fn array_gt_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(array_cmp_impl(ctx, x, y)? == Ordering::Greater))
}

fn array_le_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(array_cmp_impl(ctx, x, y)? != Ordering::Greater))
}

fn array_ge_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(array_cmp_impl(ctx, x, y)? != Ordering::Less))
}

fn btarraycmp_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    Ok(Datum::Int4(ordering_i32(array_cmp_impl(ctx, x, y)?)))
}

fn array_larger_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    if array_cmp_impl(ctx, x, y)? > Ordering::Equal {
        Ok(arg(args, 0)?.clone())
    } else {
        Ok(arg(args, 1)?.clone())
    }
}

fn array_smaller_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let x = array_arg(arg(args, 0)?)?;
    let y = array_arg(arg(args, 1)?)?;
    if array_cmp_impl(ctx, x, y)? < Ordering::Equal {
        Ok(arg(args, 0)?.clone())
    } else {
        Ok(arg(args, 1)?.clone())
    }
}

// ---------------------------------------------------------------------------------------------
// Containment: @>, <@, &&
// ---------------------------------------------------------------------------------------------

/// PG `array_contain_compare`. With `matchall` every element of `a1` must have a match in `a2`
/// (NULL elements of `a1` fail); otherwise any non-NULL element of `a1` matching a non-NULL element of
/// `a2` is enough. Matching is `=` on the element type.
fn contain_compare(env: &dyn TypeEnv, a1: &Array, a2: &Array, matchall: bool) -> Result<bool> {
    if a1.elem != a2.elem {
        return Err(different_elem_types());
    }
    compare::require_comparable(env, a1.elem, true)?;
    let elem = TypeId::of(a1.elem);
    for e1 in &a1.items {
        if e1.is_null() {
            if matchall {
                return Ok(false);
            }
            continue;
        }
        let mut found = false;
        for e2 in &a2.items {
            if e2.is_null() {
                continue;
            }
            if compare::sql_eq(env, elem, e1, e2)? == Some(true) {
                found = true;
                break;
            }
        }
        if found {
            if !matchall {
                return Ok(true);
            }
        } else if matchall {
            return Ok(false);
        }
    }
    Ok(matchall)
}

fn arrayoverlap_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a1 = array_arg(arg(args, 0)?)?;
    let a2 = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(contain_compare(ctx.env, a1, a2, false)?))
}

/// `a1 @> a2`: every element of `a2` is in `a1`.
fn arraycontains_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a1 = array_arg(arg(args, 0)?)?;
    let a2 = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(contain_compare(ctx.env, a2, a1, true)?))
}

/// `a1 <@ a2`: every element of `a1` is in `a2`.
fn arraycontained_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a1 = array_arg(arg(args, 0)?)?;
    let a2 = array_arg(arg(args, 1)?)?;
    Ok(Datum::Bool(contain_compare(ctx.env, a1, a2, true)?))
}

// ---------------------------------------------------------------------------------------------
// Hashing (hash_array, hash_array_extended)
// ---------------------------------------------------------------------------------------------

pub(crate) use crate::hash_builtin::{lacks_hash_opclass, missing_hash_function};

fn hash_array_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    Ok(Datum::Int4(crate::hash_builtin::hash_array_value_ctx(ctx, a, None)? as u32 as i32))
}

fn hash_array_extended_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let seed = int8_of(arg(args, 1)?)? as u64;
    Ok(Datum::Int8(crate::hash_builtin::hash_array_value_ctx(ctx, a, Some(seed))? as i64))
}

// ---------------------------------------------------------------------------------------------
// Text conversion: array_to_text / text_to_array / text_to_table
// ---------------------------------------------------------------------------------------------

/// PG `array_to_text_internal`: element output joined by `sep`; NULLs become `null_str` when given,
/// otherwise they are skipped.
fn array_to_text_internal(ctx: &FuncCtx, a: &Array, sep: &str, null_str: Option<&str>) -> Result<String> {
    if a.items.is_empty() {
        return Ok(String::new());
    }
    let io_ctx = ctx.io_ctx();
    let ty = TypeId::of(a.elem);
    // Cheap lower-bound check avoids allocating up to 1 GB before overflowing `MaxAllocSize`.
    let mut min_total: usize = 0;
    let mut seen: usize = 0;
    let mut guaranteed_overflow = false;
    for item in &a.items {
        let item_len = match item {
            Datum::Null => null_str.map(str::len),
            Datum::Text(s) => Some(s.len()),
            _ => Some(0),
        };
        if let Some(il) = item_len {
            let more = if seen > 0 { sep.len().saturating_add(il).saturating_add(1) } else { il };
            if more >= crate::text::size_limit::MAX_ALLOC_SIZE.saturating_sub(min_total) {
                guaranteed_overflow = true;
                break;
            }
            min_total = min_total.saturating_add(if seen > 0 { sep.len().saturating_add(il) } else { il });
            seen += 1;
        }
    }
    if guaranteed_overflow {
        // Count exact byte length without allocating so DETAIL matches PostgreSQL byte-for-byte.
        let mut len: usize = 0;
        let mut printed = false;
        for item in &a.items {
            if item.is_null() {
                if let Some(ns) = null_str {
                    let more = if printed { sep.len() + ns.len() + 1 } else { ns.len() };
                    crate::text::format::check_room(len, more)?;
                    len += if printed { sep.len() + ns.len() } else { ns.len() };
                    printed = true;
                }
            } else {
                let s = io::output(&io_ctx, ty, item)?;
                let more = if printed { sep.len() + s.len() + 1 } else { s.len() };
                crate::text::format::check_room(len, more)?;
                len += if printed { sep.len() + s.len() } else { s.len() };
                printed = true;
            }
        }
        return Err(PgError::internal("array_to_string overflow check disagreed with output length"));
    }
    let mut out = String::new();
    let mut printed = false;
    for item in &a.items {
        if item.is_null() {
            if let Some(ns) = null_str {
                if printed {
                    crate::text::format::push_formatted(&mut out, sep, ns)?;
                } else {
                    crate::text::format::push_checked(&mut out, ns)?;
                }
                printed = true;
            }
        } else {
            let s = io::output(&io_ctx, ty, item)?;
            if printed {
                crate::text::format::push_formatted(&mut out, sep, &s)?;
            } else {
                crate::text::format::push_checked(&mut out, &s)?;
            }
            printed = true;
        }
    }
    Ok(out)
}

fn array_to_text_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = match opt_array(arg(args, 0)?)? {
        Some(a) => a,
        None => return Ok(Datum::Null),
    };
    let sep = match arg(args, 1)? {
        Datum::Null => return Ok(Datum::Null),
        d => text_of(d)?,
    };
    let null_str = match args.get(2) {
        None | Some(Datum::Null) => None,
        Some(d) => Some(text_of(d)?),
    };
    Ok(Datum::Text(array_to_text_internal(ctx, a, sep, null_str)?))
}

fn field_datum(collation: Option<&TextCollation>, s: &str, null_str: Option<&str>) -> Datum {
    let is_null = null_str.is_some_and(|n| n == s || collation.is_some_and(|c| c.compare(n, s).is_eq()));
    if is_null {
        Datum::Null
    } else {
        Datum::Text(s.to_string())
    }
}

/// PG `split_text`: fields of `input` separated by `delim` (NULL = one field per character, empty =
/// the whole input). Fields equal to `null_str` become NULL. Empty input gives no fields.
fn split_fields(ctx: &FuncCtx, input: &str, delim: Option<&str>, null_str: Option<&str>) -> Result<Vec<Datum>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let collation = nondeterministic(ctx.env)?;
    let field = |s: &str| field_datum(collation, s, null_str);
    Ok(match (delim, collation) {
        (Some(""), _) => vec![field(input)],
        (Some(d), Some(c)) => c.split(input, d).into_iter().map(field).collect(),
        (Some(d), None) => input.split(d).map(field).collect(),
        (None, _) => input.chars().map(|c| field(c.encode_utf8(&mut [0; 4]))).collect(),
    })
}

fn text_to_array_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let input = match arg(args, 0)? {
        Datum::Null => return Ok(Datum::Null),
        d => text_of(d)?,
    };
    let delim = match args.get(1) {
        None | Some(Datum::Null) => None,
        Some(d) => Some(text_of(d)?),
    };
    let null_str = match args.get(2) {
        None | Some(Datum::Null) => None,
        Some(d) => Some(text_of(d)?),
    };
    let fields = split_fields(ctx, input, delim, null_str)?;
    Ok(Datum::array(Array::from_vec(oids::TEXT, fields)))
}

fn text_to_table_fn(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
    let input = match arg(args, 0)? {
        Datum::Null => return Ok(Box::new(std::iter::empty::<Result<Datum>>())),
        d => text_of(d)?,
    };
    let delim = match args.get(1) {
        None | Some(Datum::Null) => None,
        Some(d) => Some(text_of(d)?),
    };
    let null_str = match args.get(2) {
        None | Some(Datum::Null) => None,
        Some(d) => Some(text_of(d)?),
    };
    Ok(rows(split_fields(ctx, input, delim, null_str)?))
}

#[path = "funcs_ops.rs"]
mod ops;
use ops::{
    array_append_fn, array_cardinality_fn, array_cat_fn, array_dims_fn, array_fill_fn,
    array_fill_with_lower_bounds_fn, array_length_fn, array_lower_fn, array_ndims_fn,
    array_position_fn, array_position_start_fn, array_positions_fn, array_prepend_fn,
    array_remove_fn, array_replace_fn, array_reverse_fn, array_sample_fn, array_shuffle_fn,
    array_sort_fn, array_sort_order_fn, array_sort_order_nulls_first_fn, array_unnest_fn,
    array_upper_fn, generate_subscripts_fn, pg_expandarray_fn, trim_array_fn,
    width_bucket_array_fn,
};

#[cfg(test)]
#[path = "funcs_tests.rs"]
mod tests;
