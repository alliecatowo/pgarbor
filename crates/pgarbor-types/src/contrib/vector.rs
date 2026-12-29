//! Native Rust `pgvector 0.8` data types, binary wire format, operators, casts, scalar functions,
//! and aggregate transition/final/combine functions.
//!
//! Types (stored as canonical text in `Datum::Text`, matching the other `contrib` types):
//! - `vector`: `[1,2,3]`; binary `u16 BE dim, u16 BE unused=0, [f32 BE; dim]`.
//! - `halfvec`: IEEE-754 `f16` storage; `[1,2,3]`; binary `u16 BE dim, u16 BE unused=0, [u16 BE; dim]`.
//! - `sparsevec`: `{1:1.5,3:2}/5` (1-based text); binary `i32 BE dim, i32 BE nnz, i32 BE unused=0,
//!   [i32 BE; nnz] (0-based), [f32 BE; nnz]`.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use pgarbor_common::{PgError, Result, SqlState};

use super::{arg, array, array_of, comparison, int4, scalar, text, Output};
use crate::array::Array;
use crate::datum::{BitString, Datum};
use crate::numeric::Numeric;
use crate::oids;
use crate::tsearch::query::{Node as TsQueryNode, Operand as TsQueryOperand, TsQuery};
use crate::tsearch::vector::{weight_of as tsv_weight_of, TsVector};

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
    Ok(if (result & 0x7FFF) == 0 { 0 } else { result })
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
    Ok(if (bits & 0x7FFF) == 0 { 0 } else { bits })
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

// ---------------------------------------------------------------------------------------------
// Vector
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Vector {
    pub data: Vec<f32>,
}

impl Vector {
    pub fn new(data: Vec<f32>) -> Result<Self> {
        check_dim(data.len(), "vector")?;
        let mut clean = Vec::with_capacity(data.len());
        for v in data {
            clean.push(check_f32(v, "vector")?);
        }
        Ok(Self { data: clean })
    }

    pub fn parse(s: &str) -> Result<Self> {
        let data = parse_bracket_floats(s, "vector")?;
        check_dim(data.len(), "vector")?;
        Ok(Self { data })
    }

    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.data.len() * 6 + 2);
        out.push('[');
        for (i, &v) in self.data.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&fmt_f32(v));
        }
        out.push(']');
        out
    }

    /// Binary wire format: `u16 BE dim, u16 BE unused=0, [f32 BE; dim]`.
    pub fn send(&self) -> Vec<u8> {
        let dim = self.data.len() as u16;
        let mut buf = Vec::with_capacity(4 + self.data.len() * 4);
        buf.extend_from_slice(&dim.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        for &v in &self.data {
            let v = if v == 0.0 { 0.0f32 } else { v };
            buf.extend_from_slice(&v.to_be_bytes());
        }
        buf
    }

    pub fn receive(buf: &[u8]) -> Result<Self> {
        if buf.len() < 4 {
            return Err(PgError::new(SqlState(*b"08P01"), "no data left in message"));
        }
        let dim = u16::from_be_bytes([buf[0], buf[1]]) as usize;
        let unused = u16::from_be_bytes([buf[2], buf[3]]);
        if unused != 0 {
            return Err(data_err("expected unused to be 0, not non-zero"));
        }
        check_dim(dim, "vector")?;
        let expected = 4 + dim * 4;
        if buf.len() != expected {
            return Err(PgError::new(SqlState(*b"08P01"), "incorrect binary data format"));
        }
        let mut data = Vec::with_capacity(dim);
        for i in 0..dim {
            let off = 4 + i * 4;
            let v = f32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            data.push(check_f32(v, "vector")?);
        }
        Ok(Self { data })
    }

    pub fn compare(&self, other: &Self) -> Ordering {
        cmp_f32_slices(&self.data, &other.data)
    }

    pub fn sort_key(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len() * 4);
        for &v in &self.data {
            out.extend_from_slice(&f32_sort_bytes(v));
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Halfvec
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Halfvec {
    pub data: Vec<u16>,
}

impl Halfvec {
    pub fn from_f32_slice(values: &[f32]) -> Result<Self> {
        check_dim(values.len(), "halfvec")?;
        let mut data = Vec::with_capacity(values.len());
        for &v in values {
            data.push(f32_to_f16(v)?);
        }
        Ok(Self { data })
    }

    pub fn to_f32_vec(&self) -> Vec<f32> {
        self.data.iter().map(|&b| f16_to_f32(b)).collect()
    }

    pub fn parse(s: &str) -> Result<Self> {
        let values = parse_bracket_floats(s, "halfvec")?;
        Self::from_f32_slice(&values)
    }

    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.data.len() * 6 + 2);
        out.push('[');
        for (i, &b) in self.data.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&fmt_f32(f16_to_f32(b)));
        }
        out.push(']');
        out
    }

    /// Binary wire format: `u16 BE dim, u16 BE unused=0, [u16 BE (f16 bits); dim]`.
    pub fn send(&self) -> Vec<u8> {
        let dim = self.data.len() as u16;
        let mut buf = Vec::with_capacity(4 + self.data.len() * 2);
        buf.extend_from_slice(&dim.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        for &b in &self.data {
            buf.extend_from_slice(&b.to_be_bytes());
        }
        buf
    }

    pub fn receive(buf: &[u8]) -> Result<Self> {
        if buf.len() < 4 {
            return Err(PgError::new(SqlState(*b"08P01"), "no data left in message"));
        }
        let dim = u16::from_be_bytes([buf[0], buf[1]]) as usize;
        let unused = u16::from_be_bytes([buf[2], buf[3]]);
        if unused != 0 {
            return Err(data_err("expected unused to be 0, not non-zero"));
        }
        check_dim(dim, "halfvec")?;
        let expected = 4 + dim * 2;
        if buf.len() != expected {
            return Err(PgError::new(SqlState(*b"08P01"), "incorrect binary data format"));
        }
        let mut data = Vec::with_capacity(dim);
        for i in 0..dim {
            let off = 4 + i * 2;
            let b = u16::from_be_bytes([buf[off], buf[off + 1]]);
            data.push(f32_to_f16_bits_checked(b)?);
        }
        Ok(Self { data })
    }

    pub fn compare(&self, other: &Self) -> Ordering {
        let a = self.to_f32_vec();
        let b = other.to_f32_vec();
        cmp_f32_slices(&a, &b)
    }

    pub fn sort_key(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len() * 4);
        for &b in &self.data {
            out.extend_from_slice(&f32_sort_bytes(f16_to_f32(b)));
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Sparsevec
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub struct Sparsevec {
    pub dim: i32,
    /// Strictly ascending 0-based indices `< dim`.
    pub indices: Vec<i32>,
    /// Non-zero finite values aligned with `indices`.
    pub values: Vec<f32>,
}

impl Sparsevec {
    pub fn from_dense(values: &[f32]) -> Result<Self> {
        if values.is_empty() {
            return Err(syntax_err("sparsevec must have at least 1 dimension"));
        }
        let dim = i32::try_from(values.len()).map_err(|_| limit_err("sparsevec dim overflow"))?;
        if dim > SPARSEVEC_MAX_DIM {
            return Err(limit_err(format!("sparsevec cannot have more than {SPARSEVEC_MAX_DIM} dimensions")));
        }
        let mut indices = Vec::new();
        let mut vals = Vec::new();
        for (i, &raw) in values.iter().enumerate() {
            let v = check_f32(raw, "sparsevec")?;
            if v != 0.0 {
                if vals.len() >= SPARSEVEC_MAX_NNZ {
                    return Err(limit_err(format!("sparsevec cannot have more than {SPARSEVEC_MAX_NNZ} non-zero elements")));
                }
                indices.push(i as i32);
                vals.push(v);
            }
        }
        Ok(Self { dim, indices, values: vals })
    }

    pub fn to_dense(&self) -> Result<Vec<f32>> {
        let dim = usize::try_from(self.dim).map_err(|_| data_err("invalid sparsevec dimension"))?;
        check_dim(dim, "vector")?;
        let mut dense = vec![0.0f32; dim];
        for (&idx, &v) in self.indices.iter().zip(self.values.iter()) {
            let i = usize::try_from(idx).map_err(|_| data_err("invalid sparsevec index"))?;
            if i >= dim {
                return Err(data_err("sparsevec index out of bounds"));
            }
            dense[i] = v;
        }
        Ok(dense)
    }

    /// Parse `{1:1.5,3:2}/5` (1-based indices in text).
    pub fn parse(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let (body, dim_str) = trimmed
            .rsplit_once('/')
            .ok_or_else(|| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
        let dim: i32 = dim_str
            .trim()
            .parse()
            .map_err(|_| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
        if dim < 1 {
            return Err(syntax_err("sparsevec must have at least 1 dimension"));
        }
        if dim > SPARSEVEC_MAX_DIM {
            return Err(limit_err(format!("sparsevec cannot have more than {SPARSEVEC_MAX_DIM} dimensions")));
        }
        let inner = body
            .trim()
            .strip_prefix('{')
            .and_then(|rest| rest.strip_suffix('}'))
            .ok_or_else(|| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
        let inner = inner.trim();
        let mut entries: BTreeMap<i32, f32> = BTreeMap::new();
        if !inner.is_empty() {
            for pair in inner.split(',') {
                let (idx_s, val_s) = pair
                    .split_once(':')
                    .ok_or_else(|| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
                let idx_1: i32 = idx_s
                    .trim()
                    .parse()
                    .map_err(|_| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
                if idx_1 < 1 || idx_1 > dim {
                    return Err(syntax_err(format!("sparsevec index out of bounds: {idx_1}")));
                }
                let idx_0 = idx_1 - 1;
                if entries.contains_key(&idx_0) {
                    return Err(syntax_err(format!("duplicate index in sparsevec: {idx_1}")));
                }
                let raw: f32 = val_s
                    .trim()
                    .parse::<f64>()
                    .map(|x| x as f32)
                    .map_err(|_| syntax_err(format!("invalid input syntax for type sparsevec: \"{s}\"")))?;
                let v = check_f32(raw, "sparsevec")?;
                if v != 0.0 {
                    if entries.len() >= SPARSEVEC_MAX_NNZ {
                        return Err(limit_err(format!("sparsevec cannot have more than {SPARSEVEC_MAX_NNZ} non-zero elements")));
                    }
                    entries.insert(idx_0, v);
                }
            }
        }
        let mut indices = Vec::with_capacity(entries.len());
        let mut values = Vec::with_capacity(entries.len());
        for (k, v) in entries {
            indices.push(k);
            values.push(v);
        }
        Ok(Self { dim, indices, values })
    }

    pub fn to_text(&self) -> String {
        let mut out = String::with_capacity(self.indices.len() * 10 + 8);
        out.push('{');
        for (i, (&idx, &v)) in self.indices.iter().zip(self.values.iter()).enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&(idx + 1).to_string());
            out.push(':');
            out.push_str(&fmt_f32(v));
        }
        out.push_str("}/");
        out.push_str(&self.dim.to_string());
        out
    }

    /// Binary wire format: `i32 BE dim, i32 BE nnz, i32 BE unused=0, [i32 BE; nnz] (0-based), [f32 BE; nnz]`.
    pub fn send(&self) -> Vec<u8> {
        let nnz = self.indices.len() as i32;
        let mut buf = Vec::with_capacity(12 + self.indices.len() * 8);
        buf.extend_from_slice(&self.dim.to_be_bytes());
        buf.extend_from_slice(&nnz.to_be_bytes());
        buf.extend_from_slice(&0i32.to_be_bytes());
        for &idx in &self.indices {
            buf.extend_from_slice(&idx.to_be_bytes());
        }
        for &v in &self.values {
            let v = if v == 0.0 { 0.0f32 } else { v };
            buf.extend_from_slice(&v.to_be_bytes());
        }
        buf
    }

    pub fn receive(buf: &[u8]) -> Result<Self> {
        if buf.len() < 12 {
            return Err(PgError::new(SqlState(*b"08P01"), "no data left in message"));
        }
        let dim = i32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let nnz_i32 = i32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let unused = i32::from_be_bytes([buf[8], buf[9], buf[10], buf[11]]);
        if unused != 0 {
            return Err(data_err("expected unused to be 0, not non-zero"));
        }
        if dim < 1 {
            return Err(syntax_err("sparsevec must have at least 1 dimension"));
        }
        if dim > SPARSEVEC_MAX_DIM {
            return Err(limit_err(format!("sparsevec cannot have more than {SPARSEVEC_MAX_DIM} dimensions")));
        }
        if nnz_i32 < 0 {
            return Err(syntax_err("sparsevec cannot have negative non-zero elements"));
        }
        let nnz = nnz_i32 as usize;
        if nnz > SPARSEVEC_MAX_NNZ {
            return Err(limit_err(format!("sparsevec cannot have more than {SPARSEVEC_MAX_NNZ} non-zero elements")));
        }
        if nnz_i32 > dim {
            return Err(syntax_err("sparsevec cannot have more non-zero elements than dimensions"));
        }
        let expected = 12 + nnz * 8;
        if buf.len() != expected {
            return Err(PgError::new(SqlState(*b"08P01"), "incorrect binary data format"));
        }
        let mut indices = Vec::with_capacity(nnz);
        let mut prev = -1i32;
        for i in 0..nnz {
            let off = 12 + i * 4;
            let idx = i32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            if idx < 0 || idx >= dim {
                return Err(data_err("sparsevec index out of bounds"));
            }
            if idx <= prev {
                return Err(data_err("sparsevec indices must be in ascending order"));
            }
            prev = idx;
            indices.push(idx);
        }
        let val_base = 12 + nnz * 4;
        let mut values = Vec::with_capacity(nnz);
        for i in 0..nnz {
            let off = val_base + i * 4;
            let raw = f32::from_be_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]);
            let v = check_f32(raw, "sparsevec")?;
            if v == 0.0 {
                return Err(data_err("sparsevec cannot contain zero values"));
            }
            values.push(v);
        }
        Ok(Self { dim, indices, values })
    }

    pub fn compare(&self, other: &Self) -> Ordering {
        if self.dim != other.dim {
            return self.dim.cmp(&other.dim);
        }
        let (mut i, mut j) = (0usize, 0usize);
        while i < self.indices.len() && j < other.indices.len() {
            let (ia, ib) = (self.indices[i], other.indices[j]);
            match ia.cmp(&ib) {
                Ordering::Less => {
                    let ord = self.values[i].total_cmp(&0.0);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    i += 1;
                }
                Ordering::Greater => {
                    let ord = 0.0f32.total_cmp(&other.values[j]);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    j += 1;
                }
                Ordering::Equal => {
                    let ord = self.values[i].total_cmp(&other.values[j]);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                    i += 1;
                    j += 1;
                }
            }
        }
        if i < self.indices.len() {
            return self.values[i].total_cmp(&0.0);
        }
        if j < other.indices.len() {
            return 0.0f32.total_cmp(&other.values[j]);
        }
        Ordering::Equal
    }
}

// ---------------------------------------------------------------------------------------------
// Distance math (dense & sparse) — NEON / AVX2+FMA f64 SIMD with safe scalar fallback
// ---------------------------------------------------------------------------------------------

#[inline]
fn dense_l2_squared_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        let d0 = f64::from(x[0]) - f64::from(y[0]);
        let d1 = f64::from(x[1]) - f64::from(y[1]);
        let d2 = f64::from(x[2]) - f64::from(y[2]);
        let d3 = f64::from(x[3]) - f64::from(y[3]);
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut rem = 0.0f64;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        let d = f64::from(x) - f64::from(y);
        rem += d * d;
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
fn dense_dot_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += f64::from(x[0]) * f64::from(y[0]);
        s1 += f64::from(x[1]) * f64::from(y[1]);
        s2 += f64::from(x[2]) * f64::from(y[2]);
        s3 += f64::from(x[3]) * f64::from(y[3]);
    }
    let mut rem = 0.0f64;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += f64::from(x) * f64::from(y);
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
fn finalize_cosine(dot: f64, na: f64, nb: f64) -> f64 {
    let denom = (na * nb).sqrt();
    if denom == 0.0 {
        return f64::NAN;
    }
    let sim = (dot / denom).clamp(-1.0, 1.0);
    1.0 - sim
}

#[inline]
fn dense_cosine_parts_scalar(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let (mut d0, mut d1, mut d2, mut d3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let (mut a0, mut a1, mut a2, mut a3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let (mut b0, mut b1, mut b2, mut b3) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        let (x0, y0) = (f64::from(x[0]), f64::from(y[0]));
        let (x1, y1) = (f64::from(x[1]), f64::from(y[1]));
        let (x2, y2) = (f64::from(x[2]), f64::from(y[2]));
        let (x3, y3) = (f64::from(x[3]), f64::from(y[3]));
        d0 += x0 * y0; a0 += x0 * x0; b0 += y0 * y0;
        d1 += x1 * y1; a1 += x1 * x1; b1 += y1 * y1;
        d2 += x2 * y2; a2 += x2 * x2; b2 += y2 * y2;
        d3 += x3 * y3; a3 += x3 * x3; b3 += y3 * y3;
    }
    let (mut dot, mut na, mut nb) = ((d0 + d1) + (d2 + d3), (a0 + a1) + (a2 + a3), (b0 + b1) + (b2 + b3));
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        let (fx, fy) = (f64::from(x), f64::from(y));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
    }
    (dot, na, nb)
}

#[cfg(test)]
#[inline]
fn dense_cosine_distance_scalar(a: &[f32], b: &[f32]) -> f64 {
    let (dot, na, nb) = dense_cosine_parts_scalar(a, b);
    finalize_cosine(dot, na, nb)
}

#[inline]
fn dense_l1_scalar(a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    let (a, b) = (&a[..n], &b[..n]);
    let mut s0 = 0.0f64;
    let mut s1 = 0.0f64;
    let mut s2 = 0.0f64;
    let mut s3 = 0.0f64;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += (f64::from(x[0]) - f64::from(y[0])).abs();
        s1 += (f64::from(x[1]) - f64::from(y[1])).abs();
        s2 += (f64::from(x[2]) - f64::from(y[2])).abs();
        s3 += (f64::from(x[3]) - f64::from(y[3])).abs();
    }
    let mut rem = 0.0f64;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += (f64::from(x) - f64::from(y)).abs();
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_l2_squared_neon(a: &[f32], b: &[f32]) -> f64 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f64(0.0);
    let mut s1 = vdupq_n_f64(0.0);
    let mut s2 = vdupq_n_f64(0.0);
    let mut s3 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let a1 = vld1q_f32(pa.add(i + 4));
            let b1 = vld1q_f32(pb.add(i + 4));
            let d0 = vsubq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            let d1 = vsubq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
            let d2 = vsubq_f64(vcvt_f64_f32(vget_low_f32(a1)), vcvt_f64_f32(vget_low_f32(b1)));
            let d3 = vsubq_f64(vcvt_high_f64_f32(a1), vcvt_high_f64_f32(b1));
            s0 = vfmaq_f64(s0, d0, d0);
            s1 = vfmaq_f64(s1, d1, d1);
            s2 = vfmaq_f64(s2, d2, d2);
            s3 = vfmaq_f64(s3, d3, d3);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let d0 = vsubq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            let d1 = vsubq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
            s0 = vfmaq_f64(s0, d0, d0);
            s1 = vfmaq_f64(s1, d1, d1);
        }
        i += 4;
    }
    let mut sum = vaddvq_f64(vaddq_f64(vaddq_f64(s0, s1), vaddq_f64(s2, s3)));
    while i < n {
        let d = f64::from(a[i]) - f64::from(b[i]);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_dot_neon(a: &[f32], b: &[f32]) -> f64 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f64(0.0);
    let mut s1 = vdupq_n_f64(0.0);
    let mut s2 = vdupq_n_f64(0.0);
    let mut s3 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let a1 = vld1q_f32(pa.add(i + 4));
            let b1 = vld1q_f32(pb.add(i + 4));
            s0 = vfmaq_f64(s0, vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            s1 = vfmaq_f64(s1, vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
            s2 = vfmaq_f64(s2, vcvt_f64_f32(vget_low_f32(a1)), vcvt_f64_f32(vget_low_f32(b1)));
            s3 = vfmaq_f64(s3, vcvt_high_f64_f32(a1), vcvt_high_f64_f32(b1));
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            s0 = vfmaq_f64(s0, vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0)));
            s1 = vfmaq_f64(s1, vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0));
        }
        i += 4;
    }
    let mut sum = vaddvq_f64(vaddq_f64(vaddq_f64(s0, s1), vaddq_f64(s2, s3)));
    while i < n {
        sum += f64::from(a[i]) * f64::from(b[i]);
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_cosine_parts_neon(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let (mut d0, mut d1, mut d2, mut d3) =
        (vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0));
    let (mut a0_acc, mut a1_acc, mut a2_acc, mut a3_acc) =
        (vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0));
    let (mut b0_acc, mut b1_acc, mut b2_acc, mut b3_acc) =
        (vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0), vdupq_n_f64(0.0));
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let va0 = vld1q_f32(pa.add(i));
            let vb0 = vld1q_f32(pb.add(i));
            let va1 = vld1q_f32(pa.add(i + 4));
            let vb1 = vld1q_f32(pb.add(i + 4));
            let xa0 = vcvt_f64_f32(vget_low_f32(va0));
            let yb0 = vcvt_f64_f32(vget_low_f32(vb0));
            let xa1 = vcvt_high_f64_f32(va0);
            let yb1 = vcvt_high_f64_f32(vb0);
            d0 = vfmaq_f64(d0, xa0, yb0);
            a0_acc = vfmaq_f64(a0_acc, xa0, xa0);
            b0_acc = vfmaq_f64(b0_acc, yb0, yb0);
            d1 = vfmaq_f64(d1, xa1, yb1);
            a1_acc = vfmaq_f64(a1_acc, xa1, xa1);
            b1_acc = vfmaq_f64(b1_acc, yb1, yb1);
            let xa2 = vcvt_f64_f32(vget_low_f32(va1));
            let yb2 = vcvt_f64_f32(vget_low_f32(vb1));
            let xa3 = vcvt_high_f64_f32(va1);
            let yb3 = vcvt_high_f64_f32(vb1);
            d2 = vfmaq_f64(d2, xa2, yb2);
            a2_acc = vfmaq_f64(a2_acc, xa2, xa2);
            b2_acc = vfmaq_f64(b2_acc, yb2, yb2);
            d3 = vfmaq_f64(d3, xa3, yb3);
            a3_acc = vfmaq_f64(a3_acc, xa3, xa3);
            b3_acc = vfmaq_f64(b3_acc, yb3, yb3);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let va0 = vld1q_f32(pa.add(i));
            let vb0 = vld1q_f32(pb.add(i));
            let xa0 = vcvt_f64_f32(vget_low_f32(va0));
            let yb0 = vcvt_f64_f32(vget_low_f32(vb0));
            let xa1 = vcvt_high_f64_f32(va0);
            let yb1 = vcvt_high_f64_f32(vb0);
            d0 = vfmaq_f64(d0, xa0, yb0);
            a0_acc = vfmaq_f64(a0_acc, xa0, xa0);
            b0_acc = vfmaq_f64(b0_acc, yb0, yb0);
            d1 = vfmaq_f64(d1, xa1, yb1);
            a1_acc = vfmaq_f64(a1_acc, xa1, xa1);
            b1_acc = vfmaq_f64(b1_acc, yb1, yb1);
        }
        i += 4;
    }
    let mut dot = vaddvq_f64(vaddq_f64(vaddq_f64(d0, d1), vaddq_f64(d2, d3)));
    let mut na = vaddvq_f64(vaddq_f64(vaddq_f64(a0_acc, a1_acc), vaddq_f64(a2_acc, a3_acc)));
    let mut nb = vaddvq_f64(vaddq_f64(vaddq_f64(b0_acc, b1_acc), vaddq_f64(b2_acc, b3_acc)));
    while i < n {
        let (fx, fy) = (f64::from(a[i]), f64::from(b[i]));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
        i += 1;
    }
    (dot, na, nb)
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn dense_l1_neon(a: &[f32], b: &[f32]) -> f64 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f64(0.0);
    let mut s1 = vdupq_n_f64(0.0);
    let mut s2 = vdupq_n_f64(0.0);
    let mut s3 = vdupq_n_f64(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: `i + 8 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            let a1 = vld1q_f32(pa.add(i + 4));
            let b1 = vld1q_f32(pb.add(i + 4));
            s0 = vaddq_f64(s0, vabdq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0))));
            s1 = vaddq_f64(s1, vabdq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0)));
            s2 = vaddq_f64(s2, vabdq_f64(vcvt_f64_f32(vget_low_f32(a1)), vcvt_f64_f32(vget_low_f32(b1))));
            s3 = vaddq_f64(s3, vabdq_f64(vcvt_high_f64_f32(a1), vcvt_high_f64_f32(b1)));
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: `i + 4 <= n <= a.len().min(b.len())`; `vld1q_f32` permits unaligned loads.
        unsafe {
            let a0 = vld1q_f32(pa.add(i));
            let b0 = vld1q_f32(pb.add(i));
            s0 = vaddq_f64(s0, vabdq_f64(vcvt_f64_f32(vget_low_f32(a0)), vcvt_f64_f32(vget_low_f32(b0))));
            s1 = vaddq_f64(s1, vabdq_f64(vcvt_high_f64_f32(a0), vcvt_high_f64_f32(b0)));
        }
        i += 4;
    }
    let mut sum = vaddvq_f64(vaddq_f64(vaddq_f64(s0, s1), vaddq_f64(s2, s3)));
    while i < n {
        sum += (f64::from(a[i]) - f64::from(b[i])).abs();
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hsum_m256d(
    #[cfg(target_arch = "x86")] v: core::arch::x86::__m256d,
    #[cfg(target_arch = "x86_64")] v: core::arch::x86_64::__m256d,
) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let hi = _mm256_extractf128_pd(v, 1);
    let lo = _mm256_castpd256_pd128(v);
    let sum2 = _mm_add_pd(lo, hi);
    let shuf = _mm_unpackhi_pd(sum2, sum2);
    _mm_cvtsd_f64(_mm_add_sd(sum2, shuf))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_l2_squared_avx2(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_pd();
    let mut s1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let a1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let b1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            let d0 = _mm256_sub_pd(a0, b0);
            let d1 = _mm256_sub_pd(a1, b1);
            s0 = _mm256_fmadd_pd(d0, d0, s0);
            s1 = _mm256_fmadd_pd(d1, d1, s1);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let d0 = _mm256_sub_pd(a0, b0);
            s0 = _mm256_fmadd_pd(d0, d0, s0);
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256d(_mm256_add_pd(s0, s1)) };
    while i < n {
        let d = f64::from(a[i]) - f64::from(b[i]);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_dot_avx2(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_pd();
    let mut s1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let a1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let b1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            s0 = _mm256_fmadd_pd(a0, b0, s0);
            s1 = _mm256_fmadd_pd(a1, b1, s1);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            s0 = _mm256_fmadd_pd(a0, b0, s0);
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256d(_mm256_add_pd(s0, s1)) };
    while i < n {
        sum += f64::from(a[i]) * f64::from(b[i]);
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_cosine_parts_avx2(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let (mut d0, mut d1) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let (mut a0_acc, mut a1_acc) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let (mut b0_acc, mut b1_acc) = (_mm256_setzero_pd(), _mm256_setzero_pd());
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let x0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let y0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let x1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let y1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            d0 = _mm256_fmadd_pd(x0, y0, d0);
            a0_acc = _mm256_fmadd_pd(x0, x0, a0_acc);
            b0_acc = _mm256_fmadd_pd(y0, y0, b0_acc);
            d1 = _mm256_fmadd_pd(x1, y1, d1);
            a1_acc = _mm256_fmadd_pd(x1, x1, a1_acc);
            b1_acc = _mm256_fmadd_pd(y1, y1, b1_acc);
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let x0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let y0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            d0 = _mm256_fmadd_pd(x0, y0, d0);
            a0_acc = _mm256_fmadd_pd(x0, x0, a0_acc);
            b0_acc = _mm256_fmadd_pd(y0, y0, b0_acc);
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let (mut dot, mut na, mut nb) = unsafe {
        (
            hsum_m256d(_mm256_add_pd(d0, d1)),
            hsum_m256d(_mm256_add_pd(a0_acc, a1_acc)),
            hsum_m256d(_mm256_add_pd(b0_acc, b1_acc)),
        )
    };
    while i < n {
        let (fx, fy) = (f64::from(a[i]), f64::from(b[i]));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
        i += 1;
    }
    (dot, na, nb)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn dense_l1_avx2(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let sign_mask = _mm256_set1_pd(-0.0);
    let mut s0 = _mm256_setzero_pd();
    let mut s1 = _mm256_setzero_pd();
    let mut i = 0usize;
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            let a1 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i + 4)));
            let b1 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i + 4)));
            s0 = _mm256_add_pd(s0, _mm256_andnot_pd(sign_mask, _mm256_sub_pd(a0, b0)));
            s1 = _mm256_add_pd(s1, _mm256_andnot_pd(sign_mask, _mm256_sub_pd(a1, b1)));
        }
        i += 8;
    }
    if i + 4 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 4 <= n`; `_mm_loadu_ps` permits unaligned loads.
        unsafe {
            let a0 = _mm256_cvtps_pd(_mm_loadu_ps(pa.add(i)));
            let b0 = _mm256_cvtps_pd(_mm_loadu_ps(pb.add(i)));
            s0 = _mm256_add_pd(s0, _mm256_andnot_pd(sign_mask, _mm256_sub_pd(a0, b0)));
        }
        i += 4;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256d(_mm256_add_pd(s0, s1)) };
    while i < n {
        sum += (f64::from(a[i]) - f64::from(b[i])).abs();
        i += 1;
    }
    sum
}

pub fn dense_l2_squared(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        return unsafe { dense_l2_squared_neon(a, b) };
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_l2_squared_avx2(a, b) };
        }
    }
    #[allow(unreachable_code)]
    dense_l2_squared_scalar(a, b)
}

pub fn dense_l2(a: &[f32], b: &[f32]) -> f64 {
    dense_l2_squared(a, b).sqrt()
}

pub fn dense_dot(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        return unsafe { dense_dot_neon(a, b) };
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_dot_avx2(a, b) };
        }
    }
    #[allow(unreachable_code)]
    dense_dot_scalar(a, b)
}

/// Every `f32` widens cleanly into `f64` without overflow/underflow when squared
/// (`f32::MAX^2 ≈ 1.16e77 << f64::MAX`, `min_subnormal^2 ≈ 1.96e-90 >> f64::MIN_POSITIVE`),
/// and `NaN` / `±Inf` propagate identically through `dense_dot(a, a).sqrt()`.
pub fn dense_norm(a: &[f32]) -> f64 {
    dense_dot(a, a).sqrt()
}

#[inline]
fn dense_cosine_parts(a: &[f32], b: &[f32]) -> (f64, f64, f64) {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        return unsafe { dense_cosine_parts_neon(a, b) };
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_cosine_parts_avx2(a, b) };
        }
    }
    #[allow(unreachable_code)]
    dense_cosine_parts_scalar(a, b)
}

pub fn dense_cosine_distance(a: &[f32], b: &[f32]) -> f64 {
    let (dot, na, nb) = dense_cosine_parts(a, b);
    finalize_cosine(dot, na, nb)
}

const HALFVEC_CHUNK: usize = 64;

#[inline]
fn halfvec_l2_squared(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        sum += dense_l2_squared(&ba[..len], &bb[..len]);
        off += len;
    }
    sum
}

#[inline]
fn halfvec_l2(a: &[u16], b: &[u16]) -> f64 {
    halfvec_l2_squared(a, b).sqrt()
}

#[inline]
fn halfvec_dot(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        sum += dense_dot(&ba[..len], &bb[..len]);
        off += len;
    }
    sum
}

#[inline]
fn halfvec_norm(a: &[u16]) -> f64 {
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < a.len() {
        let len = (a.len() - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
        }
        sum += dense_dot(&ba[..len], &ba[..len]);
        off += len;
    }
    sum.sqrt()
}

#[inline]
fn halfvec_cosine_distance(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        let (cd, ca, cb) = dense_cosine_parts(&ba[..len], &bb[..len]);
        dot += cd;
        na += ca;
        nb += cb;
        off += len;
    }
    finalize_cosine(dot, na, nb)
}

#[inline]
fn halfvec_l1(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        sum += dense_l1(&ba[..len], &bb[..len]);
        off += len;
    }
    sum
}

pub fn dense_l1(a: &[f32], b: &[f32]) -> f64 {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
        return unsafe { dense_l1_neon(a, b) };
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            // SAFETY: AVX2+FMA verified at runtime; callee bounds all loads to `min(len)`.
            return unsafe { dense_l1_avx2(a, b) };
        }
    }
    #[allow(unreachable_code)]
    dense_l1_scalar(a, b)
}

/// Validate smoothing constant `k` and compute single-list Reciprocal Rank Fusion score
/// `1.0 / (k + rank)` (`0.0` when `rank` is `None` or `<= 0`).
pub fn rrf_score(rank: Option<i64>, k: f64) -> Result<f64> {
    if k.is_nan() || k.is_infinite() || k < 0.0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "rrf_score parameter k must be finite and non-negative",
        ));
    }
    match rank {
        Some(r) if r > 0 => Ok(1.0 / (k + r as f64)),
        _ => Ok(0.0),
    }
}

/// Compute two-list Reciprocal Rank Fusion score `rrf_score(rank1, k) + rrf_score(rank2, k)`.
pub fn rrf_score_pair(rank1: Option<i64>, rank2: Option<i64>, k: f64) -> Result<f64> {
    Ok(rrf_score(rank1, k)? + rrf_score(rank2, k)?)
}

fn opt_rank(args: &[Datum], i: usize) -> Result<Option<i64>> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Int8(n)) => Ok(Some(*n)),
        Some(Datum::Int4(n)) => Ok(Some(i64::from(*n))),
        Some(Datum::Int2(n)) => Ok(Some(i64::from(*n))),
        Some(_) => Err(PgError::internal("rrf_score rank argument is not an integer")),
    }
}

fn opt_rrf_k(args: &[Datum], i: usize) -> Result<f64> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(DEFAULT_RRF_K),
        Some(Datum::Float8(v)) => Ok(*v),
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        Some(_) => Err(PgError::internal("rrf_score k argument is not a floating point number")),
    }
}

/// Relative BM25 term-frequency boost for PostgreSQL `tsvector` weights:
/// `D` (default/unweighted) = 1.0, `C` = 1.5, `B` = 2.0, `A` = 4.0.
fn bm25_weight_factor(weight: u16) -> f64 {
    match weight {
        3 => 4.0,
        2 => 2.0,
        1 => 1.5,
        _ => 1.0,
    }
}

/// Collect positive (non-negated) query operands iteratively without recursion.
fn positive_query_operands<'a>(query: &'a TsQuery) -> Vec<&'a TsQueryOperand> {
    let Some(root) = query.root.as_ref() else {
        return Vec::new();
    };
    let mut stack: Vec<(&'a TsQueryNode, bool)> = vec![(root, false)];
    let mut out = Vec::new();
    while let Some((node, negated)) = stack.pop() {
        match node {
            TsQueryNode::Val(op) => {
                if !negated {
                    out.push(op);
                }
            }
            TsQueryNode::Not(inner) => {
                stack.push((inner, !negated));
            }
            TsQueryNode::And(a, b) | TsQueryNode::Or(a, b) | TsQueryNode::Phrase(a, b, _) => {
                stack.push((b, negated));
                stack.push((a, negated));
            }
        }
    }
    out.sort_by(|a, b| a.word.cmp(&b.word).then_with(|| a.prefix.cmp(&b.prefix)).then_with(|| a.weight.cmp(&b.weight)));
    out.dedup();
    out
}

/// Compute Okapi BM25 term-frequency and length-normalization score over a `tsvector` and
/// `tsquery` (IDF = 1.0 per matched term; callers can apply corpus IDF externally or rank directly):
/// `sum_t (tf(t, doc) * (k1 + 1)) / (tf(t, doc) + k1 * (1 - b + b * doc_len / avg_doc_len))`.
///
/// Honors `tsvector` positions/weights (`D=1.0, C=1.5, B=2.0, A=4.0`), `tsquery` prefix matching,
/// operand weight masks, and skips negated operands (`!term`).
pub fn bm25_score(
    doc: &TsVector,
    query: &TsQuery,
    doc_len: i32,
    avg_doc_len: f64,
    k1: f64,
    b: f64,
) -> Result<f64> {
    if k1.is_nan() || k1.is_infinite() || k1 < 0.0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter k1 must be finite and non-negative")); }
    if b.is_nan() || b.is_infinite() || !(0.0..=1.0).contains(&b) { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter b must be finite and between 0 and 1")); }
    if avg_doc_len.is_nan() || avg_doc_len.is_infinite() || avg_doc_len < 0.0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter avg_doc_len must be finite and non-negative")); }
    if doc_len < 0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter doc_len must be non-negative")); }
    if doc_len == 0 || avg_doc_len == 0.0 || doc.is_empty() || query.root.is_none() {
        return Ok(0.0);
    }

    let ops = positive_query_operands(query);
    if ops.is_empty() {
        return Ok(0.0);
    }

    let len_norm = if k1 == 0.0 { 0.0 } else { k1 * (1.0 - b + b * (f64::from(doc_len) / avg_doc_len)) };
    if !len_norm.is_finite() { return Ok(0.0); }
    let mut score = 0.0f64;
    for op in ops {
        let mut tf = 0.0f64;
        for lexeme in doc.matching(&op.word, op.prefix) {
            if lexeme.positions.is_empty() {
                if op.weight == 0 {
                    tf += 1.0;
                }
            } else {
                for &pos in &lexeme.positions {
                    let w = tsv_weight_of(pos);
                    if op.weight != 0 && (op.weight & (1u8 << w)) == 0 {
                        continue;
                    }
                    tf += bm25_weight_factor(w);
                }
            }
        }
        if tf > 0.0 {
            let (denom, num) = (tf + len_norm, tf * (k1 + 1.0));
            let term = if num.is_finite() { num / denom } else { tf * (k1 / denom) };
            if term.is_finite() { score += term; }
        }
    }
    Ok(if score.is_finite() { score } else { 0.0 })
}

fn tsvector_arg(args: &[Datum], i: usize) -> Result<&TsVector> {
    match arg(args, i)? {
        Datum::TsVector(v) => Ok(v.as_ref()),
        _ => Err(PgError::internal("bm25_score doc argument is not a tsvector")),
    }
}

fn tsquery_arg(args: &[Datum], i: usize) -> Result<&TsQuery> {
    match arg(args, i)? {
        Datum::TsQuery(q) => Ok(q.as_ref()),
        _ => Err(PgError::internal("bm25_score query argument is not a tsquery")),
    }
}

fn opt_bm25_float(args: &[Datum], i: usize, default: f64, name: &str) -> Result<f64> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(default),
        Some(Datum::Float8(v)) => Ok(*v),
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        Some(_) => Err(PgError::internal(format!("bm25_score {name} argument is not a floating point number"))),
    }
}

pub fn sparse_l2_squared(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let mut sum = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            Ordering::Less => {
                let v = f64::from(a.values[i]);
                sum += v * v;
                i += 1;
            }
            Ordering::Greater => {
                let v = f64::from(b.values[j]);
                sum += v * v;
                j += 1;
            }
            Ordering::Equal => {
                let d = f64::from(a.values[i]) - f64::from(b.values[j]);
                sum += d * d;
                i += 1;
                j += 1;
            }
        }
    }
    while i < a.indices.len() {
        let v = f64::from(a.values[i]);
        sum += v * v;
        i += 1;
    }
    while j < b.indices.len() {
        let v = f64::from(b.values[j]);
        sum += v * v;
        j += 1;
    }
    sum
}

pub fn sparse_dot(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let mut dot = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                dot += f64::from(a.values[i]) * f64::from(b.values[j]);
                i += 1;
                j += 1;
            }
        }
    }
    dot
}

pub fn sparse_norm(a: &Sparsevec) -> f64 {
    a.values.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>().sqrt()
}

pub fn sparse_cosine_distance(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let denom = sparse_norm(a) * sparse_norm(b);
    if denom == 0.0 {
        return f64::NAN;
    }
    let sim = (sparse_dot(a, b) / denom).clamp(-1.0, 1.0);
    1.0 - sim
}

pub fn sparse_l1(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let mut sum = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            Ordering::Less => {
                sum += f64::from(a.values[i]).abs();
                i += 1;
            }
            Ordering::Greater => {
                sum += f64::from(b.values[j]).abs();
                j += 1;
            }
            Ordering::Equal => {
                sum += (f64::from(a.values[i]) - f64::from(b.values[j])).abs();
                i += 1;
                j += 1;
            }
        }
    }
    while i < a.indices.len() {
        sum += f64::from(a.values[i]).abs();
        i += 1;
    }
    while j < b.indices.len() {
        sum += f64::from(b.values[j]).abs();
        j += 1;
    }
    sum
}

/// Extract a vector representation (as `Vec<f32>`) from a canonical text datum of `vector`, `halfvec`,
/// or `sparsevec` (used by `pgarbor-exec::vector_index`).
pub fn decode_index_vector(text: &str) -> Result<Vec<f32>> {
    let t = text.trim();
    if t.starts_with('[') {
        Vector::parse(t).map(|v| v.data)
    } else if t.starts_with('{') {
        Sparsevec::parse(t)?.to_dense()
    } else {
        Err(syntax_err(format!("invalid vector representation: \"{t}\"")))
    }
}

/// Compactly encode a `f32` vector slice as little-endian bytes for KV index storage.
pub fn encode_f32_bytes(data: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len() * 4);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    for &v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode bytes produced by [`encode_f32_bytes`].
pub fn decode_f32_bytes(buf: &[u8]) -> Result<Vec<f32>> {
    if buf.len() < 4 {
        return Err(PgError::internal("truncated vector index bytes"));
    }
    let dim = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if buf.len() != 4 + dim * 4 {
        return Err(PgError::internal("corrupt vector index bytes"));
    }
    let mut out = Vec::with_capacity(dim);
    for i in 0..dim {
        let off = 4 + i * 4;
        out.push(f32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]));
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Bit distances & quantization
// ---------------------------------------------------------------------------------------------

fn bits_arg(args: &[Datum], i: usize) -> Result<&BitString> {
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

fn hamming(a: &BitString, b: &BitString) -> Result<f64> {
    if a.len() != b.len() {
        return Err(data_err(format!("different bit lengths {} and {}", a.len(), b.len())));
    }
    Ok(bit_hamming_bytes(a.bytes(), b.bytes(), a.len()))
}

fn jaccard(a: &BitString, b: &BitString) -> Result<f64> {
    if a.len() != b.len() {
        return Err(data_err(format!("different bit lengths {} and {}", a.len(), b.len())));
    }
    Ok(bit_jaccard_bytes(a.bytes(), b.bytes(), a.len()))
}

fn binary_quantize_f32(data: &[f32]) -> Result<Datum> {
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

fn array_to_f32s(arr: &Array) -> Result<Vec<f32>> {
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

fn subvector_slice(data: &[f32], start_1: i32, count: i32, ty: &str) -> Result<Vec<f32>> {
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

fn accum_f32(state: &Array, data: &[f32]) -> Result<Datum> {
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

fn combine_state(a: &Array, b: &Array) -> Result<Datum> {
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

fn avg_from_state(state: &Array) -> Result<Option<Vec<f32>>> {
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

// ---------------------------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------------------------

pub fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // Index AM handlers are never called directly as SQL functions.
        "hnswhandler" | "ivfflathandler" => Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("index access method handler \"{symbol}\" cannot be called directly"),
        )),

        // ---------------- vector distance & ops ----------------
        "l2_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_l2(&a.data, &b.data)))
        }
        "vector_l2_squared_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_l2_squared(&a.data, &b.data)))
        }
        "inner_product" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_dot(&a.data, &b.data)))
        }
        "vector_negative_inner_product" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(-dense_dot(&a.data, &b.data)))
        }
        "cosine_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_cosine_distance(&a.data, &b.data)))
        }
        "l1_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_l1(&a.data, &b.data)))
        }
        "vector_dims" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Int4(a.data.len() as i32))
        }
        "vector_norm" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Float8(dense_norm(&a.data)))
        }
        "l2_normalize" => {
            let a = Vector::parse(text(args, 0)?)?;
            let norm = dense_norm(&a.data);
            if norm == 0.0 {
                return scalar(Datum::Text(a.to_text()));
            }
            let out = Vector::new(a.data.into_iter().map(|v| (f64::from(v) / norm) as f32).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "subvector" => {
            let a = Vector::parse(text(args, 0)?)?;
            let sub = subvector_slice(&a.data, int4(args, 1)?, int4(args, 2)?, "vector")?;
            scalar(Datum::Text(Vector::new(sub)?.to_text()))
        }
        "binary_quantize" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(binary_quantize_f32(&a.data)?)
        }
        "vector_add" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let out = Vector::new(a.data.into_iter().zip(b.data).map(|(x, y)| x + y).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "vector_sub" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let out = Vector::new(a.data.into_iter().zip(b.data).map(|(x, y)| x - y).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "vector_mul" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let out = Vector::new(a.data.into_iter().zip(b.data).map(|(x, y)| x * y).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "vector_concat" => {
            let (mut a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            if a.data.len() + b.data.len() > VECTOR_MAX_DIM {
                return Err(limit_err(format!("vector cannot have more than {VECTOR_MAX_DIM} dimensions")));
            }
            a.data.extend(b.data);
            scalar(Datum::Text(a.to_text()))
        }
        "vector_eq" | "vector_ne" | "vector_lt" | "vector_le" | "vector_gt" | "vector_ge" | "vector_cmp" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            let suffix = symbol.trim_start_matches("vector_");
            Ok(comparison(suffix, a.compare(&b)))
        }
        "vector_spherical_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let denom = dense_norm(&a.data) * dense_norm(&b.data);
            let d = if denom == 0.0 { f64::NAN } else { (dense_dot(&a.data, &b.data) / denom).clamp(-1.0, 1.0).acos() / std::f64::consts::PI };
            scalar(Datum::Float8(d))
        }

        // ---------------- vector casts ----------------
        "array_to_vector" => {
            let vals = array_to_f32s(array(args, 0)?)?;
            scalar(Datum::Text(Vector::new(vals)?.to_text()))
        }
        "vector_to_float4" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(array_of(oids::FLOAT4, a.data.into_iter().map(Datum::Float4).collect()))
        }
        "vector_to_text" => scalar(Datum::Text(Vector::parse(text(args, 0)?)?.to_text())),
        "text_to_vector" => scalar(Datum::Text(Vector::parse(text(args, 0)?)?.to_text())),

        // ---------------- vector aggregates ----------------
        "vector_accum" => {
            let v = Vector::parse(text(args, 1)?)?;
            scalar(accum_f32(array(args, 0)?, &v.data)?)
        }
        "vector_combine" => scalar(combine_state(array(args, 0)?, array(args, 1)?)?),
        "vector_avg" => match avg_from_state(array(args, 0)?)? {
            Some(vals) => scalar(Datum::Text(Vector::new(vals)?.to_text())),
            None => scalar(Datum::Null),
        },

        // ---------------- halfvec distance & ops ----------------
        "halfvec_l2_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_l2(&a.data, &b.data)))
        }
        "halfvec_l2_squared_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_l2_squared(&a.data, &b.data)))
        }
        "halfvec_inner_product" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_dot(&a.data, &b.data)))
        }
        "halfvec_negative_inner_product" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(-halfvec_dot(&a.data, &b.data)))
        }
        "halfvec_cosine_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_cosine_distance(&a.data, &b.data)))
        }
        "halfvec_l1_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_l1(&a.data, &b.data)))
        }
        "halfvec_dims" => scalar(Datum::Int4(Halfvec::parse(text(args, 0)?)?.data.len() as i32)),
        "halfvec_l2_norm" => scalar(Datum::Float8(halfvec_norm(&Halfvec::parse(text(args, 0)?)?.data))),
        "halfvec_l2_normalize" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            let f = a.to_f32_vec();
            let norm = dense_norm(&f);
            if norm == 0.0 {
                return scalar(Datum::Text(a.to_text()));
            }
            let norm_f32: Vec<f32> = f.into_iter().map(|v| (f64::from(v) / norm) as f32).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&norm_f32)?.to_text()))
        }
        "halfvec_subvector" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            let sub = subvector_slice(&a.to_f32_vec(), int4(args, 1)?, int4(args, 2)?, "halfvec")?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&sub)?.to_text()))
        }
        "halfvec_binary_quantize" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(binary_quantize_f32(&a.to_f32_vec())?)
        }
        "halfvec_add" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            let sum: Vec<f32> = a.to_f32_vec().into_iter().zip(b.to_f32_vec()).map(|(x, y)| x + y).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&sum)?.to_text()))
        }
        "halfvec_sub" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            let diff: Vec<f32> = a.to_f32_vec().into_iter().zip(b.to_f32_vec()).map(|(x, y)| x - y).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&diff)?.to_text()))
        }
        "halfvec_mul" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            let prod: Vec<f32> = a.to_f32_vec().into_iter().zip(b.to_f32_vec()).map(|(x, y)| x * y).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&prod)?.to_text()))
        }
        "halfvec_concat" => {
            let (mut a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            if a.data.len() + b.data.len() > HALFVEC_MAX_DIM {
                return Err(limit_err(format!("halfvec cannot have more than {HALFVEC_MAX_DIM} dimensions")));
            }
            a.data.extend(b.data);
            scalar(Datum::Text(a.to_text()))
        }
        "halfvec_eq" | "halfvec_ne" | "halfvec_lt" | "halfvec_le" | "halfvec_gt" | "halfvec_ge" | "halfvec_cmp" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            let suffix = symbol.trim_start_matches("halfvec_");
            Ok(comparison(suffix, a.compare(&b)))
        }
        "halfvec_accum" => {
            let v = Halfvec::parse(text(args, 1)?)?;
            scalar(accum_f32(array(args, 0)?, &v.to_f32_vec())?)
        }
        "halfvec_avg" => match avg_from_state(array(args, 0)?)? {
            Some(vals) => scalar(Datum::Text(Halfvec::from_f32_slice(&vals)?.to_text())),
            None => scalar(Datum::Null),
        },
        "array_to_halfvec" => {
            let vals = array_to_f32s(array(args, 0)?)?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&vals)?.to_text()))
        }
        "halfvec_to_float4" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(array_of(oids::FLOAT4, a.to_f32_vec().into_iter().map(Datum::Float4).collect()))
        }
        "vector_to_halfvec" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&a.data)?.to_text()))
        }
        "halfvec_to_vector" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Vector::new(a.to_f32_vec())?.to_text()))
        }
        "halfvec_to_text" | "text_to_halfvec" => scalar(Datum::Text(Halfvec::parse(text(args, 0)?)?.to_text())),

        // ---------------- sparsevec distance & ops ----------------
        "sparsevec_l2_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_l2_squared(&a, &b).sqrt()))
        }
        "sparsevec_l2_squared_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_l2_squared(&a, &b)))
        }
        "sparsevec_inner_product" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_dot(&a, &b)))
        }
        "sparsevec_negative_inner_product" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(-sparse_dot(&a, &b)))
        }
        "sparsevec_cosine_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_cosine_distance(&a, &b)))
        }
        "sparsevec_l1_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_l1(&a, &b)))
        }
        "sparsevec_dims" => scalar(Datum::Int4(Sparsevec::parse(text(args, 0)?)?.dim)),
        "sparsevec_l2_norm" => scalar(Datum::Float8(sparse_norm(&Sparsevec::parse(text(args, 0)?)?))),
        "sparsevec_l2_normalize" => {
            let mut a = Sparsevec::parse(text(args, 0)?)?;
            let norm = sparse_norm(&a);
            if norm == 0.0 {
                return scalar(Datum::Text(a.to_text()));
            }
            let mut indices = Vec::with_capacity(a.indices.len());
            let mut values = Vec::with_capacity(a.values.len());
            for (&idx, &v) in a.indices.iter().zip(a.values.iter()) {
                let nv = check_f32((f64::from(v) / norm) as f32, "sparsevec")?;
                if nv != 0.0 {
                    indices.push(idx);
                    values.push(nv);
                }
            }
            a.indices = indices;
            a.values = values;
            scalar(Datum::Text(a.to_text()))
        }
        "sparsevec_eq" | "sparsevec_ne" | "sparsevec_lt" | "sparsevec_le" | "sparsevec_gt" | "sparsevec_ge" | "sparsevec_cmp" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            let suffix = symbol.trim_start_matches("sparsevec_");
            Ok(comparison(suffix, a.compare(&b)))
        }
        "vector_to_sparsevec" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Text(Sparsevec::from_dense(&a.data)?.to_text()))
        }
        "sparsevec_to_vector" => {
            let a = Sparsevec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Vector::new(a.to_dense()?)?.to_text()))
        }
        "halfvec_to_sparsevec" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Sparsevec::from_dense(&a.to_f32_vec())?.to_text()))
        }
        "sparsevec_to_halfvec" => {
            let a = Sparsevec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&a.to_dense()?)?.to_text()))
        }
        "array_to_sparsevec" => {
            let vals = array_to_f32s(array(args, 0)?)?;
            scalar(Datum::Text(Sparsevec::from_dense(&vals)?.to_text()))
        }
        "sparsevec_to_text" | "text_to_sparsevec" => scalar(Datum::Text(Sparsevec::parse(text(args, 0)?)?.to_text())),

        // ---------------- bit distances ----------------
        "hamming_distance" => scalar(Datum::Float8(hamming(bits_arg(args, 0)?, bits_arg(args, 1)?)?)),
        "jaccard_distance" => scalar(Datum::Float8(jaccard(bits_arg(args, 0)?, bits_arg(args, 1)?)?)),

        // ---------------- hybrid search helpers (Reciprocal Rank Fusion & BM25) ----------------
        "rrf_score" => {
            let rank = opt_rank(args, 0)?;
            let k = opt_rrf_k(args, 1)?;
            scalar(Datum::Float8(rrf_score(rank, k)?))
        }
        "rrf_score_pair" => {
            let rank1 = opt_rank(args, 0)?;
            let rank2 = opt_rank(args, 1)?;
            let k = opt_rrf_k(args, 2)?;
            scalar(Datum::Float8(rrf_score_pair(rank1, rank2, k)?))
        }
        "bm25_score" => {
            let doc = tsvector_arg(args, 0)?;
            let query = tsquery_arg(args, 1)?;
            let doc_len = int4(args, 2)?;
            let avg_doc_len = opt_bm25_float(args, 3, 0.0, "avg_doc_len")?;
            let k1 = opt_bm25_float(args, 4, DEFAULT_BM25_K1, "k1")?;
            let b = opt_bm25_float(args, 5, DEFAULT_BM25_B, "b")?;
            scalar(Datum::Float8(bm25_score(doc, query, doc_len, avg_doc_len, k1, b)?))
        }

        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_text_and_binary_roundtrip() {
        let v = Vector::parse(" [ 1.0, -2.5, 0 ] ").unwrap();
        assert_eq!(v.to_text(), "[1,-2.5,0]");
        let bin = v.send();
        assert_eq!(bin.len(), 4 + 3 * 4);
        assert_eq!(&bin[..4], &[0, 3, 0, 0]);
        let rt = Vector::receive(&bin).unwrap();
        assert_eq!(rt.to_text(), "[1,-2.5,0]");
    }

    #[test]
    fn vector_rejects_nan_inf_empty_and_overdim() {
        assert!(Vector::parse("[]").is_err());
        assert!(Vector::parse("[NaN,1]").is_err());
        assert!(Vector::parse("[inf,1]").is_err());
        assert!(Vector::parse("[-inf,1]").is_err());
        let big = vec![1.0f32; VECTOR_MAX_DIM + 1];
        assert!(Vector::new(big).is_err());
        // Bad binary unused field
        let mut bin = Vector::parse("[1,2]").unwrap().send();
        bin[3] = 1;
        assert!(Vector::receive(&bin).is_err());
        // NaN in binary
        let mut nan_bin = vec![0, 1, 0, 0];
        nan_bin.extend_from_slice(&f32::NAN.to_be_bytes());
        assert!(Vector::receive(&nan_bin).is_err());
    }

    #[test]
    fn halfvec_f16_roundtrip_and_binary() {
        let h = Halfvec::parse("[1, 2.5, -0.5]").unwrap();
        assert_eq!(h.to_text(), "[1,2.5,-0.5]");
        let bin = h.send();
        assert_eq!(bin.len(), 4 + 3 * 2);
        assert_eq!(Halfvec::receive(&bin).unwrap().to_text(), "[1,2.5,-0.5]");
        assert!(Halfvec::parse("[70000]").is_err()); // overflows f16 to inf
        assert!(Halfvec::parse("[NaN]").is_err());
    }

    #[test]
    fn sparsevec_text_and_binary_roundtrip() {
        let s = Sparsevec::parse("{3:2.0, 1:1.5, 2:0}/5").unwrap();
        assert_eq!(s.to_text(), "{1:1.5,3:2}/5");
        let bin = s.send();
        assert_eq!(bin.len(), 12 + 2 * 8);
        assert_eq!(i32::from_be_bytes([bin[0], bin[1], bin[2], bin[3]]), 5);
        assert_eq!(i32::from_be_bytes([bin[4], bin[5], bin[6], bin[7]]), 2);
        assert_eq!(i32::from_be_bytes([bin[8], bin[9], bin[10], bin[11]]), 0);
        // 0-based indices
        assert_eq!(i32::from_be_bytes([bin[12], bin[13], bin[14], bin[15]]), 0);
        assert_eq!(i32::from_be_bytes([bin[16], bin[17], bin[18], bin[19]]), 2);
        assert_eq!(Sparsevec::receive(&bin).unwrap().to_text(), "{1:1.5,3:2}/5");
        assert!(Sparsevec::parse("{0:1}/5").is_err());
        assert!(Sparsevec::parse("{6:1}/5").is_err());
        assert!(Sparsevec::parse("{1:1,1:2}/5").is_err());
        assert_eq!(Sparsevec::parse("{}/5").unwrap().to_text(), "{}/5");
    }

    #[test]
    fn distances_and_negative_ip() {
        let a = [1.0f32, 0.0, 0.0];
        let b = [0.0f32, 1.0, 0.0];
        assert!((dense_l2(&a, &b) - std::f64::consts::SQRT_2).abs() < 1e-12);
        assert!((dense_cosine_distance(&a, &b) - 1.0).abs() < 1e-12);
        assert!((dense_dot(&a, &b) - 0.0).abs() < 1e-12);
        assert!((dense_l1(&a, &b) - 2.0).abs() < 1e-12);
        assert!(dense_cosine_distance(&[0.0, 0.0], &a).is_nan());
    }

    #[test]
    fn unrolled_kernels_match_scalar_across_tail_lengths() {
        for len in [1usize, 2, 3, 4, 5, 7, 8, 13, 64, 1536] {
            let a: Vec<f32> = (0..len).map(|i| (i as f32 * 0.37 + 0.25).sin()).collect();
            let b: Vec<f32> = (0..len).map(|i| (i as f32 * 0.53 + 0.15).cos()).collect();
            let l2sq: f64 = a.iter().zip(&b).map(|(&x, &y)| { let d = f64::from(x) - f64::from(y); d * d }).sum();
            let dot: f64 = a.iter().zip(&b).map(|(&x, &y)| f64::from(x) * f64::from(y)).sum();
            let na: f64 = a.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
            let nb: f64 = b.iter().map(|&y| f64::from(y) * f64::from(y)).sum();
            let l1: f64 = a.iter().zip(&b).map(|(&x, &y)| (f64::from(x) - f64::from(y)).abs()).sum();
            assert!((dense_l2_squared(&a, &b) - l2sq).abs() < 1e-10, "len={len}");
            assert!((dense_dot(&a, &b) - dot).abs() < 1e-10, "len={len}");
            assert!((dense_norm(&a) - na.sqrt()).abs() < 1e-10, "len={len}");
            assert!((dense_cosine_distance(&a, &b) - (1.0 - (dot / (na * nb).sqrt()).clamp(-1.0, 1.0))).abs() < 1e-10, "len={len}");
            assert!((dense_l1(&a, &b) - l1).abs() < 1e-10, "len={len}");
        }
    }

    fn assert_rel_eq(actual: f64, expected: f64, label: &str) {
        if expected.is_nan() {
            assert!(actual.is_nan(), "{label}: expected NaN, got {actual}");
            return;
        }
        if expected.is_infinite() {
            assert!(
                actual.is_infinite() && actual.is_sign_positive() == expected.is_sign_positive(),
                "{label}: expected {expected}, got {actual}"
            );
            return;
        }
        let scale = expected.abs().max(1.0);
        let err = (actual - expected).abs() / scale;
        assert!(err < 1e-10, "{label}: actual={actual} expected={expected} rel_err={err}");
    }

    #[test]
    fn simd_kernels_match_scalar_0_to_2048() {
        let mut a = Vec::with_capacity(2048);
        let mut b = Vec::with_capacity(2048);
        for i in 0..2048usize {
            a.push(((i as f32) * 0.371 + 0.25).sin() * 1.7 + ((i % 13) as f32) * 0.125 - 0.75);
            b.push(((i as f32) * 0.531 + 0.15).cos() * 1.3 - ((i % 11) as f32) * 0.09 + 0.4);
        }
        // Exhaustively check every length 0..=2048 (covers all odd tails plus 384, 768, 1536).
        for len in 0..=2048usize {
            let sa = &a[..len];
            let sb = &b[..len];
            assert_rel_eq(dense_l2_squared(sa, sb), dense_l2_squared_scalar(sa, sb), &format!("l2sq len={len}"));
            assert_rel_eq(dense_dot(sa, sb), dense_dot_scalar(sa, sb), &format!("dot len={len}"));
            assert_rel_eq(dense_cosine_distance(sa, sb), dense_cosine_distance_scalar(sa, sb), &format!("cos len={len}"));
            assert_rel_eq(dense_l1(sa, sb), dense_l1_scalar(sa, sb), &format!("l1 len={len}"));
        }
        // Explicit mismatched lengths honor min(a.len(), b.len()).
        for (la, lb) in [(0, 17), (17, 0), (5, 384), (768, 385), (1536, 1533)] {
            assert_rel_eq(dense_l2_squared(&a[..la], &b[..lb]), dense_l2_squared_scalar(&a[..la], &b[..lb]), "mismatch l2sq");
            assert_rel_eq(dense_dot(&a[..la], &b[..lb]), dense_dot_scalar(&a[..la], &b[..lb]), "mismatch dot");
            assert_rel_eq(dense_cosine_distance(&a[..la], &b[..lb]), dense_cosine_distance_scalar(&a[..la], &b[..lb]), "mismatch cos");
            assert_rel_eq(dense_l1(&a[..la], &b[..lb]), dense_l1_scalar(&a[..la], &b[..lb]), "mismatch l1");
        }
    }

    #[test]
    fn simd_kernels_edge_cases_nan_inf_zero_and_bit_vectors() {
        let zeros_384 = vec![0.0f32; 384];
        let ones_384 = vec![1.0f32; 384];
        for len in [1usize, 3, 4, 7, 8, 9, 15, 384] {
            let z = &zeros_384[..len];
            let o = &ones_384[..len];
            assert_eq!(dense_l2_squared(z, z), 0.0);
            assert_eq!(dense_dot(z, o), 0.0);
            assert_eq!(dense_l1(z, z), 0.0);
            assert!(dense_cosine_distance(z, o).is_nan());
            assert!(dense_cosine_distance(o, z).is_nan());
            assert!(dense_cosine_distance(z, z).is_nan());

            // NaN in first, middle, and tail lanes.
            for nan_pos in [0usize, len / 2, len - 1] {
                let mut nan_v = o.to_vec();
                nan_v[nan_pos] = f32::NAN;
                assert!(dense_l2_squared(&nan_v, o).is_nan());
                assert!(dense_dot(&nan_v, o).is_nan());
                assert!(dense_cosine_distance(&nan_v, o).is_nan());
                assert!(dense_l1(&nan_v, o).is_nan());
            }

            // Inf / -Inf propagation matches scalar exactly.
            for inf_val in [f32::INFINITY, f32::NEG_INFINITY] {
                let mut inf_v = o.to_vec();
                inf_v[len - 1] = inf_val;
                assert_rel_eq(dense_l2_squared(&inf_v, o), dense_l2_squared_scalar(&inf_v, o), "inf l2sq");
                assert_rel_eq(dense_dot(&inf_v, o), dense_dot_scalar(&inf_v, o), "inf dot");
                assert_rel_eq(dense_cosine_distance(&inf_v, o), dense_cosine_distance_scalar(&inf_v, o), "inf cos");
                assert_rel_eq(dense_l1(&inf_v, o), dense_l1_scalar(&inf_v, o), "inf l1");
                assert_rel_eq(dense_l2_squared(&inf_v, &inf_v), dense_l2_squared_scalar(&inf_v, &inf_v), "inf-inf l2sq");
                assert_rel_eq(dense_l1(&inf_v, &inf_v), dense_l1_scalar(&inf_v, &inf_v), "inf-inf l1");
            }
        }

        // Bit-vector Hamming & Jaccard across word/tail boundaries (incl. 0, odd bits, 384, 768, 1536, 2048).
        let bit_lens = [
            0u32, 1, 7, 8, 9, 63, 64, 65, 127, 128, 255, 256, 257, 319, 320, 321, 384, 768, 1536, 2048,
        ];
        for blen in bit_lens {
            let nbytes = (blen as usize).div_ceil(8);
            let mut ba = vec![0u8; nbytes];
            let mut bb = vec![0u8; nbytes];
            for i in 0..nbytes {
                ba[i] = (i.wrapping_mul(73).wrapping_add(19)) as u8;
                bb[i] = (i.wrapping_mul(41).wrapping_add(211)) as u8;
            }
            // Deliberately dirty unused trailing bits in final byte to prove masking works.
            if blen % 8 != 0 && nbytes > 0 {
                let tail_dirty = !(0xFFu8 << (8 - (blen % 8)));
                ba[nbytes - 1] |= tail_dirty;
                bb[nbytes - 1] &= !tail_dirty;
            }
            let mut ref_ham = 0u64;
            let mut ref_inter = 0u64;
            let mut ref_union = 0u64;
            for bit in 0..blen as usize {
                let byte_idx = bit / 8;
                let mask = 0x80u8 >> (bit % 8);
                let xa = (ba[byte_idx] & mask) != 0;
                let xb = (bb[byte_idx] & mask) != 0;
                if xa != xb {
                    ref_ham += 1;
                }
                if xa && xb {
                    ref_inter += 1;
                }
                if xa || xb {
                    ref_union += 1;
                }
            }
            let ref_jac = if ref_union == 0 { 0.0 } else { 1.0 - (ref_inter as f64) / (ref_union as f64) };
            assert_eq!(bit_hamming_bytes(&ba, &bb, blen), ref_ham as f64, "hamming blen={blen}");
            assert!((bit_jaccard_bytes(&ba, &bb, blen) - ref_jac).abs() < 1e-12, "jaccard blen={blen}");
        }
        // Zero bit vectors return 0.0 for Jaccard and Hamming.
        let zbits = vec![0u8; 64];
        assert_eq!(bit_hamming_bytes(&zbits, &zbits, 512), 0.0);
        assert_eq!(bit_jaccard_bytes(&zbits, &zbits, 512), 0.0);
    }

    #[test]
    fn typmod_validation_and_rrf_score() {
        assert_eq!(vector_typmod_in("vector_in", &[3]).unwrap(), 3);
        assert_eq!(vector_typmod_in("halfvec_in", &[16_000]).unwrap(), 16_000);
        assert_eq!(vector_typmod_in("sparsevec_in", &[1_000_000_000]).unwrap(), 1_000_000_000);
        assert_eq!(vector_typmod_in("vector_in", &[0]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("vector_in", &[16_001]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("halfvec_in", &[16_001]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("sparsevec_in", &[1_000_000_001]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("vector_in", &[3, 4]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_out(3), "(3)");
        assert_eq!(vector_typmod_out(-1), "");

        check_vector_typmod_text("vector_in", "[1,2,3]", 3).unwrap();
        let err = check_vector_typmod_text("vector_in", "[1,2]", 3).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::DATA_EXCEPTION);
        assert_eq!(err.message, "expected 3 dimensions, not 2");
        check_vector_typmod_text("sparsevec_in", "{1:2.5}/30522", 30522).unwrap();
        let serr = check_vector_typmod_text("sparsevec_in", "{1:2.5}/5", 30522).unwrap_err();
        assert_eq!(serr.sqlstate, SqlState::DATA_EXCEPTION);
        assert_eq!(serr.message, "expected 30522 dimensions, not 5");

        assert!((rrf_score(Some(1), 60.0).unwrap() - 1.0 / 61.0).abs() < 1e-12);
        assert_eq!(rrf_score(None, 60.0).unwrap(), 0.0);
        assert_eq!(rrf_score(Some(0), 60.0).unwrap(), 0.0);
        assert!((rrf_score_pair(Some(1), Some(2), 60.0).unwrap() - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
        assert!((rrf_score_pair(None, Some(2), 60.0).unwrap() - 1.0 / 62.0).abs() < 1e-12);
        assert!(rrf_score(Some(1), -1.0).is_err());
        assert!(rrf_score(Some(1), f64::NAN).is_err());
    }

    #[test]
    fn bm25_score_properties_and_validation() {
        let doc = TsVector::parse("'postgres':1 'vector':2 'search':3").unwrap();
        let q_single = TsQuery::parse("postgres").unwrap();
        let q_two = TsQuery::parse("postgres | vector").unwrap();
        let q_neg = TsQuery::parse("postgres & !vector").unwrap();
        let q_prefix = TsQuery::parse("post:*").unwrap();

        // Exact 1.0 when tf=1, doc_len == avg_doc_len, k1=1.2, b=0.75.
        let s1 = bm25_score(&doc, &q_single, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s1 - 1.0).abs() < 1e-12, "got {s1}");

        // Multiple matching terms sum their BM25 contributions.
        let s2 = bm25_score(&doc, &q_two, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s2 - 2.0).abs() < 1e-12, "got {s2}");

        // Negated terms do not contribute positively.
        let s_neg = bm25_score(&doc, &q_neg, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s_neg - 1.0).abs() < 1e-12, "got {s_neg}");

        // Prefix query matches 'postgres'.
        let s_pre = bm25_score(&doc, &q_prefix, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s_pre - 1.0).abs() < 1e-12, "got {s_pre}");

        // Length normalization: shorter doc scores higher than longer doc when b > 0.
        let short_s = bm25_score(&doc, &q_single, 5, 10.0, 1.2, 0.75).unwrap();
        let long_s = bm25_score(&doc, &q_single, 20, 10.0, 1.2, 0.75).unwrap();
        assert!(short_s > s1 && s1 > long_s, "short={short_s} mid={s1} long={long_s}");

        // When b = 0, doc_len has no effect.
        let b0_short = bm25_score(&doc, &q_single, 2, 10.0, 1.2, 0.0).unwrap();
        let b0_long = bm25_score(&doc, &q_single, 100, 10.0, 1.2, 0.0).unwrap();
        assert!((b0_short - b0_long).abs() < 1e-12);

        // When k1 = 0, any match saturates to 1.0.
        let doc_rep = TsVector::parse("'postgres':1,2,3").unwrap();
        let k0 = bm25_score(&doc_rep, &q_single, 10, 10.0, 0.0, 0.75).unwrap();
        assert!((k0 - 1.0).abs() < 1e-12);

        // Higher term frequency and higher weight (A vs D) increase score.
        let doc_a = TsVector::parse("'postgres':1A").unwrap();
        let doc_d = TsVector::parse("'postgres':1D").unwrap();
        let sa = bm25_score(&doc_a, &q_single, 10, 10.0, 1.2, 0.75).unwrap();
        let sd = bm25_score(&doc_d, &q_single, 10, 10.0, 1.2, 0.75).unwrap();
        assert!(sa > sd, "weight A ({sa}) must outscore weight D ({sd})");

        // Parameter filtering in tsquery ('postgres':A).
        let q_a = TsQuery::parse("postgres:A").unwrap();
        assert!(bm25_score(&doc_a, &q_a, 10, 10.0, 1.2, 0.75).unwrap() > 0.0);
        assert_eq!(bm25_score(&doc_d, &q_a, 10, 10.0, 1.2, 0.75).unwrap(), 0.0);

        // Zero-length or empty document/query returns 0.0.
        assert_eq!(bm25_score(&doc, &q_single, 0, 10.0, 1.2, 0.75).unwrap(), 0.0);
        assert_eq!(bm25_score(&doc, &q_single, 10, 0.0, 1.2, 0.75).unwrap(), 0.0);
        for res in [bm25_score(&doc, &q_single, 1, f64::MIN_POSITIVE / 1e10, 1.2, 0.75), bm25_score(&doc, &q_single, 1, f64::MIN_POSITIVE / 1e10, 0.0, 0.75), bm25_score(&doc_rep, &q_single, 10, 100.0, f64::MAX, 0.75), bm25_score(&doc_rep, &q_single, 10, 10.0, f64::MAX, 0.75)] {
            let v = res.unwrap(); assert!(v.is_finite() && v >= 0.0, "got {v}"); }

        // Invalid parameters rejected with 22023.
        for res in [
            bm25_score(&doc, &q_single, 10, 10.0, -0.1, 0.75),
            bm25_score(&doc, &q_single, 10, 10.0, f64::NAN, 0.75),
            bm25_score(&doc, &q_single, 10, 10.0, 1.2, -0.01),
            bm25_score(&doc, &q_single, 10, 10.0, 1.2, 1.01),
            bm25_score(&doc, &q_single, 10, 10.0, 1.2, f64::INFINITY),
            bm25_score(&doc, &q_single, -1, 10.0, 1.2, 0.75),
            bm25_score(&doc, &q_single, 10, -1.0, 1.2, 0.75),
        ] {
            assert_eq!(res.unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        }
    }

    #[test]
    fn sparsevec_l2_normalize_keeps_indices_aligned_on_underflow() {
        let out = call("sparsevec_l2_normalize", &[Datum::Text("{1:1e-30,2:1e20}/5".to_string())])
            .expect("call ok")
            .expect("handled");
        let Output::Scalar(Datum::Text(text)) = out else {
            panic!("expected scalar text");
        };
        assert_eq!(text, "{2:1}/5");
        let parsed = Sparsevec::parse(&text).expect("valid sparsevec");
        assert_eq!(parsed.indices, vec![1]);
        assert_eq!(parsed.values, vec![1.0]);
    }

    fn dense_norm_scalar_ref(a: &[f32]) -> f64 {
        dense_dot_scalar(a, a).sqrt()
    }

    #[test]
    fn simd_and_chunked_halfvec_match_scalar_across_dims_and_specials() {
        let dims = [0usize, 1, 3, 4, 7, 8, 15, 16, 127, 128, 1536];
        for dim in dims {
            let a_f32: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.213 + 0.1).sin() * 3.5).collect();
            let b_f32: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.317 - 0.2).cos() * 2.75).collect();
            assert_rel_eq(dense_norm(&a_f32), dense_norm_scalar_ref(&a_f32), &format!("norm dim={dim}"));
            assert_rel_eq(dense_l2_squared(&a_f32, &b_f32), dense_l2_squared_scalar(&a_f32, &b_f32), &format!("l2sq dim={dim}"));
            assert_rel_eq(dense_dot(&a_f32, &b_f32), dense_dot_scalar(&a_f32, &b_f32), &format!("dot dim={dim}"));
            assert_rel_eq(dense_cosine_distance(&a_f32, &b_f32), dense_cosine_distance_scalar(&a_f32, &b_f32), &format!("cos dim={dim}"));
            assert_rel_eq(dense_l1(&a_f32, &b_f32), dense_l1_scalar(&a_f32, &b_f32), &format!("l1 dim={dim}"));

            let a_h: Vec<u16> = a_f32.iter().map(|&v| f32_to_f16(v).unwrap()).collect();
            let b_h: Vec<u16> = b_f32.iter().map(|&v| f32_to_f16(v).unwrap()).collect();
            let a_ref: Vec<f32> = a_h.iter().map(|&h| f16_to_f32(h)).collect();
            let b_ref: Vec<f32> = b_h.iter().map(|&h| f16_to_f32(h)).collect();
            assert_rel_eq(halfvec_l2_squared(&a_h, &b_h), dense_l2_squared_scalar(&a_ref, &b_ref), &format!("hv l2sq dim={dim}"));
            assert_rel_eq(halfvec_l2(&a_h, &b_h), dense_l2_squared_scalar(&a_ref, &b_ref).sqrt(), &format!("hv l2 dim={dim}"));
            assert_rel_eq(halfvec_dot(&a_h, &b_h), dense_dot_scalar(&a_ref, &b_ref), &format!("hv dot dim={dim}"));
            assert_rel_eq(halfvec_norm(&a_h), dense_norm_scalar_ref(&a_ref), &format!("hv norm dim={dim}"));
            assert_rel_eq(halfvec_cosine_distance(&a_h, &b_h), dense_cosine_distance_scalar(&a_ref, &b_ref), &format!("hv cos dim={dim}"));
            assert_rel_eq(halfvec_l1(&a_h, &b_h), dense_l1_scalar(&a_ref, &b_ref), &format!("hv l1 dim={dim}"));
        }

        // dense_norm extreme finite f32 values do not overflow/underflow in f64.
        assert_rel_eq(dense_norm(&[f32::MAX, f32::MAX]), f64::from(f32::MAX) * std::f64::consts::SQRT_2, "norm f32::MAX");
        let f32_sub = f32::from_bits(1);
        assert_rel_eq(dense_norm(&[f32_sub, f32_sub]), f64::from(f32_sub) * std::f64::consts::SQRT_2, "norm f32 subnormal");
        assert_eq!(dense_norm(&[]), 0.0);
        assert!(dense_norm(&[f32::NAN, 1.0]).is_nan());
        assert_eq!(dense_norm(&[f32::INFINITY, 1.0]), f64::INFINITY);
        assert_eq!(dense_norm(&[f32::NEG_INFINITY, 1.0]), f64::INFINITY);

        // halfvec raw f16 NaN, ±Inf, and subnormals across chunk boundaries.
        let h_sub: u16 = 0x0001; // smallest positive f16 subnormal (2^-24)
        let h_one: u16 = 0x3C00; // 1.0
        let h_nan: u16 = 0x7E00; // quiet NaN
        let h_pinf: u16 = 0x7C00; // +Inf
        let h_ninf: u16 = 0xFC00; // -Inf
        for dim in [1usize, 7, 8, 63, 64, 65, 128] {
            let sub_a = vec![h_sub; dim];
            let sub_b = vec![h_one; dim];
            let sub_ar: Vec<f32> = sub_a.iter().map(|&h| f16_to_f32(h)).collect();
            let sub_br: Vec<f32> = sub_b.iter().map(|&h| f16_to_f32(h)).collect();
            assert_rel_eq(halfvec_l2_squared(&sub_a, &sub_b), dense_l2_squared_scalar(&sub_ar, &sub_br), "hv sub l2sq");
            assert_rel_eq(halfvec_dot(&sub_a, &sub_b), dense_dot_scalar(&sub_ar, &sub_br), "hv sub dot");
            assert_rel_eq(halfvec_norm(&sub_a), dense_norm_scalar_ref(&sub_ar), "hv sub norm");
            assert_rel_eq(halfvec_cosine_distance(&sub_a, &sub_b), dense_cosine_distance_scalar(&sub_ar, &sub_br), "hv sub cos");
            assert_rel_eq(halfvec_l1(&sub_a, &sub_b), dense_l1_scalar(&sub_ar, &sub_br), "hv sub l1");

            let mut nan_a = sub_b.clone();
            nan_a[dim - 1] = h_nan;
            assert!(halfvec_l2(&nan_a, &sub_b).is_nan());
            assert!(halfvec_l2_squared(&nan_a, &sub_b).is_nan());
            assert!(halfvec_dot(&nan_a, &sub_b).is_nan());
            assert!(halfvec_norm(&nan_a).is_nan());
            assert!(halfvec_cosine_distance(&nan_a, &sub_b).is_nan());
            assert!(halfvec_l1(&nan_a, &sub_b).is_nan());

            for inf_h in [h_pinf, h_ninf] {
                let mut inf_a = sub_b.clone();
                inf_a[dim - 1] = inf_h;
                let inf_ar: Vec<f32> = inf_a.iter().map(|&h| f16_to_f32(h)).collect();
                assert_rel_eq(halfvec_l2_squared(&inf_a, &sub_b), dense_l2_squared_scalar(&inf_ar, &sub_br), "hv inf l2sq");
                assert_rel_eq(halfvec_dot(&inf_a, &sub_b), dense_dot_scalar(&inf_ar, &sub_br), "hv inf dot");
                assert_rel_eq(halfvec_norm(&inf_a), dense_norm_scalar_ref(&inf_ar), "hv inf norm");
                assert_rel_eq(halfvec_cosine_distance(&inf_a, &sub_b), dense_cosine_distance_scalar(&inf_ar, &sub_br), "hv inf cos");
                assert_rel_eq(halfvec_l1(&inf_a, &sub_b), dense_l1_scalar(&inf_ar, &sub_br), "hv inf l1");
            }
        }

        // halfvec dimension mismatch error preserved on all distance functions.
        for sym in [
            "halfvec_l2_distance",
            "halfvec_l2_squared_distance",
            "halfvec_inner_product",
            "halfvec_negative_inner_product",
            "halfvec_cosine_distance",
            "halfvec_l1_distance",
        ] {
            let err = match call(sym, &[Datum::Text("[1,2]".into()), Datum::Text("[1,2,3]".into())]) {
                Err(e) => e,
                Ok(_) => panic!("{sym}: expected dimension mismatch error"),
            };
            assert_eq!(err.sqlstate, SqlState::DATA_EXCEPTION, "{sym}");
        }
    }
}
