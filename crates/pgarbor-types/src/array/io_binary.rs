//! Array binary I/O (`array_recv`, `array_send`) extracted from `io.rs`.
use super::*;

fn short_msg() -> PgError {
    PgError::new(SqlState::PROTOCOL_VIOLATION, "insufficient data left in message")
}

fn get_i32(buf: &[u8], pos: &mut usize) -> Result<i32> {
    let end = pos.checked_add(4).ok_or_else(short_msg)?;
    let bytes = buf.get(*pos..end).ok_or_else(short_msg)?;
    *pos = end;
    Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// `array_recv`.
pub fn recv(ctx: &IoCtx, ty: TypeId, buf: &[u8]) -> Result<Datum> {
    let expected = elem_info(ctx, ty)?;
    let mut pos = 0usize;
    let ndim = get_i32(buf, &mut pos)?;
    if ndim < 0 {
        return Err(PgError::new(
            SqlState::INVALID_BINARY_REPRESENTATION,
            format!("invalid number of dimensions: {ndim}"),
        ));
    }
    if ndim as usize > MAXDIM {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("number of array dimensions ({ndim}) exceeds the maximum allowed ({MAXDIM})"),
        ));
    }
    let flags = get_i32(buf, &mut pos)?;
    if flags != 0 && flags != 1 {
        return Err(PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, "invalid array flags"));
    }
    let wire_elem = get_i32(buf, &mut pos)? as u32;
    if wire_elem != expected && wire_elem < FIRST_NORMAL_OID && expected < FIRST_NORMAL_OID {
        return Err(PgError::new(
            SqlState::DATATYPE_MISMATCH,
            format!(
                "binary data has array element type {} ({}) instead of expected {} ({})",
                wire_elem,
                names::display_name(ctx.env, wire_elem),
                expected,
                names::display_name(ctx.env, expected)
            ),
        ));
    }
    let elem = expected;
    let ndim = ndim as usize;
    let mut dims: Vec<(i32, i32)> = Vec::with_capacity(ndim);
    for _ in 0..ndim {
        let len = get_i32(buf, &mut pos)?;
        let lb = get_i32(buf, &mut pos)?;
        dims.push((len, lb));
    }
    // ArrayGetNItems
    let mut nitems: i64 = i64::from(ndim != 0);
    for (len, _) in &dims {
        if *len < 0 {
            return Err(size_error());
        }
        nitems *= i64::from(*len);
        if nitems > i64::from(i32::MAX) {
            return Err(size_error());
        }
    }
    if nitems > MAX_ARRAY_SIZE {
        return Err(size_error());
    }
    // ArrayCheckBounds
    for (len, lb) in &dims {
        if len.checked_add(*lb).is_none() {
            return Err(PgError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("array lower bound is too large: {lb}"),
            ));
        }
    }
    if nitems == 0 {
        if pos != buf.len() {
            return Err(tio::invalid_binary(""));
        }
        return Ok(Datum::Array(Box::new(Array::empty(elem))));
    }
    let elem_ty = TypeId::new(elem, ty.typmod);
    let cap = (nitems as usize).min((buf.len() - pos) / 4 + 1);
    let mut items: Vec<Datum> = Vec::with_capacity(cap);
    for index in 0..nitems {
        let itemlen = get_i32(buf, &mut pos)?;
        if itemlen == -1 {
            items.push(Datum::Null);
            continue;
        }
        if itemlen < -1 || itemlen as usize > buf.len() - pos {
            return Err(PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, "insufficient data left in message"));
        }
        let end = pos + itemlen as usize;
        items.push(tio::recv(ctx, elem_ty, &buf[pos..end]).map_err(|e| {
            if !tio::is_unread_binary(&e) {
                return e;
            }
            let message = format!("improper binary format in array element {}", index + 1);
            PgError::new(SqlState::INVALID_BINARY_REPRESENTATION, message)
        })?);
        pos = end;
    }
    if pos != buf.len() {
        return Err(tio::invalid_binary(""));
    }
    Ok(Datum::Array(Box::new(Array { elem, dims, items })))
}

/// `array_send`.
pub fn send(ctx: &IoCtx, ty: TypeId, d: &Datum) -> Result<Vec<u8>> {
    let a = as_array(d, "array_send")?;
    check_shape(a)?;
    let elem_ty = TypeId::new(a.elem, ty.typmod);
    let mut out: Vec<u8> = Vec::with_capacity(12 + a.dims.len() * 8 + a.items.len() * 8);
    out.extend_from_slice(&(a.dims.len() as i32).to_be_bytes());
    out.extend_from_slice(&i32::from(a.has_nulls()).to_be_bytes());
    out.extend_from_slice(&a.elem.to_be_bytes());
    for (len, lb) in &a.dims {
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&lb.to_be_bytes());
    }
    for item in &a.items {
        if item.is_null() {
            out.extend_from_slice(&(-1i32).to_be_bytes());
        } else {
            let bytes = tio::send(ctx, elem_ty, item)?;
            let len = i32::try_from(bytes.len()).map_err(|_| size_error())?;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&bytes);
        }
    }
    Ok(out)
}
