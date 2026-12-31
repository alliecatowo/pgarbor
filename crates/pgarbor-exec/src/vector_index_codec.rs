//! Vector element representation, KV key constructors, binary codecs, and distance helpers.

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::contrib::vector::{
    bit_hamming_bytes, bit_jaccard_bytes, decode_f32_bytes, decode_index_vector,
    dense_cosine_distance, dense_dot, dense_l1, dense_l2_squared, encode_f32_bytes,
    sparse_cosine_distance, sparse_dot, sparse_l1, sparse_l2_squared, Sparsevec, VECTOR_MAX_DIM,
};

use super::index_key;
use super::{TAG_CENTROID, TAG_LIST, TAG_META, TAG_NODE, TAG_REV};


pub(super) fn metric_to_u8(m: VectorMetric) -> u8 {
    match m {
        VectorMetric::L2 => 0,
        VectorMetric::Cosine => 1,
        VectorMetric::InnerProduct => 2,
        VectorMetric::L1 => 3,
        VectorMetric::Hamming => 4,
        VectorMetric::Jaccard => 5,
    }
}

/// Mask unused trailing bits in the final byte of an MSB-first packed bit vector.
pub(super) fn mask_trailing_bits(bit_len: u32, bytes: &mut [u8]) {
    let rem = bit_len % 8;
    if rem != 0
        && let Some(last) = bytes.last_mut() {
            *last &= 0xFFu8 << (8 - rem);
        }
}

/// Sentinel header word marking a sparse-encoded vector payload in KV index records.
/// Dense vectors always have `dim <= VECTOR_MAX_DIM` (`16_000`) and bit vectors have
/// `bit_len <= MAX_PACKED_BIT_LEN` (`0x00FF_FFFF`), so `u32::MAX` never collides.
pub(super) const SPARSE_ELEM_TAG: u32 = u32::MAX;

/// Internal element representation stored in HNSW/IVFFlat graphs.
/// Dense vectors use `f32` slices (100% compatible with existing KV layout);
/// high-dimensional `sparsevec` (`dim > VECTOR_MAX_DIM`) stores compact sorted sparse pairs;
/// binary-quantized bit vectors use MSB-first packed bytes with exact popcount distances.
#[derive(Clone, Debug, PartialEq)]
pub enum Elem {
    Dense(Vec<f32>),
    Sparse(Sparsevec),
    Bits { bit_len: u32, bytes: Vec<u8> },
}

impl Elem {
    pub(super) fn encode_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Elem::Dense(v) => Ok(encode_f32_bytes(v)),
            Elem::Sparse(sp) => encode_sparse_bytes(sp),
            Elem::Bits { bit_len, bytes } => Ok(encode_bit_bytes(*bit_len, bytes)),
        }
    }

    pub(super) fn encode_into(&self, out: &mut Vec<u8>) -> Result<()> {
        match self {
            Elem::Dense(v) => {
                let dim = u32::try_from(v.len()).map_err(|_| {
                    PgError::new(
                        SqlState::PROGRAM_LIMIT_EXCEEDED,
                        "dense vector dimension exceeds u32 limit",
                    )
                })?;
                out.reserve(4 + v.len() * 4);
                out.extend_from_slice(&dim.to_le_bytes());
                for &x in v {
                    out.extend_from_slice(&x.to_le_bytes());
                }
                Ok(())
            }
            Elem::Sparse(sp) => encode_sparse_into(sp, out),
            Elem::Bits { bit_len, bytes } => {
                encode_bit_into(*bit_len, bytes, out);
                Ok(())
            }
        }
    }

    pub(super) fn encoded_len(&self) -> usize {
        match self {
            Elem::Dense(v) => 4 + v.len() * 4,
            Elem::Sparse(sp) => 12 + sp.indices.len() * 8,
            Elem::Bits { bit_len, .. } => 4 + (*bit_len as usize).div_ceil(8),
        }
    }

    pub(super) fn decode_bytes(buf: &[u8], is_bit: bool) -> Result<Self> {
        if is_bit {
            let (bit_len, bytes) = decode_bit_bytes(buf)?;
            Ok(Elem::Bits { bit_len, bytes })
        } else if buf.len() >= 4 && u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) == SPARSE_ELEM_TAG {
            Ok(Elem::Sparse(decode_sparse_bytes(buf)?))
        } else {
            Ok(Elem::Dense(decode_f32_bytes(buf)?))
        }
    }
}

pub(super) fn encode_sparse_bytes(sp: &Sparsevec) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(12 + sp.indices.len() * 8);
    encode_sparse_into(sp, &mut out)?;
    Ok(out)
}

pub(super) fn encode_sparse_into(sp: &Sparsevec, out: &mut Vec<u8>) -> Result<()> {
    let nnz = u32::try_from(sp.indices.len()).map_err(|_| {
        PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "sparse vector entry count exceeds u32 limit",
        )
    })?;
    out.reserve(12 + sp.indices.len() * 8);
    out.extend_from_slice(&SPARSE_ELEM_TAG.to_le_bytes());
    out.extend_from_slice(&sp.dim.to_le_bytes());
    out.extend_from_slice(&nnz.to_le_bytes());
    for &idx in &sp.indices {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    for &v in &sp.values {
        out.extend_from_slice(&v.to_le_bytes());
    }
    Ok(())
}

pub(super) fn decode_sparse_bytes(buf: &[u8]) -> Result<Sparsevec> {
    if buf.len() < 12 {
        return Err(PgError::internal("truncated sparse vector index bytes"));
    }
    let dim = i32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let nnz = u32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]) as usize;
    let body = nnz.checked_mul(8).ok_or_else(|| PgError::internal("sparse vector index size overflow"))?;
    let expected = 12usize.checked_add(body).ok_or_else(|| PgError::internal("sparse vector index size overflow"))?;
    if dim < 1 || buf.len() != expected {
        return Err(PgError::internal("corrupt sparse vector index bytes"));
    }
    let mut indices = Vec::with_capacity(nnz);
    let mut values = Vec::with_capacity(nnz);
    let mut pos = 12usize;
    for _ in 0..nnz {
        let idx = i32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
        if idx < 0 || idx >= dim {
            return Err(PgError::internal("corrupt sparse vector index coordinate"));
        }
        indices.push(idx);
        pos += 4;
    }
    for _ in 0..nnz {
        let v = f32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]);
        if !v.is_finite() {
            return Err(PgError::internal("corrupt sparse vector index value"));
        }
        values.push(v);
        pos += 4;
    }
    Ok(Sparsevec { dim, indices, values })
}

pub(super) fn encode_bit_bytes(bit_len: u32, bytes: &[u8]) -> Vec<u8> {
    let nbytes = (bit_len as usize).div_ceil(8);
    let mut out = Vec::with_capacity(4 + nbytes);
    encode_bit_into(bit_len, bytes, &mut out);
    out
}

pub(super) fn encode_bit_into(bit_len: u32, bytes: &[u8], out: &mut Vec<u8>) {
    let nbytes = (bit_len as usize).div_ceil(8);
    let base = out.len();
    out.reserve(4 + nbytes);
    out.extend_from_slice(&bit_len.to_le_bytes());
    let take = bytes.len().min(nbytes);
    out.extend_from_slice(&bytes[..take]);
    if take < nbytes {
        out.resize(base + 4 + nbytes, 0);
    }
    mask_trailing_bits(bit_len, &mut out[base + 4..base + 4 + nbytes]);
}

pub(super) fn decode_bit_bytes(buf: &[u8]) -> Result<(u32, Vec<u8>)> {
    if buf.len() < 4 {
        return Err(PgError::internal("truncated bit vector index bytes"));
    }
    let bit_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let nbytes = (bit_len as usize).div_ceil(8);
    let expected = 4usize
        .checked_add(nbytes)
        .ok_or_else(|| PgError::internal("bit vector index size overflow"))?;
    if buf.len() != expected {
        return Err(PgError::internal("corrupt bit vector index bytes"));
    }
    let mut bytes = buf[4..].to_vec();
    mask_trailing_bits(bit_len, &mut bytes);
    Ok((bit_len, bytes))
}

/// Losslessly pack a bit string into finite exact integer `f32` values (24 bits per lane) so it
/// can traverse the existing `eval_query_vector -> HnswSearch::new / ivfflat_search` boundary
/// with zero NaN/Inf/precision loss.
pub(super) const MAX_PACKED_BIT_LEN: u32 = 0x00FF_FFFF;

pub(super) fn pack_bits_to_f32(bit_len: u32, bytes: &[u8]) -> Result<Vec<f32>> {
    if bit_len > MAX_PACKED_BIT_LEN {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "bit string is too large for vector index",
        ));
    }
    let nbytes = (bit_len as usize).div_ceil(8);
    if bytes.len() < nbytes {
        return Err(PgError::internal("truncated bit string bytes"));
    }
    let rem = bit_len % 8;
    let last_mask = if rem == 0 { 0xFFu8 } else { 0xFFu8 << (8 - rem) };
    let n_chunks = nbytes.div_ceil(3);
    let mut out = Vec::with_capacity(1 + n_chunks);
    out.push(bit_len as f32);
    for c in 0..n_chunks {
        let base = c * 3;
        let get_b = |idx: usize| -> u8 {
            if idx >= nbytes {
                0
            } else if rem != 0 && idx == nbytes - 1 {
                bytes[idx] & last_mask
            } else {
                bytes[idx]
            }
        };
        let word = u32::from(get_b(base))
            | (u32::from(get_b(base + 1)) << 8)
            | (u32::from(get_b(base + 2)) << 16);
        out.push(word as f32);
    }
    Ok(out)
}

pub(super) fn unpack_bits_from_f32(packed: &[f32]) -> Result<Elem> {
    let Some(&len_f) = packed.first() else {
        return Err(PgError::internal("empty packed bit query vector"));
    };
    if !len_f.is_finite() || len_f < 0.0 || len_f > MAX_PACKED_BIT_LEN as f32 || len_f.fract() != 0.0 {
        return Err(PgError::internal("invalid packed bit query length"));
    }
    let bit_len = len_f as u32;
    let nbytes = (bit_len as usize).div_ceil(8);
    let n_chunks = nbytes.div_ceil(3);
    if packed.len() != 1 + n_chunks {
        return Err(PgError::internal("corrupt packed bit query vector length"));
    }
    let mut bytes = Vec::with_capacity(nbytes);
    for &lane in &packed[1..] {
        if !lane.is_finite() || !(0.0..=16_777_215.0).contains(&lane) || lane.fract() != 0.0 {
            return Err(PgError::internal("corrupt packed bit query word"));
        }
        let w = lane as u32;
        if bytes.len() < nbytes {
            bytes.push((w & 0xFF) as u8);
        }
        if bytes.len() < nbytes {
            bytes.push(((w >> 8) & 0xFF) as u8);
        }
        if bytes.len() < nbytes {
            bytes.push(((w >> 16) & 0xFF) as u8);
        }
    }
    mask_trailing_bits(bit_len, &mut bytes);
    Ok(Elem::Bits { bit_len, bytes })
}

pub(super) fn elem_from_query_f32(metric: VectorMetric, query: &[f32]) -> Result<Elem> {
    if metric.is_bit() {
        unpack_bits_from_f32(query)
    } else {
        Ok(Elem::Dense(query.to_vec()))
    }
}

pub(super) fn decode_text_elem(s: &str) -> Result<Elem> {
    let t = s.trim();
    if t.starts_with('{') {
        let sp = Sparsevec::parse(t)?;
        if (sp.dim as usize) <= VECTOR_MAX_DIM {
            Ok(Elem::Dense(sp.to_dense()?))
        } else {
            Ok(Elem::Sparse(sp))
        }
    } else {
        Ok(Elem::Dense(decode_index_vector(t)?))
    }
}

pub(super) fn elem_distance(metric: VectorMetric, a: &Elem, b: &Elem) -> f64 {
    match (metric, a, b) {
        (VectorMetric::L2, Elem::Dense(x), Elem::Dense(y)) => {
            if x.len() != y.len() {
                return f64::INFINITY;
            }
            let d = dense_l2_squared(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::Cosine, Elem::Dense(x), Elem::Dense(y)) => {
            if x.len() != y.len() {
                return f64::INFINITY;
            }
            let d = dense_cosine_distance(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::InnerProduct, Elem::Dense(x), Elem::Dense(y)) => {
            if x.len() != y.len() {
                return f64::INFINITY;
            }
            let d = -dense_dot(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::L1, Elem::Dense(x), Elem::Dense(y)) => {
            if x.len() != y.len() {
                return f64::INFINITY;
            }
            let d = dense_l1(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::L2, Elem::Sparse(x), Elem::Sparse(y)) => {
            if x.dim != y.dim {
                return f64::INFINITY;
            }
            let d = sparse_l2_squared(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::Cosine, Elem::Sparse(x), Elem::Sparse(y)) => {
            if x.dim != y.dim {
                return f64::INFINITY;
            }
            let d = sparse_cosine_distance(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::InnerProduct, Elem::Sparse(x), Elem::Sparse(y)) => {
            if x.dim != y.dim {
                return f64::INFINITY;
            }
            let d = -sparse_dot(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (VectorMetric::L1, Elem::Sparse(x), Elem::Sparse(y)) => {
            if x.dim != y.dim {
                return f64::INFINITY;
            }
            let d = sparse_l1(x, y);
            if d.is_nan() { f64::INFINITY } else { d }
        }
        (
            VectorMetric::Hamming,
            Elem::Bits { bit_len: la, bytes: ba },
            Elem::Bits { bit_len: lb, bytes: bb },
        ) => {
            if la != lb {
                return f64::INFINITY;
            }
            bit_hamming_bytes(ba, bb, *la)
        }
        (
            VectorMetric::Jaccard,
            Elem::Bits { bit_len: la, bytes: ba },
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

/// Deterministic SplitMix64 PRNG (wasm32-safe, zero external crates).
pub(super) fn next_rand_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub(super) fn rand_unit_f64(state: &mut u64) -> f64 {
    let r = next_rand_u64(state) >> 11;
    ((r as f64) + 1.0) / ((1u64 << 53) as f64 + 1.0)
}

// ---------------------------------------------------------------------------------------------
// Key builders
// ---------------------------------------------------------------------------------------------

pub(super) fn meta_key(index_oid: Oid) -> Vec<u8> {
    let mut k = Vec::with_capacity(5);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_META);
    k
}

pub(super) fn node_key(index_oid: Oid, rowid: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(13);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_NODE);
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}

pub(super) fn node_prefix(index_oid: Oid) -> Vec<u8> {
    let mut k = Vec::with_capacity(5);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_NODE);
    k
}

#[inline]
pub(super) fn node_key_stack(index_oid: Oid, rowid: u64) -> [u8; 13] {
    let p = index_key::index_prefix(index_oid);
    let r = rowid.to_be_bytes();
    [p[0], p[1], p[2], p[3], TAG_NODE, r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]]
}

pub(super) fn centroid_key(index_oid: Oid, list_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_CENTROID);
    k.extend_from_slice(&list_id.to_be_bytes());
    k
}

pub(super) fn list_prefix(index_oid: Oid, list_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_LIST);
    k.extend_from_slice(&list_id.to_be_bytes());
    k
}

pub(super) fn list_entry_key(index_oid: Oid, list_id: u32, rowid: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(17);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_LIST);
    k.extend_from_slice(&list_id.to_be_bytes());
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}

pub(super) fn rev_key(index_oid: Oid, rowid: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(13);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_REV);
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}


pub(super) fn hnsw_payload_end(buf: &[u8], len_hdr: u32, is_bit: bool) -> Result<usize> {
    if is_bit {
        let payload_body = (len_hdr as usize).div_ceil(8);
        8usize.checked_add(payload_body).ok_or_else(|| PgError::internal("HNSW node size overflow"))
    } else if len_hdr == SPARSE_ELEM_TAG {
        if buf.len() < 16 {
            return Err(PgError::internal("truncated sparse HNSW node"));
        }
        let nnz = u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]) as usize;
        let body = nnz.checked_mul(8).ok_or_else(|| PgError::internal("HNSW sparse size overflow"))?;
        16usize.checked_add(body).ok_or_else(|| PgError::internal("HNSW sparse size overflow"))
    } else {
        let payload_body = (len_hdr as usize)
            .checked_mul(4)
            .ok_or_else(|| PgError::internal("HNSW node dim overflow"))?;
        8usize.checked_add(payload_body).ok_or_else(|| PgError::internal("HNSW node size overflow"))
    }
}
