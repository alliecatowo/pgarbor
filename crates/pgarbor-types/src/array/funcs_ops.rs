use super::*;

// ---------------------------------------------------------------------------------------------
// Construction: array_append / array_prepend / array_cat
// ---------------------------------------------------------------------------------------------

pub(super) fn array_append_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let value = arg(args, 1)?.clone();
    let arr = opt_array(arg(args, 0)?)?;
    let elem = match arr {
        Some(a) => a.elem,
        None => null_array_elem(ctx, 0)?,
    };
    let mut out = match arr {
        Some(a) => a.clone(),
        None => Array::empty(elem),
    };
    match out.dims.len() {
        0 => out.dims = vec![(1, 1)],
        1 => {
            let (len, lb) = out.dims[0];
            lb.checked_add(len).ok_or_else(int_out_of_range)?;
            let new_len = len.checked_add(1).ok_or_else(int_out_of_range)?;
            out.dims[0] = (new_len, lb);
        }
        _ => return Err(one_dim_err()),
    }
    check_count(out.items.len() + 1)?;
    out.items.push(value);
    Ok(Datum::array(out))
}

pub(super) fn array_prepend_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let value = arg(args, 0)?.clone();
    let arr = opt_array(arg(args, 1)?)?;
    let elem = match arr {
        Some(a) => a.elem,
        None => null_array_elem(ctx, 1)?,
    };
    let mut out = match arr {
        Some(a) => a.clone(),
        None => Array::empty(elem),
    };
    match out.dims.len() {
        0 => out.dims = vec![(1, 1)],
        1 => {
            let (len, lb) = out.dims[0];
            // PG keeps the existing lower bound on prepend (`[2:3]` -> `[2:4]`);
            // the checked_sub mirrors PG's "integer out of range" at INT_MIN.
            lb.checked_sub(1).ok_or_else(int_out_of_range)?;
            let new_len = len.checked_add(1).ok_or_else(int_out_of_range)?;
            out.dims[0] = (new_len, lb);
        }
        _ => return Err(one_dim_err()),
    }
    check_count(out.items.len() + 1)?;
    out.items.insert(0, value);
    Ok(Datum::array(out))
}

/// PG `array_cat` dimension rules on two non-NULL arrays.
fn cat_arrays(env: &dyn TypeEnv, v1: &Array, v2: &Array) -> Result<Array> {
    if v1.elem != v2.elem {
        let detail = format!(
            "Arrays with element types {} and {} are not compatible for concatenation.",
            display_name(env, v1.elem),
            display_name(env, v2.elem)
        );
        return Err(PgError::new(SqlState::DATATYPE_MISMATCH, "cannot concatenate incompatible arrays")
            .with_detail(detail));
    }
    let nd1 = v1.dims.len();
    let nd2 = v2.dims.len();
    if nd1 == 0 && nd2 > 0 {
        return Ok(v2.clone());
    }
    if nd2 == 0 {
        return Ok(v1.clone());
    }
    if nd1 != nd2 && nd1 != nd2 + 1 && nd1 + 1 != nd2 {
        let detail = format!("Arrays of {nd1} and {nd2} dimensions are not compatible for concatenation.");
        return Err(incompatible(&detail));
    }
    let differing = "Arrays with differing dimensions are not compatible for concatenation.";
    let dims = if nd1 == nd2 {
        for i in 1..nd1 {
            if v1.dims[i] != v2.dims[i] {
                return Err(incompatible(
                    "Arrays with differing element dimensions are not compatible for concatenation.",
                ));
            }
        }
        let len = v1.dims[0].0.checked_add(v2.dims[0].0).ok_or_else(too_big)?;
        let mut d = v1.dims.clone();
        d[0] = (len, v1.dims[0].1);
        d
    } else if nd1 + 1 == nd2 {
        // The first argument becomes one more element of the outer dimension of the second.
        let mut d = v2.dims.clone();
        d[0].0 = d[0].0.checked_add(1).ok_or_else(too_big)?;
        for i in 0..nd1 {
            if v1.dims[i] != d[i + 1] {
                return Err(incompatible(differing));
            }
        }
        d
    } else {
        // nd1 == nd2 + 1: the second argument is appended to the outer dimension of the first.
        let mut d = v1.dims.clone();
        d[0].0 = d[0].0.checked_add(1).ok_or_else(too_big)?;
        for i in 0..nd2 {
            if v2.dims[i] != d[i + 1] {
                return Err(incompatible(differing));
            }
        }
        d
    };
    let mut items = Vec::with_capacity(v1.items.len() + v2.items.len());
    items.extend(v1.items.iter().cloned());
    items.extend(v2.items.iter().cloned());
    n_items(&dims)?;
    Ok(Array { elem: v1.elem, dims, items })
}

pub(super) fn array_cat_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = opt_array(arg(args, 0)?)?;
    let b = opt_array(arg(args, 1)?)?;
    match (a, b) {
        (None, None) => Ok(Datum::Null),
        (None, Some(b)) => Ok(Datum::array(b.clone())),
        (Some(a), None) => Ok(Datum::array(a.clone())),
        (Some(a), Some(b)) => Ok(Datum::array(cat_arrays(ctx.env, a, b)?)),
    }
}

// ---------------------------------------------------------------------------------------------
// Dimension introspection
// ---------------------------------------------------------------------------------------------

pub(super) fn array_length_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let req = int4_of(arg(args, 1)?)?;
    let nd = a.dims.len();
    if nd == 0 || nd > MAXDIM || req <= 0 || req as usize > nd {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int4(a.dims[req as usize - 1].0))
}

pub(super) fn array_upper_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let req = int4_of(arg(args, 1)?)?;
    let nd = a.dims.len();
    if nd == 0 || nd > MAXDIM || req <= 0 || req as usize > nd {
        return Ok(Datum::Null);
    }
    let (len, lb) = a.dims[req as usize - 1];
    Ok(Datum::Int4((lb as i64 + len as i64 - 1) as i32))
}

pub(super) fn array_lower_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let req = int4_of(arg(args, 1)?)?;
    let nd = a.dims.len();
    if nd == 0 || nd > MAXDIM || req <= 0 || req as usize > nd {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int4(a.dims[req as usize - 1].1))
}

pub(super) fn array_ndims_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let nd = a.dims.len();
    if nd == 0 || nd > MAXDIM {
        return Ok(Datum::Null);
    }
    Ok(Datum::Int4(nd as i32))
}

pub(super) fn array_dims_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let nd = a.dims.len();
    if nd == 0 || nd > MAXDIM {
        return Ok(Datum::Null);
    }
    let mut s = String::new();
    for &(len, lb) in &a.dims {
        s.push_str(&format!("[{}:{}]", lb, lb as i64 + len as i64 - 1));
    }
    Ok(Datum::Text(s))
}

pub(super) fn array_cardinality_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    Ok(Datum::Int4(a.items.len() as i32))
}

// ---------------------------------------------------------------------------------------------
// Searching: array_position / array_positions
// ---------------------------------------------------------------------------------------------

/// Shared logic of `array_position(_start)` and `array_positions`: returns the matching positions
/// (1-based subscripts, starting at `min`). `search` NULL matches NULL elements only.
fn matching_positions(ctx: &FuncCtx, a: &Array, search: &Datum, min: i64, stop_at_first: bool) -> Result<Vec<i32>> {
    compare::require_comparable(ctx.env, a.elem, true)?;
    let elem = TypeId::of(a.elem);
    let search_null = search.is_null();
    let mut position = a.dims[0].1 as i64 - 1;
    let mut out = Vec::new();
    for item in &a.items {
        position += 1;
        if position < min {
            continue;
        }
        let hit = if search_null {
            item.is_null()
        } else if item.is_null() {
            false
        } else {
            compare::sql_eq(ctx.env, elem, search, item)? == Some(true)
        };
        if hit {
            out.push(position as i32);
            if stop_at_first {
                break;
            }
        }
    }
    Ok(out)
}

/// PG `array_position_common`: NULL array -> NULL; multi-dim -> 0A000; empty array -> NULL;
/// NULL search without NULL elements -> NULL; NULL start -> 22004.
fn array_position_common(args: &[Datum], ctx: &FuncCtx, with_start: bool) -> Result<Datum> {
    let a = match opt_array(arg(args, 0)?)? {
        Some(a) => a,
        None => return Ok(Datum::Null),
    };
    if a.dims.len() > 1 {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "searching for elements in multidimensional arrays is not supported",
        ));
    }
    if a.dims.is_empty() {
        return Ok(Datum::Null);
    }
    let search = arg(args, 1)?;
    if search.is_null() && !a.items.iter().any(|d| d.is_null()) {
        return Ok(Datum::Null);
    }
    let min = if with_start {
        match args.get(2) {
            Some(Datum::Null) | None => {
                return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "initial position must not be null"))
            }
            Some(d) => int4_of(d)? as i64,
        }
    } else {
        a.dims[0].1 as i64
    };
    let found = matching_positions(ctx, a, search, min, true)?;
    Ok(match found.first() {
        Some(p) => Datum::Int4(*p),
        None => Datum::Null,
    })
}

pub(super) fn array_position_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    array_position_common(args, ctx, false)
}

pub(super) fn array_position_start_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    array_position_common(args, ctx, true)
}

pub(super) fn array_positions_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = match opt_array(arg(args, 0)?)? {
        Some(a) => a,
        None => return Ok(Datum::Null),
    };
    if a.dims.len() > 1 {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "searching for elements in multidimensional arrays is not supported",
        ));
    }
    if a.dims.is_empty() {
        return Ok(Datum::array(Array::empty(oids::INT4)));
    }
    let search = arg(args, 1)?;
    if search.is_null() && !a.items.iter().any(|d| d.is_null()) {
        return Ok(Datum::array(Array::empty(oids::INT4)));
    }
    let min = a.dims[0].1 as i64;
    let found = matching_positions(ctx, a, search, min, false)?;
    let items: Vec<Datum> = found.into_iter().map(Datum::Int4).collect();
    Ok(Datum::array(Array::from_vec(oids::INT4, items)))
}

// ---------------------------------------------------------------------------------------------
// array_remove / array_replace
// ---------------------------------------------------------------------------------------------

/// PG `array_replace_internal`. `remove` drops matching elements (1-D only); otherwise matching
/// elements become `replace`. A NULL `search` matches NULL elements.
fn replace_internal(env: &dyn TypeEnv, a: &Array, search: &Datum, replace: &Datum, remove: bool) -> Result<Array> {
    if a.items.is_empty() {
        return Ok(a.clone());
    }
    if remove && a.dims.len() > 1 {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "removing elements from multidimensional arrays is not supported",
        ));
    }
    compare::require_comparable(env, a.elem, true)?;
    let elem = TypeId::of(a.elem);
    let search_null = search.is_null();
    let mut out: Vec<Datum> = Vec::with_capacity(a.items.len());
    let mut changed = false;
    for item in &a.items {
        if item.is_null() {
            if search_null {
                if remove {
                    changed = true;
                    continue;
                }
                if !replace.is_null() {
                    out.push(replace.clone());
                    changed = true;
                    continue;
                }
            }
            out.push(Datum::Null);
        } else if search_null {
            out.push(item.clone());
        } else if compare::sql_eq(env, elem, item, search)? == Some(true) {
            changed = true;
            if !remove {
                out.push(replace.clone());
            }
        } else {
            out.push(item.clone());
        }
    }
    if !changed {
        return Ok(a.clone());
    }
    if out.is_empty() {
        return Ok(Array::empty(a.elem));
    }
    let mut dims = a.dims.clone();
    if remove {
        dims[0].0 = out.len() as i32;
    }
    Ok(Array { elem: a.elem, dims, items: out })
}

pub(super) fn array_remove_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = match opt_array(arg(args, 0)?)? {
        Some(a) => a,
        None => return Ok(Datum::Null),
    };
    Ok(Datum::array(replace_internal(ctx.env, a, arg(args, 1)?, &Datum::Null, true)?))
}

pub(super) fn array_replace_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = match opt_array(arg(args, 0)?)? {
        Some(a) => a,
        None => return Ok(Datum::Null),
    };
    Ok(Datum::array(replace_internal(ctx.env, a, arg(args, 1)?, arg(args, 2)?, false)?))
}

// ---------------------------------------------------------------------------------------------
// array_fill
// ---------------------------------------------------------------------------------------------

/// Shared body of `array_fill` and `array_fill_with_lower_bounds` (PG `array_fill_internal`).
fn array_fill_common(ctx: &FuncCtx, value: &Datum, dims_d: &Datum, lbs_d: Option<&Datum>) -> Result<Datum> {
    let elmtype = ctx.arg_type(0).oid;
    if dims_d.is_null() || lbs_d.is_some_and(|d| d.is_null()) {
        return Err(PgError::new(
            SqlState::NULL_VALUE_NOT_ALLOWED,
            "dimension array or low bound array cannot be null",
        ));
    }
    let dims = array_arg(dims_d)?;
    if dims.dims.len() > 1 {
        return Err(subscript_err("wrong number of array subscripts").with_detail("Dimension array must be one dimensional."));
    }
    if dims.items.iter().any(|d| d.is_null()) {
        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "dimension values cannot be null"));
    }
    let ndims = dims.items.len();
    if ndims > MAXDIM {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("number of array dimensions ({ndims}) exceeds the maximum allowed ({MAXDIM})"),
        ));
    }
    let mut dimv = Vec::with_capacity(ndims);
    for d in &dims.items {
        dimv.push(int4_of(d)?);
    }
    let lbsv: Vec<i32> = match lbs_d {
        None => vec![1; ndims],
        Some(d) => {
            let l = array_arg(d)?;
            if l.dims.len() > 1 {
                return Err(subscript_err("wrong number of array subscripts")
                    .with_detail("Dimension array must be one dimensional."));
            }
            if l.items.iter().any(|d| d.is_null()) {
                return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "dimension values cannot be null"));
            }
            if ndims != l.items.len() {
                return Err(subscript_err("wrong number of array subscripts")
                    .with_detail("Low bound array has different size than dimensions array."));
            }
            let mut v = Vec::with_capacity(ndims);
            for d in &l.items {
                v.push(int4_of(d)?);
            }
            v
        }
    };
    let pairs: Vec<(i32, i32)> = dimv.into_iter().zip(lbsv).collect();
    let nitems = n_items(&pairs)?;
    if nitems == 0 {
        return Ok(Datum::array(Array::empty(elmtype)));
    }
    Ok(Datum::array(Array { elem: elmtype, dims: pairs, items: vec![value.clone(); nitems] }))
}

pub(super) fn array_fill_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    array_fill_common(ctx, arg(args, 0)?, arg(args, 1)?, None)
}

pub(super) fn array_fill_with_lower_bounds_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    array_fill_common(ctx, arg(args, 0)?, arg(args, 1)?, Some(arg(args, 2)?))
}

// ---------------------------------------------------------------------------------------------
// Set-returning: unnest, generate_subscripts, _pg_expandarray
// ---------------------------------------------------------------------------------------------

pub(super) fn array_unnest_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<SetIter> {
    let a = array_arg(arg(args, 0)?)?;
    Ok(rows(a.items.clone()))
}

pub(super) fn generate_subscripts_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<SetIter> {
    let a = array_arg(arg(args, 0)?)?;
    let reqdim = int4_of(arg(args, 1)?)?;
    let reverse = match args.get(2) {
        Some(d) => bool_of(d)?,
        None => false,
    };
    let nd = a.dims.len();
    if nd == 0 || nd > MAXDIM || reqdim <= 0 || reqdim as usize > nd {
        return Ok(Box::new(std::iter::empty::<Result<Datum>>()));
    }
    let (len, lb) = a.dims[reqdim as usize - 1];
    let lower = lb as i64;
    let upper = lb as i64 + len as i64 - 1;
    if reverse {
        Ok(Box::new((lower..=upper).rev().map(int4_row)))
    } else {
        Ok(Box::new((lower..=upper).map(int4_row)))
    }
}

/// `_pg_expandarray(anyarray)`: `SELECT * FROM unnest($1) WITH ORDINALITY`, so every element of
/// every dimension, counted from 1 whatever the array's lower bound.
pub(super) fn pg_expandarray_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<SetIter> {
    let a = array_arg(arg(args, 0)?)?;
    let out = a.items.iter().zip(1i32..).map(|(x, n)| Datum::record(vec![x.clone(), Datum::Int4(n)])).collect();
    Ok(rows(out))
}

// ---------------------------------------------------------------------------------------------
// trim_array, array_reverse, array_shuffle, array_sample, array_sort, width_bucket_array
// ---------------------------------------------------------------------------------------------

pub(super) fn trim_array_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let n = int4_of(arg(args, 1)?)?;
    let len = if a.dims.is_empty() { 0 } else { a.dims[0].0 };
    if n < 0 || n > len {
        return Err(PgError::new(
            SqlState::ARRAY_SUBSCRIPT_ERROR,
            format!("number of elements to trim must be between 0 and {len}"),
        ));
    }
    let keep = len - n;
    if a.dims.is_empty() || keep == 0 {
        return Ok(Datum::array(Array::empty(a.elem)));
    }
    let row = a.items.len() / len as usize;
    let mut dims = vec![(keep, 1)];
    for &(l, _) in &a.dims[1..] {
        dims.push((l, 1));
    }
    let items = a.items[..keep as usize * row].to_vec();
    Ok(Datum::array(Array { elem: a.elem, dims, items }))
}

pub(super) fn array_reverse_fn(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    if a.dims.is_empty() || a.dims[0].0 < 2 {
        return Ok(arg(args, 0)?.clone());
    }
    let mut rows_v = rows_of(a);
    rows_v.reverse();
    let items: Vec<Datum> = rows_v.concat();
    Ok(Datum::array(Array { elem: a.elem, dims: a.dims.clone(), items }))
}

/// Partial Fisher-Yates over the rows: the first `take` rows of a random permutation.
fn shuffle_rows(ctx: &FuncCtx, a: &Array, take: usize) -> Vec<Vec<Datum>> {
    let mut rows_v: Vec<Vec<Datum>> = rows_of(a).into_iter().map(|r| r.to_vec()).collect();
    let n = rows_v.len();
    for i in 0..take.min(n) {
        let j = i + random_index(ctx, n - i);
        rows_v.swap(i, j);
    }
    rows_v.truncate(take);
    rows_v
}

pub(super) fn array_shuffle_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    if a.dims.is_empty() || a.dims[0].0 < 2 {
        return Ok(arg(args, 0)?.clone());
    }
    let n = a.dims[0].0 as usize;
    let rows_v = shuffle_rows(ctx, a, n);
    let items: Vec<Datum> = rows_v.into_iter().flatten().collect();
    Ok(Datum::array(Array { elem: a.elem, dims: a.dims.clone(), items }))
}

pub(super) fn array_sample_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let n = int4_of(arg(args, 1)?)?;
    let nitem = if a.dims.is_empty() { 0 } else { a.dims[0].0 };
    if n < 0 || n > nitem {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("sample size must be between 0 and {nitem}"),
        ));
    }
    if n < 1 {
        return Ok(Datum::array(Array::empty(a.elem)));
    }
    let mut dims = a.dims.clone();
    dims[0] = (n, 1);
    let rows_v = shuffle_rows(ctx, a, n as usize);
    let items: Vec<Datum> = rows_v.into_iter().flatten().collect();
    Ok(Datum::array(Array { elem: a.elem, dims, items }))
}

fn cmp_rows(env: &dyn TypeEnv, elem: TypeId, x: &[Datum], y: &[Datum]) -> Result<Ordering> {
    for (p, q) in x.iter().zip(y.iter()) {
        let o = cmp_elem_nulls_last(env, elem, p, q)?;
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    Ok(Ordering::Equal)
}

/// PG `array_sort_internal`: 1-D sorts elements (NULL placement by `nulls_first`); N-D sorts the
/// first-dimension sub-arrays as arrays. The first lower bound is kept.
fn sort_array(ctx: &FuncCtx, a: &Array, desc: bool, nulls_first: bool) -> Result<Datum> {
    if a.dims.is_empty() || a.dims[0].0 < 2 {
        return Ok(Datum::array(a.clone()));
    }
    let env = ctx.env;
    let elem = TypeId::of(a.elem);
    if !compare::is_orderable(env, elem)? || !compare::has_default_comparison(env, a.elem) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("could not identify a comparison function for type {}", display_name(env, a.elem)),
        ));
    }
    let items: Vec<Datum> = if a.dims.len() == 1 {
        let mut v = a.items.clone();
        compare::try_sort_by(&mut v, |x, y| compare::cmp_sort(env, elem, x, y, desc, nulls_first))?;
        v
    } else {
        let mut rows_v = rows_of(a);
        compare::try_sort_by(&mut rows_v, |x, y| {
            let order = cmp_rows(env, elem, x, y)?;
            Ok(if desc { order.reverse() } else { order })
        })?;
        rows_v.concat()
    };
    Ok(Datum::array(Array { elem: a.elem, dims: a.dims.clone(), items }))
}

pub(super) fn array_sort_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    sort_array(ctx, a, false, false)
}

pub(super) fn array_sort_order_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let desc = bool_of(arg(args, 1)?)?;
    sort_array(ctx, a, desc, desc)
}

pub(super) fn array_sort_order_nulls_first_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let a = array_arg(arg(args, 0)?)?;
    let desc = bool_of(arg(args, 1)?)?;
    let nulls_first = bool_of(arg(args, 2)?)?;
    sort_array(ctx, a, desc, nulls_first)
}

/// PG `width_bucket_array`: number of thresholds `<= operand` (binary search).
pub(super) fn width_bucket_array_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let operand = arg(args, 0)?;
    let th = array_arg(arg(args, 1)?)?;
    if th.dims.len() > 1 {
        return Err(subscript_err("thresholds must be one-dimensional array"));
    }
    if th.items.iter().any(|d| d.is_null()) {
        return Err(PgError::new(SqlState::NULL_VALUE_NOT_ALLOWED, "thresholds array must not contain NULLs"));
    }
    let n = th.items.len();
    if th.elem == oids::FLOAT8 {
        let op = match operand {
            Datum::Float8(f) => *f,
            other => return Err(type_mismatch("float8", other)),
        };
        if op.is_nan() {
            return Ok(Datum::Int4(n as i32));
        }
        let mut left = 0usize;
        let mut right = n;
        while left < right {
            let mid = left.midpoint(right);
            let t = match &th.items[mid] {
                Datum::Float8(f) => *f,
                other => return Err(type_mismatch("float8", other)),
            };
            if t.is_nan() || op < t {
                right = mid;
            } else {
                left = mid + 1;
            }
        }
        return Ok(Datum::Int4(left as i32));
    }
    let elem = TypeId::of(th.elem);
    if !compare::is_orderable(ctx.env, elem)? {
        return Err(PgError::new(
            SqlState::UNDEFINED_FUNCTION,
            format!("could not identify a comparison function for type {}", display_name(ctx.env, th.elem)),
        ));
    }
    let mut left = 0usize;
    let mut right = n;
    while left < right {
        let mid = left.midpoint(right);
        if compare::cmp_datums(ctx.env, elem, operand, &th.items[mid])? == Ordering::Less {
            right = mid;
        } else {
            left = mid + 1;
        }
    }
    Ok(Datum::Int4(left as i32))
}
