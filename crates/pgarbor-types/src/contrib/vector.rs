//! Native Rust `pgvector 0.8` data types, binary wire format, operators, casts, scalar functions,
//! and aggregate transition/final/combine functions.
//!
//! Types (stored as canonical text in `Datum::Text`, matching the other `contrib` types):
//! - `vector`: `[1,2,3]`; binary `u16 BE dim, u16 BE unused=0, [f32 BE; dim]`.
//! - `halfvec`: IEEE-754 `f16` storage; `[1,2,3]`; binary `u16 BE dim, u16 BE unused=0, [u16 BE; dim]`.
//! - `sparsevec`: `{1:1.5,3:2}/5` (1-based text); binary `i32 BE dim, i32 BE nnz, i32 BE unused=0,
//!   [i32 BE; nnz] (0-based), [f32 BE; nnz]`.

use std::cmp::Ordering;

use pgarbor_common::{PgError, Result, SqlState};


#[path = "vector_types.rs"]
mod vector_types;
#[path = "vector_simd.rs"]
mod vector_simd;
#[path = "vector_metrics.rs"]
mod vector_metrics;
#[path = "vector_dispatch.rs"]
mod vector_dispatch;

pub use vector_dispatch::call;
pub use vector_metrics::{
    bit_hamming_bytes, bit_jaccard_bytes, bm25_score, decode_f32_bytes, decode_index_vector,
    encode_f32_bytes, rrf_score, rrf_score_pair, sparse_cosine_distance, sparse_dot, sparse_l1,
    sparse_l2_squared, sparse_norm,
};
pub use vector_simd::{
    dense_cosine_distance, dense_dot, dense_l1, dense_l2, dense_l2_squared, dense_norm,
};
pub use vector_types::{Halfvec, Sparsevec, Vector};

pub const VECTOR_MAX_DIM: usize = 16_000;
pub const HALFVEC_MAX_DIM: usize = 16_000;
pub const SPARSEVEC_MAX_DIM: i32 = 1_000_000_000;
pub const SPARSEVEC_MAX_NNZ: usize = 16_000;
pub const DEFAULT_RRF_K: f64 = 60.0;
pub const DEFAULT_BM25_K1: f64 = 1.2;
pub const DEFAULT_BM25_B: f64 = 0.75;

/// Whether `symbol` is the `typinput` routine of a `pgvector` type (`vector`, `halfvec`,
/// or `sparsevec`).
pub fn is_vector_input(symbol: &str) -> bool {
    matches!(symbol, "vector_in" | "halfvec_in" | "sparsevec_in")
}

/// Display name of the `pgvector` type corresponding to its `typinput` symbol.
fn vector_type_name(input_symbol: &str) -> &'static str {
    match input_symbol {
        "halfvec_in" => "halfvec",
        "sparsevec_in" => "sparsevec",
        _ => "vector",
    }
}

/// Validate and encode a `vector(n)` / `halfvec(n)` / `sparsevec(n)` type modifier.
/// Matches `pgvector 0.8`: `typmod == dim` directly (no `VARHDRSZ` offset).
pub fn vector_typmod_in(input_symbol: &str, mods: &[i32]) -> Result<i32> {
    let ty = vector_type_name(input_symbol);
    let max: i32 = match input_symbol {
        "sparsevec_in" => SPARSEVEC_MAX_DIM,
        _ => VECTOR_MAX_DIM as i32,
    };
    let &[dim] = mods else {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "invalid type modifier"));
    };
    if dim < 1 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("dimensions for type {ty} must be at least 1"),
        ));
    }
    if dim > max {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("dimensions for type {ty} cannot exceed {max}"),
        ));
    }
    Ok(dim)
}

/// Format a `vector` / `halfvec` / `sparsevec` typmod suffix (e.g. `(3)`).
pub fn vector_typmod_out(typmod: i32) -> String {
    if typmod >= 0 { format!("({typmod})") } else { String::new() }
}

/// Verify that `actual` matches an explicit `typmod` dimension (SQLSTATE `22000`).
pub fn check_vector_dim(expected: i32, actual: usize) -> Result<()> {
    if expected >= 0 && actual != expected as usize {
        return Err(data_err(format!("expected {expected} dimensions, not {actual}")));
    }
    Ok(())
}

/// Verify that a canonical text representation of a `vector`, `halfvec`, or `sparsevec` matches
/// `typmod` dimensions without allocating a dense buffer for large `sparsevec` values.
pub fn check_vector_typmod_text(input_symbol: &str, s: &str, typmod: i32) -> Result<()> {
    if typmod < 0 {
        return Ok(());
    }
    let actual = if input_symbol == "sparsevec_in" {
        let (_, dim_s) = s
            .trim()
            .rsplit_once('/')
            .ok_or_else(|| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
        dim_s
            .trim()
            .parse::<i32>()
            .map_err(|_| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?
            as usize
    } else {
        let ty = vector_type_name(input_symbol);
        let inner = s
            .trim()
            .strip_prefix('[')
            .and_then(|rest| rest.strip_suffix(']'))
            .ok_or_else(|| syntax_err(format!("invalid input syntax for type {ty}: \"{s}\"")))?
            .trim();
        if inner.is_empty() {
            0
        } else {
            inner.bytes().filter(|&b| b == b',').count() + 1
        }
    };
    check_vector_dim(typmod, actual)
}

/// Estimate the binary payload size in bytes for a canonical `vector`, `halfvec`, or `sparsevec`
/// text datum (used for `pg_relation_size` on HNSW/IVFFlat indexes).
pub fn indexed_byte_size(text: &str) -> Option<usize> {
    let t = text.trim();
    if let Some(inner) = t.strip_prefix('[').and_then(|r| r.strip_suffix(']')) {
        let inner = inner.trim();
        let dim = if inner.is_empty() { 0 } else { inner.bytes().filter(|&b| b == b',').count() + 1 };
        return Some(4 + dim * 4);
    }
    if let Some((body, _)) = t.rsplit_once('/') {
        let inner = body.trim().strip_prefix('{').and_then(|r| r.strip_suffix('}'))?.trim();
        let nnz = if inner.is_empty() { 0 } else { inner.bytes().filter(|&b| b == b',').count() + 1 };
        return Some(12 + nnz * 8);
    }
    None
}

fn data_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::DATA_EXCEPTION, msg.into())
}

fn syntax_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_TEXT_REPRESENTATION, msg.into())
}

fn limit_err(msg: impl Into<String>) -> PgError {
    PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, msg.into())
}

fn check_f32(v: f32, ty: &str) -> Result<f32> {
    if v.is_nan() {
        return Err(syntax_err(format!("NaN not allowed in {ty}")));
    }
    if v.is_infinite() {
        return Err(syntax_err(format!("infinite value not allowed in {ty}")));
    }
    Ok(if v == 0.0 { 0.0 } else { v })
}

fn check_dim(dim: usize, ty: &str) -> Result<()> {
    if dim < 1 {
        return Err(syntax_err(format!("{ty} must have at least 1 dimension")));
    }
    if dim > VECTOR_MAX_DIM {
        return Err(limit_err(format!("{ty} cannot have more than {VECTOR_MAX_DIM} dimensions")));
    }
    Ok(())
}

fn check_same_dim(a: usize, b: usize, ty: &str) -> Result<()> {
    if a != b {
        return Err(data_err(format!("different {ty} dimensions {a} and {b}")));
    }
    Ok(())
}

/// Format an `f32` in pgvector's canonical shortest form, normalizing `-0.0` to `0`.
fn fmt_f32(v: f32) -> String {
    let v = if v == 0.0 { 0.0f32 } else { v };
    format!("{v}")
}

/// Convert IEEE-754 binary16 (`u16`) to `f32` in pure Rust.
pub fn f16_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exp = ((bits >> 10) & 0x1F) as i32;
    let mant = (bits & 0x03FF) as u32;

    let out = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            // Subnormal: normalize mantissa
            let mut m = mant;
            let mut e = -14i32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            m &= 0x03FF;
            sign | (((e + 127) as u32) << 23) | (m << 13)
        }
    } else if exp == 0x1F {
        // Inf or NaN
        sign | 0x7F80_0000 | (mant << 13)
    } else {
        // Normal
        sign | (((exp - 15 + 127) as u32) << 23) | (mant << 13)
    };
    f32::from_bits(out)
}

/// Convert `f32` to IEEE-754 binary16 (`u16`) using round-to-nearest-even.
/// Rejects NaN and infinity (including overflow to infinity).
pub fn f32_to_f16(v: f32) -> Result<u16> {
    if v.is_nan() {
        return Err(syntax_err("NaN not allowed in halfvec"));
    }
    if v.is_infinite() {
        return Err(syntax_err("infinite value not allowed in halfvec"));
    }
    if v == 0.0 {
        return Ok(0);
    }
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exp = ((bits >> 23) & 0xFF) as i32 - 127;
    let mant = bits & 0x007F_FFFF;

    let result = if exp > 15 {
        return Err(syntax_err("infinite value not allowed in halfvec"));
    } else if exp >= -14 {
        let half_exp = (exp + 15) as u32;
        let round_bit = 1u32 << 12;
        let rem = mant & 0x1FFF;
        let mut half_mant = mant >> 13;
        if rem > round_bit || (rem == round_bit && (half_mant & 1) != 0) {
            half_mant += 1;
            if half_mant == 0x0400 {
                let next_exp = half_exp + 1;
                if next_exp >= 0x1F {
                    return Err(syntax_err("infinite value not allowed in halfvec"));
                }
                return Ok(sign | ((next_exp as u16) << 10));
            }
        }
        sign | ((half_exp as u16) << 10) | (half_mant as u16)
    } else if exp >= -25 {
        // Subnormal or rounds to smallest subnormal / zero.
        let shift = (-14 - exp) as u32;
        let full_mant = 0x0080_0000u32 | mant;
        let total_shift = shift + 13;
        let half_mask = (1u32 << total_shift) - 1;
        let round_bit = 1u32 << (total_shift - 1);
        let rem = full_mant & half_mask;
        let mut half_mant = full_mant >> total_shift;
        if rem > round_bit || (rem == round_bit && (half_mant & 1) != 0) {
            half_mant += 1;
        }
        sign | (half_mant as u16)
    } else {
        0
    };
    // Normalize -0.0 to +0.0
    Ok(if result.trailing_zeros() >= 15 { 0 } else { result })
}

/// Convert `f32` to `u16` half-precision checking for NaN/Inf.
fn f32_to_f16_bits_checked(bits: u16) -> Result<u16> {
    let exp = (bits >> 10) & 0x1F;
    let mant = bits & 0x03FF;
    if exp == 0x1F {
        if mant != 0 {
            return Err(syntax_err("NaN not allowed in halfvec"));
        }
        return Err(syntax_err("infinite value not allowed in halfvec"));
    }
    Ok(if bits.trailing_zeros() >= 15 { 0 } else { bits })
}

/// Parse a bracketed list of floats `[1,2,3]` shared by `vector` and `halfvec`.
fn parse_bracket_floats(s: &str, ty: &str) -> Result<Vec<f32>> {
    let trimmed = s.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .ok_or_else(|| syntax_err(format!("invalid input syntax for type {ty}: \"{s}\"")))?;
    let inner = inner.trim();
    if inner.is_empty() {
        return Err(syntax_err(format!("{ty} must have at least 1 dimension")));
    }
    let est = inner.bytes().filter(|&b| b == b',').count().saturating_add(1).min(VECTOR_MAX_DIM);
    let mut out = Vec::with_capacity(est);
    for part in inner.split(',') {
        let tok = part.trim();
        if tok.is_empty() {
            return Err(syntax_err(format!("invalid input syntax for type {ty}: \"{s}\"")));
        }
        let v: f32 = tok
            .parse::<f32>()
            .map_err(|_| syntax_err(format!("invalid input syntax for type {ty}: \"{s}\"")))?;
        if v.is_nan() {
            return Err(syntax_err(format!("NaN not allowed in {ty}")));
        }
        if v.is_infinite() {
            return Err(syntax_err(format!("infinite value not allowed in {ty}")));
        }
        if out.len() >= VECTOR_MAX_DIM {
            return Err(limit_err(format!("{ty} cannot have more than {VECTOR_MAX_DIM} dimensions")));
        }
        out.push(if v == 0.0 { 0.0 } else { v });
    }
    Ok(out)
}

/// Order-preserving big-endian bytes for an `f32` (with `-0.0` normalized to `+0.0`).
fn f32_sort_bytes(v: f32) -> [u8; 4] {
    let bits = (if v == 0.0 { 0.0f32 } else { v }).to_bits();
    let key = if (bits & 0x8000_0000) != 0 { !bits } else { bits ^ 0x8000_0000 };
    key.to_be_bytes()
}

/// Order-preserving comparison of two `f32` slices.
fn cmp_f32_slices(a: &[f32], b: &[f32]) -> Ordering {
    for (x, y) in a.iter().zip(b.iter()) {
        let ord = x.total_cmp(y);
        // Treat -0.0 and +0.0 as equal.
        if *x == 0.0 && *y == 0.0 {
            continue;
        }
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

#[cfg(test)]
#[path = "vector_tests.rs"]
mod tests;
