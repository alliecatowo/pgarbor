//! Substring/overlay/trim helpers, Jenkins lookup3 hashing, and scalar function impls (split from `bytea.rs`).

use super::{
    arg, arg_bytes, arg_i16, arg_i32, arg_i64, arg_text, base64_decode, base64_encode,
    escape_decode, escape_encode, find_format, format_bytea, hex_decode, index_error,
    int_out_of_range, len_to_i32, BinFormat,
};
use crate::context::FuncCtx;
use crate::datum::Datum;
use pgarbor_common::{PgError, Result, SqlState};

/// SQLSTATE 22011 (`ERRCODE_SUBSTRING_ERROR`), not in the shared table.
const SUBSTRING_ERROR: SqlState = SqlState(*b"22011");

// ---------------------------------------------------------------------------------------------
// Substring, overlay, trim (varlena.c, oracle_compat.c)
// ---------------------------------------------------------------------------------------------

/// `bytea_substring`: `len` of `None` means "to the end of the string".
pub(super) fn substring_bytes(data: &[u8], s: i32, len: Option<i32>) -> Result<&[u8]> {
    let n = data.len() as i64;
    let s1: i64 = (s as i64).max(1);
    let (start, count): (i64, Option<i64>) = match len {
        None => (s1 - 1, None),
        Some(l) if l < 0 => {
            return Err(PgError::new(SUBSTRING_ERROR, "negative substring length not allowed"));
        }
        Some(l) => match s.checked_add(l) {
            // S + L overflowed: the substring runs to the end of the string.
            None => (s1 - 1, None),
            Some(e) => {
                if e < 1 {
                    return Ok(&data[..0]);
                }
                (s1 - 1, Some(e as i64 - s1))
            }
        },
    };
    let start = start.min(n).max(0) as usize;
    let end = match count {
        None => n as usize,
        Some(c) => ((start as i64).saturating_add(c)).min(n).max(start as i64) as usize,
    };
    Ok(&data[start..end])
}

pub(super) fn overlay_bytes(t1: &[u8], t2: &[u8], sp: i32, sl: i32) -> Result<Vec<u8>> {
    if sp <= 0 {
        return Err(PgError::new(SUBSTRING_ERROR, "negative substring length not allowed"));
    }
    let sp_pl_sl = sp.checked_add(sl).ok_or_else(int_out_of_range)?;
    let s1 = substring_bytes(t1, 1, Some(sp - 1))?;
    let s2 = substring_bytes(t1, sp_pl_sl, None)?;
    let mut out = Vec::with_capacity(s1.len() + t2.len() + s2.len());
    out.extend_from_slice(s1);
    out.extend_from_slice(t2);
    out.extend_from_slice(s2);
    Ok(out)
}

/// `dobyteatrim`: strip bytes belonging to `set` from the left and/or right end.
pub(super) fn trim_bytes<'a>(s: &'a [u8], set: &[u8], left: bool, right: bool) -> &'a [u8] {
    if s.is_empty() || set.is_empty() {
        return s;
    }
    let mut start = 0usize;
    let mut end = s.len();
    if left {
        while start < end && set.contains(&s[start]) {
            start += 1;
        }
    }
    if right {
        while end > start && set.contains(&s[end - 1]) {
            end -= 1;
        }
    }
    &s[start..end]
}

// ---------------------------------------------------------------------------------------------
// Hashing (hashfn.c: hash_bytes, hash_bytes_extended; Jenkins lookup3 mix/final)
// ---------------------------------------------------------------------------------------------

#[inline]
fn mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *a = a.wrapping_sub(*c);
    *a ^= c.rotate_left(4);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a);
    *b ^= a.rotate_left(6);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b);
    *c ^= b.rotate_left(8);
    *b = b.wrapping_add(*a);
    *a = a.wrapping_sub(*c);
    *a ^= c.rotate_left(16);
    *c = c.wrapping_add(*b);
    *b = b.wrapping_sub(*a);
    *b ^= a.rotate_left(19);
    *a = a.wrapping_add(*c);
    *c = c.wrapping_sub(*b);
    *c ^= b.rotate_left(4);
    *b = b.wrapping_add(*a);
}

#[inline]
fn final_mix(a: &mut u32, b: &mut u32, c: &mut u32) {
    *c ^= *b;
    *c = c.wrapping_sub(b.rotate_left(14));
    *a ^= *c;
    *a = a.wrapping_sub(c.rotate_left(11));
    *b ^= *a;
    *b = b.wrapping_sub(a.rotate_left(25));
    *c ^= *b;
    *c = c.wrapping_sub(b.rotate_left(16));
    *a ^= *c;
    *a = a.wrapping_sub(c.rotate_left(4));
    *b ^= *a;
    *b = b.wrapping_sub(a.rotate_left(14));
    *c ^= *b;
    *c = c.wrapping_sub(b.rotate_left(24));
}

/// Little-endian word from up to four bytes (missing bytes are zero).
#[inline]
fn le_word(bytes: &[u8]) -> u32 {
    let mut w = 0u32;
    for (i, &b) in bytes.iter().take(4).enumerate() {
        w |= (b as u32) << (8 * i);
    }
    w
}

/// Shared core of `hash_bytes` and `hash_bytes_extended` (seed 0 means unseeded).
fn hash_core(k: &[u8], seed: u64) -> (u32, u32, u32) {
    let len = k.len() as u32;
    let init = 0x9e37_79b9u32.wrapping_add(len).wrapping_add(3_923_095);
    let (mut a, mut b, mut c) = (init, init, init);
    if seed != 0 {
        a = a.wrapping_add((seed >> 32) as u32);
        b = b.wrapping_add(seed as u32);
        mix(&mut a, &mut b, &mut c);
    }
    let mut rest = k;
    while rest.len() >= 12 {
        a = a.wrapping_add(le_word(&rest[0..4]));
        b = b.wrapping_add(le_word(&rest[4..8]));
        c = c.wrapping_add(le_word(&rest[8..12]));
        mix(&mut a, &mut b, &mut c);
        rest = &rest[12..];
    }
    // Tail: the low byte of `c` is reserved for the length, so bytes 8..11 land shifted left by 8.
    if !rest.is_empty() {
        a = a.wrapping_add(le_word(rest));
    }
    if rest.len() > 4 {
        b = b.wrapping_add(le_word(&rest[4..]));
    }
    if rest.len() > 8 {
        c = c.wrapping_add(le_word(&rest[8..]) << 8);
    }
    final_mix(&mut a, &mut b, &mut c);
    (a, b, c)
}

/// `hash_bytes`, as used by `hashbytea`.
fn hash_bytes(k: &[u8]) -> u32 {
    hash_core(k, 0).2
}

/// `hash_bytes_extended`, as used by `hashbyteaextended`.
fn hash_bytes_extended(k: &[u8], seed: u64) -> u64 {
    let (_, b, c) = hash_core(k, seed);
    ((b as u64) << 32) | c as u64
}

// ---------------------------------------------------------------------------------------------
// Scalar implementations
// ---------------------------------------------------------------------------------------------

pub(super) fn f_octet_length(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let n = arg_bytes(arg(args, 0)?)?.len();
    Ok(Datum::Int4(len_to_i32(n)?))
}

/// SQL-language `bit_length(bytea)` = `octet_length($1) * 8` (int4 arithmetic).
pub(super) fn f_bit_length(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let n = arg_bytes(arg(args, 0)?)?.len();
    let bytes = len_to_i32(n)?;
    let bits = bytes.checked_mul(8).ok_or_else(int_out_of_range)?;
    Ok(Datum::Int4(bits))
}

pub(super) fn f_get_byte(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let n = arg_i32(arg(args, 1)?)?;
    let len = data.len() as i64;
    if n < 0 || n as i64 >= len {
        return Err(index_error(n as i64, len - 1));
    }
    Ok(Datum::Int4(data[n as usize] as i32))
}

pub(super) fn f_set_byte(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let n = arg_i32(arg(args, 1)?)?;
    let new_byte = arg_i32(arg(args, 2)?)?;
    let len = data.len() as i64;
    if n < 0 || n as i64 >= len {
        return Err(index_error(n as i64, len - 1));
    }
    let mut out = data.to_vec();
    // PG stores the int into an unsigned char, so the value is truncated mod 256.
    out[n as usize] = new_byte as u8;
    Ok(Datum::Bytea(out))
}

pub(super) fn f_get_bit(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let n = arg_i64(arg(args, 1)?)?;
    let total = (data.len() as i64).saturating_mul(8);
    if n < 0 || n >= total {
        return Err(index_error(n, total - 1));
    }
    let byte = data[(n / 8) as usize];
    let bit = (byte >> (n % 8)) & 1;
    Ok(Datum::Int4(bit as i32))
}

pub(super) fn f_set_bit(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let n = arg_i64(arg(args, 1)?)?;
    let new_bit = arg_i32(arg(args, 2)?)?;
    let total = (data.len() as i64).saturating_mul(8);
    if n < 0 || n >= total {
        return Err(index_error(n, total - 1));
    }
    if new_bit != 0 && new_bit != 1 {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "new bit must be 0 or 1"));
    }
    let mut out = data.to_vec();
    let byte_no = (n / 8) as usize;
    let mask = 1u8 << (n % 8);
    if new_bit == 0 {
        out[byte_no] &= !mask;
    } else {
        out[byte_no] |= mask;
    }
    Ok(Datum::Bytea(out))
}

pub(super) fn f_overlay(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t1 = arg_bytes(arg(args, 0)?)?;
    let t2 = arg_bytes(arg(args, 1)?)?;
    let sp = arg_i32(arg(args, 2)?)?;
    let sl = arg_i32(arg(args, 3)?)?;
    Ok(Datum::Bytea(overlay_bytes(t1, t2, sp, sl)?))
}

pub(super) fn f_overlay_no_len(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let t1 = arg_bytes(arg(args, 0)?)?;
    let t2 = arg_bytes(arg(args, 1)?)?;
    let sp = arg_i32(arg(args, 2)?)?;
    let sl = len_to_i32(t2.len())?;
    Ok(Datum::Bytea(overlay_bytes(t1, t2, sp, sl)?))
}

pub(super) fn f_substr(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let s = arg_i32(arg(args, 1)?)?;
    let l = arg_i32(arg(args, 2)?)?;
    Ok(Datum::Bytea(substring_bytes(data, s, Some(l))?.to_vec()))
}

pub(super) fn f_substr_no_len(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let s = arg_i32(arg(args, 1)?)?;
    Ok(Datum::Bytea(substring_bytes(data, s, None)?.to_vec()))
}

/// `binary_encode(bytea, text)`.
pub(super) fn f_encode(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let name = arg_text(arg(args, 1)?)?;
    let fmt = find_format(name)?;
    let encoded_len = match fmt {
        BinFormat::Hex => 2 * data.len(),
        BinFormat::Base64 => crate::text::size_limit::base64_encoded_len(data.len()),
        BinFormat::Escape => crate::text::size_limit::escape_encoded_len(data),
    };
    crate::text::size_limit::encode_result_check(encoded_len)?;
    let out = match fmt {
        BinFormat::Hex => format_bytea(data, true)?[2..].to_string(),
        BinFormat::Base64 => base64_encode(data),
        BinFormat::Escape => escape_encode(data),
    };
    Ok(Datum::Text(out))
}

/// `binary_decode(text, text)`.
pub(super) fn f_decode(args: &[Datum], ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_text(arg(args, 0)?)?.as_bytes();
    let name = arg_text(arg(args, 1)?)?;
    let out = match find_format(name)? {
        BinFormat::Hex => hex_decode(data)?,
        BinFormat::Base64 => base64_decode(data)?,
        BinFormat::Escape => escape_decode(&ctx.server_bytes(arg_text(arg(args, 0)?)?))?,
    };
    Ok(Datum::Bytea(out))
}

pub(super) fn f_eq(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(arg_bytes(arg(args, 0)?)? == arg_bytes(arg(args, 1)?)?))
}

pub(super) fn f_ne(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(arg_bytes(arg(args, 0)?)? != arg_bytes(arg(args, 1)?)?))
}

pub(super) fn f_lt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(arg_bytes(arg(args, 0)?)? < arg_bytes(arg(args, 1)?)?))
}

pub(super) fn f_le(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(arg_bytes(arg(args, 0)?)? <= arg_bytes(arg(args, 1)?)?))
}

pub(super) fn f_gt(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(arg_bytes(arg(args, 0)?)? > arg_bytes(arg(args, 1)?)?))
}

pub(super) fn f_ge(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bool(arg_bytes(arg(args, 0)?)? >= arg_bytes(arg(args, 1)?)?))
}

/// `byteacmp`: memcmp over the common prefix (its byte difference, as glibc returns it), then length.
pub(super) fn f_cmp(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_bytes(arg(args, 0)?)?;
    let b = arg_bytes(arg(args, 1)?)?;
    let common = crate::compare::pg_memcmp(a, b);
    if common != 0 {
        return Ok(Datum::Int4(common));
    }
    let r = match a.len().cmp(&b.len()) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    };
    Ok(Datum::Int4(r))
}

/// `bytea_larger`: first argument when it is greater, otherwise the second.
pub(super) fn f_larger(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_bytes(arg(args, 0)?)?;
    let b = arg_bytes(arg(args, 1)?)?;
    let pick_first = a > b;
    Ok(Datum::Bytea(if pick_first { a.to_vec() } else { b.to_vec() }))
}

/// `bytea_smaller`: first argument when it is less, otherwise the second.
pub(super) fn f_smaller(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_bytes(arg(args, 0)?)?;
    let b = arg_bytes(arg(args, 1)?)?;
    let pick_first = a < b;
    Ok(Datum::Bytea(if pick_first { a.to_vec() } else { b.to_vec() }))
}

pub(super) fn f_cat(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let a = arg_bytes(arg(args, 0)?)?;
    let b = arg_bytes(arg(args, 1)?)?;
    crate::text::funcs::check_value_size(a.len() + b.len())?;
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    Ok(Datum::Bytea(out))
}

/// `byteapos(string, substring)`: 1-based position of the first occurrence, 0 when absent,
/// 1 for an empty substring.
pub(super) fn f_pos(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let hay = arg_bytes(arg(args, 0)?)?;
    let needle = arg_bytes(arg(args, 1)?)?;
    if needle.is_empty() {
        return Ok(Datum::Int4(1));
    }
    let pos = hay
        .windows(needle.len())
        .position(|w| w == needle)
        .map_or(0, |p| p as i32 + 1);
    Ok(Datum::Int4(pos))
}

pub(super) fn f_btrim(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = arg_bytes(arg(args, 0)?)?;
    let set = arg_bytes(arg(args, 1)?)?;
    Ok(Datum::Bytea(trim_bytes(s, set, true, true).to_vec()))
}

pub(super) fn f_ltrim(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = arg_bytes(arg(args, 0)?)?;
    let set = arg_bytes(arg(args, 1)?)?;
    Ok(Datum::Bytea(trim_bytes(s, set, true, false).to_vec()))
}

pub(super) fn f_rtrim(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let s = arg_bytes(arg(args, 0)?)?;
    let set = arg_bytes(arg(args, 1)?)?;
    Ok(Datum::Bytea(trim_bytes(s, set, false, true).to_vec()))
}

pub(super) fn f_bit_count(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let n: u64 = data.iter().map(|b| b.count_ones() as u64).sum();
    Ok(Datum::Int8(n as i64))
}

pub(super) fn f_reverse(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let mut out = data.to_vec();
    out.reverse();
    Ok(Datum::Bytea(out))
}

pub(super) fn f_hash(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    Ok(Datum::Int4(hash_bytes(data) as i32))
}

pub(super) fn f_hash_extended(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    let seed = arg_i64(arg(args, 1)?)?;
    Ok(Datum::Int8(hash_bytes_extended(data, seed as u64) as i64))
}

pub(super) fn f_int2_bytea(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bytea(arg_i16(arg(args, 0)?)?.to_be_bytes().to_vec()))
}

pub(super) fn f_int4_bytea(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bytea(arg_i32(arg(args, 0)?)?.to_be_bytes().to_vec()))
}

pub(super) fn f_int8_bytea(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    Ok(Datum::Bytea(arg_i64(arg(args, 0)?)?.to_be_bytes().to_vec()))
}

/// Big-endian unsigned accumulation over at most `width` bytes (PG's `bytea_int*` casts).
pub(super) fn be_accumulate(data: &[u8]) -> u64 {
    data.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64)
}

pub(super) fn f_bytea_int2(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    if data.len() > 2 {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "smallint out of range"));
    }
    Ok(Datum::Int2(be_accumulate(data) as u16 as i16))
}

pub(super) fn f_bytea_int4(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    if data.len() > 4 {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "integer out of range"));
    }
    Ok(Datum::Int4(be_accumulate(data) as u32 as i32))
}

pub(super) fn f_bytea_int8(args: &[Datum], _ctx: &FuncCtx) -> Result<Datum> {
    let data = arg_bytes(arg(args, 0)?)?;
    if data.len() > 8 {
        return Err(PgError::new(SqlState::NUMERIC_VALUE_OUT_OF_RANGE, "bigint out of range"));
    }
    Ok(Datum::Int8(be_accumulate(data) as i64))
}
