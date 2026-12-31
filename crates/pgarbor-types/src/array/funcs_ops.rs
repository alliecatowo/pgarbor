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
