use super::*;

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
