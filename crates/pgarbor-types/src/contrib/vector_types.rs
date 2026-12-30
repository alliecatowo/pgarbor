//! `pgvector` data types: `Vector`, `Halfvec`, and `Sparsevec`.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use pgarbor_common::{PgError, Result, SqlState};

use super::{
    check_dim, check_f32, cmp_f32_slices, data_err, f16_to_f32, f32_sort_bytes, f32_to_f16,
    f32_to_f16_bits_checked, fmt_f32, limit_err, parse_bracket_floats, syntax_err,
    SPARSEVEC_MAX_DIM, SPARSEVEC_MAX_NNZ,
};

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
