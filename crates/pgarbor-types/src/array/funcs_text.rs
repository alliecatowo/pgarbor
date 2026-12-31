use super::*;
use crate::io;
use crate::text::collate::{nondeterministic, TextCollation};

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

pub(super) fn array_to_text_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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

pub(super) fn text_to_array_fn(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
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

pub(super) fn text_to_table_fn(args: &[Datum], ctx: &FuncCtx) -> Result<SetIter> {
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
