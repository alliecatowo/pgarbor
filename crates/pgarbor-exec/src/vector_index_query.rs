//! Prepared query representations, raw LE distance kernels, and compact `u64` visited sets.

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::{PgError, Result};
use pgarbor_types::contrib::vector::{
    bit_hamming_bytes, bit_jaccard_bytes, dense_cosine_distance, dense_dot, dense_l1,
    dense_l2_squared, sparse_cosine_distance, sparse_dot, sparse_l1, sparse_l2_squared, Sparsevec,
};

use super::codec::{hnsw_payload_end, Elem};

// ---------------------------------------------------------------------------------------------
// Fast query preparation, raw decode, compact bitset/set, and snapshot-keyed HNSW graph cache
// ---------------------------------------------------------------------------------------------

pub(super) enum PreparedQuery {
    CosineUnit { unit: Vec<f32>, is_zero: bool, orig: Vec<f32> },
    Dense(Vec<f32>),
    Sparse(Sparsevec),
    Bits { bit_len: u32, bytes: Vec<u8> },
}

impl PreparedQuery {
    pub(super) fn from_elem(metric: VectorMetric, elem: Elem) -> Self {
        match (metric, elem) {
            (VectorMetric::Cosine, Elem::Dense(orig)) => {
                let norm = dense_dot(&orig, &orig).sqrt();
                if norm > 0.0 && norm.is_finite() {
                    let inv = 1.0 / norm;
                    let unit = orig.iter().map(|&x| (f64::from(x) * inv) as f32).collect();
                    Self::CosineUnit { unit, is_zero: false, orig }
                } else {
                    let unit = vec![0.0; orig.len()];
                    Self::CosineUnit { unit, is_zero: true, orig }
                }
            }
            (_, Elem::Dense(v)) => Self::Dense(v),
            (_, Elem::Sparse(sp)) => Self::Sparse(sp),
            (_, Elem::Bits { bit_len, bytes }) => Self::Bits { bit_len, bytes },
        }
    }

    pub(super) fn dist_to_elem(&self, metric: VectorMetric, b: &Elem) -> f64 {
        match (metric, self, b) {
            (VectorMetric::Cosine, Self::CosineUnit { orig, .. }, Elem::Dense(y)) => {
                if orig.len() != y.len() {
                    return f64::INFINITY;
                }
                let d = dense_cosine_distance(orig, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::L2, Self::Dense(x), Elem::Dense(y)) => {
                if x.len() != y.len() {
                    return f64::INFINITY;
                }
                let d = dense_l2_squared(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::InnerProduct, Self::Dense(x), Elem::Dense(y)) => {
                if x.len() != y.len() {
                    return f64::INFINITY;
                }
                let d = -dense_dot(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::L1, Self::Dense(x), Elem::Dense(y)) => {
                if x.len() != y.len() {
                    return f64::INFINITY;
                }
                let d = dense_l1(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::L2, Self::Sparse(x), Elem::Sparse(y)) => {
                if x.dim != y.dim {
                    return f64::INFINITY;
                }
                let d = sparse_l2_squared(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::Cosine, Self::Sparse(x), Elem::Sparse(y)) => {
                if x.dim != y.dim {
                    return f64::INFINITY;
                }
                let d = sparse_cosine_distance(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::InnerProduct, Self::Sparse(x), Elem::Sparse(y)) => {
                if x.dim != y.dim {
                    return f64::INFINITY;
                }
                let d = -sparse_dot(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::L1, Self::Sparse(x), Elem::Sparse(y)) => {
                if x.dim != y.dim {
                    return f64::INFINITY;
                }
                let d = sparse_l1(x, y);
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (
                VectorMetric::Hamming,
                Self::Bits { bit_len: la, bytes: ba },
                Elem::Bits { bit_len: lb, bytes: bb },
            ) => {
                if la != lb {
                    return f64::INFINITY;
                }
                bit_hamming_bytes(ba, bb, *la)
            }
            (
                VectorMetric::Jaccard,
                Self::Bits { bit_len: la, bytes: ba },
                Elem::Bits { bit_len: lb, bytes: bb },
            ) => {
                if la != lb {
                    return f64::INFINITY;
                }
                bit_jaccard_bytes(ba, bb, *la)
            }
            _ => f64::INFINITY,
        }
    }

    #[inline]
    pub(super) fn dist_to_raw(&self, metric: VectorMetric, payload: &[u8]) -> f64 {
        match (metric, self) {
            (VectorMetric::Cosine, Self::CosineUnit { unit, is_zero, .. }) => {
                if *is_zero {
                    return f64::INFINITY;
                }
                let Some((dim, data)) = raw_dense_parts(payload) else {
                    return f64::INFINITY;
                };
                if dim != unit.len() {
                    return f64::INFINITY;
                }
                let (dot, norm_sq) = fast_dot_and_norm_sq_f32_le(unit, data);
                if norm_sq <= 0.0 || !norm_sq.is_finite() || !dot.is_finite() {
                    return f64::INFINITY;
                }
                let cos = (dot / norm_sq.sqrt()).clamp(-1.0, 1.0);
                let d = 1.0 - cos;
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::L2, Self::Dense(q)) => {
                let Some((dim, data)) = raw_dense_parts(payload) else {
                    return f64::INFINITY;
                };
                if dim != q.len() {
                    return f64::INFINITY;
                }
                let d = f64::from(fast_l2_sq_f32_le(q, data));
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::InnerProduct, Self::Dense(q)) => {
                let Some((dim, data)) = raw_dense_parts(payload) else {
                    return f64::INFINITY;
                };
                if dim != q.len() {
                    return f64::INFINITY;
                }
                let d = -f64::from(fast_dot_f32_le(q, data));
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (VectorMetric::L1, Self::Dense(q)) => {
                let Some((dim, data)) = raw_dense_parts(payload) else {
                    return f64::INFINITY;
                };
                if dim != q.len() {
                    return f64::INFINITY;
                }
                let d = f64::from(fast_l1_f32_le(q, data));
                if d.is_nan() { f64::INFINITY } else { d }
            }
            (_, Self::Sparse(_)) => {
                let Ok(elem) = Elem::decode_bytes(payload, false) else {
                    return f64::INFINITY;
                };
                self.dist_to_elem(metric, &elem)
            }
            (VectorMetric::Hamming, Self::Bits { bit_len: la, bytes: ba }) => {
                let Some((lb, bb)) = raw_bit_parts(payload) else {
                    return f64::INFINITY;
                };
                if *la != lb {
                    return f64::INFINITY;
                }
                bit_hamming_bytes(ba, bb, *la)
            }
            (VectorMetric::Jaccard, Self::Bits { bit_len: la, bytes: ba }) => {
                let Some((lb, bb)) = raw_bit_parts(payload) else {
                    return f64::INFINITY;
                };
                if *la != lb {
                    return f64::INFINITY;
                }
                bit_jaccard_bytes(ba, bb, *la)
            }
            _ => f64::INFINITY,
        }
    }
}

#[inline]
pub(super) fn raw_dense_parts(payload: &[u8]) -> Option<(usize, &[u8])> {
    if payload.len() < 4 {
        return None;
    }
    let dim = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
    let body = dim.checked_mul(4)?;
    if payload.len() != 4 + body {
        return None;
    }
    Some((dim, &payload[4..]))
}

#[inline]
pub(super) fn raw_bit_parts(payload: &[u8]) -> Option<(u32, &[u8])> {
    if payload.len() < 4 {
        return None;
    }
    let bit_len = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
    let nbytes = (bit_len as usize).div_ceil(8);
    if payload.len() != 4 + nbytes {
        return None;
    }
    Some((bit_len, &payload[4..]))
}

#[inline]
pub(super) fn read_f32_le(bytes: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

#[inline]
pub(super) fn fast_dot_and_norm_sq_f32_le(q: &[f32], data: &[u8]) -> (f64, f64) {
    let mut d0 = 0.0f32;
    let mut d1 = 0.0f32;
    let mut d2 = 0.0f32;
    let mut d3 = 0.0f32;
    let mut n0 = 0.0f32;
    let mut n1 = 0.0f32;
    let mut n2 = 0.0f32;
    let mut n3 = 0.0f32;
    let mut qc = q.chunks_exact(4);
    let mut bc = data.chunks_exact(16);
    for (x, y) in qc.by_ref().zip(bc.by_ref()) {
        let y0 = read_f32_le(y, 0);
        let y1 = read_f32_le(y, 4);
        let y2 = read_f32_le(y, 8);
        let y3 = read_f32_le(y, 12);
        d0 += x[0] * y0;
        d1 += x[1] * y1;
        d2 += x[2] * y2;
        d3 += x[3] * y3;
        n0 += y0 * y0;
        n1 += y1 * y1;
        n2 += y2 * y2;
        n3 += y3 * y3;
    }
    let mut dot_rem = 0.0f32;
    let mut norm_rem = 0.0f32;
    for (&x, y) in qc.remainder().iter().zip(bc.remainder().chunks_exact(4)) {
        let yv = f32::from_le_bytes([y[0], y[1], y[2], y[3]]);
        dot_rem += x * yv;
        norm_rem += yv * yv;
    }
    (
        f64::from((d0 + d1) + (d2 + d3) + dot_rem),
        f64::from((n0 + n1) + (n2 + n3) + norm_rem),
    )
}

#[inline]
pub(super) fn fast_dot_f32_le(q: &[f32], data: &[u8]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut qc = q.chunks_exact(4);
    let mut bc = data.chunks_exact(16);
    for (x, y) in qc.by_ref().zip(bc.by_ref()) {
        s0 += x[0] * read_f32_le(y, 0);
        s1 += x[1] * read_f32_le(y, 4);
        s2 += x[2] * read_f32_le(y, 8);
        s3 += x[3] * read_f32_le(y, 12);
    }
    let mut rem = 0.0f32;
    for (&x, y) in qc.remainder().iter().zip(bc.remainder().chunks_exact(4)) {
        rem += x * f32::from_le_bytes([y[0], y[1], y[2], y[3]]);
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
pub(super) fn fast_l2_sq_f32_le(q: &[f32], data: &[u8]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut qc = q.chunks_exact(4);
    let mut bc = data.chunks_exact(16);
    for (x, y) in qc.by_ref().zip(bc.by_ref()) {
        let d0 = x[0] - read_f32_le(y, 0);
        let d1 = x[1] - read_f32_le(y, 4);
        let d2 = x[2] - read_f32_le(y, 8);
        let d3 = x[3] - read_f32_le(y, 12);
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut rem = 0.0f32;
    for (&x, y) in qc.remainder().iter().zip(bc.remainder().chunks_exact(4)) {
        let d = x - f32::from_le_bytes([y[0], y[1], y[2], y[3]]);
        rem += d * d;
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
pub(super) fn fast_l1_f32_le(q: &[f32], data: &[u8]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut qc = q.chunks_exact(4);
    let mut bc = data.chunks_exact(16);
    for (x, y) in qc.by_ref().zip(bc.by_ref()) {
        s0 += (x[0] - read_f32_le(y, 0)).abs();
        s1 += (x[1] - read_f32_le(y, 4)).abs();
        s2 += (x[2] - read_f32_le(y, 8)).abs();
        s3 += (x[3] - read_f32_le(y, 12)).abs();
    }
    let mut rem = 0.0f32;
    for (&x, y) in qc.remainder().iter().zip(bc.remainder().chunks_exact(4)) {
        rem += (x - f32::from_le_bytes([y[0], y[1], y[2], y[3]])).abs();
    }
    (s0 + s1) + (s2 + s3) + rem
}

/// Zero-alloc slice view of a `TAG_NODE` record: returns `(payload_slice, layers_bytes)`.
pub(super) fn split_hnsw_node_raw(buf: &[u8], is_bit: bool) -> Result<(&[u8], &[u8])> {
    if buf.len() < 8 {
        return Err(PgError::internal("corrupt HNSW node"));
    }
    let len_hdr = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let vec_end = hnsw_payload_end(buf, len_hdr, is_bit)?;
    if buf.len() < vec_end + 4 {
        return Err(PgError::internal("truncated HNSW node"));
    }
    Ok((&buf[4..vec_end], &buf[vec_end..]))
}

/// Return raw LE `u64` neighbor bytes for `target_layer` without allocating.
pub(super) fn raw_layer_neighbors(layers_buf: &[u8], target_layer: usize) -> Result<Option<&[u8]>> {
    if layers_buf.len() < 4 {
        return Err(PgError::internal("truncated HNSW node layers"));
    }
    let n_layers = u32::from_le_bytes([layers_buf[0], layers_buf[1], layers_buf[2], layers_buf[3]]) as usize;
    if target_layer >= n_layers {
        return Ok(None);
    }
    let mut pos = 4usize;
    for lc in 0..=target_layer {
        if pos + 4 > layers_buf.len() {
            return Err(PgError::internal("truncated HNSW neighbor header"));
        }
        let cnt = u32::from_le_bytes([
            layers_buf[pos],
            layers_buf[pos + 1],
            layers_buf[pos + 2],
            layers_buf[pos + 3],
        ]) as usize;
        pos += 4;
        let bytes = cnt.checked_mul(8).ok_or_else(|| PgError::internal("HNSW neighbor overflow"))?;
        if pos + bytes > layers_buf.len() {
            return Err(PgError::internal("truncated HNSW neighbors"));
        }
        if lc == target_layer {
            return Ok(Some(&layers_buf[pos..pos + bytes]));
        }
        pos += bytes;
    }
    Ok(None)
}

#[inline]
pub(super) fn decode_neighbor_ids(raw: &[u8], out: &mut Vec<u64>) {
    out.clear();
    out.reserve(raw.len() / 8);
    for chunk in raw.chunks_exact(8) {
        out.push(u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]));
    }
}

/// Fast open-addressed `u64` set using SplitMix64 mixing (zero SipHash, zero external crates).
pub(super) struct FastU64Set {
    pub(super) slots: Vec<u64>,
    pub(super) has_zero: bool,
    pub(super) len: usize,
}

impl FastU64Set {
    pub(super) fn new() -> Self {
        Self { slots: Vec::new(), has_zero: false, len: 0 }
    }

    pub(super) fn with_capacity(cap: usize) -> Self {
        let pow2 = cap.max(64).next_power_of_two();
        Self { slots: vec![0u64; pow2], has_zero: false, len: 0 }
    }

    #[inline]
    fn mix(mut x: u64) -> usize {
        x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (x ^ (x >> 31)) as usize
    }

    fn grow(&mut self) {
        let new_cap = (self.slots.len() * 2).max(64);
        let mask = new_cap - 1;
        let mut next = vec![0u64; new_cap];
        for &v in &self.slots {
            if v != 0 {
                let mut i = Self::mix(v) & mask;
                while next[i] != 0 {
                    i = (i + 1) & mask;
                }
                next[i] = v;
            }
        }
        self.slots = next;
    }

    #[inline]
    pub(super) fn contains(&self, val: u64) -> bool {
        if val == 0 {
            return self.has_zero;
        }
        if self.slots.is_empty() {
            return false;
        }
        let mask = self.slots.len() - 1;
        let mut i = Self::mix(val) & mask;
        loop {
            let cur = self.slots[i];
            if cur == 0 {
                return false;
            }
            if cur == val {
                return true;
            }
            i = (i + 1) & mask;
        }
    }

    #[inline]
    pub(super) fn insert(&mut self, val: u64) -> bool {
        if val == 0 {
            let fresh = !self.has_zero;
            self.has_zero = true;
            return fresh;
        }
        if self.len * 10 >= self.slots.len() * 7 {
            self.grow();
        }
        let mask = self.slots.len() - 1;
        let mut i = Self::mix(val) & mask;
        loop {
            let cur = self.slots[i];
            if cur == 0 {
                self.slots[i] = val;
                self.len += 1;
                return true;
            }
            if cur == val {
                return false;
            }
            i = (i + 1) & mask;
        }
    }
}

#[inline]
pub(super) fn bitset_test_and_set(bits: &mut [u64], idx: usize) -> bool {
    let word = idx >> 6;
    let mask = 1u64 << (idx & 63);
    let fresh = (bits[word] & mask) == 0;
    bits[word] |= mask;
    fresh
}
