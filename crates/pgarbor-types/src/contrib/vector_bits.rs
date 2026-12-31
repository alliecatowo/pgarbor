//! Bit distances, quantization, array/numeric extraction, and aggregate helpers for `pgvector`.

use pgarbor_common::PgError;

use super::super::super::{arg, array_of};
use super::super::{check_f32, check_same_dim, data_err, syntax_err};
use super::Result;
use crate::array::Array;
use crate::datum::{BitString, Datum};
use crate::numeric::Numeric;
use crate::oids;

// ---------------------------------------------------------------------------------------------
// Bit distances & quantization
// ---------------------------------------------------------------------------------------------

pub(in super::super) fn bits_arg(args: &[Datum], i: usize) -> Result<&BitString> {
    match arg(args, i)? {
        Datum::Bits(b) => Ok(b),
        _ => Err(PgError::internal("extension function argument is not a bit string")),
    }
}

/// Exact Hamming distance over bit-packed MSB-first byte slices of length `bit_len` bits.
/// Unused trailing bits in the final byte are masked out before counting.
/// Uses a 4x64-bit word `u64::count_ones()` fast path (endian-independent) with safe tail handling.
pub fn bit_hamming_bytes(a: &[u8], b: &[u8], bit_len: u32) -> f64 {
    let nbytes = (bit_len as usize).div_ceil(8);
    if nbytes == 0 || a.len() < nbytes || b.len() < nbytes {
        return if nbytes == 0 { 0.0 } else { f64::INFINITY };
    }
    let a = &a[..nbytes];
    let b = &b[..nbytes];
    let rem_bits = (bit_len % 8) as usize;
    let last_mask = if rem_bits == 0 { 0xFFu8 } else { 0xFFu8 << (8 - rem_bits) };
    let full = if rem_bits == 0 { nbytes } else { nbytes - 1 };

    let (mut d0, mut d1, mut d2, mut d3) = (0u64, 0u64, 0u64, 0u64);
    let mut ac32 = a[..full].chunks_exact(32);
    let mut bc32 = b[..full].chunks_exact(32);
    for (xa, xb) in ac32.by_ref().zip(bc32.by_ref()) {
        d0 += (u64::from_ne_bytes([xa[0], xa[1], xa[2], xa[3], xa[4], xa[5], xa[6], xa[7]])
            ^ u64::from_ne_bytes([xb[0], xb[1], xb[2], xb[3], xb[4], xb[5], xb[6], xb[7]]))
            .count_ones() as u64;
        d1 += (u64::from_ne_bytes([xa[8], xa[9], xa[10], xa[11], xa[12], xa[13], xa[14], xa[15]])
            ^ u64::from_ne_bytes([xb[8], xb[9], xb[10], xb[11], xb[12], xb[13], xb[14], xb[15]]))
            .count_ones() as u64;
        d2 += (u64::from_ne_bytes([xa[16], xa[17], xa[18], xa[19], xa[20], xa[21], xa[22], xa[23]])
            ^ u64::from_ne_bytes([xb[16], xb[17], xb[18], xb[19], xb[20], xb[21], xb[22], xb[23]]))
            .count_ones() as u64;
        d3 += (u64::from_ne_bytes([xa[24], xa[25], xa[26], xa[27], xa[28], xa[29], xa[30], xa[31]])
            ^ u64::from_ne_bytes([xb[24], xb[25], xb[26], xb[27], xb[28], xb[29], xb[30], xb[31]]))
            .count_ones() as u64;
    }
    let mut dist = (d0 + d1) + (d2 + d3);
    let mut ac8 = ac32.remainder().chunks_exact(8);
    let mut bc8 = bc32.remainder().chunks_exact(8);
    for (xa, xb) in ac8.by_ref().zip(bc8.by_ref()) {
        let wa = u64::from_ne_bytes([xa[0], xa[1], xa[2], xa[3], xa[4], xa[5], xa[6], xa[7]]);
        let wb = u64::from_ne_bytes([xb[0], xb[1], xb[2], xb[3], xb[4], xb[5], xb[6], xb[7]]);
        dist += (wa ^ wb).count_ones() as u64;
    }
    for (&xa, &xb) in ac8.remainder().iter().zip(bc8.remainder().iter()) {
        dist += (xa ^ xb).count_ones() as u64;
    }
    if rem_bits != 0 {
        dist += ((a[full] ^ b[full]) & last_mask).count_ones() as u64;
    }
    dist as f64
}

/// Exact Jaccard distance (`1 - |A ∩ B| / |A ∪ B|`) over bit-packed MSB-first byte slices of
/// length `bit_len` bits. Returns `0.0` when both bit strings are all zeros.
/// Uses a 4x64-bit word `u64::count_ones()` fast path (endian-independent) with safe tail handling.
pub fn bit_jaccard_bytes(a: &[u8], b: &[u8], bit_len: u32) -> f64 {
    let nbytes = (bit_len as usize).div_ceil(8);
    if nbytes == 0 || a.len() < nbytes || b.len() < nbytes {
        return if nbytes == 0 { 0.0 } else { f64::INFINITY };
    }
    let a = &a[..nbytes];
    let b = &b[..nbytes];
    let rem_bits = (bit_len % 8) as usize;
    let last_mask = if rem_bits == 0 { 0xFFu8 } else { 0xFFu8 << (8 - rem_bits) };
    let full = if rem_bits == 0 { nbytes } else { nbytes - 1 };

    let (mut i0, mut i1, mut i2, mut i3) = (0u64, 0u64, 0u64, 0u64);
    let (mut u0, mut u1, mut u2, mut u3) = (0u64, 0u64, 0u64, 0u64);
    let mut ac32 = a[..full].chunks_exact(32);
    let mut bc32 = b[..full].chunks_exact(32);
    for (xa, xb) in ac32.by_ref().zip(bc32.by_ref()) {
        let a0 = u64::from_ne_bytes([xa[0], xa[1], xa[2], xa[3], xa[4], xa[5], xa[6], xa[7]]);
        let b0 = u64::from_ne_bytes([xb[0], xb[1], xb[2], xb[3], xb[4], xb[5], xb[6], xb[7]]);
        let a1 = u64::from_ne_bytes([xa[8], xa[9], xa[10], xa[11], xa[12], xa[13], xa[14], xa[15]]);
        let b1 = u64::from_ne_bytes([xb[8], xb[9], xb[10], xb[11], xb[12], xb[13], xb[14], xb[15]]);
        let a2 = u64::from_ne_bytes([xa[16], xa[17], xa[18], xa[19], xa[20], xa[21], xa[22], xa[23]]);
        let b2 = u64::from_ne_bytes([xb[16], xb[17], xb[18], xb[19], xb[20], xb[21], xb[22], xb[23]]);
        let a3 = u64::from_ne_bytes([xa[24], xa[25], xa[26], xa[27], xa[28], xa[29], xa[30], xa[31]]);
        let b3 = u64::from_ne_bytes([xb[24], xb[25], xb[26], xb[27], xb[28], xb[29], xb[30], xb[31]]);
        i0 += (a0 & b0).count_ones() as u64;
        u0 += (a0 | b0).count_ones() as u64;
        i1 += (a1 & b1).count_ones() as u64;
        u1 += (a1 | b1).count_ones() as u64;
        i2 += (a2 & b2).count_ones() as u64;
        u2 += (a2 | b2).count_ones() as u64;
        i3 += (a3 & b3).count_ones() as u64;
        u3 += (a3 | b3).count_ones() as u64;
    }
    let mut inter = (i0 + i1) + (i2 + i3);
    let mut union = (u0 + u1) + (u2 + u3);
    let mut ac8 = ac32.remainder().chunks_exact(8);
    let mut bc8 = bc32.remainder().chunks_exact(8);
    for (xa, xb) in ac8.by_ref().zip(bc8.by_ref()) {
        let wa = u64::from_ne_bytes([xa[0], xa[1], xa[2], xa[3], xa[4], xa[5], xa[6], xa[7]]);
        let wb = u64::from_ne_bytes([xb[0], xb[1], xb[2], xb[3], xb[4], xb[5], xb[6], xb[7]]);
        inter += (wa & wb).count_ones() as u64;
        union += (wa | wb).count_ones() as u64;
    }
    for (&xa, &xb) in ac8.remainder().iter().zip(bc8.remainder().iter()) {
        inter += (xa & xb).count_ones() as u64;
        union += (xa | xb).count_ones() as u64;
    }
    if rem_bits != 0 {
        let xa = a[full] & last_mask;
        let xb = b[full] & last_mask;
        inter += (xa & xb).count_ones() as u64;
        union += (xa | xb).count_ones() as u64;
    }
    if union == 0 {
        return 0.0;
    }
    1.0 - (inter as f64) / (union as f64)
}

pub(in super::super) fn hamming(a: &BitString, b: &BitString) -> Result<f64> {
    if a.len() != b.len() {
        return Err(data_err(format!("different bit lengths {} and {}", a.len(), b.len())));
    }
    Ok(bit_hamming_bytes(a.bytes(), b.bytes(), a.len()))
}

pub(in super::super) fn jaccard(a: &BitString, b: &BitString) -> Result<f64> {
    if a.len() != b.len() {
        return Err(data_err(format!("different bit lengths {} and {}", a.len(), b.len())));
    }
    Ok(bit_jaccard_bytes(a.bytes(), b.bytes(), a.len()))
}

pub(in super::super) fn binary_quantize_f32(data: &[f32]) -> Result<Datum> {
    let mut bs = BitString::zeroed(data.len() as u32)?;
    for (i, &v) in data.iter().enumerate() {
        if v > 0.0 {
            bs.set(i as u32, true);
        }
    }
    Ok(Datum::Bits(bs))
}

// ---------------------------------------------------------------------------------------------
// Array / Numeric extraction helpers
// ---------------------------------------------------------------------------------------------

fn numeric_to_f32(n: &Numeric) -> Result<f32> {
    let v = crate::numeric::funcs::to_f64(n)? as f32;
    check_f32(v, "vector")
}

pub(in super::super) fn array_to_f32s(arr: &Array) -> Result<Vec<f32>> {
    if arr.dims.len() > 1 {
        return Err(data_err("array must be 1-D"));
    }
    let mut out = Vec::with_capacity(arr.items.len());
    for item in &arr.items {
        let v = match item {
            Datum::Null => return Err(data_err("array must not contain nulls")),
            Datum::Float4(x) => *x,
            Datum::Float8(x) => *x as f32,
            Datum::Int4(x) => *x as f32,
            Datum::Int2(x) => *x as f32,
            Datum::Int8(x) => *x as f32,
            Datum::Numeric(n) => numeric_to_f32(n)?,
            _ => return Err(PgError::internal("unsupported array element type for vector cast")),
        };
        out.push(check_f32(v, "vector")?);
    }
    Ok(out)
}

pub(in super::super) fn subvector_slice(data: &[f32], start_1: i32, count: i32, ty: &str) -> Result<Vec<f32>> {
    if count < 1 {
        return Err(syntax_err(format!("{ty} must have at least 1 dimension")));
    }
    let len = data.len() as i64;
    let start_i = i64::from(start_1);
    let end_excl = (start_i + i64::from(count)).min(len + 1);
    let start = start_i.max(1);
    if start > len || start >= end_excl {
        return Err(data_err(format!("{ty} must have at least 1 dimension")));
    }
    Ok(data[(start - 1) as usize..(end_excl - 1) as usize].to_vec())
}

// ---------------------------------------------------------------------------------------------
// Aggregate helpers (`float8[]` state = `[count, sum_0, sum_1, ...]`)
// ---------------------------------------------------------------------------------------------

fn float8_array_to_vec(arr: &Array) -> Result<Vec<f64>> {
    let mut out = Vec::with_capacity(arr.items.len());
    for item in &arr.items {
        match item {
            Datum::Float8(v) => out.push(*v),
            _ => return Err(PgError::internal("vector_accum state must be float8[]")),
        }
    }
    Ok(out)
}

fn vec_to_float8_array(vals: Vec<f64>) -> Datum {
    array_of(oids::FLOAT8, vals.into_iter().map(Datum::Float8).collect())
}

pub(in super::super) fn accum_f32(state: &Array, data: &[f32]) -> Result<Datum> {
    let mut s = float8_array_to_vec(state)?;
    if s.is_empty() || (s.len() == 1 && s[0] == 0.0) {
        s = Vec::with_capacity(1 + data.len());
        s.push(1.0);
        for &v in data {
            s.push(f64::from(v));
        }
    } else {
        check_same_dim(s.len() - 1, data.len(), "vector")?;
        s[0] += 1.0;
        for (acc, &v) in s[1..].iter_mut().zip(data.iter()) {
            *acc += f64::from(v);
        }
    }
    Ok(vec_to_float8_array(s))
}

pub(in super::super) fn combine_state(a: &Array, b: &Array) -> Result<Datum> {
    let mut sa = float8_array_to_vec(a)?;
    let sb = float8_array_to_vec(b)?;
    if sa.is_empty() || (sa.len() == 1 && sa[0] == 0.0) {
        return Ok(vec_to_float8_array(sb));
    }
    if sb.is_empty() || (sb.len() == 1 && sb[0] == 0.0) {
        return Ok(vec_to_float8_array(sa));
    }
    check_same_dim(sa.len() - 1, sb.len() - 1, "vector")?;
    for (x, &y) in sa.iter_mut().zip(sb.iter()) {
        *x += y;
    }
    Ok(vec_to_float8_array(sa))
}

pub(in super::super) fn avg_from_state(state: &Array) -> Result<Option<Vec<f32>>> {
    let s = float8_array_to_vec(state)?;
    if s.len() <= 1 || s[0] == 0.0 {
        return Ok(None);
    }
    let count = s[0];
    let mut out = Vec::with_capacity(s.len() - 1);
    for &sum in &s[1..] {
        out.push(check_f32((sum / count) as f32, "vector")?);
    }
    Ok(Some(out))
}
