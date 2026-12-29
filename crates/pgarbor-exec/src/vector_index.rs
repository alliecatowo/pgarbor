//! Persistent KV-backed `pgvector` HNSW and IVFFlat indexes.
//!
//! All graph nodes, centroids, and posting lists live inside the index's own KV keyspace
//! (`index_key::index_prefix(idx.oid)`), using `KvRead`/`KvWrite` exclusively. That gives:
//! - Zero-copy CoW branching (`CREATE BRANCH`) for vector indexes automatically.
//! - Full MVCC snapshot consistency and transactional rollback.
//! - Synchronous execution compatible with `wasm32-unknown-unknown`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use pgarbor_catalog::index_am::{self, VectorAm, VectorMetric};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{BranchId, CommitSeq, Oid, PageId, PgError, Result, SqlState};
use pgarbor_core::types::IsolationLevel;
use pgarbor_core::Engine;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::contrib::vector::{
    bit_hamming_bytes, bit_jaccard_bytes, decode_f32_bytes, decode_index_vector,
    dense_cosine_distance, dense_dot, dense_l1, dense_l2_squared, encode_f32_bytes,
    sparse_cosine_distance, sparse_dot, sparse_l1, sparse_l2_squared, Sparsevec, VECTOR_MAX_DIM,
};
use pgarbor_types::Datum;

use crate::eval::eval;
use crate::index_key;
use crate::rowstore::HeapCursor;
use crate::runtime::Executor;
use crate::tabledesc::{IndexDesc, TableDesc};
use crate::txn::kv_scan_vec;

const TAG_META: u8 = b'M';
const TAG_NODE: u8 = b'N';
const TAG_CENTROID: u8 = b'C';
const TAG_LIST: u8 = b'L';
const TAG_REV: u8 = b'R';

const DEFAULT_HNSW_M: usize = 16;
const DEFAULT_HNSW_EF_CONSTRUCTION: usize = 64;
const DEFAULT_HNSW_EF_SEARCH: usize = 40;
const DEFAULT_IVFFLAT_LISTS: usize = 100;
const DEFAULT_IVFFLAT_PROBES: usize = 1;
const MAX_SCAN_TUPLES: usize = 20_000;
const MAX_LLOYD_ITERS: usize = 10;

/// Iterative scan mode matching `pgvector 0.8` `hnsw.iterative_scan`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IterativeScan {
    Off,
    RelaxedOrder,
    StrictOrder,
}

impl IterativeScan {
    fn from_guc(s: Option<&str>) -> Self {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            Some("relaxed_order") => Self::RelaxedOrder,
            Some("strict_order") => Self::StrictOrder,
            _ => Self::Off,
        }
    }
}

/// Information describing a `pgvector` index.
#[derive(Clone, Copy, Debug)]
pub struct VectorIndexInfo {
    pub am: VectorAm,
    pub metric: VectorMetric,
    pub m: usize,
    pub ef_construction: usize,
    pub lists: usize,
    pub quant: crate::vector_sq8::HnswQuantOptions,
}

/// Return `Some(VectorIndexInfo)` if `idx` is an `hnsw` or `ivfflat` vector index.
pub fn info(ex: &Executor, idx: &IndexDesc) -> Option<VectorIndexInfo> {
    let env = &ex.cx.se.env;
    let cat_idx = env.snapshot().index(idx.oid)?;
    let am = index_am::vector_am_of(env, cat_idx.user_am)?;
    let opclass = cat_idx.key_columns().first()?.opclass;
    let metric = index_am::vector_metric_of(env, opclass)?;
    let m_raw = index_am::int_option(&cat_idx.options, "m", DEFAULT_HNSW_M as i64);
    let ef_raw = index_am::int_option(&cat_idx.options, "ef_construction", DEFAULT_HNSW_EF_CONSTRUCTION as i64);
    let lists_raw = index_am::int_option(&cat_idx.options, "lists", DEFAULT_IVFFLAT_LISTS as i64);
    let m = usize::try_from(m_raw.clamp(2, 100)).unwrap_or(DEFAULT_HNSW_M);
    let ef_construction =
        usize::try_from(ef_raw.clamp(4, 1000)).unwrap_or(DEFAULT_HNSW_EF_CONSTRUCTION).max(2 * m);
    let lists = usize::try_from(lists_raw.clamp(1, 32_768)).unwrap_or(DEFAULT_IVFFLAT_LISTS);
    let quant = crate::vector_sq8::HnswQuantOptions::from_options(&cat_idx.options);
    Some(VectorIndexInfo { am, metric, m, ef_construction, lists, quant })
}

fn validate_build_options(ex: &Executor, idx: &IndexDesc, am: VectorAm) -> Result<()> {
    let env = &ex.cx.se.env;
    let snap = env.snapshot();
    let Some(cat_idx) = snap.index(idx.oid) else {
        return Ok(());
    };
    let opts = cat_idx.options.as_slice();
    if opts.is_empty() {
        return Ok(());
    }
    index_am::validate_vector_options(am, opts).map(|_| ()).map_err(|e| {
        if e.sqlstate == SqlState::INVALID_PARAMETER_VALUE {
            e
        } else {
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, e.message.clone())
        }
    })?;
    let quant = crate::vector_sq8::HnswQuantOptions::from_options(opts);
    if quant.is_sq8()
        && let Some(opclass) = cat_idx.key_columns().first().map(|c| c.opclass)
        && let Some(metric) = index_am::vector_metric_of(env, opclass)
        && !matches!(metric, VectorMetric::L2 | VectorMetric::Cosine | VectorMetric::InnerProduct)
    {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("quantization = 'sq8' is not supported for {metric:?} opclass"),
        ));
    }
    Ok(())
}

/// Whether `vector_index` manages `idx`.
pub fn handles(ex: &Executor, idx: &IndexDesc) -> bool {
    let env = &ex.cx.se.env;
    env.snapshot()
        .index(idx.oid)
        .is_some_and(|ci| index_am::vector_am_of(env, ci.user_am).is_some())
}

fn metric_to_u8(m: VectorMetric) -> u8 {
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
fn mask_trailing_bits(bit_len: u32, bytes: &mut [u8]) {
    let rem = bit_len % 8;
    if rem != 0
        && let Some(last) = bytes.last_mut() {
            *last &= 0xFFu8 << (8 - rem);
        }
}

/// Sentinel header word marking a sparse-encoded vector payload in KV index records.
/// Dense vectors always have `dim <= VECTOR_MAX_DIM` (`16_000`) and bit vectors have
/// `bit_len <= MAX_PACKED_BIT_LEN` (`0x00FF_FFFF`), so `u32::MAX` never collides.
const SPARSE_ELEM_TAG: u32 = u32::MAX;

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
    fn encode_bytes(&self) -> Vec<u8> {
        match self {
            Elem::Dense(v) => encode_f32_bytes(v),
            Elem::Sparse(sp) => encode_sparse_bytes(sp),
            Elem::Bits { bit_len, bytes } => encode_bit_bytes(*bit_len, bytes),
        }
    }

    fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            Elem::Dense(v) => {
                out.reserve(4 + v.len() * 4);
                out.extend_from_slice(&(v.len() as u32).to_le_bytes());
                for &x in v {
                    out.extend_from_slice(&x.to_le_bytes());
                }
            }
            Elem::Sparse(sp) => encode_sparse_into(sp, out),
            Elem::Bits { bit_len, bytes } => encode_bit_into(*bit_len, bytes, out),
        }
    }

    fn encoded_len(&self) -> usize {
        match self {
            Elem::Dense(v) => 4 + v.len() * 4,
            Elem::Sparse(sp) => 12 + sp.indices.len() * 8,
            Elem::Bits { bit_len, .. } => 4 + (*bit_len as usize).div_ceil(8),
        }
    }

    fn decode_bytes(buf: &[u8], is_bit: bool) -> Result<Self> {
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

fn encode_sparse_bytes(sp: &Sparsevec) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + sp.indices.len() * 8);
    encode_sparse_into(sp, &mut out);
    out
}

fn encode_sparse_into(sp: &Sparsevec, out: &mut Vec<u8>) {
    out.reserve(12 + sp.indices.len() * 8);
    out.extend_from_slice(&SPARSE_ELEM_TAG.to_le_bytes());
    out.extend_from_slice(&sp.dim.to_le_bytes());
    out.extend_from_slice(&(sp.indices.len() as u32).to_le_bytes());
    for &idx in &sp.indices {
        out.extend_from_slice(&idx.to_le_bytes());
    }
    for &v in &sp.values {
        out.extend_from_slice(&v.to_le_bytes());
    }
}

fn decode_sparse_bytes(buf: &[u8]) -> Result<Sparsevec> {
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

fn encode_bit_bytes(bit_len: u32, bytes: &[u8]) -> Vec<u8> {
    let nbytes = (bit_len as usize).div_ceil(8);
    let mut out = Vec::with_capacity(4 + nbytes);
    encode_bit_into(bit_len, bytes, &mut out);
    out
}

fn encode_bit_into(bit_len: u32, bytes: &[u8], out: &mut Vec<u8>) {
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

fn decode_bit_bytes(buf: &[u8]) -> Result<(u32, Vec<u8>)> {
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
const MAX_PACKED_BIT_LEN: u32 = 0x00FF_FFFF;

fn pack_bits_to_f32(bit_len: u32, bytes: &[u8]) -> Result<Vec<f32>> {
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

fn unpack_bits_from_f32(packed: &[f32]) -> Result<Elem> {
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

fn elem_from_query_f32(metric: VectorMetric, query: &[f32]) -> Result<Elem> {
    if metric.is_bit() {
        unpack_bits_from_f32(query)
    } else {
        Ok(Elem::Dense(query.to_vec()))
    }
}

fn decode_text_elem(s: &str) -> Result<Elem> {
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

fn elem_distance(metric: VectorMetric, a: &Elem, b: &Elem) -> f64 {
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
fn next_rand_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn rand_unit_f64(state: &mut u64) -> f64 {
    let r = next_rand_u64(state) >> 11;
    ((r as f64) + 1.0) / ((1u64 << 53) as f64 + 1.0)
}

// ---------------------------------------------------------------------------------------------
// Key builders
// ---------------------------------------------------------------------------------------------

fn meta_key(index_oid: Oid) -> Vec<u8> {
    let mut k = Vec::with_capacity(5);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_META);
    k
}

fn node_key(index_oid: Oid, rowid: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(13);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_NODE);
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}

fn node_prefix(index_oid: Oid) -> Vec<u8> {
    let mut k = Vec::with_capacity(5);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_NODE);
    k
}

#[inline]
fn node_key_stack(index_oid: Oid, rowid: u64) -> [u8; 13] {
    let p = index_key::index_prefix(index_oid);
    let r = rowid.to_be_bytes();
    [p[0], p[1], p[2], p[3], TAG_NODE, r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]]
}

fn centroid_key(index_oid: Oid, list_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_CENTROID);
    k.extend_from_slice(&list_id.to_be_bytes());
    k
}

fn list_prefix(index_oid: Oid, list_id: u32) -> Vec<u8> {
    let mut k = Vec::with_capacity(9);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_LIST);
    k.extend_from_slice(&list_id.to_be_bytes());
    k
}

fn list_entry_key(index_oid: Oid, list_id: u32, rowid: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(17);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_LIST);
    k.extend_from_slice(&list_id.to_be_bytes());
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}

fn rev_key(index_oid: Oid, rowid: u64) -> Vec<u8> {
    let mut k = Vec::with_capacity(13);
    k.extend_from_slice(&index_key::index_prefix(index_oid));
    k.push(TAG_REV);
    k.extend_from_slice(&rowid.to_be_bytes());
    k
}

// ---------------------------------------------------------------------------------------------
// Serialization
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct HnswMeta {
    m: u32,
    ef_construction: u32,
    metric: u8,
    entry_point: Option<u64>,
    max_level: u32,
    count: u64,
    rng_state: u64,
    quant_mode: u8,
    dim: u32,
}

impl HnswMeta {
    fn new(info: VectorIndexInfo) -> Self {
        Self {
            m: info.m as u32,
            ef_construction: info.ef_construction as u32,
            metric: metric_to_u8(info.metric),
            entry_point: None,
            max_level: 0,
            count: 0,
            rng_state: 0x517C_C1B7_2722_0A95,
            quant_mode: info.quant.quant_mode,
            dim: 0,
        }
    }

    fn encode(&self) -> Vec<u8> {
        crate::vector_sq8::DecodedHnswMeta {
            version: if self.quant_mode != crate::vector_sq8::QUANT_NONE {
                crate::vector_sq8::META_VERSION_V2
            } else {
                crate::vector_sq8::META_VERSION_V1
            },
            m: self.m,
            ef_construction: self.ef_construction,
            metric: self.metric,
            entry_point: self.entry_point,
            max_level: self.max_level,
            count: self.count,
            rng_state: self.rng_state,
            quant_mode: self.quant_mode,
            dim: self.dim,
        }
        .encode()
    }

    fn decode(buf: &[u8]) -> Result<Self> {
        let d = crate::vector_sq8::DecodedHnswMeta::decode(buf)?;
        Ok(Self {
            m: d.m,
            ef_construction: d.ef_construction,
            metric: d.metric,
            entry_point: d.entry_point,
            max_level: d.max_level,
            count: d.count,
            rng_state: d.rng_state,
            quant_mode: d.quant_mode,
            dim: d.dim,
        })
    }
}

fn metric_from_u8(code: u8) -> VectorMetric {
    match code {
        1 => VectorMetric::Cosine,
        2 => VectorMetric::InnerProduct,
        3 => VectorMetric::L1,
        4 => VectorMetric::Hamming,
        5 => VectorMetric::Jaccard,
        _ => VectorMetric::L2,
    }
}

#[derive(Clone, Debug)]
struct HnswNode {
    level: u32,
    elem: Elem,
    neighbors: Vec<Vec<u64>>,
}

impl HnswNode {
    fn encode(&self) -> Vec<u8> {
        let payload = self.elem.encode_bytes();
        let mut buf = Vec::with_capacity(4 + payload.len() + 4 + self.neighbors.len() * 16);
        buf.extend_from_slice(&self.level.to_le_bytes());
        buf.extend_from_slice(&payload);
        buf.extend_from_slice(&(self.neighbors.len() as u32).to_le_bytes());
        for layer in &self.neighbors {
            buf.extend_from_slice(&(layer.len() as u32).to_le_bytes());
            for &id in layer {
                buf.extend_from_slice(&id.to_le_bytes());
            }
        }
        buf
    }

    fn decode(buf: &[u8], is_bit: bool) -> Result<Self> {
        if buf.len() < 8 {
            return Err(PgError::internal("corrupt HNSW node"));
        }
        let level = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let len_hdr = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
        let vec_end = hnsw_payload_end(buf, len_hdr, is_bit)?;
        if buf.len() < vec_end + 4 {
            return Err(PgError::internal("truncated HNSW node"));
        }
        let elem = Elem::decode_bytes(&buf[4..vec_end], is_bit)?;
        let mut pos = vec_end;
        let n_layers = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
        pos += 4;
        let mut neighbors = Vec::with_capacity(n_layers);
        for _ in 0..n_layers {
            if pos + 4 > buf.len() {
                return Err(PgError::internal("truncated HNSW neighbor header"));
            }
            let cnt = u32::from_le_bytes([buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]]) as usize;
            pos += 4;
            let bytes = cnt.checked_mul(8).ok_or_else(|| PgError::internal("HNSW neighbor overflow"))?;
            if pos + bytes > buf.len() {
                return Err(PgError::internal("truncated HNSW neighbors"));
            }
            let mut layer = Vec::with_capacity(cnt);
            for _ in 0..cnt {
                let id = u64::from_le_bytes([
                    buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3],
                    buf[pos + 4], buf[pos + 5], buf[pos + 6], buf[pos + 7],
                ]);
                pos += 8;
                layer.push(id);
            }
            neighbors.push(layer);
        }
        Ok(Self { level, elem, neighbors })
    }
}

#[derive(Clone, Debug)]
struct IvfflatMeta {
    lists: u32,
    metric: u8,
    n_lists: u32,
    count: u64,
}

impl IvfflatMeta {
    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(18);
        buf.push(1);
        buf.extend_from_slice(&self.lists.to_le_bytes());
        buf.push(self.metric);
        buf.extend_from_slice(&self.n_lists.to_le_bytes());
        buf.extend_from_slice(&self.count.to_le_bytes());
        buf
    }

    fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != 18 || buf[0] != 1 {
            return Err(PgError::internal("corrupt IVFFlat metadata"));
        }
        Ok(Self {
            lists: u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]),
            metric: buf[5],
            n_lists: u32::from_le_bytes([buf[6], buf[7], buf[8], buf[9]]),
            count: u64::from_le_bytes([buf[10], buf[11], buf[12], buf[13], buf[14], buf[15], buf[16], buf[17]]),
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Priority queue entry helpers
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct MinDist {
    dist: f64,
    id: u64,
}

impl PartialEq for MinDist {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for MinDist {}
impl PartialOrd for MinDist {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinDist {
    fn cmp(&self, other: &Self) -> Ordering {
        other.dist.total_cmp(&self.dist).then_with(|| other.id.cmp(&self.id))
    }
}

#[derive(Clone, Debug)]
struct ResultCandidate {
    dist: f64,
    id: u64,
    elem: Elem,
}

impl PartialEq for ResultCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for ResultCandidate {}
impl PartialOrd for ResultCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for ResultCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.total_cmp(&other.dist).then_with(|| self.id.cmp(&other.id))
    }
}

// ---------------------------------------------------------------------------------------------
// KV load / save helpers
// ---------------------------------------------------------------------------------------------

fn load_hnsw_meta(ex: &mut Executor, idx_oid: Oid, info: VectorIndexInfo) -> Result<HnswMeta> {
    match ex.txn().get(&meta_key(idx_oid))? {
        Some(bytes) => HnswMeta::decode(&bytes),
        None => Ok(HnswMeta::new(info)),
    }
}

fn save_hnsw_meta(ex: &mut Executor, idx_oid: Oid, meta: &HnswMeta) -> Result<()> {
    ex.txn().put(&meta_key(idx_oid), &meta.encode())
}

fn load_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64, is_bit: bool) -> Result<Option<HnswNode>> {
    match ex.txn().get(&node_key_stack(idx_oid, rowid))? {
        Some(bytes) => Ok(Some(HnswNode::decode(&bytes, is_bit)?)),
        None => Ok(None),
    }
}

fn save_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64, node: &HnswNode) -> Result<()> {
    ex.txn().put(&node_key_stack(idx_oid, rowid), &node.encode())
}

fn extract_row_elem(ex: &mut Executor, idx: &IndexDesc, metric: VectorMetric, row: &[Datum]) -> Result<Option<Elem>> {
    if !index_key::row_in_index(ex, idx, row)? {
        return Ok(None);
    }
    let vals = index_key::index_values(ex, idx, row)?;
    let Some(val) = vals.first() else {
        return Ok(None);
    };
    if metric.is_bit() {
        match val {
            Datum::Null => Ok(None),
            Datum::Bits(bs) => {
                let mut bytes = bs.bytes().to_vec();
                mask_trailing_bits(bs.len(), &mut bytes);
                Ok(Some(Elem::Bits { bit_len: bs.len(), bytes }))
            }
            _ => Err(PgError::internal("bit vector index key is not a bit string value")),
        }
    } else {
        match val {
            Datum::Null => Ok(None),
            Datum::Text(s) => Ok(Some(decode_text_elem(s)?)),
            _ => Err(PgError::internal("vector index key is not a vector value")),
        }
    }
}

fn clear_prefix(ex: &mut Executor, prefix: &[u8]) -> Result<()> {
    let upper = prefix_upper_bound(prefix);
    let upper_b = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    loop {
        let batch = kv_scan_vec(&*ex.txn(), Bound::Included(prefix), upper_b, 1024)?;
        if batch.is_empty() {
            break;
        }
        for (k, _) in batch {
            ex.txn().delete(&k)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// HNSW algorithm
// ---------------------------------------------------------------------------------------------

fn random_level(m: usize, rng: &mut u64) -> u32 {
    let m_l = 1.0 / (m.max(2) as f64).ln();
    let u = rand_unit_f64(rng).clamp(1e-12, 1.0);
    (-u.ln() * m_l).floor().min(16.0) as u32
}

/// Greedy search for the single nearest neighbor at `layer`.
fn hnsw_search_layer_greedy(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
    query: &Elem,
    mut cur_id: u64,
    mut cur_dist: f64,
    mut cur_elem: Elem,
    layer: usize,
) -> Result<(u64, f64, Elem)> {
    let is_bit = metric.is_bit();
    while let Some(cur_node) = load_hnsw_node(ex, idx_oid, cur_id, is_bit)? {
        let Some(neighbors) = cur_node.neighbors.get(layer) else {
            break;
        };
        let mut improved = false;
        for &nb_id in neighbors {
            let Some(nb_node) = load_hnsw_node(ex, idx_oid, nb_id, is_bit)? else {
                continue;
            };
            let d = elem_distance(metric, query, &nb_node.elem);
            if d < cur_dist {
                cur_dist = d;
                cur_id = nb_id;
                cur_elem = nb_node.elem;
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    Ok((cur_id, cur_dist, cur_elem))
}

/// Beam search at `layer`, returning up to `ef` nearest `(dist, rowid)` sorted ascending
/// alongside the elements for those surviving candidates.
type LayerSearchResult = (Vec<(f64, u64)>, HashMap<u64, Elem>);

fn hnsw_search_layer(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
    query: &Elem,
    entry_id: u64,
    entry_dist: f64,
    entry_elem: Elem,
    ef: usize,
    layer: usize,
) -> Result<LayerSearchResult> {
    let is_bit = metric.is_bit();
    let ef = ef.max(1);
    let mut visited = FastU64Set::with_capacity(ef.saturating_mul(4).max(64));
    let mut candidates: BinaryHeap<MinDist> = BinaryHeap::with_capacity(ef.saturating_mul(2));
    let mut results: BinaryHeap<ResultCandidate> = BinaryHeap::with_capacity(ef + 1);

    visited.insert(entry_id);
    candidates.push(MinDist { dist: entry_dist, id: entry_id });
    results.push(ResultCandidate { dist: entry_dist, id: entry_id, elem: entry_elem });
    let mut res_len = 1usize;
    let mut worst_dist = entry_dist;

    while let Some(cur) = candidates.pop() {
        if res_len >= ef && cur.dist > worst_dist {
            break;
        }
        let Some(node) = load_hnsw_node(ex, idx_oid, cur.id, is_bit)? else {
            continue;
        };
        let Some(neighbors) = node.neighbors.get(layer) else {
            continue;
        };
        for &nb_id in neighbors {
            if !visited.insert(nb_id) {
                continue;
            }
            let Some(nb_node) = load_hnsw_node(ex, idx_oid, nb_id, is_bit)? else {
                continue;
            };
            let d = elem_distance(metric, query, &nb_node.elem);
            if res_len < ef || d < worst_dist {
                candidates.push(MinDist { dist: d, id: nb_id });
                results.push(ResultCandidate { dist: d, id: nb_id, elem: nb_node.elem });
                res_len += 1;
                if res_len > ef {
                    results.pop();
                    res_len = ef;
                }
                worst_dist = results.peek().map_or(f64::INFINITY, |w| w.dist);
            }
        }
    }

    let mut out: Vec<(f64, u64)> = Vec::with_capacity(res_len);
    let mut elems: HashMap<u64, Elem> = HashMap::with_capacity(res_len);
    for r in results {
        out.push((r.dist, r.id));
        elems.insert(r.id, r.elem);
    }
    out.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((out, elems))
}

/// HNSW Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC` with `keepPrunedConnections = true`),
/// matching `pgvector`'s `SelectNeighbors` / `CheckElementCloser`.
///
/// Accepts candidate `e` iff for every already-selected neighbor `r`, `dist(e, r) > dist(q, e)`
/// (ties are pushed to `discarded` so diverse directions are prioritized). Any remaining slots
/// up to `max_m` are filled from `discarded` in ascending distance order.
fn select_neighbors_heuristic_with<'a>(
    metric: VectorMetric,
    mut candidates: Vec<(f64, u64)>,
    max_m: usize,
    lookup: impl Fn(u64) -> Option<&'a Elem>,
) -> Vec<u64> {
    if max_m == 0 || candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if candidates.len() <= max_m {
        return candidates.into_iter().map(|(_, id)| id).collect();
    }

    let mut selected: Vec<(u64, &Elem)> = Vec::with_capacity(max_m);
    let mut discarded: Vec<u64> = Vec::new();

    for (d_qe, e_id) in candidates {
        if selected.len() >= max_m {
            break;
        }
        let Some(e_elem) = lookup(e_id) else {
            continue;
        };
        // Match pgvector CheckElementCloser: reject e if any r in selected has dist(e, r) <= dist(q, e).
        let is_closer = selected
            .iter()
            .all(|&(_, r_elem)| elem_distance(metric, e_elem, r_elem) > d_qe);
        if is_closer {
            selected.push((e_id, e_elem));
        } else {
            discarded.push(e_id);
        }
    }

    let mut out: Vec<u64> = selected.into_iter().map(|(id, _)| id).collect();
    if out.len() < max_m {
        let need = max_m - out.len();
        out.extend(discarded.into_iter().take(need));
    }
    out
}

fn select_neighbors_heuristic(
    metric: VectorMetric,
    candidates: Vec<(f64, u64)>,
    max_m: usize,
    elems: &HashMap<u64, Elem>,
    extra: Option<(u64, &Elem)>,
) -> Vec<u64> {
    select_neighbors_heuristic_with(metric, candidates, max_m, |id| {
        if let Some((eid, ev)) = extra
            && id == eid {
                return Some(ev);
            }
        elems.get(&id)
    })
}

fn hnsw_payload_end(buf: &[u8], len_hdr: u32, is_bit: bool) -> Result<usize> {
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

#[inline]
fn fast_dot_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut s4 = 0.0f32;
    let mut s5 = 0.0f32;
    let mut s6 = 0.0f32;
    let mut s7 = 0.0f32;
    let mut ac = a.chunks_exact(8);
    let mut bc = b.chunks_exact(8);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += x[0] * y[0];
        s1 += x[1] * y[1];
        s2 += x[2] * y[2];
        s3 += x[3] * y[3];
        s4 += x[4] * y[4];
        s5 += x[5] * y[5];
        s6 += x[6] * y[6];
        s7 += x[7] * y[7];
    }
    let mut rem = 0.0f32;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += x * y;
    }
    ((s0 + s1) + (s2 + s3)) + ((s4 + s5) + (s6 + s7)) + rem
}

#[inline]
fn fast_l2_sq_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        let d0 = x[0] - y[0];
        let d1 = x[1] - y[1];
        let d2 = x[2] - y[2];
        let d3 = x[3] - y[3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
    }
    let mut rem = 0.0f32;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        let d = x - y;
        rem += d * d;
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[inline]
fn fast_l1_f32_scalar(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut ac = a.chunks_exact(4);
    let mut bc = b.chunks_exact(4);
    for (x, y) in ac.by_ref().zip(bc.by_ref()) {
        s0 += (x[0] - y[0]).abs();
        s1 += (x[1] - y[1]).abs();
        s2 += (x[2] - y[2]).abs();
        s3 += (x[3] - y[3]).abs();
    }
    let mut rem = 0.0f32;
    for (&x, &y) in ac.remainder().iter().zip(bc.remainder().iter()) {
        rem += (x - y).abs();
    }
    (s0 + s1) + (s2 + s3) + rem
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn fast_dot_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f32(0.0);
    let mut s1 = vdupq_n_f32(0.0);
    let mut s2 = vdupq_n_f32(0.0);
    let mut s3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    // SAFETY: Both loops guard loads with `i + 16 <= n` / `i + 4 <= n` where `n = a.len().min(b.len())`;
    // `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 16 <= n {
            s0 = vfmaq_f32(s0, vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            s1 = vfmaq_f32(s1, vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4)));
            s2 = vfmaq_f32(s2, vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8)));
            s3 = vfmaq_f32(s3, vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12)));
            i += 16;
        }
        while i + 4 <= n {
            s0 = vfmaq_f32(s0, vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            i += 4;
        }
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn fast_l2_sq_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f32(0.0);
    let mut s1 = vdupq_n_f32(0.0);
    let mut s2 = vdupq_n_f32(0.0);
    let mut s3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    // SAFETY: Both loops guard loads with `i + 16 <= n` / `i + 4 <= n` where `n = a.len().min(b.len())`;
    // `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 16 <= n {
            let d0 = vsubq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            let d1 = vsubq_f32(vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4)));
            let d2 = vsubq_f32(vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8)));
            let d3 = vsubq_f32(vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12)));
            s0 = vfmaq_f32(s0, d0, d0);
            s1 = vfmaq_f32(s1, d1, d1);
            s2 = vfmaq_f32(s2, d2, d2);
            s3 = vfmaq_f32(s3, d3, d3);
            i += 16;
        }
        while i + 4 <= n {
            let d0 = vsubq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
            s0 = vfmaq_f32(s0, d0, d0);
            i += 4;
        }
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
    while i < n {
        let d = a[i] - b[i];
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[target_feature(enable = "neon")]
#[inline]
unsafe fn fast_l1_f32_neon(a: &[f32], b: &[f32]) -> f32 {
    use core::arch::aarch64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = vdupq_n_f32(0.0);
    let mut s1 = vdupq_n_f32(0.0);
    let mut s2 = vdupq_n_f32(0.0);
    let mut s3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    // SAFETY: Both loops guard loads with `i + 16 <= n` / `i + 4 <= n` where `n = a.len().min(b.len())`;
    // `vld1q_f32` permits unaligned loads.
    unsafe {
        while i + 16 <= n {
            s0 = vaddq_f32(s0, vabdq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i))));
            s1 = vaddq_f32(s1, vabdq_f32(vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4))));
            s2 = vaddq_f32(s2, vabdq_f32(vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8))));
            s3 = vaddq_f32(s3, vabdq_f32(vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12))));
            i += 16;
        }
        while i + 4 <= n {
            s0 = vaddq_f32(s0, vabdq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i))));
            i += 4;
        }
    }
    let mut sum = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
    while i < n {
        sum += (a[i] - b[i]).abs();
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn hsum_m256(
    #[cfg(target_arch = "x86")] v: core::arch::x86::__m256,
    #[cfg(target_arch = "x86_64")] v: core::arch::x86_64::__m256,
) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let hi = _mm256_extractf128_ps(v, 1);
    let lo = _mm256_castps256_ps128(v);
    let s4 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(s4);
    let s2 = _mm_add_ps(s4, shuf);
    let hi1 = _mm_movehl_ps(shuf, s2);
    _mm_cvtss_f32(_mm_add_ss(s2, hi1))
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn fast_dot_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_ps();
    let mut s1 = _mm256_setzero_ps();
    let mut s2 = _mm256_setzero_ps();
    let mut s3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 32 <= n`; `_mm256_loadu_ps` allows unaligned loads.
        unsafe {
            s0 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), s0);
            s1 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)), s1);
            s2 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)), s2);
            s3 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)), s3);
        }
        i += 32;
    }
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`.
        unsafe {
            s0 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), s0);
        }
        i += 8;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3))) };
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn fast_l2_sq_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut s0 = _mm256_setzero_ps();
    let mut s1 = _mm256_setzero_ps();
    let mut s2 = _mm256_setzero_ps();
    let mut s3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 32 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            let d1 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)));
            let d2 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)));
            let d3 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)));
            s0 = _mm256_fmadd_ps(d0, d0, s0);
            s1 = _mm256_fmadd_ps(d1, d1, s1);
            s2 = _mm256_fmadd_ps(d2, d2, s2);
            s3 = _mm256_fmadd_ps(d3, d3, s3);
        }
        i += 32;
    }
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            s0 = _mm256_fmadd_ps(d0, d0, s0);
        }
        i += 8;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3))) };
    while i < n {
        let d = a[i] - b[i];
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma")]
unsafe fn fast_l1_f32_avx2(a: &[f32], b: &[f32]) -> f32 {
    #[cfg(target_arch = "x86")]
    use core::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use core::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let sign_mask = _mm256_set1_ps(-0.0);
    let mut s0 = _mm256_setzero_ps();
    let mut s1 = _mm256_setzero_ps();
    let mut s2 = _mm256_setzero_ps();
    let mut s3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 32 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            let d1 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 8)), _mm256_loadu_ps(pb.add(i + 8)));
            let d2 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 16)), _mm256_loadu_ps(pb.add(i + 16)));
            let d3 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i + 24)), _mm256_loadu_ps(pb.add(i + 24)));
            s0 = _mm256_add_ps(s0, _mm256_andnot_ps(sign_mask, d0));
            s1 = _mm256_add_ps(s1, _mm256_andnot_ps(sign_mask, d1));
            s2 = _mm256_add_ps(s2, _mm256_andnot_ps(sign_mask, d2));
            s3 = _mm256_add_ps(s3, _mm256_andnot_ps(sign_mask, d3));
        }
        i += 32;
    }
    while i + 8 <= n {
        // SAFETY: Caller verified AVX2+FMA; `i + 8 <= n`.
        unsafe {
            let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
            s0 = _mm256_add_ps(s0, _mm256_andnot_ps(sign_mask, d0));
        }
        i += 8;
    }
    // SAFETY: Caller verified AVX2.
    let mut sum = unsafe { hsum_m256(_mm256_add_ps(_mm256_add_ps(s0, s1), _mm256_add_ps(s2, s3))) };
    while i < n {
        sum += (a[i] - b[i]).abs();
        i += 1;
    }
    sum
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
fn dot_f32_neon_safe(a: &[f32], b: &[f32]) -> f32 {
    // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
    unsafe { fast_dot_f32_neon(a, b) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
fn l2_sq_f32_neon_safe(a: &[f32], b: &[f32]) -> f32 {
    // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
    unsafe { fast_l2_sq_f32_neon(a, b) }
}

#[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
#[inline(always)]
fn l1_f32_neon_safe(a: &[f32], b: &[f32]) -> f32 {
    // SAFETY: NEON target feature is statically enabled; callee bounds all loads to `min(len)`.
    unsafe { fast_l1_f32_neon(a, b) }
}

fn cosine_from_dot(dot: f32) -> f32 {
    if dot.is_finite() { 1.0 - dot.clamp(-1.0, 1.0) } else { f32::NAN }
}

type F32DistFn = fn(&[f32], &[f32]) -> f32;

fn resolve_dot_fn() -> F32DistFn {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        return dot_f32_neon_safe;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return |a, b| {
                // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                unsafe { fast_dot_f32_avx2(a, b) }
            };
        }
    }
    #[allow(unreachable_code)]
    fast_dot_f32_scalar
}

fn resolve_l2_sq_fn() -> F32DistFn {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        return l2_sq_f32_neon_safe;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return |a, b| {
                // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                unsafe { fast_l2_sq_f32_avx2(a, b) }
            };
        }
    }
    #[allow(unreachable_code)]
    fast_l2_sq_f32_scalar
}

fn resolve_l1_fn() -> F32DistFn {
    #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
    {
        return l1_f32_neon_safe;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
            return |a, b| {
                // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                unsafe { fast_l1_f32_avx2(a, b) }
            };
        }
    }
    #[allow(unreachable_code)]
    fast_l1_f32_scalar
}

/// Resolve the flat `f32` metric distance function pointer once per `MemVecStore`,
/// hoisting both CPU feature detection and `metric` dispatch out of the hot loop.
fn resolve_dist_fn(metric: VectorMetric) -> Option<F32DistFn> {
    match metric {
        VectorMetric::Cosine => {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            {
                Some(|a, b| cosine_from_dot(dot_f32_neon_safe(a, b)))
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            {
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
                    return Some(|a, b| {
                        // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                        cosine_from_dot(unsafe { fast_dot_f32_avx2(a, b) })
                    });
                }
                Some(|a, b| cosine_from_dot(fast_dot_f32_scalar(a, b)))
            }
        }
        VectorMetric::InnerProduct => {
            #[cfg(all(target_arch = "aarch64", target_feature = "neon"))]
            {
                Some(|a, b| -dot_f32_neon_safe(a, b))
            }
            #[cfg(not(all(target_arch = "aarch64", target_feature = "neon")))]
            {
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("fma") {
                    return Some(|a, b| {
                        // SAFETY: Feature check above verified AVX2+FMA before returning this closure.
                        -unsafe { fast_dot_f32_avx2(a, b) }
                    });
                }
                Some(|a, b| -fast_dot_f32_scalar(a, b))
            }
        }
        VectorMetric::L2 => Some(resolve_l2_sq_fn()),
        VectorMetric::L1 => Some(resolve_l1_fn()),
        _ => None,
    }
}

/// SIMD-accelerated `f32` dot product (NEON / AVX2+FMA with safe scalar fallback for WASM).
#[inline(always)]
fn fast_dot_f32(a: &[f32], b: &[f32]) -> f32 {
    resolve_dot_fn()(a, b)
}

/// SIMD-accelerated `f32` squared L2 distance (NEON / AVX2+FMA with safe scalar fallback for WASM).
#[inline(always)]
fn fast_l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
    resolve_l2_sq_fn()(a, b)
}

/// SIMD-accelerated `f32` L1 distance (NEON / AVX2+FMA with safe scalar fallback for WASM).
#[inline(always)]
fn fast_l1_f32(a: &[f32], b: &[f32]) -> f32 {
    resolve_l1_fn()(a, b)
}

/// Dense-index in-memory distance evaluator for bulk HNSW construction.
/// For `VectorMetric::Cosine`, pre-normalizes copies into a flat `f32` buffer so each distance
/// check is a single SIMD-friendly dot product while exact original `Elem` values are stored
/// untouched in the final KV flush.
struct MemVecStore {
    metric: VectorMetric,
    elems: Vec<Elem>,
    /// Fixed dimension when all dense rows share the same length (enables flat contiguous layout).
    flat_dim: usize,
    /// Flat row-major `f32` buffer (`elems.len() * flat_dim`) when `flat_dim > 0`.
    /// For `Cosine`, rows are unit-normalized (with `is_zero[i] == true` for zero/invalid vectors).
    flat_f32: Vec<f32>,
    /// Marks zero/invalid vectors when `metric == Cosine` and `flat_dim > 0`.
    is_zero: Vec<bool>,
    /// Resolved distance function pointer for `flat_f32` (hoists feature detection + metric dispatch).
    dist_fn: Option<F32DistFn>,
    /// True when all rows fit in the branch-free `f32` distance fast path (no zero vectors for
    /// Cosine, no magnitudes >= 1e15 for L2/IP/L1).
    safe_f32: bool,
}

impl MemVecStore {
    fn new(metric: VectorMetric, elems: Vec<Elem>) -> Self {
        let mut flat_dim = 0usize;
        let mut flat_f32 = Vec::new();
        let mut is_zero = Vec::new();
        let mut safe_f32 = false;

        if !metric.is_bit()
            && let Some(Elem::Dense(first)) = elems.first() {
                let dim = first.len();
                if dim > 0 && elems.iter().all(|e| matches!(e, Elem::Dense(v) if v.len() == dim))
                    && let Some(total) = elems.len().checked_mul(dim) {
                        flat_dim = dim;
                        flat_f32 = Vec::with_capacity(total);
                        let mut any_zero = false;
                        let mut max_abs = 0.0f32;
                        if metric == VectorMetric::Cosine {
                            is_zero = Vec::with_capacity(elems.len());
                        }
                        for e in &elems {
                            if let Elem::Dense(v) = e {
                                if metric == VectorMetric::Cosine {
                                    let norm = dense_dot(v, v).sqrt();
                                    if norm > 0.0 && norm.is_finite() {
                                        let inv = 1.0 / norm;
                                        for &x in v {
                                            flat_f32.push((f64::from(x) * inv) as f32);
                                        }
                                        is_zero.push(false);
                                    } else {
                                        flat_f32.resize(flat_f32.len() + dim, 0.0);
                                        is_zero.push(true);
                                        any_zero = true;
                                    }
                                } else {
                                    for &x in v {
                                        let ax = x.abs();
                                        if ax > max_abs {
                                            max_abs = ax;
                                        }
                                        flat_f32.push(x);
                                    }
                                }
                            }
                        }
                        safe_f32 = match metric {
                            VectorMetric::Cosine => !any_zero,
                            VectorMetric::L2 | VectorMetric::InnerProduct | VectorMetric::L1 => {
                                max_abs.is_finite() && max_abs < 1e15
                            }
                            _ => false,
                        };
                    }
            }

        let dist_fn = if flat_dim > 0 { resolve_dist_fn(metric) } else { None };
        Self { metric, elems, flat_dim, flat_f32, is_zero, dist_fn, safe_f32 }
    }

    #[inline]
    fn dist(&self, a: usize, b: usize) -> f64 {
        if let Some(dist_fn) = self.dist_fn {
            if !self.safe_f32 && !self.is_zero.is_empty() && (self.is_zero[a] || self.is_zero[b]) {
                return f64::INFINITY;
            }
            let dim = self.flat_dim;
            let xa = &self.flat_f32[a * dim..(a + 1) * dim];
            let xb = &self.flat_f32[b * dim..(b + 1) * dim];
            let d = f64::from(dist_fn(xa, xb));
            if d.is_finite() {
                d
            } else {
                let fallback = elem_distance(self.metric, &self.elems[a], &self.elems[b]);
                if fallback.is_nan() { f64::INFINITY } else { fallback }
            }
        } else {
            elem_distance(self.metric, &self.elems[a], &self.elems[b])
        }
    }
}

/// Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC` with `keepPrunedConnections = true`) over dense
/// in-memory node indices (`usize`), matching `select_neighbors_heuristic_with` exactly.
fn select_neighbors_heuristic_idx(
    store: &MemVecStore,
    candidates: &mut [(f64, usize)],
    max_m: usize,
    discarded: &mut Vec<usize>,
    selected: &mut Vec<usize>,
    out: &mut Vec<usize>,
) {
    out.clear();
    if max_m == 0 || candidates.is_empty() {
        return;
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if candidates.len() <= max_m {
        out.extend(candidates.iter().map(|&(_, id)| id));
        return;
    }

    selected.clear();
    discarded.clear();

    for &(d_qe, e_id) in candidates.iter() {
        if selected.len() >= max_m {
            break;
        }
        // Match pgvector CheckElementCloser: reject e if any r in selected has dist(e, r) <= dist(q, e).
        let is_closer = selected.iter().all(|&r_id| store.dist(e_id, r_id) > d_qe);
        if is_closer {
            selected.push(e_id);
        } else {
            discarded.push(e_id);
        }
    }

    out.extend(selected.iter().copied());
    if out.len() < max_m {
        let need = max_m - out.len();
        out.extend(discarded.iter().copied().take(need));
    }
}

#[derive(Clone, Copy, Debug)]
struct MinDistIdx {
    dist: f64,
    id: usize,
}
impl PartialEq for MinDistIdx {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for MinDistIdx {}
impl PartialOrd for MinDistIdx {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinDistIdx {
    fn cmp(&self, other: &Self) -> Ordering {
        other.dist.total_cmp(&self.dist).then_with(|| other.id.cmp(&self.id))
    }
}

#[derive(Clone, Copy, Debug)]
struct MaxDistIdx {
    dist: f64,
    id: usize,
}
impl PartialEq for MaxDistIdx {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.dist.to_bits() == other.dist.to_bits()
    }
}
impl Eq for MaxDistIdx {}
impl PartialOrd for MaxDistIdx {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MaxDistIdx {
    fn cmp(&self, other: &Self) -> Ordering {
        self.dist.total_cmp(&other.dist).then_with(|| self.id.cmp(&other.id))
    }
}

/// In-memory greedy search for the single nearest neighbor at `layer` over dense node indices.
fn hnsw_search_layer_greedy_idx(
    store: &MemVecStore,
    neighbors: &[Vec<Vec<usize>>],
    query_idx: usize,
    mut cur_id: usize,
    mut cur_dist: f64,
    layer: usize,
) -> (usize, f64) {
    while let Some(nbs) = neighbors[cur_id].get(layer) {
        let mut improved = false;
        for &nb_id in nbs {
            let d = store.dist(query_idx, nb_id);
            if d < cur_dist {
                cur_dist = d;
                cur_id = nb_id;
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    (cur_id, cur_dist)
}

/// In-memory beam search at `layer` using generation-stamped `visited` array (O(1), zero hashing).
#[allow(clippy::too_many_arguments)]
fn hnsw_search_layer_idx(
    store: &MemVecStore,
    neighbors: &[Vec<Vec<usize>>],
    query_idx: usize,
    entry_id: usize,
    entry_dist: f64,
    ef: usize,
    layer: usize,
    visited: &mut [u32],
    visit_gen: &mut u32,
    candidates: &mut BinaryHeap<MinDistIdx>,
    results: &mut BinaryHeap<MaxDistIdx>,
    out_cands: &mut Vec<(f64, usize)>,
) {
    let ef = ef.max(1);
    *visit_gen = visit_gen.wrapping_add(1);
    if *visit_gen == 0 {
        visited.fill(0);
        *visit_gen = 1;
    }
    let stamp = *visit_gen;
    candidates.clear();
    results.clear();

    visited[entry_id] = stamp;
    candidates.push(MinDistIdx { dist: entry_dist, id: entry_id });
    results.push(MaxDistIdx { dist: entry_dist, id: entry_id });
    let mut res_len = 1usize;
    let mut worst_dist = entry_dist;

    while let Some(cur) = candidates.pop() {
        if res_len >= ef && cur.dist > worst_dist {
            break;
        }
        let Some(nbs) = neighbors[cur.id].get(layer) else {
            continue;
        };
        for &nb_id in nbs {
            if visited[nb_id] == stamp {
                continue;
            }
            visited[nb_id] = stamp;
            let d = store.dist(query_idx, nb_id);
            if res_len < ef || d < worst_dist {
                candidates.push(MinDistIdx { dist: d, id: nb_id });
                results.push(MaxDistIdx { dist: d, id: nb_id });
                res_len += 1;
                if res_len > ef {
                    results.pop();
                    res_len = ef;
                }
                worst_dist = results.peek().map_or(f64::INFINITY, |w| w.dist);
            }
        }
    }

    out_cands.clear();
    out_cands.extend(results.drain().map(|r| (r.dist, r.id)));
}

const METRIC_L2: u8 = 0;
const METRIC_COSINE: u8 = 1;
const METRIC_IP: u8 = 2;
const METRIC_L1: u8 = 3;

#[inline(always)]
fn metric_dist_f32<const M: u8>(a: &[f32], b: &[f32]) -> f32 {
    match M {
        METRIC_COSINE => 1.0 - fast_dot_f32(a, b),
        METRIC_L2 => fast_l2_sq_f32(a, b),
        METRIC_IP => -fast_dot_f32(a, b),
        _ => fast_l1_f32(a, b),
    }
}

#[inline(always)]
fn row_slice(flat: &[f32], dim: usize, idx: u32) -> &[f32] {
    let start = (idx as usize) * dim;
    &flat[start..start + dim]
}

/// Layer-0 greedy descent on flat `f32` vectors and flat CSR/fixed-stride `u32` upper layers.
#[inline]
fn search_upper_greedy_f32<const M: u8>(
    flat: &[f32],
    dim: usize,
    upper_slot: &[u32],
    upper_nodes: &[Vec<Vec<u32>>],
    query_idx: u32,
    mut cur_id: u32,
    mut cur_dist: f32,
    top_layer: usize,
    bottom_layer: usize,
) -> (u32, f32) {
    let q = row_slice(flat, dim, query_idx);
    for layer in (bottom_layer..=top_layer).rev() {
        loop {
            let slot = upper_slot[cur_id as usize];
            if slot == u32::MAX {
                break;
            }
            let Some(nbs) = upper_nodes[slot as usize].get(layer - 1) else {
                break;
            };
            let mut improved = false;
            for &nb_id in nbs {
                let d = metric_dist_f32::<M>(q, row_slice(flat, dim, nb_id));
                if d < cur_dist {
                    cur_dist = d;
                    cur_id = nb_id;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }
    (cur_id, cur_dist)
}

/// Zero-alloc layer-0 beam search using flat contiguous `l0_edges`, `u32` node IDs,
/// generation-stamped `visited`, and `f32` pre-normalized distances.
#[allow(clippy::too_many_arguments)]
fn search_layer0_f32<const M: u8>(
    flat: &[f32],
    dim: usize,
    l0_edges: &[u32],
    l0_len: &[u8],
    m0: usize,
    query_idx: u32,
    entry_id: u32,
    entry_dist: f32,
    ef: usize,
    visited: &mut [u32],
    visit_gen: &mut u32,
    candidates: &mut BinaryHeap<MinDistF32>,
    results: &mut BinaryHeap<MaxDistF32>,
    out_cands: &mut Vec<(f32, u32)>,
) {
    let ef = ef.max(1);
    *visit_gen = visit_gen.wrapping_add(1);
    if *visit_gen == 0 {
        visited.fill(0);
        *visit_gen = 1;
    }
    let stamp = *visit_gen;
    candidates.clear();
    results.clear();

    let entry_key = f32_to_ord_key(entry_dist);
    visited[entry_id as usize] = stamp;
    candidates.push(MinDistF32 { key: entry_key, id: entry_id });
    results.push(MaxDistF32 { key: entry_key, id: entry_id });
    let mut res_len = 1usize;
    let mut worst_key = entry_key;

    let q = row_slice(flat, dim, query_idx);
    while let Some(cur) = candidates.pop() {
        if res_len >= ef && cur.key > worst_key {
            break;
        }
        let cid = cur.id as usize;
        let deg = l0_len[cid] as usize;
        let base = cid * m0;
        for &nb_id in &l0_edges[base..base + deg] {
            let ni = nb_id as usize;
            if visited[ni] == stamp {
                continue;
            }
            visited[ni] = stamp;
            let d = metric_dist_f32::<M>(q, row_slice(flat, dim, nb_id));
            let k = f32_to_ord_key(d);
            if res_len < ef || k < worst_key {
                candidates.push(MinDistF32 { key: k, id: nb_id });
                results.push(MaxDistF32 { key: k, id: nb_id });
                res_len += 1;
                if res_len > ef {
                    results.pop();
                    res_len = ef;
                }
                worst_key = results.peek().map_or(u32::MAX, |w| w.key);
            }
        }
    }

    out_cands.clear();
    out_cands.extend(results.drain().map(|r| (ord_key_to_f32(r.key), r.id)));
}

#[inline(always)]
fn ord_key_to_f32(key: u32) -> f32 {
    let bits = if (key & 0x8000_0000) != 0 { key ^ 0x8000_0000 } else { !key };
    f32::from_bits(bits)
}

#[allow(clippy::too_many_arguments)]
fn search_upper_layer_f32<const M: u8>(
    flat: &[f32],
    dim: usize,
    upper_slot: &[u32],
    upper_nodes: &[Vec<Vec<u32>>],
    query_idx: u32,
    entry_id: u32,
    entry_dist: f32,
    ef: usize,
    layer: usize,
    visited: &mut [u32],
    visit_gen: &mut u32,
    candidates: &mut BinaryHeap<MinDistF32>,
    results: &mut BinaryHeap<MaxDistF32>,
    out_cands: &mut Vec<(f32, u32)>,
) {
    let ef = ef.max(1);
    *visit_gen = visit_gen.wrapping_add(1);
    if *visit_gen == 0 {
        visited.fill(0);
        *visit_gen = 1;
    }
    let stamp = *visit_gen;
    candidates.clear();
    results.clear();

    let entry_key = f32_to_ord_key(entry_dist);
    visited[entry_id as usize] = stamp;
    candidates.push(MinDistF32 { key: entry_key, id: entry_id });
    results.push(MaxDistF32 { key: entry_key, id: entry_id });
    let mut res_len = 1usize;
    let mut worst_key = entry_key;

    let q = row_slice(flat, dim, query_idx);
    while let Some(cur) = candidates.pop() {
        if res_len >= ef && cur.key > worst_key {
            break;
        }
        let slot = upper_slot[cur.id as usize];
        if slot == u32::MAX {
            continue;
        }
        let Some(nbs) = upper_nodes[slot as usize].get(layer - 1) else {
            continue;
        };
        for &nb_id in nbs {
            let ni = nb_id as usize;
            if visited[ni] == stamp {
                continue;
            }
            visited[ni] = stamp;
            let d = metric_dist_f32::<M>(q, row_slice(flat, dim, nb_id));
            let k = f32_to_ord_key(d);
            if res_len < ef || k < worst_key {
                candidates.push(MinDistF32 { key: k, id: nb_id });
                results.push(MaxDistF32 { key: k, id: nb_id });
                res_len += 1;
                if res_len > ef {
                    results.pop();
                    res_len = ef;
                }
                worst_key = results.peek().map_or(u32::MAX, |w| w.key);
            }
        }
    }

    out_cands.clear();
    out_cands.extend(results.drain().map(|r| (ord_key_to_f32(r.key), r.id)));
}

#[inline(always)]
fn cmp_dist_id_f32(a: &(f32, u32), b: &(f32, u32)) -> Ordering {
    f32_to_ord_key(a.0).cmp(&f32_to_ord_key(b.0)).then_with(|| a.1.cmp(&b.1))
}

/// Forward-pass Algorithm 4 heuristic over `f32` candidates. Returns survivors in ascending
/// `(dist, id)` order alongside exact `(sel_mask, tested_mask)` bitmasks (valid when `max_m <= 126`).
#[allow(clippy::too_many_arguments)]
fn select_neighbors_forward_f32<const M: u8>(
    flat: &[f32],
    dim: usize,
    candidates: &mut [(f32, u32)],
    max_m: usize,
    selected: &mut Vec<u32>,
    discarded: &mut Vec<usize>,
    keep_flags: &mut Vec<u8>,
    out_pairs: &mut Vec<(f32, u32)>,
) -> (u128, u128) {
    out_pairs.clear();
    if max_m == 0 || candidates.is_empty() {
        return (0, 0);
    }
    candidates.sort_unstable_by(cmp_dist_id_f32);
    if candidates.len() <= max_m {
        out_pairs.extend_from_slice(candidates);
        return (0, 0);
    }

    let track_masks = max_m <= 126;
    keep_flags.clear();
    keep_flags.resize(candidates.len(), 0u8);
    selected.clear();
    discarded.clear();

    for (pos, &(d_qe, e_id)) in candidates.iter().enumerate() {
        if selected.len() >= max_m {
            break;
        }
        let e_row = row_slice(flat, dim, e_id);
        let is_closer = selected
            .iter()
            .all(|&r_id| metric_dist_f32::<M>(e_row, row_slice(flat, dim, r_id)) > d_qe);
        if is_closer {
            selected.push(e_id);
            keep_flags[pos] = 2; // selected & tested
        } else {
            discarded.push(pos);
            keep_flags[pos] = 1; // discarded & tested
        }
    }

    if selected.len() < max_m {
        let need = max_m - selected.len();
        for &pos in discarded.iter().take(need) {
            keep_flags[pos] |= 4; // kept from discarded
        }
    }

    let mut sel_mask = 0u128;
    let mut tested_mask = 0u128;
    for (pos, &flag) in keep_flags.iter().enumerate() {
        if (flag & (2 | 4)) != 0 {
            if track_masks {
                let bit = 1u128 << out_pairs.len();
                if (flag & 2) != 0 {
                    sel_mask |= bit;
                    tested_mask |= bit;
                } else if (flag & 1) != 0 {
                    tested_mask |= bit;
                }
            }
            out_pairs.push(candidates[pos]);
        }
    }
    (sel_mask, tested_mask)
}

/// Insert `(d_new, new_id)` into neighbor `nb`'s layer-0 adjacency list in exact ascending
/// `(dist, id)` order, applying mathematically exact incremental Algorithm 4 pruning when full.
#[allow(clippy::too_many_arguments)]
fn add_reverse_edge_l0_f32<const M: u8>(
    flat: &[f32],
    dim: usize,
    l0_edges: &mut [u32],
    l0_dists: &mut [f32],
    l0_len: &mut [u8],
    l0_sel_mask: &mut [u128],
    l0_tested_mask: &mut [u128],
    m0: usize,
    nb_id: u32,
    new_id: u32,
    d_new: f32,
    selected: &mut Vec<u32>,
    discarded: &mut Vec<usize>,
    merged_ids: &mut Vec<u32>,
    merged_dists: &mut Vec<f32>,
) {
    let nb = nb_id as usize;
    let base = nb * m0;
    let len = l0_len[nb] as usize;
    let new_key = f32_to_ord_key(d_new);

    // Find exact sorted insertion slot `p` in `0..=len`.
    let mut p = len;
    for i in 0..len {
        let ek = f32_to_ord_key(l0_dists[base + i]);
        if new_key < ek || (new_key == ek && new_id < l0_edges[base + i]) {
            p = i;
            break;
        }
    }

    if len < m0 {
        // Shift tail right by 1 and insert without pruning.
        if p < len {
            l0_edges.copy_within(base + p..base + len, base + p + 1);
            l0_dists.copy_within(base + p..base + len, base + p + 1);
        }
        l0_edges[base + p] = new_id;
        l0_dists[base + p] = d_new;
        l0_len[nb] = (len + 1) as u8;
        if m0 <= 126 { l0_sel_mask[nb] = 0; l0_tested_mask[nb] = 0; }
        return;
    }

    // Full (`len == m0`): check O(1) exact reject when all `m0` existing edges are already diverse.
    let track_masks = m0 <= 126;
    let old_sel = if track_masks { l0_sel_mask[nb] } else { 0 };
    let old_tested = if track_masks { l0_tested_mask[nb] } else { 0 };
    if track_masks && p == m0 && old_sel.count_ones() as usize == m0 {
        return;
    }

    // Build merged sorted list of length `m0 + 1` in scratch buffers (zero dot products!).
    merged_ids.clear();
    merged_dists.clear();
    merged_ids.extend_from_slice(&l0_edges[base..base + p]);
    merged_dists.extend_from_slice(&l0_dists[base..base + p]);
    merged_ids.push(new_id);
    merged_dists.push(d_new);
    merged_ids.extend_from_slice(&l0_edges[base + p..base + m0]);
    merged_dists.extend_from_slice(&l0_dists[base + p..base + m0]);

    let total = m0 + 1;
    let mut new_sel = 0u128;
    let mut new_tested = 0u128;
    let mut idx_added = false;
    let mut changed = false;
    selected.clear();
    discarded.clear();

    for i in 0..total {
        if selected.len() >= m0 {
            break;
        }
        let e_id = merged_ids[i];
        let d_qe = merged_dists[i];
        let is_closer = if track_masks && i < p && ((old_tested >> i) & 1) != 0 {
            ((old_sel >> i) & 1) != 0
        } else if i == p {
            let e_row = row_slice(flat, dim, e_id);
            let ok = selected
                .iter()
                .all(|&r_id| metric_dist_f32::<M>(e_row, row_slice(flat, dim, r_id)) > d_qe);
            if ok {
                idx_added = true;
            }
            ok
        } else if track_masks && i > p && !idx_added && ((old_tested >> (i - 1)) & 1) != 0 {
            ((old_sel >> (i - 1)) & 1) != 0
        } else if track_masks && i > p && idx_added && !changed && ((old_tested >> (i - 1)) & 1) != 0 {
            if ((old_sel >> (i - 1)) & 1) == 0 {
                false
            } else {
                let ok = metric_dist_f32::<M>(
                    row_slice(flat, dim, e_id),
                    row_slice(flat, dim, new_id),
                ) > d_qe;
                if !ok {
                    changed = true;
                }
                ok
            }
        } else {
            if i > p && idx_added {
                changed = true;
            }
            let e_row = row_slice(flat, dim, e_id);
            selected
                .iter()
                .all(|&r_id| metric_dist_f32::<M>(e_row, row_slice(flat, dim, r_id)) > d_qe)
        };

        if track_masks {
            new_tested |= 1u128 << i;
        }
        if is_closer {
            selected.push(e_id);
            if track_masks {
                new_sel |= 1u128 << i;
            }
        } else {
            discarded.push(i);
        }
    }

    // Exactly 1 index out of `total = m0 + 1` is dropped.
    let mut dropped = total - 1;
    if track_masks {
        let mut need = m0 - selected.len();
        for &pos in discarded.iter() {
            if need == 0 {
                dropped = pos;
                break;
            }
            need -= 1;
        }
        if selected.len() == m0 {
            // Find the single index not in `new_sel`.
            let full_mask = (1u128 << total) - 1;
            let missing = (!new_sel) & full_mask;
            if missing != 0 {
                dropped = missing.trailing_zeros() as usize;
            }
        }
    } else {
        let mut flags = vec![0u8; total];
        let mut w = 0usize;
        for i in 0..total {
            if selected.contains(&merged_ids[i]) {
                flags[i] = 1;
            }
        }
        let need = m0 - selected.len();
        for &pos in discarded.iter().take(need) {
            flags[pos] = 1;
        }
        for i in 0..total {
            if flags[i] != 0 && w < m0 {
                l0_edges[base + w] = merged_ids[i];
                l0_dists[base + w] = merged_dists[i];
                w += 1;
            }
        }
        return;
    }

    // Compact surviving `m0` entries in sorted ascending order and shift bitmasks down past `dropped`.
    let mut w = 0usize;
    let mut out_sel = 0u128;
    let mut out_tested = 0u128;
    for i in 0..total {
        if i == dropped {
            continue;
        }
        l0_edges[base + w] = merged_ids[i];
        l0_dists[base + w] = merged_dists[i];
        if ((new_sel >> i) & 1) != 0 {
            out_sel |= 1u128 << w;
        }
        if ((new_tested >> i) & 1) != 0 {
            out_tested |= 1u128 << w;
        }
        w += 1;
    }
    l0_sel_mask[nb] = out_sel;
    l0_tested_mask[nb] = out_tested;
}

/// Dense `f32` monomorphized HNSW bulk builder: flat contiguous vectors, flat `u32` layer-0
/// adjacency + distances, exact incremental Algorithm 4 reverse pruning, and generation-stamped
/// `visited` array.
fn hnsw_build_dense_f32<const M: u8>(
    ex: &mut Executor,
    idx_oid: Oid,
    meta: &mut HnswMeta,
    rowids: &[u64],
    elems: &[Elem],
    flat: &[f32],
    dim: usize,
    is_fresh: bool,
) -> Result<u64> {
    let n = rowids.len();
    let m = meta.m as usize;
    let m0 = m.saturating_mul(2);
    let ef_c = meta.ef_construction as usize;

    let mut levels: Vec<u32> = Vec::with_capacity(n);
    let mut l0_edges: Vec<u32> = vec![0u32; n.saturating_mul(m0)];
    let mut l0_dists: Vec<f32> = vec![0.0f32; n.saturating_mul(m0)];
    let mut l0_len: Vec<u8> = vec![0u8; n];
    let mut l0_sel_mask: Vec<u128> = if m0 <= 126 { vec![0u128; n] } else { Vec::new() };
    let mut l0_tested_mask: Vec<u128> = if m0 <= 126 { vec![0u128; n] } else { Vec::new() };
    let mut upper_slot: Vec<u32> = vec![u32::MAX; n];
    let mut upper_nodes: Vec<Vec<Vec<u32>>> = Vec::new();

    let mut visited: Vec<u32> = vec![0u32; n];
    let mut visit_gen: u32 = 0;
    let mut candidates: BinaryHeap<MinDistF32> = BinaryHeap::with_capacity(ef_c.saturating_mul(2));
    let mut results: BinaryHeap<MaxDistF32> = BinaryHeap::with_capacity(ef_c + 1);
    let mut cands_buf: Vec<(f32, u32)> = Vec::with_capacity(ef_c + 1);
    let mut chosen_buf: Vec<(f32, u32)> = Vec::with_capacity(m0);
    let mut upper_scored: Vec<(f32, u32)> = Vec::with_capacity(m + 1);
    let mut upper_out_tmp: Vec<(f32, u32)> = Vec::with_capacity(m);
    let mut selected_buf: Vec<u32> = Vec::with_capacity(m0 + 1);
    let mut discarded_buf: Vec<usize> = Vec::with_capacity(ef_c + 1);
    let mut keep_flags_buf: Vec<u8> = Vec::with_capacity(ef_c + 1);
    let mut merged_ids: Vec<u32> = Vec::with_capacity(m0 + 1);
    let mut merged_dists: Vec<f32> = Vec::with_capacity(m0 + 1);

    let mut ep_idx: Option<u32> = None;
    let mut ticks = 0u32;

    for idx_usize in 0..n {
        ex.tick(&mut ticks)?;
        let idx = idx_usize as u32;
        let level = random_level(m, &mut meta.rng_state);
        levels.push(level);
        if level > 0 {
            upper_slot[idx_usize] = upper_nodes.len() as u32;
            upper_nodes.push(vec![Vec::new(); level as usize]);
        }

        let Some(entry_idx) = ep_idx else {
            ep_idx = Some(idx);
            meta.entry_point = Some(rowids[idx_usize]);
            meta.max_level = level;
            meta.count = 1;
            continue;
        };

        let mut cur_id = entry_idx;
        let mut cur_dist = metric_dist_f32::<M>(
            row_slice(flat, dim, idx),
            row_slice(flat, dim, entry_idx),
        );

        // Phase 1: greedy descent on upper layers strictly above `level`.
        if meta.max_level > level {
            let (next_id, next_dist) = search_upper_greedy_f32::<M>(
                flat,
                dim,
                &upper_slot,
                &upper_nodes,
                idx,
                cur_id,
                cur_dist,
                meta.max_level as usize,
                (level + 1) as usize,
            );
            cur_id = next_id;
            cur_dist = next_dist;
        }

        // Phase 2: beam search and connect on upper layers `min(level, max_level)` down to 1.
        let top_connect = level.min(meta.max_level);
        if top_connect >= 1 {
            for lc in (1..=top_connect).rev() {
                let layer = lc as usize;
                search_upper_layer_f32::<M>(
                    flat,
                    dim,
                    &upper_slot,
                    &upper_nodes,
                    idx,
                    cur_id,
                    cur_dist,
                    ef_c,
                    layer,
                    &mut visited,
                    &mut visit_gen,
                    &mut candidates,
                    &mut results,
                    &mut cands_buf,
                );
                let _ = select_neighbors_forward_f32::<M>(
                    flat,
                    dim,
                    &mut cands_buf,
                    m,
                    &mut selected_buf,
                    &mut discarded_buf,
                    &mut keep_flags_buf,
                    &mut chosen_buf,
                );
                if let Some(&(d, id)) = cands_buf.first() {
                    cur_id = id;
                    cur_dist = d;
                }
                let my_slot = upper_slot[idx_usize] as usize;
                upper_nodes[my_slot][layer - 1].extend(chosen_buf.iter().map(|&(_, id)| id));

                for &(d_nb, nb_id) in &chosen_buf {
                    let nb_slot = upper_slot[nb_id as usize] as usize;
                    let nb_list = &mut upper_nodes[nb_slot][layer - 1];
                    nb_list.push(idx);
                    if nb_list.len() > m {
                        let nb_row = row_slice(flat, dim, nb_id);
                        upper_scored.clear();
                        for &other_id in nb_list.iter() {
                            let d = if other_id == idx {
                                d_nb
                            } else {
                                metric_dist_f32::<M>(nb_row, row_slice(flat, dim, other_id))
                            };
                            upper_scored.push((d, other_id));
                        }
                        let _ = select_neighbors_forward_f32::<M>(
                            flat,
                            dim,
                            &mut upper_scored,
                            m,
                            &mut selected_buf,
                            &mut discarded_buf,
                            &mut keep_flags_buf,
                            &mut upper_out_tmp,
                        );
                        nb_list.clear();
                        nb_list.extend(upper_out_tmp.iter().map(|&(_, id)| id));
                    }
                }
            }
        }

        // Phase 3: layer 0 beam search + flat contiguous adjacency + exact incremental prune.
        search_layer0_f32::<M>(
            flat,
            dim,
            &l0_edges,
            &l0_len,
            m0,
            idx,
            cur_id,
            cur_dist,
            ef_c,
            &mut visited,
            &mut visit_gen,
            &mut candidates,
            &mut results,
            &mut cands_buf,
        );
        let (sel_mask, tested_mask) = select_neighbors_forward_f32::<M>(
            flat,
            dim,
            &mut cands_buf,
            m0,
            &mut selected_buf,
            &mut discarded_buf,
            &mut keep_flags_buf,
            &mut chosen_buf,
        );
        let my_base = idx_usize * m0;
        for (j, &(d, nb_id)) in chosen_buf.iter().enumerate() {
            l0_edges[my_base + j] = nb_id;
            l0_dists[my_base + j] = d;
        }
        l0_len[idx_usize] = chosen_buf.len() as u8;
        if m0 <= 126 {
            l0_sel_mask[idx_usize] = sel_mask;
            l0_tested_mask[idx_usize] = tested_mask;
        }

        let sel_slice: &mut [u128] = &mut l0_sel_mask;
        let tested_slice: &mut [u128] = &mut l0_tested_mask;
        for &(d_nb, nb_id) in &chosen_buf {
            add_reverse_edge_l0_f32::<M>(
                flat,
                dim,
                &mut l0_edges,
                &mut l0_dists,
                &mut l0_len,
                sel_slice,
                tested_slice,
                m0,
                nb_id,
                idx,
                d_nb,
                &mut selected_buf,
                &mut discarded_buf,
                &mut merged_ids,
                &mut merged_dists,
            );
        }

        if level > meta.max_level {
            ep_idx = Some(idx);
            meta.entry_point = Some(rowids[idx_usize]);
            meta.max_level = level;
        }
        meta.count = meta.count.saturating_add(1);
    }

    flush_hnsw_flat(
        ex,
        idx_oid,
        meta,
        rowids,
        elems,
        &levels,
        &l0_edges,
        &l0_len,
        m0,
        &upper_slot,
        &upper_nodes,
        is_fresh,
    )
}

#[allow(clippy::too_many_arguments)]
fn encode_hnsw_node_flat_into(
    buf: &mut Vec<u8>,
    level: u32,
    elem: &Elem,
    l0_nbs: &[u32],
    upper_layers: Option<&[Vec<u32>]>,
    rowids: &[u64],
) {
    let n_layers = 1 + upper_layers.map_or(0, <[Vec<u32>]>::len);
    buf.extend_from_slice(&level.to_le_bytes());
    elem.encode_into(buf);
    buf.extend_from_slice(&(n_layers as u32).to_le_bytes());
    buf.extend_from_slice(&(l0_nbs.len() as u32).to_le_bytes());
    for &nb_idx in l0_nbs {
        buf.extend_from_slice(&rowids[nb_idx as usize].to_le_bytes());
    }
    if let Some(layers) = upper_layers {
        for layer in layers {
            buf.extend_from_slice(&(layer.len() as u32).to_le_bytes());
            for &nb_idx in layer {
                buf.extend_from_slice(&rowids[nb_idx as usize].to_le_bytes());
            }
        }
    }
}

fn push_u32_offset(offsets: &mut Vec<u32>, len: usize, what: &str) -> Result<()> {
    let off = u32::try_from(len).map_err(|_| {
        PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("HNSW bulk {what} buffer exceeds u32 offset limit ({len} bytes)"),
        )
    })?;
    offsets.push(off);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flush_hnsw_flat(
    ex: &mut Executor,
    idx_oid: Oid,
    meta: &HnswMeta,
    rowids: &[u64],
    elems: &[Elem],
    levels: &[u32],
    l0_edges: &[u32],
    l0_len: &[u8],
    m0: usize,
    upper_slot: &[u32],
    upper_nodes: &[Vec<Vec<u32>>],
    is_fresh: bool,
) -> Result<u64> {
    let n = rowids.len();
    let mut ticks = 0u32;
    let avg_node_bytes = elems.first().map_or(64, Elem::encoded_len) + 12 + m0 * 8;
    if is_fresh && ex.txn().can_bulk_insert() {
        let is_sq8 = meta.quant_mode == crate::vector_sq8::QUANT_SQ8;
        let extra = if is_sq8 { n } else { 0 };
        let cap = n.saturating_add(extra).saturating_add(2);
        let avg_sq8_bytes = if is_sq8 {
            elems.first().map_or(64, |e| match e { Elem::Dense(v) => v.len().saturating_add(12), _ => 0 })
        } else {
            0
        };
        let mut key_offsets = Vec::with_capacity(cap);
        let mut val_offsets = Vec::with_capacity(cap);
        let mut keys = Vec::with_capacity(5usize.saturating_add(n.saturating_add(extra).saturating_mul(13)));
        let mut vals = Vec::with_capacity(
            44usize
                .saturating_add(n.saturating_mul(avg_node_bytes))
                .saturating_add(extra.saturating_mul(avg_sq8_bytes)),
        );
        key_offsets.push(0u32);
        val_offsets.push(0u32);

        // TAG_META ('M') < TAG_NODE ('N') < TAG_SQ8 ('Q') so the entire index flush is one strictly ascending run.
        let pfx = index_key::index_prefix(idx_oid);
        keys.extend_from_slice(&pfx);
        keys.push(TAG_META);
        vals.extend_from_slice(&meta.encode());
        push_u32_offset(&mut key_offsets, keys.len(), "key")?;
        push_u32_offset(&mut val_offsets, vals.len(), "value")?;

        for i in 0..n {
            ex.tick(&mut ticks)?;
            let k = node_key_stack(idx_oid, rowids[i]);
            keys.extend_from_slice(&k);
            let deg = l0_len[i] as usize;
            let base = i * m0;
            let u_layers = if upper_slot[i] == u32::MAX {
                None
            } else {
                Some(upper_nodes[upper_slot[i] as usize].as_slice())
            };
            encode_hnsw_node_flat_into(
                &mut vals,
                levels[i],
                &elems[i],
                &l0_edges[base..base + deg],
                u_layers,
                rowids,
            );
            push_u32_offset(&mut key_offsets, keys.len(), "key")?;
            push_u32_offset(&mut val_offsets, vals.len(), "value")?;
        }
        if is_sq8 {
            let metric = metric_from_u8(meta.metric);
            for i in 0..n {
                if let Elem::Dense(v) = &elems[i]
                    && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(metric, v)
                {
                    keys.extend_from_slice(&crate::vector_sq8::sq8_key(idx_oid, rowids[i]));
                    vals.extend_from_slice(&qb);
                    push_u32_offset(&mut key_offsets, keys.len(), "key")?;
                    push_u32_offset(&mut val_offsets, vals.len(), "value")?;
                }
            }
        }
        ex.txn().put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
        return Ok(n as u64);
    }

    let mut encode_buf: Vec<u8> = Vec::with_capacity(avg_node_bytes);
    let sq8_metric = (meta.quant_mode == crate::vector_sq8::QUANT_SQ8).then(|| metric_from_u8(meta.metric));
    for i in 0..n {
        ex.tick(&mut ticks)?;
        encode_buf.clear();
        let deg = l0_len[i] as usize;
        let base = i * m0;
        let u_layers = if upper_slot[i] == u32::MAX {
            None
        } else {
            Some(upper_nodes[upper_slot[i] as usize].as_slice())
        };
        encode_hnsw_node_flat_into(
            &mut encode_buf,
            levels[i],
            &elems[i],
            &l0_edges[base..base + deg],
            u_layers,
            rowids,
        );
        ex.txn().put(&node_key_stack(idx_oid, rowids[i]), &encode_buf)?;
        if let (Some(metric), Elem::Dense(v)) = (sq8_metric, &elems[i])
            && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(metric, v)
        {
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, rowids[i]), &qb)?;
        }
    }
    save_hnsw_meta(ex, idx_oid, meta)?;
    Ok(n as u64)
}

fn prepare_hnsw_rows(rows: Vec<(u64, Elem)>) -> (Vec<u64>, Vec<Elem>) {
    // Fast path: HeapCursor yields strictly ascending unique rowids, avoiding HashMap dedup and sort.
    let strictly_sorted = rows.windows(2).all(|w| w[0].0 < w[1].0);
    if strictly_sorted {
        let mut r = Vec::with_capacity(rows.len());
        let mut e = Vec::with_capacity(rows.len());
        for (rowid, elem) in rows {
            r.push(rowid);
            e.push(elem);
        }
        return (r, e);
    }
    // Deduplicate by rowid keeping last occurrence, then sort ascending by rowid.
    let mut unique_rows: Vec<(u64, Elem)> = Vec::with_capacity(rows.len());
    let mut seen: HashMap<u64, usize> = HashMap::with_capacity(rows.len());
    for (rowid, elem) in rows {
        if let Some(&pos) = seen.get(&rowid) {
            unique_rows[pos] = (rowid, elem);
        } else {
            seen.insert(rowid, unique_rows.len());
            unique_rows.push((rowid, elem));
        }
    }
    unique_rows.sort_unstable_by_key(|(id, _)| *id);
    let mut r = Vec::with_capacity(unique_rows.len());
    let mut e = Vec::with_capacity(unique_rows.len());
    for (rowid, elem) in unique_rows {
        r.push(rowid);
        e.push(elem);
    }
    (r, e)
}

/// Bulk-build the entire multi-layer HNSW graph in memory (Algorithm 4 with
/// `keep_pruned_connections = true`), using dense node indices and a generation-stamped
/// visited table for zero-hashing graph construction, then flush all `TAG_NODE` and `TAG_META`
/// records once into the persistent CoW B+tree in ascending `rowid` order.
fn hnsw_build_from_rows(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rows: Vec<(u64, Elem)>,
    is_fresh: bool,
) -> Result<u64> {
    let mut meta = HnswMeta::new(info);
    if rows.is_empty() {
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(0);
    }

    let (rowids, elems) = prepare_hnsw_rows(rows);

    let n = rowids.len();
    let store = MemVecStore::new(info.metric, elems);
    if meta.quant_mode == crate::vector_sq8::QUANT_SQ8 {
        meta.dim = if store.flat_dim > 0 {
            store.flat_dim as u32
        } else {
            store
                .elems
                .iter()
                .find_map(|e| match e {
                    Elem::Dense(v) if !v.is_empty() => Some(v.len() as u32),
                    _ => None,
                })
                .unwrap_or(0)
        };
    }
    if store.safe_f32 && n <= u32::MAX as usize {
        match info.metric {
            VectorMetric::L2 => {
                return hnsw_build_dense_f32::<METRIC_L2>(
                    ex, idx_oid, &mut meta, &rowids, &store.elems, &store.flat_f32, store.flat_dim, is_fresh,
                );
            }
            VectorMetric::Cosine => {
                return hnsw_build_dense_f32::<METRIC_COSINE>(
                    ex, idx_oid, &mut meta, &rowids, &store.elems, &store.flat_f32, store.flat_dim, is_fresh,
                );
            }
            VectorMetric::InnerProduct => {
                return hnsw_build_dense_f32::<METRIC_IP>(
                    ex, idx_oid, &mut meta, &rowids, &store.elems, &store.flat_f32, store.flat_dim, is_fresh,
                );
            }
            VectorMetric::L1 => {
                return hnsw_build_dense_f32::<METRIC_L1>(
                    ex, idx_oid, &mut meta, &rowids, &store.elems, &store.flat_f32, store.flat_dim, is_fresh,
                );
            }
            VectorMetric::Hamming | VectorMetric::Jaccard => {}
        }
    }

    let m = meta.m as usize;
    let m0 = m.saturating_mul(2);
    let ef_c = meta.ef_construction as usize;
    let mut levels: Vec<u32> = Vec::with_capacity(n);
    let mut neighbors: Vec<Vec<Vec<usize>>> = Vec::with_capacity(n);
    let mut visited: Vec<u32> = vec![0u32; n];
    let mut visit_gen: u32 = 0;
    let mut candidates: BinaryHeap<MinDistIdx> = BinaryHeap::with_capacity(ef_c.saturating_mul(2));
    let mut results: BinaryHeap<MaxDistIdx> = BinaryHeap::with_capacity(ef_c + 1);
    let mut cands_buf: Vec<(f64, usize)> = Vec::with_capacity(ef_c + 1);
    let mut scored_buf: Vec<(f64, usize)> = Vec::with_capacity(m0 + 1);
    let mut discarded_buf: Vec<usize> = Vec::with_capacity(ef_c + 1);
    let mut selected_buf: Vec<usize> = Vec::with_capacity(m0 + 1);
    let mut chosen_buf: Vec<usize> = Vec::with_capacity(m0);
    let mut pruned_buf: Vec<usize> = Vec::with_capacity(m0);
    let mut ep_idx: Option<usize> = None;
    let mut ticks = 0u32;

    for idx in 0..n {
        ex.tick(&mut ticks)?;
        let level = random_level(m, &mut meta.rng_state);
        levels.push(level);
        neighbors.push(vec![Vec::new(); (level as usize) + 1]);

        let Some(entry_idx) = ep_idx else {
            ep_idx = Some(idx);
            meta.entry_point = Some(rowids[idx]);
            meta.max_level = level;
            meta.count = 1;
            continue;
        };

        let mut cur_id = entry_idx;
        let mut cur_dist = store.dist(idx, entry_idx);

        // Phase 1: greedy descent on upper layers above `level`.
        if meta.max_level > level {
            for lc in ((level + 1)..=meta.max_level).rev() {
                let (next_id, next_dist) =
                    hnsw_search_layer_greedy_idx(&store, &neighbors, idx, cur_id, cur_dist, lc as usize);
                cur_id = next_id;
                cur_dist = next_dist;
            }
        }

        // Phase 2: beam search and connect on layers `min(level, max_level)` down to 0.
        let top_connect = level.min(meta.max_level);
        for lc in (0..=top_connect).rev() {
            let layer = lc as usize;
            let max_m = if layer == 0 { m0 } else { m };
            hnsw_search_layer_idx(
                &store,
                &neighbors,
                idx,
                cur_id,
                cur_dist,
                ef_c,
                layer,
                &mut visited,
                &mut visit_gen,
                &mut candidates,
                &mut results,
                &mut cands_buf,
            );
            select_neighbors_heuristic_idx(
                &store,
                &mut cands_buf,
                max_m,
                &mut discarded_buf,
                &mut selected_buf,
                &mut chosen_buf,
            );
            if let Some(&(d, id)) = cands_buf.first() {
                cur_id = id;
                cur_dist = d;
            }
            neighbors[idx][layer].extend_from_slice(&chosen_buf);

            for &nb_id in &chosen_buf {
                let nb_list = &mut neighbors[nb_id][layer];
                if !nb_list.contains(&idx) {
                    nb_list.push(idx);
                }
                if nb_list.len() > max_m {
                    scored_buf.clear();
                    for &other_id in nb_list.iter() {
                        scored_buf.push((store.dist(nb_id, other_id), other_id));
                    }
                    select_neighbors_heuristic_idx(
                        &store,
                        &mut scored_buf,
                        max_m,
                        &mut discarded_buf,
                        &mut selected_buf,
                        &mut pruned_buf,
                    );
                    nb_list.clear();
                    nb_list.extend_from_slice(&pruned_buf);
                }
            }
        }

        if level > meta.max_level {
            ep_idx = Some(idx);
            meta.entry_point = Some(rowids[idx]);
            meta.max_level = level;
        }
        meta.count = meta.count.saturating_add(1);
    }

    // Flush all TAG_NODE records once in ascending rowid order (rowids is already sorted ascending).
    let avg_node_bytes = store.elems.first().map_or(64, Elem::encoded_len) + 12 + m0 * 8;
    if is_fresh && ex.txn().can_bulk_insert() {
        let is_sq8 = meta.quant_mode == crate::vector_sq8::QUANT_SQ8;
        let extra = if is_sq8 { n } else { 0 };
        let cap = n.saturating_add(extra).saturating_add(2);
        let avg_sq8_bytes = if is_sq8 {
            store.elems.first().map_or(64, |e| match e { Elem::Dense(v) => v.len().saturating_add(12), _ => 0 })
        } else {
            0
        };
        let mut key_offsets = Vec::with_capacity(cap);
        let mut val_offsets = Vec::with_capacity(cap);
        let mut keys = Vec::with_capacity(5usize.saturating_add(n.saturating_add(extra).saturating_mul(13)));
        let mut vals = Vec::with_capacity(
            44usize
                .saturating_add(n.saturating_mul(avg_node_bytes))
                .saturating_add(extra.saturating_mul(avg_sq8_bytes)),
        );
        key_offsets.push(0u32);
        val_offsets.push(0u32);

        let pfx = index_key::index_prefix(idx_oid);
        keys.extend_from_slice(&pfx);
        keys.push(TAG_META);
        vals.extend_from_slice(&meta.encode());
        push_u32_offset(&mut key_offsets, keys.len(), "key")?;
        push_u32_offset(&mut val_offsets, vals.len(), "value")?;

        for i in 0..n {
            ex.tick(&mut ticks)?;
            keys.extend_from_slice(&node_key_stack(idx_oid, rowids[i]));
            encode_hnsw_node_into(&mut vals, levels[i], &store.elems[i], &neighbors[i], &rowids);
            push_u32_offset(&mut key_offsets, keys.len(), "key")?;
            push_u32_offset(&mut val_offsets, vals.len(), "value")?;
        }
        if is_sq8 {
            for (&rowid, elem) in rowids.iter().zip(store.elems.iter()).take(n) {
                if let Elem::Dense(v) = elem
                    && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
                {
                    keys.extend_from_slice(&crate::vector_sq8::sq8_key(idx_oid, rowid));
                    vals.extend_from_slice(&qb);
                    push_u32_offset(&mut key_offsets, keys.len(), "key")?;
                    push_u32_offset(&mut val_offsets, vals.len(), "value")?;
                }
            }
        }
        ex.txn().put_sorted_packed(key_offsets, val_offsets, keys, vals)?;
        return Ok(n as u64);
    }

    let mut encode_buf: Vec<u8> = Vec::with_capacity(avg_node_bytes);
    for i in 0..n {
        ex.tick(&mut ticks)?;
        encode_buf.clear();
        encode_hnsw_node_into(
            &mut encode_buf,
            levels[i],
            &store.elems[i],
            &neighbors[i],
            &rowids,
        );
        ex.txn().put(&node_key_stack(idx_oid, rowids[i]), &encode_buf)?;
        if meta.quant_mode == crate::vector_sq8::QUANT_SQ8
            && let Elem::Dense(v) = &store.elems[i]
            && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
        {
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, rowids[i]), &qb)?;
        }
    }
    save_hnsw_meta(ex, idx_oid, &meta)?;
    Ok(n as u64)
}

fn encode_hnsw_node_into(
    buf: &mut Vec<u8>,
    level: u32,
    elem: &Elem,
    layers: &[Vec<usize>],
    rowids: &[u64],
) {
    buf.reserve(4 + elem.encoded_len() + 4 + layers.len() * 16);
    buf.extend_from_slice(&level.to_le_bytes());
    elem.encode_into(buf);
    buf.extend_from_slice(&(layers.len() as u32).to_le_bytes());
    for layer in layers {
        buf.extend_from_slice(&(layer.len() as u32).to_le_bytes());
        for &nb_idx in layer {
            buf.extend_from_slice(&rowids[nb_idx].to_le_bytes());
        }
    }
}

fn hnsw_insert_elem(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rowid: u64,
    elem: Elem,
) -> Result<()> {
    let is_bit = info.metric.is_bit();
    // Idempotent overwrite if rowid already exists in the graph.
    if load_hnsw_node(ex, idx_oid, rowid, is_bit)?.is_some() {
        hnsw_delete_id(ex, idx_oid, info, rowid)?;
    }
    let mut meta = load_hnsw_meta(ex, idx_oid, info)?;
    if info.quant.is_sq8()
        && let Elem::Dense(v) = &elem
        && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
    {
        meta.quant_mode = crate::vector_sq8::QUANT_SQ8;
        if meta.dim == 0 {
            meta.dim = v.len() as u32;
        }
        ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, rowid), &qb)?;
    }
    let level = random_level(meta.m as usize, &mut meta.rng_state);
    let m = meta.m as usize;
    let m0 = m.saturating_mul(2);
    let ef_c = meta.ef_construction as usize;

    let Some(ep_id) = meta.entry_point else {
        let node = HnswNode { level, elem, neighbors: vec![Vec::new(); (level as usize) + 1] };
        save_hnsw_node(ex, idx_oid, rowid, &node)?;
        meta.entry_point = Some(rowid);
        meta.max_level = level;
        meta.count = 1;
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(());
    };

    let Some(ep_node) = load_hnsw_node(ex, idx_oid, ep_id, is_bit)? else {
        let node = HnswNode { level, elem, neighbors: vec![Vec::new(); (level as usize) + 1] };
        save_hnsw_node(ex, idx_oid, rowid, &node)?;
        meta.entry_point = Some(rowid);
        meta.max_level = level;
        meta.count = 1;
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(());
    };

    let mut cur_id = ep_id;
    let mut cur_dist = elem_distance(info.metric, &elem, &ep_node.elem);
    let mut cur_elem = ep_node.elem;

    // Phase 1: greedy descent on upper layers above `level`.
    if meta.max_level > level {
        for lc in ((level + 1)..=meta.max_level).rev() {
            let (next_id, next_dist, next_elem) = hnsw_search_layer_greedy(
                ex,
                idx_oid,
                info.metric,
                &elem,
                cur_id,
                cur_dist,
                cur_elem,
                lc as usize,
            )?;
            cur_id = next_id;
            cur_dist = next_dist;
            cur_elem = next_elem;
        }
    }

    // Phase 2: beam search and connect on layers `min(level, max_level)` down to 0.
    let mut new_neighbors: Vec<Vec<u64>> = vec![Vec::new(); (level as usize) + 1];
    let top_connect = level.min(meta.max_level);
    for lc in (0..=top_connect).rev() {
        let layer = lc as usize;
        let max_m = if layer == 0 { m0 } else { m };
        let (cands, mut elem_cache) = hnsw_search_layer(
            ex,
            idx_oid,
            info.metric,
            &elem,
            cur_id,
            cur_dist,
            cur_elem.clone(),
            ef_c,
            layer,
        )?;
        if let Some(&(d, id)) = cands.first() {
            cur_id = id;
            cur_dist = d;
            if let Some(found) = elem_cache.get(&id) {
                cur_elem = found.clone();
            }
        }
        let chosen = select_neighbors_heuristic(info.metric, cands, max_m, &elem_cache, None);
        new_neighbors[layer] = chosen.clone();

        for nb_id in chosen {
            let Some(mut nb_node) = load_hnsw_node(ex, idx_oid, nb_id, is_bit)? else {
                continue;
            };
            while nb_node.neighbors.len() <= layer {
                nb_node.neighbors.push(Vec::new());
            }
            if !nb_node.neighbors[layer].contains(&rowid) {
                nb_node.neighbors[layer].push(rowid);
            }
            if nb_node.neighbors[layer].len() > max_m {
                // Prune overflowed adjacency list with Algorithm 4 diversity heuristic.
                let mut scored = Vec::with_capacity(nb_node.neighbors[layer].len());
                for &other_id in &nb_node.neighbors[layer] {
                    if other_id == rowid {
                        scored.push((elem_distance(info.metric, &nb_node.elem, &elem), other_id));
                    } else if let Some(other_elem) = elem_cache.get(&other_id) {
                        scored.push((elem_distance(info.metric, &nb_node.elem, other_elem), other_id));
                    } else if let Some(other_node) = load_hnsw_node(ex, idx_oid, other_id, is_bit)? {
                        let d = elem_distance(info.metric, &nb_node.elem, &other_node.elem);
                        elem_cache.insert(other_id, other_node.elem);
                        scored.push((d, other_id));
                    }
                }
                nb_node.neighbors[layer] = select_neighbors_heuristic(
                    info.metric,
                    scored,
                    max_m,
                    &elem_cache,
                    Some((rowid, &elem)),
                );
            }
            save_hnsw_node(ex, idx_oid, nb_id, &nb_node)?;
        }
    }

    let node = HnswNode { level, elem, neighbors: new_neighbors };
    save_hnsw_node(ex, idx_oid, rowid, &node)?;

    if level > meta.max_level {
        meta.entry_point = Some(rowid);
        meta.max_level = level;
    }
    meta.count = meta.count.saturating_add(1);
    save_hnsw_meta(ex, idx_oid, &meta)
}

fn hnsw_delete_id(ex: &mut Executor, idx_oid: Oid, info: VectorIndexInfo, rowid: u64) -> Result<()> {
    let is_bit = info.metric.is_bit();
    let Some(node) = load_hnsw_node(ex, idx_oid, rowid, is_bit)? else {
        return Ok(());
    };
    for (layer, nbs) in node.neighbors.iter().enumerate() {
        for &nb_id in nbs {
            if nb_id == rowid {
                continue;
            }
            if let Some(mut nb_node) = load_hnsw_node(ex, idx_oid, nb_id, is_bit)?
                && let Some(nb_list) = nb_node.neighbors.get_mut(layer) {
                    nb_list.retain(|&id| id != rowid);
                    save_hnsw_node(ex, idx_oid, nb_id, &nb_node)?;
                }
        }
    }
    ex.txn().delete(&node_key(idx_oid, rowid))?;
    if info.quant.is_sq8() {
        ex.txn().delete(&crate::vector_sq8::sq8_key(idx_oid, rowid))?;
    }

    let mut meta = load_hnsw_meta(ex, idx_oid, info)?;
    meta.count = meta.count.saturating_sub(1);
    if meta.entry_point == Some(rowid) {
        let prefix = node_prefix(idx_oid);
        let upper = prefix_upper_bound(&prefix);
        let upper_b = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
        let mut best: Option<(u32, u64)> = None;
        let mut after: Option<Vec<u8>> = None;
        loop {
            let start = match &after {
                Some(k) => Bound::Excluded(k.as_slice()),
                None => Bound::Included(prefix.as_slice()),
            };
            let batch = kv_scan_vec(&*ex.txn(), start, upper_b, 256)?;
            if batch.is_empty() {
                break;
            }
            for (k, v) in &batch {
                if k.len() == 13 {
                    let id = u64::from_be_bytes([k[5], k[6], k[7], k[8], k[9], k[10], k[11], k[12]]);
                    let n = HnswNode::decode(v, is_bit)?;
                    if best.is_none_or(|(lvl, _)| n.level > lvl) {
                        best = Some((n.level, id));
                    }
                }
            }
            after = batch.last().map(|(k, _)| k.clone());
        }
        match best {
            Some((lvl, id)) => {
                meta.entry_point = Some(id);
                meta.max_level = lvl;
            }
            None => {
                meta.entry_point = None;
                meta.max_level = 0;
            }
        }
    }
    save_hnsw_meta(ex, idx_oid, &meta)
}

/// Stateful HNSW search supporting `hnsw.ef_search` and `hnsw.iterative_scan`
/// (`off` / `relaxed_order` / `strict_order`).
///
/// Uses a bounded, snapshot-keyed, 100% invalidation-exact in-process CSR graph cache when safe
/// (core `Txn` snapshot present, no `LaterCatalog`, non-`SERIALIZABLE` isolation, and zero
/// uncommitted overlay writes overlapping the index keyspace). Falls back cleanly to a zero-alloc
/// uncached KV search path otherwise.
pub struct HnswSearch {
    idx_oid: Oid,
    metric: VectorMetric,
    query: Result<PreparedQuery>,
    mode: IterativeScan,
    ef: usize,
    quant: crate::vector_sq8::HnswQuantOptions,
    sq8_query: Option<Vec<u8>>,
    sq8_cache: Option<crate::vector_sq8::DiskHnswNodeCache>,
    sq8_cache_scope: Option<crate::vector_sq8::DiskNodeCacheScope>,
    pending_reranked: BinaryHeap<MinDist>,
    sq8_watermark: Option<f64>,
    sq8_expanded: usize,
    /// Immutable snapshot graph when served from `HNSW_CACHE`.
    cached_graph: Option<Arc<CachedHnswGraph>>,
    cached_visited: Vec<u64>,
    cached_emitted: Vec<u64>,
    cached_candidates: BinaryHeap<MinDistIdx>,
    /// Uncached fallback state (used for dirty overlays, SSI, `LaterCatalog`, or non-core KV).
    emitted: FastU64Set,
    visited: FastU64Set,
    candidates: BinaryHeap<MinDist>,
    node_l0_cache: HashMap<u64, Vec<u64>>,
    initialized: bool,
    exhausted: bool,
    scanned: usize,
}

// ---------------------------------------------------------------------------------------------
// Fast query preparation, raw decode, compact bitset/set, and snapshot-keyed HNSW graph cache
// ---------------------------------------------------------------------------------------------

enum PreparedQuery {
    CosineUnit { unit: Vec<f32>, is_zero: bool, orig: Vec<f32> },
    Dense(Vec<f32>),
    Sparse(Sparsevec),
    Bits { bit_len: u32, bytes: Vec<u8> },
}

impl PreparedQuery {
    fn from_elem(metric: VectorMetric, elem: Elem) -> Self {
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

    fn dist_to_elem(&self, metric: VectorMetric, b: &Elem) -> f64 {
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
    fn dist_to_raw(&self, metric: VectorMetric, payload: &[u8]) -> f64 {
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
fn raw_dense_parts(payload: &[u8]) -> Option<(usize, &[u8])> {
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
fn raw_bit_parts(payload: &[u8]) -> Option<(u32, &[u8])> {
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
fn read_f32_le(bytes: &[u8], off: usize) -> f32 {
    f32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]])
}

#[inline]
fn fast_dot_and_norm_sq_f32_le(q: &[f32], data: &[u8]) -> (f64, f64) {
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
fn fast_dot_f32_le(q: &[f32], data: &[u8]) -> f32 {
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
fn fast_l2_sq_f32_le(q: &[f32], data: &[u8]) -> f32 {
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
fn fast_l1_f32_le(q: &[f32], data: &[u8]) -> f32 {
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
fn split_hnsw_node_raw(buf: &[u8], is_bit: bool) -> Result<(&[u8], &[u8])> {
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
fn raw_layer_neighbors(layers_buf: &[u8], target_layer: usize) -> Result<Option<&[u8]>> {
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
fn decode_neighbor_ids(raw: &[u8], out: &mut Vec<u64>) {
    out.clear();
    out.reserve(raw.len() / 8);
    for chunk in raw.chunks_exact(8) {
        out.push(u64::from_le_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]));
    }
}

/// Fast open-addressed `u64` set using SplitMix64 mixing (zero SipHash, zero external crates).
struct FastU64Set {
    slots: Vec<u64>,
    has_zero: bool,
    len: usize,
}

impl FastU64Set {
    fn new() -> Self {
        Self { slots: Vec::new(), has_zero: false, len: 0 }
    }

    fn with_capacity(cap: usize) -> Self {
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
    fn contains(&self, val: u64) -> bool {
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
    fn insert(&mut self, val: u64) -> bool {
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
fn bitset_test_and_set(bits: &mut [u64], idx: usize) -> bool {
    let word = idx >> 6;
    let mask = 1u64 << (idx & 63);
    let fresh = (bits[word] & mask) == 0;
    bits[word] |= mask;
    fresh
}

const HNSW_CACHE_MAX_ENTRIES: usize = 16;
const HNSW_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
const HNSW_CACHE_MAX_NODES: usize = 500_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct HnswCacheKey {
    engine_addr: usize,
    branch: BranchId,
    db_oid: Oid,
    idx_oid: Oid,
    metric: u8,
}

struct HnswCacheEntry {
    engine: Weak<Engine>,
    commit_seq: CommitSeq,
    root: PageId,
    graph: Arc<CachedHnswGraph>,
    last_used: u64,
}

struct HnswGraphCache {
    entries: HashMap<HnswCacheKey, HnswCacheEntry>,
    total_bytes: usize,
    clock: u64,
}

impl HnswGraphCache {
    fn new() -> Self {
        Self { entries: HashMap::new(), total_bytes: 0, clock: 0 }
    }

    fn prune_dead(&mut self) {
        let mut removed = 0usize;
        self.entries.retain(|_, e| {
            let alive = e.engine.strong_count() > 0;
            if !alive {
                removed = removed.saturating_add(e.graph.approx_bytes);
            }
            alive
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed);
    }

    fn get(
        &mut self,
        key: &HnswCacheKey,
        engine: &Arc<Engine>,
        commit_seq: CommitSeq,
        root: PageId,
    ) -> Option<Arc<CachedHnswGraph>> {
        let matched = self.entries.get(key).is_some_and(|e| {
            e.engine.upgrade().is_some_and(|cur| Arc::ptr_eq(&cur, engine))
                && e.commit_seq == commit_seq
                && e.root == root
        });
        if matched {
            self.clock = self.clock.wrapping_add(1);
            let tick = self.clock;
            let e = self.entries.get_mut(key)?;
            e.last_used = tick;
            return Some(Arc::clone(&e.graph));
        }
        if let Some(old) = self.entries.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.graph.approx_bytes);
        }
        None
    }

    fn insert(
        &mut self,
        key: HnswCacheKey,
        engine: &Arc<Engine>,
        commit_seq: CommitSeq,
        root: PageId,
        graph: Arc<CachedHnswGraph>,
    ) {
        let bytes = graph.approx_bytes;
        if bytes > HNSW_CACHE_MAX_BYTES {
            return;
        }
        self.prune_dead();
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.graph.approx_bytes);
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= HNSW_CACHE_MAX_ENTRIES
                || self.total_bytes.saturating_add(bytes) > HNSW_CACHE_MAX_BYTES)
        {
            let Some(evict_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| *k)
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&evict_key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.graph.approx_bytes);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            HnswCacheEntry {
                engine: Arc::downgrade(engine),
                commit_seq,
                root,
                graph,
                last_used: self.clock,
            },
        );
    }
}

fn hnsw_cache() -> &'static Mutex<HnswGraphCache> {
    static CACHE: OnceLock<Mutex<HnswGraphCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HnswGraphCache::new()))
}

struct CachedHnswGraph {
    metric: VectorMetric,
    entry_idx: usize,
    max_level: u32,
    rowids: Vec<u64>,
    flat_dim: usize,
    flat_f32: Vec<f32>,
    is_zero: Vec<bool>,
    fallback_elems: Vec<Elem>,
    l0_offsets: Vec<u32>,
    l0_edges: Vec<u32>,
    /// Maps dense node index -> index into `upper_nodes`, or `u32::MAX` if node has level 0.
    upper_slot: Vec<u32>,
    /// Upper layers (`layer >= 1`), indexed by `layer - 1`.
    upper_nodes: Vec<Vec<Vec<u32>>>,
    approx_bytes: usize,
}

#[inline]
fn f32_to_ord_key(v: f32) -> u32 {
    let bits = if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() };
    if (bits & 0x8000_0000) != 0 { !bits } else { bits ^ 0x8000_0000 }
}

#[derive(Clone, Copy, Debug)]
struct MinDistF32 {
    key: u32,
    id: u32,
}
impl PartialEq for MinDistF32 {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.id == other.id
    }
}
impl Eq for MinDistF32 {}
impl PartialOrd for MinDistF32 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinDistF32 {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        other.key.cmp(&self.key).then_with(|| other.id.cmp(&self.id))
    }
}

#[derive(Clone, Copy, Debug)]
struct MaxDistF32 {
    key: u32,
    id: u32,
}
impl PartialEq for MaxDistF32 {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.id == other.id
    }
}
impl Eq for MaxDistF32 {}
impl PartialOrd for MaxDistF32 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MaxDistF32 {
    #[inline]
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key).then_with(|| self.id.cmp(&other.id))
    }
}

#[derive(Default)]
struct HnswSearchScratch {
    visited: Vec<u64>,
    cands_f32: BinaryHeap<MinDistF32>,
    results_f32: BinaryHeap<MaxDistF32>,
    cands_f64: BinaryHeap<MinDistIdx>,
    results_f64: BinaryHeap<MaxDistIdx>,
    out_keys_f32: Vec<(u32, u64)>,
}

thread_local! {
    static HNSW_SCRATCH: std::cell::RefCell<HnswSearchScratch> =
        std::cell::RefCell::new(HnswSearchScratch::default());
}

/// Hoisted monomorphized flat `f32` search over a cached CSR HNSW graph: validates query
/// dimension and zero-vector flag once outside the neighbor loop, tracks `worst_key`/`res_len`
/// without redundant heap peeks, and reuses `out_keys` to return a single output `Vec<u64>`.
#[allow(clippy::too_many_arguments)]
fn search_cached_flat_f32<const M: u8>(
    graph: &CachedHnswGraph,
    q: &[f32],
    query_is_zero: bool,
    ef: usize,
    vis: &mut [u64],
    cands_f32: &mut BinaryHeap<MinDistF32>,
    results_f32: &mut BinaryHeap<MaxDistF32>,
    out_keys: &mut Vec<(u32, u64)>,
) -> Vec<u64> {
    let dim = graph.flat_dim;
    let dim_ok = q.len() == dim;
    let has_zero_mask = M == METRIC_COSINE;
    let inf_key = f32_to_ord_key(f32::INFINITY);
    let score = |node_idx: usize| -> u32 {
        if !dim_ok || (has_zero_mask && (query_is_zero || graph.is_zero[node_idx])) {
            return inf_key;
        }
        let start = node_idx * dim;
        let row = &graph.flat_f32[start..start + dim];
        let d = match M {
            METRIC_COSINE => {
                let dot = fast_dot_f32(q, row);
                if dot.is_finite() { 1.0 - dot } else { f32::INFINITY }
            }
            METRIC_L2 => fast_l2_sq_f32(q, row),
            METRIC_IP => -fast_dot_f32(q, row),
            _ => fast_l1_f32(q, row),
        };
        if d.is_nan() { inf_key } else { f32_to_ord_key(d) }
    };

    let mut cur_idx = graph.entry_idx;
    let mut cur_key = score(cur_idx);
    for lc in (1..=graph.max_level).rev() {
        let layer = lc as usize;
        while let Some(nbs) = graph.upper_neighbors(cur_idx, layer) {
            let mut improved = false;
            for &nb in nbs {
                let k = score(nb as usize);
                if k < cur_key {
                    cur_key = k;
                    cur_idx = nb as usize;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }

    cands_f32.clear();
    results_f32.clear();
    bitset_test_and_set(vis, cur_idx);
    cands_f32.push(MinDistF32 { key: cur_key, id: cur_idx as u32 });
    results_f32.push(MaxDistF32 { key: cur_key, id: cur_idx as u32 });
    let mut res_len = 1usize;
    let mut worst_key = cur_key;

    while let Some(cur) = cands_f32.pop() {
        if res_len >= ef && cur.key > worst_key {
            break;
        }
        for &nb in graph.l0_neighbors(cur.id as usize) {
            let nb_idx = nb as usize;
            if !bitset_test_and_set(vis, nb_idx) {
                continue;
            }
            let k = score(nb_idx);
            if res_len < ef || k < worst_key {
                cands_f32.push(MinDistF32 { key: k, id: nb });
                results_f32.push(MaxDistF32 { key: k, id: nb });
                res_len += 1;
                if res_len > ef {
                    results_f32.pop();
                    res_len = ef;
                }
                worst_key = results_f32.peek().map_or(u32::MAX, |w| w.key);
            }
        }
    }

    out_keys.clear();
    out_keys.extend(results_f32.drain().map(|r| (r.key, graph.rowids[r.id as usize])));
    out_keys.sort_unstable();
    out_keys.iter().map(|&(_, id)| id).collect()
}

impl CachedHnswGraph {
    #[inline]
    fn dist(&self, query: &PreparedQuery, node_idx: usize) -> f64 {
        if self.flat_dim > 0 {
            let dim = self.flat_dim;
            let row = &self.flat_f32[node_idx * dim..(node_idx + 1) * dim];
            let d = match (self.metric, query) {
                (VectorMetric::Cosine, PreparedQuery::CosineUnit { unit, is_zero, .. }) => {
                    if *is_zero || self.is_zero[node_idx] || unit.len() != dim {
                        return f64::INFINITY;
                    }
                    let dot = f64::from(fast_dot_f32(unit, row));
                    if dot.is_finite() { 1.0 - dot.clamp(-1.0, 1.0) } else { f64::INFINITY }
                }
                (VectorMetric::L2, PreparedQuery::Dense(q)) => {
                    if q.len() != dim {
                        return f64::INFINITY;
                    }
                    f64::from(fast_l2_sq_f32(q, row))
                }
                (VectorMetric::InnerProduct, PreparedQuery::Dense(q)) => {
                    if q.len() != dim {
                        return f64::INFINITY;
                    }
                    -f64::from(fast_dot_f32(q, row))
                }
                (VectorMetric::L1, PreparedQuery::Dense(q)) => {
                    if q.len() != dim {
                        return f64::INFINITY;
                    }
                    f64::from(fast_l1_f32(q, row))
                }
                _ => f64::INFINITY,
            };
            if d.is_nan() { f64::INFINITY } else { d }
        } else {
            query.dist_to_elem(self.metric, &self.fallback_elems[node_idx])
        }
    }

    #[inline]
    fn l0_neighbors(&self, node_idx: usize) -> &[u32] {
        let s = self.l0_offsets[node_idx] as usize;
        let e = self.l0_offsets[node_idx + 1] as usize;
        &self.l0_edges[s..e]
    }

    #[inline]
    fn upper_neighbors(&self, node_idx: usize, layer: usize) -> Option<&[u32]> {
        if layer == 0 {
            return Some(self.l0_neighbors(node_idx));
        }
        let slot = self.upper_slot[node_idx];
        if slot == u32::MAX {
            return None;
        }
        self.upper_nodes[slot as usize].get(layer - 1).map(Vec::as_slice)
    }

    fn build_from_txn(ex: &mut Executor, idx_oid: Oid, metric: VectorMetric) -> Result<Option<Self>> {
        let is_bit = metric.is_bit();
        let Some(meta_bytes) = ex.txn().get(&meta_key(idx_oid))? else {
            return Ok(None);
        };
        let meta = HnswMeta::decode(&meta_bytes)?;
        let Some(ep_rowid) = meta.entry_point else {
            return Ok(None);
        };
        let cap = meta.count as usize;
        if cap > HNSW_CACHE_MAX_NODES {
            return Ok(None);
        }

        let prefix = node_prefix(idx_oid);
        let Some(upper) = prefix_upper_bound(&prefix) else {
            return Ok(None);
        };

        let mut rowids: Vec<u64> = Vec::with_capacity(cap);
        let mut rowid_to_idx: HashMap<u64, u32> = HashMap::with_capacity(cap);
        let mut flat_dim = 0usize;
        let mut flat_ok = !is_bit;
        let mut flat_f32: Vec<f32> = Vec::new();
        let mut is_zero: Vec<bool> = Vec::new();
        let mut fallback_elems: Vec<Elem> = Vec::new();
        // Temporarily hold raw rowid edges to avoid per-node Vec allocations.
        let mut l0_offsets: Vec<u32> = Vec::with_capacity(cap + 1);
        let mut l0_raw_edges: Vec<u64> = Vec::with_capacity(cap.saturating_mul(24));
        l0_offsets.push(0);
        let mut upper_slot: Vec<u32> = Vec::with_capacity(cap);
        let mut upper_raw: Vec<Vec<Vec<u64>>> = Vec::new();
        let mut too_large = false;
        let mut decode_err: Option<PgError> = None;

        let mut push_entry = |k: &[u8], v: &[u8]| -> Result<bool> {
            if k.len() != 13 {
                return Ok(true);
            }
            if rowids.len() >= HNSW_CACHE_MAX_NODES {
                return Ok(false);
            }
            let rowid = u64::from_be_bytes([k[5], k[6], k[7], k[8], k[9], k[10], k[11], k[12]]);
            let (payload, layers_buf) = split_hnsw_node_raw(v, is_bit)?;
            let idx = rowids.len() as u32;

            if flat_ok {
                if payload.len() >= 4
                    && u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]) == SPARSE_ELEM_TAG
                {
                    if flat_dim > 0 {
                        // Mixed dense and sparse encountered: bail out to uncached cleanly.
                        return Ok(false);
                    }
                    flat_ok = false;
                    fallback_elems.reserve(cap);
                    fallback_elems.push(Elem::decode_bytes(payload, false)?);
                } else if let Some((dim, data)) = raw_dense_parts(payload) {
                    if dim > 0 && (flat_dim == 0 || dim == flat_dim) {
                        if flat_dim == 0 {
                            flat_dim = dim;
                            if let Some(total) = cap.checked_mul(dim) {
                                flat_f32.reserve(total);
                            }
                            if metric == VectorMetric::Cosine {
                                is_zero.reserve(cap);
                            }
                        }
                        let base = flat_f32.len();
                        flat_f32.reserve(dim);
                        let mut norm_sq = 0.0f64;
                        for chunk in data.chunks_exact(4) {
                            let val = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                            flat_f32.push(val);
                            if metric == VectorMetric::Cosine {
                                norm_sq += f64::from(val) * f64::from(val);
                            }
                        }
                        if metric == VectorMetric::Cosine {
                            let norm = norm_sq.sqrt();
                            if norm > 0.0 && norm.is_finite() {
                                let inv = 1.0 / norm;
                                for slot in &mut flat_f32[base..base + dim] {
                                    *slot = (f64::from(*slot) * inv) as f32;
                                }
                                is_zero.push(false);
                            } else {
                                for slot in &mut flat_f32[base..base + dim] {
                                    *slot = 0.0;
                                }
                                is_zero.push(true);
                            }
                        }
                    } else {
                        // Mixed dimension encountered: materialize prior rows into fallback_elems.
                        flat_ok = false;
                        if flat_dim > 0 {
                            fallback_elems.reserve(cap);
                            // Re-decode from current node onwards isn't enough; abort flat path cleanly.
                            // Caller treats mixed-dim dense cache build as uncached.
                            return Ok(false);
                        }
                    }
                } else {
                    return Err(PgError::internal("corrupt dense HNSW node payload"));
                }
            } else {
                fallback_elems.push(Elem::decode_bytes(payload, is_bit)?);
            }

            if layers_buf.len() < 4 {
                return Err(PgError::internal("truncated HNSW node layers"));
            }
            let n_layers = u32::from_le_bytes([
                layers_buf[0], layers_buf[1], layers_buf[2], layers_buf[3],
            ]) as usize;
            let mut pos = 4usize;
            if n_layers > 0 {
                if pos + 4 > layers_buf.len() {
                    return Err(PgError::internal("truncated HNSW neighbor header"));
                }
                let cnt = u32::from_le_bytes([
                    layers_buf[pos], layers_buf[pos + 1], layers_buf[pos + 2], layers_buf[pos + 3],
                ]) as usize;
                pos += 4;
                let bytes = cnt.checked_mul(8).ok_or_else(|| PgError::internal("HNSW neighbor overflow"))?;
                if pos + bytes > layers_buf.len() {
                    return Err(PgError::internal("truncated HNSW neighbors"));
                }
                for chunk in layers_buf[pos..pos + bytes].chunks_exact(8) {
                    l0_raw_edges.push(u64::from_le_bytes([
                        chunk[0], chunk[1], chunk[2], chunk[3],
                        chunk[4], chunk[5], chunk[6], chunk[7],
                    ]));
                }
                pos += bytes;
            }
            l0_offsets.push(l0_raw_edges.len() as u32);

            if n_layers > 1 {
                let mut u_layers = Vec::with_capacity(n_layers - 1);
                for _ in 1..n_layers {
                    if pos + 4 > layers_buf.len() {
                        return Err(PgError::internal("truncated HNSW neighbor header"));
                    }
                    let cnt = u32::from_le_bytes([
                        layers_buf[pos], layers_buf[pos + 1], layers_buf[pos + 2], layers_buf[pos + 3],
                    ]) as usize;
                    pos += 4;
                    let bytes = cnt.checked_mul(8).ok_or_else(|| PgError::internal("HNSW neighbor overflow"))?;
                    if pos + bytes > layers_buf.len() {
                        return Err(PgError::internal("truncated HNSW neighbors"));
                    }
                    let mut mapped = Vec::with_capacity(cnt);
                    for chunk in layers_buf[pos..pos + bytes].chunks_exact(8) {
                        mapped.push(u64::from_le_bytes([
                            chunk[0], chunk[1], chunk[2], chunk[3],
                            chunk[4], chunk[5], chunk[6], chunk[7],
                        ]));
                    }
                    pos += bytes;
                    u_layers.push(mapped);
                }
                upper_slot.push(upper_raw.len() as u32);
                upper_raw.push(u_layers);
            } else {
                upper_slot.push(u32::MAX);
            }

            rowids.push(rowid);
            rowid_to_idx.insert(rowid, idx);
            Ok(true)
        };

        let direct = ex.txn().visit_prefix_raw(&prefix, &upper, &mut |k, v| {
            match push_entry(k, v) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    too_large = true;
                    Ok(false)
                }
                Err(e) => {
                    decode_err = Some(e);
                    Ok(false)
                }
            }
        })?;
        if let Some(e) = decode_err {
            return Err(e);
        }
        if !direct {
            let upper_b = Bound::Excluded(upper.as_slice());
            let mut after: Option<Vec<u8>> = None;
            loop {
                let start = match &after {
                    Some(k) => Bound::Excluded(k.as_slice()),
                    None => Bound::Included(prefix.as_slice()),
                };
                let batch = kv_scan_vec(&*ex.txn(), start, upper_b, 512)?;
                if batch.is_empty() {
                    break;
                }
                for (k, v) in &batch {
                    if !push_entry(k, v)? {
                        too_large = true;
                        break;
                    }
                }
                if too_large {
                    break;
                }
                after = batch.last().map(|(k, _)| k.clone());
            }
        }
        if too_large || rowids.is_empty() {
            return Ok(None);
        }
        let Some(&entry_idx_u32) = rowid_to_idx.get(&ep_rowid) else {
            return Ok(None);
        };
        let n = rowids.len();

        // Remap raw rowid adjacency lists to dense u32 indices in CSR form.
        let mut l0_edges = Vec::with_capacity(l0_raw_edges.len());
        let mut new_offsets = Vec::with_capacity(n + 1);
        new_offsets.push(0);
        for i in 0..n {
            let s = l0_offsets[i] as usize;
            let e = l0_offsets[i + 1] as usize;
            for &nb_rowid in &l0_raw_edges[s..e] {
                if let Some(&nb_idx) = rowid_to_idx.get(&nb_rowid) {
                    l0_edges.push(nb_idx);
                }
            }
            new_offsets.push(l0_edges.len() as u32);
        }
        let mut upper_nodes = Vec::with_capacity(upper_raw.len());
        for layers in upper_raw {
            let mut u_layers = Vec::with_capacity(layers.len());
            for layer in layers {
                let mut mapped = Vec::with_capacity(layer.len());
                for nb_rowid in layer {
                    if let Some(&nb_idx) = rowid_to_idx.get(&nb_rowid) {
                        mapped.push(nb_idx);
                    }
                }
                u_layers.push(mapped);
            }
            upper_nodes.push(u_layers);
        }

        let upper_bytes: usize = upper_nodes
            .iter()
            .map(|ls| {
                std::mem::size_of::<Vec<Vec<u32>>>()
                    + ls.iter().map(|l| std::mem::size_of::<Vec<u32>>() + l.len() * 4).sum::<usize>()
            })
            .sum();
        let fallback_bytes: usize = fallback_elems
            .iter()
            .map(|e| match e {
                Elem::Dense(v) => std::mem::size_of::<Elem>() + v.len() * 4,
                Elem::Sparse(sp) => std::mem::size_of::<Elem>() + sp.indices.len() * 8,
                Elem::Bits { bytes, .. } => std::mem::size_of::<Elem>() + bytes.len(),
            })
            .sum();
        let approx_bytes = rowids.len() * 8
            + flat_f32.len() * 4
            + is_zero.len()
            + fallback_bytes
            + new_offsets.len() * 4
            + l0_edges.len() * 4
            + upper_slot.len() * 4
            + upper_bytes;

        Ok(Some(Self {
            metric,
            entry_idx: entry_idx_u32 as usize,
            max_level: meta.max_level,
            rowids,
            flat_dim: if flat_ok { flat_dim } else { 0 },
            flat_f32,
            is_zero,
            fallback_elems,
            l0_offsets: new_offsets,
            l0_edges,
            upper_slot,
            upper_nodes,
            approx_bytes,
        }))
    }
}

/// Look up or populate the snapshot-keyed HNSW graph cache iff 100% safe and invalidation-exact.
fn acquire_cached_hnsw_graph(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
) -> Result<Option<Arc<CachedHnswGraph>>> {
    let idx_prefix = index_key::index_prefix(idx_oid);
    let Some(idx_upper) = prefix_upper_bound(&idx_prefix) else {
        return Ok(None);
    };
    let (key, engine_arc, commit_seq, root) = {
        let Some(txn) = ex.txn().parallel_reader() else {
            return Ok(None);
        };
        if txn.isolation() == IsolationLevel::Serializable {
            return Ok(None);
        }
        let Some(snap) = txn.snapshot() else {
            return Ok(None);
        };
        if snap.later.is_some() {
            return Ok(None);
        }
        if txn.overlay().overlaps_range(&idx_prefix, &idx_upper) {
            return Ok(None);
        }
        let engine = Arc::clone(txn.engine());
        let key = HnswCacheKey {
            engine_addr: Arc::as_ptr(&engine) as usize,
            branch: txn.branch(),
            db_oid: txn.database(),
            idx_oid,
            metric: metric_to_u8(metric),
        };
        (key, engine, snap.commit_seq, snap.tree.root())
    };

    if let Ok(mut guard) = hnsw_cache().lock()
        && let Some(hit) = guard.get(&key, &engine_arc, commit_seq, root) {
            return Ok(Some(hit));
        }

    let Some(built) = CachedHnswGraph::build_from_txn(ex, idx_oid, metric)? else {
        return Ok(None);
    };
    let arc = Arc::new(built);
    if let Ok(mut guard) = hnsw_cache().lock() {
        guard.insert(key, &engine_arc, commit_seq, root, Arc::clone(&arc));
    }
    Ok(Some(arc))
}

fn sq8_engines() -> &'static Mutex<HashMap<usize, Weak<Engine>>> {
    static ENGINES: OnceLock<Mutex<HashMap<usize, Weak<Engine>>>> = OnceLock::new();
    ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_sq8_engine(engine_addr: usize, engine: &Arc<Engine>) {
    let mut map = sq8_engines().lock().unwrap_or_else(PoisonError::into_inner);
    let same_alive = map
        .get(&engine_addr)
        .and_then(Weak::upgrade)
        .is_some_and(|cur| Arc::ptr_eq(&cur, engine));
    if !same_alive {
        let mut dead_addrs = Vec::new();
        map.retain(|&addr, w| {
            let alive = w.strong_count() > 0;
            if !alive {
                dead_addrs.push(addr);
            }
            alive
        });
        map.insert(engine_addr, Arc::downgrade(engine));
        // Keep `sq8_engines()` held across invalidation (strict lock order:
        // `sq8_engines -> global_disk_node_cache`) to close the ABA window.
        let mut cache = crate::vector_sq8::global_disk_node_cache()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        cache.invalidate_engine(engine_addr);
        for addr in dead_addrs {
            cache.invalidate_engine(addr);
        }
    }
}

/// Return the full snapshot scope for the shared process-wide SQ8 node cache when the
/// current transaction sees an exact, uncontaminated MVCC snapshot of `idx_oid`.
fn sq8_snapshot_scope(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
) -> Option<crate::vector_sq8::DiskNodeCacheScope> {
    let idx_prefix = index_key::index_prefix(idx_oid);
    let idx_upper = prefix_upper_bound(&idx_prefix)?;
    let (engine, branch, db_oid, branch_generation, snap_seq, root) = {
        let txn = ex.txn().parallel_reader()?;
        if txn.isolation() == IsolationLevel::Serializable {
            return None;
        }
        let snap = txn.snapshot()?;
        if snap.later.is_some() {
            return None;
        }
        if txn.overlay().overlaps_range(&idx_prefix, &idx_upper) {
            return None;
        }
        (
            Arc::clone(txn.engine()),
            txn.branch(),
            txn.database(),
            txn.generation(),
            snap.commit_seq.0,
            snap.tree.root().0,
        )
    };
    let engine_addr = Arc::as_ptr(&engine) as usize;
    register_sq8_engine(engine_addr, &engine);
    Some(crate::vector_sq8::DiskNodeCacheScope {
        engine_addr,
        db_oid,
        branch,
        branch_generation,
        root,
        idx_oid,
        metric: metric_to_u8(metric),
        snap_seq,
    })
}

/// Remove all cached SQ8 node entries for `idx_oid` from the process-wide shared cache.
pub fn invalidate_node_cache(idx_oid: Oid) {
    crate::vector_sq8::invalidate_global_node_cache(idx_oid);
}

struct LoadedSq8 {
    qbytes: Vec<u8>,
    node_bytes: Option<Vec<u8>>,
}

impl HnswSearch {
    pub fn new_elem(ex: &Executor, idx_oid: Oid, info: VectorIndexInfo, query: Elem) -> Self {
        let ef = ex
            .se()
            .guc
            .get("hnsw.ef_search")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_HNSW_EF_SEARCH)
            .clamp(1, 1000);
        let mode = IterativeScan::from_guc(ex.se().guc.get("hnsw.iterative_scan").as_deref());
        let sq8_query = if info.quant.is_sq8()
            && let Elem::Dense(ref v) = query
        {
            crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
        } else {
            None
        };
        let sq8_cache = sq8_query
            .is_some()
            .then(|| crate::vector_sq8::DiskHnswNodeCache::with_mb(info.quant.node_cache_mb));
        let query = Ok(PreparedQuery::from_elem(info.metric, query));
        Self {
            idx_oid,
            metric: info.metric,
            query,
            mode,
            ef,
            quant: info.quant,
            sq8_query,
            sq8_cache,
            sq8_cache_scope: None,
            pending_reranked: BinaryHeap::new(),
            sq8_watermark: None,
            sq8_expanded: 0,
            cached_graph: None,
            cached_visited: Vec::new(),
            cached_emitted: Vec::new(),
            cached_candidates: BinaryHeap::new(),
            emitted: FastU64Set::new(),
            visited: FastU64Set::new(),
            candidates: BinaryHeap::new(),
            node_l0_cache: HashMap::new(),
            initialized: false,
            exhausted: false,
            scanned: 0,
        }
    }

    pub fn new(ex: &Executor, idx_oid: Oid, info: VectorIndexInfo, query: Vec<f32>) -> Self {
        let ef = ex
            .se()
            .guc
            .get("hnsw.ef_search")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_HNSW_EF_SEARCH)
            .clamp(1, 1000);
        let mode = IterativeScan::from_guc(ex.se().guc.get("hnsw.iterative_scan").as_deref());
        let sq8_query = if info.quant.is_sq8() {
            crate::vector_sq8::encode_sq8_if_supported(info.metric, &query)
        } else {
            None
        };
        let sq8_cache = sq8_query
            .is_some()
            .then(|| crate::vector_sq8::DiskHnswNodeCache::with_mb(info.quant.node_cache_mb));
        let query = elem_from_query_f32(info.metric, &query)
            .map(|elem| PreparedQuery::from_elem(info.metric, elem));
        Self {
            idx_oid,
            metric: info.metric,
            query,
            mode,
            ef,
            quant: info.quant,
            sq8_query,
            sq8_cache,
            sq8_cache_scope: None,
            pending_reranked: BinaryHeap::new(),
            sq8_watermark: None,
            sq8_expanded: 0,
            cached_graph: None,
            cached_visited: Vec::new(),
            cached_emitted: Vec::new(),
            cached_candidates: BinaryHeap::new(),
            emitted: FastU64Set::new(),
            visited: FastU64Set::new(),
            candidates: BinaryHeap::new(),
            node_l0_cache: HashMap::new(),
            initialized: false,
            exhausted: false,
            scanned: 0,
        }
    }

    fn init(&mut self, ex: &mut Executor) -> Result<()> {
        self.initialized = true;
        // Validate query before touching KV/cache.
        let _ = self.query.as_ref().map_err(Clone::clone)?;

        // Fast path: immutable snapshot-keyed CSR graph cache (zero KV lookups after cold build).
        // SQ8 indexes use the bounded disk-backed node cache instead of pinning full f32 graphs.
        if !self.quant.is_sq8()
            && let Some(graph) = acquire_cached_hnsw_graph(ex, self.idx_oid, self.metric)?
        {
            let query = self.query.as_ref().map_err(Clone::clone)?;
            if self.mode == IterativeScan::Off {
                // Defer full search to next_batch_cached using thread-local scratch (zero allocs).
                self.cached_graph = Some(graph);
                return Ok(());
            }
            let mut cur_idx = graph.entry_idx;
            let mut cur_dist = graph.dist(query, cur_idx);
            for lc in (1..=graph.max_level).rev() {
                let layer = lc as usize;
                while let Some(nbs) = graph.upper_neighbors(cur_idx, layer) {
                    let mut improved = false;
                    for &nb in nbs {
                        let nb_idx = nb as usize;
                        let d = graph.dist(query, nb_idx);
                        if d < cur_dist {
                            cur_dist = d;
                            cur_idx = nb_idx;
                            improved = true;
                        }
                    }
                    if !improved {
                        break;
                    }
                }
            }
            let words = graph.rowids.len().div_ceil(64);
            self.cached_visited = vec![0u64; words];
            self.cached_emitted = vec![0u64; words];
            bitset_test_and_set(&mut self.cached_visited, cur_idx);
            self.cached_candidates.push(MinDistIdx { dist: cur_dist, id: cur_idx });
            self.cached_graph = Some(graph);
            return Ok(());
        }

        // Uncached fallback path: zero-alloc raw node decode + stack keys + local L0 neighbor cache.
        let is_bit = self.metric.is_bit();
        let Some(meta_bytes) = ex.txn().get(&meta_key(self.idx_oid))? else {
            self.exhausted = true;
            return Ok(());
        };
        let meta = HnswMeta::decode(&meta_bytes)?;
        let Some(ep_id) = meta.entry_point else {
            self.exhausted = true;
            return Ok(());
        };
        let Some(ep_bytes) = ex.txn().get(&node_key_stack(self.idx_oid, ep_id))? else {
            self.exhausted = true;
            return Ok(());
        };
        // Determine whether SQ8 scoring can be used consistently from the entry point onward.
        let mut sq8_ep_q: Option<Vec<u8>> = None;
        if self.quant.is_sq8() && self.sq8_query.is_some() {
            self.sq8_cache_scope = sq8_snapshot_scope(ex, self.idx_oid, self.metric);
            if let Some(ep_q) = crate::vector_sq8::load_sq8_bytes(&*ex.txn(), self.idx_oid, ep_id)? {
                sq8_ep_q = Some(ep_q);
            } else {
                // Avoid mixing exact f32 entry distance with SQ8 neighbor distances.
                self.sq8_query = None;
            }
        }
        let (ep_payload, _) = split_hnsw_node_raw(&ep_bytes, is_bit)?;
        let mut cur_id = ep_id;
        let sq8_query = self.sq8_query.clone();
        let mut cur_dist = if let (Some(q_sq8), Some(ep_q)) = (sq8_query.as_ref(), sq8_ep_q.as_ref()) {
            use crate::vector_sq8::Quantizer as _;
            crate::vector_sq8::Sq8Quantizer.distance(self.metric, q_sq8, ep_q)?
        } else {
            self.query.as_ref().map_err(Clone::clone)?.dist_to_raw(self.metric, ep_payload)
        };
        let mut cur_bytes = ep_bytes;

        let mut nb_buf: Vec<u64> = Vec::with_capacity(64);
        for lc in (1..=meta.max_level).rev() {
            let layer = lc as usize;
            loop {
                let (_, layers_buf) = split_hnsw_node_raw(&cur_bytes, is_bit)?;
                let Some(raw_nbs) = raw_layer_neighbors(layers_buf, layer)? else {
                    break;
                };
                decode_neighbor_ids(raw_nbs, &mut nb_buf);
                let mut improved = false;
                for &nb_id in &nb_buf {
                    if let Some(q_sq8) = sq8_query.as_deref() {
                        use crate::vector_sq8::Quantizer as _;
                        let Some(loaded) = self.load_or_encode_sq8_bytes(ex, nb_id)? else {
                            continue;
                        };
                        let d = crate::vector_sq8::Sq8Quantizer.distance(self.metric, q_sq8, &loaded.qbytes)?;
                        if d < cur_dist {
                            let nb_bytes = match loaded.node_bytes {
                                Some(bytes) => bytes,
                                None => {
                                    let Some(bytes) = ex.txn().get(&node_key_stack(self.idx_oid, nb_id))? else {
                                        continue;
                                    };
                                    bytes
                                }
                            };
                            cur_dist = d;
                            cur_id = nb_id;
                            cur_bytes = nb_bytes;
                            improved = true;
                        }
                    } else {
                        let Some(nb_bytes) = ex.txn().get(&node_key_stack(self.idx_oid, nb_id))? else {
                            continue;
                        };
                        let (nb_payload, _) = split_hnsw_node_raw(&nb_bytes, is_bit)?;
                        let d = self.query.as_ref().map_err(Clone::clone)?.dist_to_raw(self.metric, nb_payload);
                        if d < cur_dist {
                            cur_dist = d;
                            cur_id = nb_id;
                            cur_bytes = nb_bytes;
                            improved = true;
                        }
                    }
                }
                if !improved {
                    break;
                }
            }
        }
        // Seed layer-0 neighbor cache for the entry node so first pop avoids a re-read.
        let (_, entry_layers) = split_hnsw_node_raw(&cur_bytes, is_bit)?;
        if let Some(raw_l0) = raw_layer_neighbors(entry_layers, 0)? {
            let mut l0 = Vec::with_capacity(raw_l0.len() / 8);
            decode_neighbor_ids(raw_l0, &mut l0);
            if self.sq8_query.is_some() {
                self.sq8_cache_put_l0(cur_id, l0);
            } else {
                self.node_l0_cache.insert(cur_id, l0);
            }
        }
        self.visited.insert(cur_id);
        self.candidates.push(MinDist { dist: cur_dist, id: cur_id });
        Ok(())
    }

    #[inline]
    fn sq8_cache_key(&self, rowid: u64) -> Option<crate::vector_sq8::DiskNodeCacheKey> {
        self.sq8_cache_scope
            .map(|scope| crate::vector_sq8::DiskNodeCacheKey::from_scope(scope, rowid))
    }

    #[inline]
    fn sq8_local_key(&self, rowid: u64) -> crate::vector_sq8::DiskNodeCacheKey {
        crate::vector_sq8::DiskNodeCacheKey::local(self.idx_oid, metric_to_u8(self.metric), rowid)
    }

    fn sq8_cache_get_qbytes(&mut self, rowid: u64) -> Option<Vec<u8>> {
        if let Some(key) = self.sq8_cache_key(rowid) {
            return crate::vector_sq8::global_disk_node_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_qbytes(key);
        }
        let key = self.sq8_local_key(rowid);
        self.sq8_cache.as_mut()?.get_qbytes(key)
    }

    fn sq8_cache_put_qbytes(&mut self, rowid: u64, qbytes: Vec<u8>) {
        if let Some(key) = self.sq8_cache_key(rowid) {
            let mut guard = crate::vector_sq8::global_disk_node_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.upsert_qbytes(key, qbytes);
            return;
        }
        let key = self.sq8_local_key(rowid);
        if let Some(cache) = self.sq8_cache.as_mut() {
            cache.upsert_qbytes(key, qbytes);
        }
    }

    fn sq8_cache_get_l0(&mut self, rowid: u64) -> Option<Vec<u64>> {
        if let Some(key) = self.sq8_cache_key(rowid) {
            return crate::vector_sq8::global_disk_node_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_l0(key);
        }
        let key = self.sq8_local_key(rowid);
        self.sq8_cache.as_mut()?.get_l0(key)
    }

    fn sq8_cache_put_l0(&mut self, rowid: u64, l0: Vec<u64>) {
        if let Some(key) = self.sq8_cache_key(rowid) {
            let mut guard = crate::vector_sq8::global_disk_node_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            guard.upsert_l0(key, l0);
            return;
        }
        let key = self.sq8_local_key(rowid);
        if let Some(cache) = self.sq8_cache.as_mut() {
            cache.upsert_l0(key, l0);
        }
    }

    /// Encode a raw dense HNSW node payload to SQ8 bytes on the fly when `TAG_SQ8` is missing.
    fn encode_raw_payload_sq8(&self, payload: &[u8]) -> Result<Option<Vec<u8>>> {
        if self.metric.is_bit()
            || (payload.len() >= 4
                && u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]])
                    == SPARSE_ELEM_TAG)
        {
            return Ok(None);
        }
        let nb_vec = decode_f32_bytes(payload)?;
        Ok(crate::vector_sq8::encode_sq8_if_supported(self.metric, &nb_vec))
    }

    /// Load SQ8 bytes for `rowid` from cache, `TAG_SQ8`, or on-the-fly encoding of `TAG_NODE`,
    /// caching the result via `sq8_cache_put_qbytes`.
    fn load_or_encode_sq8_bytes(
        &mut self,
        ex: &mut Executor,
        rowid: u64,
    ) -> Result<Option<LoadedSq8>> {
        if let Some(qbytes) = self.sq8_cache_get_qbytes(rowid) {
            return Ok(Some(LoadedSq8 { qbytes, node_bytes: None }));
        }
        if let Some(qbytes) = crate::vector_sq8::load_sq8_bytes(&*ex.txn(), self.idx_oid, rowid)? {
            self.sq8_cache_put_qbytes(rowid, qbytes.clone());
            return Ok(Some(LoadedSq8 { qbytes, node_bytes: None }));
        }
        let Some(nb_bytes) = ex.txn().get(&node_key_stack(self.idx_oid, rowid))? else {
            return Ok(None);
        };
        let (nb_payload, _) = split_hnsw_node_raw(&nb_bytes, self.metric.is_bit())?;
        let Some(qbytes) = self.encode_raw_payload_sq8(nb_payload)? else {
            return Ok(None);
        };
        self.sq8_cache_put_qbytes(rowid, qbytes.clone());
        Ok(Some(LoadedSq8 { qbytes, node_bytes: Some(nb_bytes) }))
    }

    /// Expand up to `beam_ef` un-emitted live nodes from the SQ8 beam frontier.
    ///
    /// `expand_budget` bounds total candidate pops (newly queued live, vanished, and already-emitted
    /// live nodes) so global SQ8 expansion stays capped at `MAX_SCAN_TUPLES`.
    fn expand_sq8_beam(
        &mut self,
        ex: &mut Executor,
        q_sq8: &[u8],
        beam_ef: usize,
        expand_budget: usize,
    ) -> Result<(Vec<(f64, u64)>, usize)> {
        use crate::vector_sq8::Quantizer as _;
        let is_bit = self.metric.is_bit();
        let quantizer = crate::vector_sq8::Sq8Quantizer;
        let mut raw_batch: Vec<(f64, u64)> = Vec::with_capacity(beam_ef);
        let mut l0_scratch: Vec<u64> = Vec::with_capacity(64);
        let mut skipped_pops: usize = 0;
        while raw_batch.len() < beam_ef
            && raw_batch.len().saturating_add(skipped_pops) < expand_budget
        {
            let Some(cur) = self.candidates.pop() else {
                break;
            };
            // Lazily load TAG_NODE neighbor list only when cur.id is popped for expansion.
            // Skip vanished nodes before adding to raw_batch so rerank=false never emits ghosts
            // and vanished nodes do not consume beam_ef budget.
            let neighbors = if let Some(cached_l0) = self.sq8_cache_get_l0(cur.id) {
                l0_scratch = cached_l0;
                l0_scratch.as_slice()
            } else {
                let Some(bytes) = ex.txn().get(&node_key_stack(self.idx_oid, cur.id))? else {
                    skipped_pops += 1;
                    continue;
                };
                let (_, layers_buf) = split_hnsw_node_raw(&bytes, is_bit)?;
                let Some(raw_l0) = raw_layer_neighbors(layers_buf, 0)? else {
                    self.sq8_cache_put_l0(cur.id, Vec::new());
                    if !self.emitted.contains(cur.id) {
                        raw_batch.push((cur.dist, cur.id));
                    } else {
                        skipped_pops += 1;
                    }
                    continue;
                };
                decode_neighbor_ids(raw_l0, &mut l0_scratch);
                self.sq8_cache_put_l0(cur.id, l0_scratch.clone());
                l0_scratch.as_slice()
            };
            if !self.emitted.contains(cur.id) {
                raw_batch.push((cur.dist, cur.id));
            } else {
                skipped_pops += 1;
            }
            for &nb_id in neighbors {
                if !self.visited.insert(nb_id) {
                    continue;
                }
                let Some(loaded) = self.load_or_encode_sq8_bytes(ex, nb_id)? else {
                    continue;
                };
                let d = quantizer.distance(self.metric, q_sq8, &loaded.qbytes)?;
                self.candidates.push(MinDist { dist: d, id: nb_id });
            }
        }
        Ok((raw_batch, skipped_pops))
    }

    fn drain_pending_sq8(&mut self, emitted_batch: &mut Vec<u64>, target: usize) {
        while emitted_batch.len() < target && self.scanned < MAX_SCAN_TUPLES {
            let Some(cand) = self.pending_reranked.pop() else {
                break;
            };
            if self.mode == IterativeScan::StrictOrder
                && self.sq8_watermark.is_some_and(|wm| cand.dist < wm)
            {
                self.emitted.insert(cand.id);
                continue;
            }
            if self.emitted.insert(cand.id) {
                if self.mode == IterativeScan::StrictOrder {
                    self.sq8_watermark =
                        Some(self.sq8_watermark.map_or(cand.dist, |wm| wm.max(cand.dist)));
                }
                emitted_batch.push(cand.id);
                self.scanned += 1;
            }
        }
    }

    fn next_batch_sq8(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        let target = if self.mode == IterativeScan::Off {
            self.ef
        } else {
            self.ef.min(MAX_SCAN_TUPLES.saturating_sub(self.scanned))
        };
        if target == 0 {
            self.exhausted = true;
            return Ok(Vec::new());
        }
        let mut emitted_batch: Vec<u64> = Vec::with_capacity(target);
        let Some(q_sq8) = self.sq8_query.clone() else {
            self.drain_pending_sq8(&mut emitted_batch, target);
            if self.mode == IterativeScan::Off
                || self.scanned >= MAX_SCAN_TUPLES
                || (self.candidates.is_empty() && self.pending_reranked.is_empty())
            {
                self.exhausted = true;
            }
            return Ok(emitted_batch);
        };
        let is_bit = self.metric.is_bit();
        while emitted_batch.len() < target && self.scanned < MAX_SCAN_TUPLES {
            let remaining_target = target.saturating_sub(emitted_batch.len());
            let scan_budget = MAX_SCAN_TUPLES.saturating_sub(self.scanned);
            let expand_budget = MAX_SCAN_TUPLES.saturating_sub(self.sq8_expanded);
            let step_budget = scan_budget.min(expand_budget);
            let need_more = self.pending_reranked.len() < remaining_target;
            let need_order_refresh = self.mode == IterativeScan::StrictOrder
                && !self.candidates.is_empty()
                && if self.quant.rerank {
                    // `candidates` holds SQ8 distances while `pending_reranked` holds exact f32
                    // distances; never compare them directly or advance `sq8_watermark` past an
                    // un-expanded candidate whose exact distance could be smaller.
                    step_budget > 0
                } else {
                    self.candidates.peek().is_some_and(|c| {
                        self.pending_reranked.peek().is_none_or(|p| c.dist < p.dist)
                    })
                };
            if (need_more || need_order_refresh) && !self.candidates.is_empty() && step_budget > 0 {
                let base_need = if need_more {
                    remaining_target.saturating_sub(self.pending_reranked.len())
                } else {
                    remaining_target
                };
                let beam_ef = if self.quant.rerank {
                    base_need
                        .saturating_mul(self.quant.rerank_k_mult)
                        .max(base_need)
                        .min(step_budget)
                } else {
                    base_need.min(step_budget)
                };
                let (raw_batch, skipped_pops) =
                    self.expand_sq8_beam(ex, &q_sq8, beam_ef, expand_budget)?;
                // Account for vanished and already-emitted pops as well as expanded nodes so
                // pathological runs consume the `sq8_expanded` budget and terminate within
                // MAX_SCAN_TUPLES.
                let consumed = raw_batch.len().saturating_add(skipped_pops).max(1);
                self.sq8_expanded =
                    self.sq8_expanded.saturating_add(consumed).min(MAX_SCAN_TUPLES);
                if self.quant.rerank {
                    let query = self.query.as_ref().map_err(Clone::clone)?;
                    for (_, rowid) in raw_batch {
                        // Drop entries whose exact TAG_NODE vanished instead of keeping approximate SQ8 distance.
                        if let Some(nb_bytes) = ex.txn().get(&node_key_stack(self.idx_oid, rowid))? {
                            let (nb_payload, _) = split_hnsw_node_raw(&nb_bytes, is_bit)?;
                            let dist = query.dist_to_raw(self.metric, nb_payload);
                            self.pending_reranked.push(MinDist { dist, id: rowid });
                        }
                    }
                } else {
                    for (dist, rowid) in raw_batch {
                        self.pending_reranked.push(MinDist { dist, id: rowid });
                    }
                }
                if need_order_refresh {
                    continue;
                }
            }
            self.drain_pending_sq8(&mut emitted_batch, target);
            if self.mode == IterativeScan::Off
                || self.candidates.is_empty()
                || self.sq8_expanded >= MAX_SCAN_TUPLES
                || (self.pending_reranked.is_empty() && emitted_batch.len() >= target)
            {
                break;
            }
        }
        if self.mode == IterativeScan::Off
            || self.scanned >= MAX_SCAN_TUPLES
            || (self.pending_reranked.is_empty()
                && (self.candidates.is_empty() || self.sq8_expanded >= MAX_SCAN_TUPLES))
        {
            self.exhausted = true;
        }
        Ok(emitted_batch)
    }

    fn next_batch_cached(&mut self) -> Result<Vec<u64>> {
        let Some(graph) = self.cached_graph.as_ref() else {
            return Ok(Vec::new());
        };
        let query = self.query.as_ref().map_err(Clone::clone)?;

        if self.mode == IterativeScan::Off {
            let ef = self.ef;
            let words = graph.rowids.len().div_ceil(64);
            let out = HNSW_SCRATCH.with(|cell| {
                let mut sc = cell.borrow_mut();
                if sc.visited.len() < words {
                    sc.visited.resize(words, 0);
                }
                sc.visited[..words].fill(0);
                let HnswSearchScratch {
                    visited,
                    cands_f32,
                    results_f32,
                    cands_f64,
                    results_f64,
                    out_keys_f32,
                } = &mut *sc;
                let vis = &mut visited[..words];

                if graph.flat_dim > 0 {
                    match (graph.metric, query) {
                        (VectorMetric::Cosine, PreparedQuery::CosineUnit { unit, is_zero, .. }) => {
                            search_cached_flat_f32::<METRIC_COSINE>(
                                graph, unit, *is_zero, ef, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        (VectorMetric::L2, PreparedQuery::Dense(q)) => {
                            search_cached_flat_f32::<METRIC_L2>(
                                graph, q, false, ef, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        (VectorMetric::InnerProduct, PreparedQuery::Dense(q)) => {
                            search_cached_flat_f32::<METRIC_IP>(
                                graph, q, false, ef, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        (VectorMetric::L1, PreparedQuery::Dense(q)) => {
                            search_cached_flat_f32::<METRIC_L1>(
                                graph, q, false, ef, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        _ => {
                            search_cached_flat_f32::<METRIC_L2>(
                                graph, &[], true, ef, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                    }
                } else {
                    let mut cur_idx = graph.entry_idx;
                    let mut cur_dist = graph.dist(query, cur_idx);
                    for lc in (1..=graph.max_level).rev() {
                        let layer = lc as usize;
                        while let Some(nbs) = graph.upper_neighbors(cur_idx, layer) {
                            let mut improved = false;
                            for &nb in nbs {
                                let nb_idx = nb as usize;
                                let d = graph.dist(query, nb_idx);
                                if d < cur_dist {
                                    cur_dist = d;
                                    cur_idx = nb_idx;
                                    improved = true;
                                }
                            }
                            if !improved {
                                break;
                            }
                        }
                    }
                    cands_f64.clear();
                    results_f64.clear();
                    bitset_test_and_set(vis, cur_idx);
                    cands_f64.push(MinDistIdx { dist: cur_dist, id: cur_idx });
                    results_f64.push(MaxDistIdx { dist: cur_dist, id: cur_idx });
                    while let Some(cur) = cands_f64.pop() {
                        let worst = results_f64.peek().map_or(f64::INFINITY, |w| w.dist);
                        if cur.dist > worst && results_f64.len() >= ef {
                            break;
                        }
                        for &nb in graph.l0_neighbors(cur.id) {
                            let nb_idx = nb as usize;
                            if !bitset_test_and_set(vis, nb_idx) {
                                continue;
                            }
                            let d = graph.dist(query, nb_idx);
                            let worst = results_f64.peek().map_or(f64::INFINITY, |w| w.dist);
                            if results_f64.len() < ef || d < worst {
                                cands_f64.push(MinDistIdx { dist: d, id: nb_idx });
                                results_f64.push(MaxDistIdx { dist: d, id: nb_idx });
                                if results_f64.len() > ef {
                                    results_f64.pop();
                                }
                            }
                        }
                    }
                    let mut out: Vec<(f64, u64)> = results_f64
                        .drain()
                        .map(|r| (r.dist, graph.rowids[r.id]))
                        .collect();
                    out.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                    out.into_iter().map(|(_, id)| id).collect::<Vec<u64>>()
                }
            });
            self.exhausted = true;
            return Ok(out);
        }

        // Iterative scan (`relaxed_order` / `strict_order`): seamless best-first resumption.
        let target = self.ef.min(MAX_SCAN_TUPLES.saturating_sub(self.scanned));
        if target == 0 {
            self.exhausted = true;
            return Ok(Vec::new());
        }
        let mut batch: Vec<(f64, u64)> = Vec::with_capacity(target);
        while batch.len() < target {
            let Some(cur) = self.cached_candidates.pop() else {
                self.exhausted = true;
                break;
            };
            if bitset_test_and_set(&mut self.cached_emitted, cur.id) {
                batch.push((cur.dist, graph.rowids[cur.id]));
                self.scanned += 1;
            }
            for &nb in graph.l0_neighbors(cur.id) {
                let nb_idx = nb as usize;
                if !bitset_test_and_set(&mut self.cached_visited, nb_idx) {
                    continue;
                }
                let d = graph.dist(query, nb_idx);
                self.cached_candidates.push(MinDistIdx { dist: d, id: nb_idx });
            }
            if self.scanned >= MAX_SCAN_TUPLES {
                self.exhausted = true;
                break;
            }
        }
        if self.cached_candidates.is_empty() {
            self.exhausted = true;
        }
        batch.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(batch.into_iter().map(|(_, id)| id).collect())
    }

    /// Return the next batch of candidate rowids sorted by distance.
    /// Returns an empty `Vec` when no more candidates are available (or when `iterative_scan = off`
    /// after the first batch).
    pub fn next_batch(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        if self.exhausted {
            return Ok(Vec::new());
        }
        if !self.initialized {
            self.init(ex)?;
            if self.exhausted {
                return Ok(Vec::new());
            }
        }
        if self.cached_graph.is_some() {
            return self.next_batch_cached();
        }
        if self.quant.is_sq8() && self.sq8_query.is_some() {
            return self.next_batch_sq8(ex);
        }
        let query = self.query.as_ref().map_err(Clone::clone)?;
        let is_bit = self.metric.is_bit();
        let target = if self.mode == IterativeScan::Off {
            self.ef
        } else {
            self.ef.min(MAX_SCAN_TUPLES.saturating_sub(self.scanned))
        };
        if target == 0 {
            self.exhausted = true;
            return Ok(Vec::new());
        }

        // Uncached best-first expansion over layer-0 graph (with local L0 cache to avoid re-reads).
        let mut batch: Vec<(f64, u64)> = Vec::with_capacity(target);
        let mut l0_scratch: Vec<u64> = Vec::with_capacity(64);
        while batch.len() < target {
            let Some(cur) = self.candidates.pop() else {
                self.exhausted = true;
                break;
            };
            if self.emitted.insert(cur.id) {
                batch.push((cur.dist, cur.id));
                self.scanned += 1;
            }
            let neighbors = if let Some(cached) = self.node_l0_cache.remove(&cur.id) {
                l0_scratch = cached;
                l0_scratch.as_slice()
            } else {
                let Some(bytes) = ex.txn().get(&node_key_stack(self.idx_oid, cur.id))? else {
                    continue;
                };
                let (_, layers_buf) = split_hnsw_node_raw(&bytes, is_bit)?;
                let Some(raw_l0) = raw_layer_neighbors(layers_buf, 0)? else {
                    continue;
                };
                decode_neighbor_ids(raw_l0, &mut l0_scratch);
                l0_scratch.as_slice()
            };
            for &nb_id in neighbors {
                if !self.visited.insert(nb_id) {
                    continue;
                }
                let Some(nb_bytes) = ex.txn().get(&node_key_stack(self.idx_oid, nb_id))? else {
                    continue;
                };
                let (nb_payload, nb_layers) = split_hnsw_node_raw(&nb_bytes, is_bit)?;
                let d = query.dist_to_raw(self.metric, nb_payload);
                if let Some(raw_l0) = raw_layer_neighbors(nb_layers, 0)? {
                    let mut l0 = Vec::with_capacity(raw_l0.len() / 8);
                    decode_neighbor_ids(raw_l0, &mut l0);
                    self.node_l0_cache.insert(nb_id, l0);
                }
                self.candidates.push(MinDist { dist: d, id: nb_id });
            }
            if self.scanned >= MAX_SCAN_TUPLES {
                self.exhausted = true;
                break;
            }
        }
        if self.mode == IterativeScan::Off || self.candidates.is_empty() {
            self.exhausted = true;
        }
        batch.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        Ok(batch.into_iter().map(|(_, id)| id).collect())
    }
}

// ---------------------------------------------------------------------------------------------
// IVFFlat algorithm
// ---------------------------------------------------------------------------------------------

fn load_ivfflat_meta(ex: &mut Executor, idx_oid: Oid) -> Result<Option<IvfflatMeta>> {
    match ex.txn().get(&meta_key(idx_oid))? {
        Some(bytes) => Ok(Some(IvfflatMeta::decode(&bytes)?)),
        None => Ok(None),
    }
}

fn nearest_centroid(metric: VectorMetric, centroids: &[Elem], elem: &Elem) -> u32 {
    let mut best_id = 0u32;
    let mut best_dist = f64::INFINITY;
    for (i, c) in centroids.iter().enumerate() {
        let d = elem_distance(metric, elem, c);
        if d < best_dist {
            best_dist = d;
            best_id = i as u32;
        }
    }
    best_id
}

fn load_centroids(ex: &mut Executor, idx_oid: Oid, n_lists: u32, is_bit: bool) -> Result<Vec<Elem>> {
    let mut centroids = Vec::with_capacity(n_lists as usize);
    for i in 0..n_lists {
        if let Some(bytes) = ex.txn().get(&centroid_key(idx_oid, i))? {
            centroids.push(Elem::decode_bytes(&bytes, is_bit)?);
        }
    }
    Ok(centroids)
}

fn ivfflat_insert_elem(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rowid: u64,
    elem: Elem,
) -> Result<()> {
    let is_bit = info.metric.is_bit();
    // Idempotent replace if already indexed.
    ivfflat_delete_id(ex, idx_oid, rowid)?;
    let encoded = elem.encode_bytes();
    let Some(mut meta) = load_ivfflat_meta(ex, idx_oid)? else {
        let meta = IvfflatMeta {
            lists: info.lists as u32,
            metric: metric_to_u8(info.metric),
            n_lists: 1,
            count: 1,
        };
        ex.txn().put(&centroid_key(idx_oid, 0), &encoded)?;
        ex.txn().put(&list_entry_key(idx_oid, 0, rowid), &encoded)?;
        ex.txn().put(&rev_key(idx_oid, rowid), &0u32.to_be_bytes())?;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        return Ok(());
    };
    let centroids = load_centroids(ex, idx_oid, meta.n_lists, is_bit)?;
    let list_id = if centroids.is_empty() {
        ex.txn().put(&centroid_key(idx_oid, 0), &encoded)?;
        meta.n_lists = 1;
        0
    } else {
        nearest_centroid(info.metric, &centroids, &elem)
    };
    ex.txn().put(&list_entry_key(idx_oid, list_id, rowid), &encoded)?;
    ex.txn().put(&rev_key(idx_oid, rowid), &list_id.to_be_bytes())?;
    meta.count = meta.count.saturating_add(1);
    ex.txn().put(&meta_key(idx_oid), &meta.encode())
}

fn ivfflat_delete_id(ex: &mut Executor, idx_oid: Oid, rowid: u64) -> Result<()> {
    let rk = rev_key(idx_oid, rowid);
    let Some(list_bytes) = ex.txn().get(&rk)? else {
        return Ok(());
    };
    if list_bytes.len() == 4 {
        let list_id = u32::from_be_bytes([list_bytes[0], list_bytes[1], list_bytes[2], list_bytes[3]]);
        ex.txn().delete(&list_entry_key(idx_oid, list_id, rowid))?;
    }
    ex.txn().delete(&rk)?;
    if let Some(mut meta) = load_ivfflat_meta(ex, idx_oid)? {
        meta.count = meta.count.saturating_sub(1);
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
    }
    Ok(())
}

fn ivfflat_build_from_rows(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rows: &[(u64, Elem)],
) -> Result<u64> {
    if rows.is_empty() {
        let meta = IvfflatMeta {
            lists: info.lists as u32,
            metric: metric_to_u8(info.metric),
            n_lists: 0,
            count: 0,
        };
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        return Ok(0);
    }
    let k = info.lists.min(rows.len()).max(1);
    let mut rng = 0xD1B5_4A32_D192_ED03u64;

    // Deterministic k-means++ centroid seeding.
    let mut centroids: Vec<Elem> = Vec::with_capacity(k);
    let first = (next_rand_u64(&mut rng) as usize) % rows.len();
    centroids.push(rows[first].1.clone());
    while centroids.len() < k {
        let mut dists = Vec::with_capacity(rows.len());
        let mut total = 0.0f64;
        for (_, v) in rows {
            let mut min_d = f64::INFINITY;
            for c in &centroids {
                let d = elem_distance(info.metric, v, c);
                if d < min_d {
                    min_d = d;
                }
            }
            let w = if min_d.is_finite() && min_d > 0.0 { min_d } else { 0.0 };
            dists.push(w);
            total += w;
        }
        let chosen = if total == 0.0 {
            (next_rand_u64(&mut rng) as usize) % rows.len()
        } else {
            let mut target = rand_unit_f64(&mut rng) * total;
            let mut idx = rows.len() - 1;
            for (i, &w) in dists.iter().enumerate() {
                target -= w;
                if target <= 0.0 {
                    idx = i;
                    break;
                }
            }
            idx
        };
        centroids.push(rows[chosen].1.clone());
    }

    // Lloyd iterations (mean for dense vectors, majority-vote bit centroid for binary vectors).
    let mut assign = vec![0u32; rows.len()];
    match &rows[0].1 {
        Elem::Dense(first_v) => {
            let dim = first_v.len();
            for _ in 0..MAX_LLOYD_ITERS {
                let mut changed = false;
                let mut sums = vec![vec![0.0f64; dim]; k];
                let mut counts = vec![0usize; k];
                for (i, (_, el)) in rows.iter().enumerate() {
                    let Elem::Dense(v) = el else { continue };
                    if v.len() != dim {
                        continue;
                    }
                    let cid = nearest_centroid(info.metric, &centroids, el);
                    if assign[i] != cid {
                        assign[i] = cid;
                        changed = true;
                    }
                    counts[cid as usize] += 1;
                    for (s, &x) in sums[cid as usize].iter_mut().zip(v.iter()) {
                        *s += f64::from(x);
                    }
                }
                for c in 0..k {
                    if counts[c] > 0 {
                        let inv = 1.0 / (counts[c] as f64);
                        if let Elem::Dense(dst_v) = &mut centroids[c] {
                            for (dst, &s) in dst_v.iter_mut().zip(sums[c].iter()) {
                                *dst = (s * inv) as f32;
                            }
                        }
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        Elem::Sparse(first_sp) => {
            let dim = first_sp.dim;
            for _ in 0..MAX_LLOYD_ITERS {
                let mut changed = false;
                let mut sums: Vec<BTreeMap<i32, f64>> = vec![BTreeMap::new(); k];
                let mut counts = vec![0usize; k];
                for (i, (_, el)) in rows.iter().enumerate() {
                    let Elem::Sparse(sp) = el else { continue };
                    if sp.dim != dim {
                        continue;
                    }
                    let cid = nearest_centroid(info.metric, &centroids, el);
                    if assign[i] != cid {
                        assign[i] = cid;
                        changed = true;
                    }
                    counts[cid as usize] += 1;
                    let map = &mut sums[cid as usize];
                    for (&idx, &val) in sp.indices.iter().zip(sp.values.iter()) {
                        *map.entry(idx).or_insert(0.0) += f64::from(val);
                    }
                }
                for c in 0..k {
                    if counts[c] > 0 {
                        let inv = 1.0 / (counts[c] as f64);
                        let mut indices = Vec::with_capacity(sums[c].len());
                        let mut values = Vec::with_capacity(sums[c].len());
                        for (&idx, &s) in &sums[c] {
                            let v = (s * inv) as f32;
                            if v != 0.0 && v.is_finite() {
                                indices.push(idx);
                                values.push(v);
                            }
                        }
                        centroids[c] = Elem::Sparse(Sparsevec { dim, indices, values });
                    }
                }
                if !changed {
                    break;
                }
            }
        }
        Elem::Bits { bit_len, .. } => {
            let blen = *bit_len;
            let nbytes = (blen as usize).div_ceil(8);
            for _ in 0..MAX_LLOYD_ITERS {
                let mut changed = false;
                let mut bit_counts = vec![vec![0usize; blen as usize]; k];
                let mut counts = vec![0usize; k];
                for (i, (_, el)) in rows.iter().enumerate() {
                    let Elem::Bits { bit_len: rl, bytes } = el else { continue };
                    if *rl != blen || bytes.len() < nbytes {
                        continue;
                    }
                    let cid = nearest_centroid(info.metric, &centroids, el);
                    if assign[i] != cid {
                        assign[i] = cid;
                        changed = true;
                    }
                    counts[cid as usize] += 1;
                    let cc = &mut bit_counts[cid as usize];
                    for b in 0..blen as usize {
                        if bytes[b / 8] & (0x80 >> (b % 8)) != 0 {
                            cc[b] += 1;
                        }
                    }
                }
                for c in 0..k {
                    if counts[c] > 0 {
                        let mut next_bytes = vec![0u8; nbytes];
                        let total = counts[c];
                        for b in 0..blen as usize {
                            if bit_counts[c][b] * 2 > total {
                                next_bytes[b / 8] |= 0x80 >> (b % 8);
                            }
                        }
                        mask_trailing_bits(blen, &mut next_bytes);
                        centroids[c] = Elem::Bits { bit_len: blen, bytes: next_bytes };
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    }

    for (i, c) in centroids.iter().enumerate() {
        ex.txn().put(&centroid_key(idx_oid, i as u32), &c.encode_bytes())?;
    }
    for (i, &(rowid, ref v)) in rows.iter().enumerate() {
        let list_id = assign[i];
        ex.txn().put(&list_entry_key(idx_oid, list_id, rowid), &v.encode_bytes())?;
        ex.txn().put(&rev_key(idx_oid, rowid), &list_id.to_be_bytes())?;
    }
    let meta = IvfflatMeta {
        lists: info.lists as u32,
        metric: metric_to_u8(info.metric),
        n_lists: k as u32,
        count: rows.len() as u64,
    };
    ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
    Ok(rows.len() as u64)
}

/// Stateful IVFFlat search supporting `ivfflat.probes`, `ivfflat.max_probes`, and
/// `ivfflat.iterative_scan` (`off` / `relaxed_order` / `strict_order`).
pub struct IvfflatSearch {
    idx_oid: Oid,
    metric: VectorMetric,
    q_elem: Elem,
    mode: IterativeScan,
    probes: usize,
    max_probes_guc: Option<usize>,
    ranked_lists: Vec<u32>,
    next_rank: usize,
    max_probes: usize,
    batch_lists: usize,
    last_batch_dists: HashMap<u64, f64>,
    emitted_watermark: Option<f64>,
    initialized: bool,
    exhausted: bool,
    scanned: usize,
}

impl IvfflatSearch {
    pub fn new_elem(ex: &Executor, idx_oid: Oid, info: VectorIndexInfo, q_elem: Elem) -> Self {
        let probes = ex
            .se()
            .guc
            .get("ivfflat.probes")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_IVFFLAT_PROBES)
            .max(1);
        let max_probes_guc = ex
            .se()
            .guc
            .get("ivfflat.max_probes")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .map(|v| v.max(1));
        let mode = IterativeScan::from_guc(ex.se().guc.get("ivfflat.iterative_scan").as_deref());
        Self {
            idx_oid,
            metric: info.metric,
            q_elem,
            mode,
            probes,
            max_probes_guc,
            ranked_lists: Vec::new(),
            next_rank: 0,
            max_probes: 0,
            batch_lists: probes,
            last_batch_dists: HashMap::new(),
            emitted_watermark: None,
            initialized: false,
            exhausted: false,
            scanned: 0,
        }
    }

    /// Record that `rowid` passed downstream filters so `strict_order` enforces monotonic
    /// non-decreasing distances across expanded centroid batches without letting filtered-out rows
    /// raise the watermark.
    pub fn note_emitted(&mut self, rowid: u64) {
        if self.mode == IterativeScan::StrictOrder
            && let Some(&d) = self.last_batch_dists.get(&rowid) {
                self.emitted_watermark = Some(self.emitted_watermark.map_or(d, |w| w.max(d)));
            }
    }

    fn init(&mut self, ex: &mut Executor) -> Result<()> {
        self.initialized = true;
        let is_bit = self.metric.is_bit();
        let Some(meta) = load_ivfflat_meta(ex, self.idx_oid)? else {
            self.exhausted = true;
            return Ok(());
        };
        if meta.n_lists == 0 {
            self.exhausted = true;
            return Ok(());
        }
        let n_lists = meta.n_lists as usize;
        let probes = self.probes.clamp(1, n_lists);
        self.probes = probes;
        self.batch_lists = probes;
        self.max_probes = if self.mode == IterativeScan::Off {
            probes
        } else {
            self.max_probes_guc.unwrap_or(n_lists).clamp(probes, n_lists)
        };

        let centroids = load_centroids(ex, self.idx_oid, meta.n_lists, is_bit)?;
        let mut ranked: Vec<(f64, u32)> = centroids
            .iter()
            .enumerate()
            .map(|(i, c)| (elem_distance(self.metric, &self.q_elem, c), i as u32))
            .collect();
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        self.ranked_lists = ranked.into_iter().map(|(_, id)| id).collect();
        if self.ranked_lists.is_empty() {
            self.exhausted = true;
        }
        Ok(())
    }

    /// Return the next batch of candidate rowids sorted ascending by `(distance, rowid)`.
    /// Returns an empty `Vec` once `ivfflat.probes` (when `iterative_scan = off`),
    /// `ivfflat.max_probes`, or `MAX_SCAN_TUPLES` is reached.
    pub fn next_batch(&mut self, ex: &mut Executor) -> Result<Vec<u64>> {
        if self.exhausted {
            return Ok(Vec::new());
        }
        if !self.initialized {
            self.init(ex)?;
            if self.exhausted {
                return Ok(Vec::new());
            }
        }
        let limit_lists = self.max_probes.min(self.ranked_lists.len());
        if self.next_rank >= limit_lists || self.scanned >= MAX_SCAN_TUPLES {
            self.exhausted = true;
            return Ok(Vec::new());
        }
        let is_bit = self.metric.is_bit();
        let start_rank = self.next_rank;
        let end_rank = start_rank.saturating_add(self.batch_lists).min(limit_lists);
        self.next_rank = end_rank;
        // Double step size on subsequent expansions to avoid many tiny scans under selective WHERE/RLS.
        if self.mode != IterativeScan::Off {
            self.batch_lists = self.batch_lists.saturating_mul(2).max(1);
        }

        let mut found: Vec<(f64, u64)> = Vec::new();
        for &list_id in &self.ranked_lists[start_rank..end_rank] {
            let lp = list_prefix(self.idx_oid, list_id);
            let upper = prefix_upper_bound(&lp);
            let upper_b = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
            let mut after: Option<Vec<u8>> = None;
            loop {
                let start = match &after {
                    Some(k) => Bound::Excluded(k.as_slice()),
                    None => Bound::Included(lp.as_slice()),
                };
                let batch = kv_scan_vec(&*ex.txn(), start, upper_b, 256)?;
                if batch.is_empty() {
                    break;
                }
                for (k, v) in &batch {
                    if k.len() == 17 {
                        let rowid = u64::from_be_bytes([
                            k[9], k[10], k[11], k[12], k[13], k[14], k[15], k[16],
                        ]);
                        let elem = Elem::decode_bytes(v, is_bit)?;
                        let d = elem_distance(self.metric, &self.q_elem, &elem);
                        if self.mode == IterativeScan::StrictOrder
                            && let Some(wm) = self.emitted_watermark
                                && d < wm {
                                    continue;
                                }
                        found.push((d, rowid));
                    }
                }
                after = batch.last().map(|(k, _)| k.clone());
            }
        }
        self.scanned = self.scanned.saturating_add(found.len());
        if self.mode == IterativeScan::Off
            || self.next_rank >= limit_lists
            || self.scanned >= MAX_SCAN_TUPLES
        {
            self.exhausted = true;
        }
        found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        if self.mode == IterativeScan::StrictOrder {
            self.last_batch_dists.clear();
            self.last_batch_dists.reserve(found.len());
            for &(d, id) in &found {
                self.last_batch_dists.insert(id, d);
            }
        }
        Ok(found.into_iter().map(|(_, id)| id).collect())
    }
}

pub fn ivfflat_search(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    query: &[f32],
) -> Result<Vec<u64>> {
    let q_elem = elem_from_query_f32(info.metric, query)?;
    let mut search = IvfflatSearch::new_elem(ex, idx_oid, info, q_elem);
    search.next_batch(ex)
}

// ---------------------------------------------------------------------------------------------
// Public executor hooks
// ---------------------------------------------------------------------------------------------

pub fn insert(ex: &mut Executor, idx: &IndexDesc, rowid: u64, row: &[Datum]) -> Result<()> {
    let Some(vi) = info(ex, idx) else {
        return Ok(());
    };
    let Some(elem) = extract_row_elem(ex, idx, vi.metric, row)? else {
        return Ok(());
    };
    match vi.am {
        VectorAm::Hnsw => hnsw_insert_elem(ex, idx.oid, vi, rowid, elem),
        VectorAm::Ivfflat => ivfflat_insert_elem(ex, idx.oid, vi, rowid, elem),
    }
}

pub fn delete(ex: &mut Executor, idx: &IndexDesc, rowid: u64, _old_row: &[Datum]) -> Result<()> {
    let Some(vi) = info(ex, idx) else {
        return Ok(());
    };
    match vi.am {
        VectorAm::Hnsw => hnsw_delete_id(ex, idx.oid, vi, rowid),
        VectorAm::Ivfflat => ivfflat_delete_id(ex, idx.oid, rowid),
    }
}

pub fn update(
    ex: &mut Executor,
    idx: &IndexDesc,
    rowid: u64,
    old_row: &[Datum],
    new_row: &[Datum],
) -> Result<()> {
    let Some(vi) = info(ex, idx) else {
        return Ok(());
    };
    let old_v = extract_row_elem(ex, idx, vi.metric, old_row)?;
    let new_v = extract_row_elem(ex, idx, vi.metric, new_row)?;
    if old_v == new_v {
        return Ok(());
    }
    delete(ex, idx, rowid, old_row)?;
    insert(ex, idx, rowid, new_row)
}

pub fn build(ex: &mut Executor, td: &TableDesc, idx: &IndexDesc) -> Result<u64> {
    let Some(vi) = info(ex, idx) else {
        return Ok(0);
    };
    validate_build_options(ex, idx, vi.am)?;
    invalidate_node_cache(idx.oid);
    let prefix = index_key::index_prefix(idx.oid);
    let upper = prefix_upper_bound(&prefix);
    let upper_b = upper.as_deref().map_or(Bound::Unbounded, Bound::Excluded);
    let is_fresh = kv_scan_vec(&*ex.txn(), Bound::Included(prefix.as_slice()), upper_b, 1)?.is_empty();
    if !is_fresh {
        clear_prefix(ex, &prefix)?;
    }
    let mut cursor = HeapCursor::new(td.oid);
    let mut rows: Vec<(u64, Elem)> = Vec::new();
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if let Some(elem) = extract_row_elem(ex, idx, vi.metric, &row)? {
            rows.push((rowid, elem));
        }
    }
    match vi.am {
        VectorAm::Hnsw => hnsw_build_from_rows(ex, idx.oid, vi, rows, is_fresh),
        VectorAm::Ivfflat => ivfflat_build_from_rows(ex, idx.oid, vi, &rows),
    }
}

/// Evaluate the query element directly from `order_by[0]` (`col <op> query_expr`), preserving
/// bit strings and high-dimensional `sparsevec` values without intermediate packing.
pub fn eval_query_elem(ex: &mut Executor, order_by: &[BoundExpr], metric: VectorMetric) -> Result<Option<Elem>> {
    let Some(first) = order_by.first() else {
        return Ok(None);
    };
    let ExprKind::Op(o) = &first.kind else {
        return Ok(None);
    };
    let Some(rhs) = o.args.get(1) else {
        return Ok(None);
    };
    let val = eval(ex, rhs, &[])?;
    match val {
        Datum::Null => Ok(None),
        Datum::Bits(bs) if metric.is_bit() => {
            let mut bytes = bs.bytes().to_vec();
            mask_trailing_bits(bs.len(), &mut bytes);
            Ok(Some(Elem::Bits { bit_len: bs.len(), bytes }))
        }
        Datum::Bits(bs) => {
            let packed = pack_bits_to_f32(bs.len(), bs.bytes())?;
            Ok(Some(elem_from_query_f32(metric, &packed)?))
        }
        Datum::Text(s) => Ok(Some(decode_text_elem(&s)?)),
        _ => Ok(None),
    }
}

/// Evaluate the query vector from `order_by[0]` (`col <op> query_expr`).
pub fn eval_query_vector(ex: &mut Executor, order_by: &[BoundExpr]) -> Result<Option<Vec<f32>>> {
    let Some(first) = order_by.first() else {
        return Ok(None);
    };
    let ExprKind::Op(o) = &first.kind else {
        return Ok(None);
    };
    let Some(rhs) = o.args.get(1) else {
        return Ok(None);
    };
    let val = eval(ex, rhs, &[])?;
    match val {
        Datum::Null => Ok(None),
        Datum::Bits(bs) => Ok(Some(pack_bits_to_f32(bs.len(), bs.bytes())?)),
        Datum::Text(s) => Ok(Some(decode_index_vector(&s)?)),
        _ => Ok(None),
    }
}

#[cfg(test)]
#[path = "vector_index_tests.rs"]
mod tests;

#[cfg(test)]
mod wave53_tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    fn with_test_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> T {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let mut txn = MemTxn::new();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        f(&mut ex).expect("exec")
    }

    #[test]
    fn sq8_iterative_scan_retains_reranked_overflow_and_drops_vanished_nodes() {
        with_test_ex(|ex| {
            let idx_oid = 77701u32;
            let metric = VectorMetric::L2;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![1.0f32, 0.0]),
                (3u64, vec![2.0f32, 0.0]),
                (4u64, vec![3.0f32, 0.0]),
                (5u64, vec![4.0f32, 0.0]),
            ];
            let info = VectorIndexInfo {
                am: VectorAm::Hnsw,
                metric,
                m: 16,
                ef_construction: 64,
                lists: 1,
                quant: crate::vector_sq8::HnswQuantOptions {
                    quant_mode: crate::vector_sq8::QUANT_SQ8,
                    rerank: true,
                    rerank_k_mult: 4,
                    node_cache_mb: 1,
                },
            };
            let mut meta = HnswMeta::new(info);
            meta.entry_point = Some(1);
            meta.max_level = 0;
            meta.count = vecs.len() as u64;
            meta.dim = 2;
            ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
            let rowids: Vec<u64> = vecs.iter().map(|(r, _)| *r).collect();
            for (rowid, v) in &vecs {
                let nbs: Vec<Vec<usize>> = vec![(0..vecs.len()).filter(|&j| vecs[j].0 != *rowid).collect()];
                let mut buf = Vec::new();
                encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(v.clone()), &nbs, &rowids);
                ex.txn().put(&node_key(idx_oid, *rowid), &buf)?;
                let qb = crate::vector_sq8::encode_sq8_if_supported(metric, v).expect("sq8");
                ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, *rowid), &qb)?;
            }
            // Delete TAG_NODE for rowid 3 while leaving its TAG_SQ8 record behind to simulate vanished node.
            ex.txn().delete(&node_key(idx_oid, 3))?;

            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::StrictOrder;
            search.ef = 2;

            let b1 = search.next_batch(ex)?;
            assert_eq!(b1, vec![1, 2]);
            assert_eq!(search.scanned, 2);
            assert!(!search.exhausted, "overflow entries must remain pending");
            assert_eq!(search.pending_reranked.len(), 2, "rowids 4 and 5 should be retained (3 dropped)");

            let b2 = search.next_batch(ex)?;
            assert_eq!(b2, vec![4, 5]);
            assert_eq!(search.scanned, 4);
            assert!(search.exhausted);
            assert!(search.next_batch(ex)?.is_empty());
            Ok(())
        });
    }

    #[test]
    fn sq8_init_falls_back_cleanly_when_entry_point_lacks_sq8() {
        with_test_ex(|ex| {
            let idx_oid = 77702u32;
            let metric = VectorMetric::L2;
            let info = VectorIndexInfo {
                am: VectorAm::Hnsw,
                metric,
                m: 16,
                ef_construction: 64,
                lists: 1,
                quant: crate::vector_sq8::HnswQuantOptions {
                    quant_mode: crate::vector_sq8::QUANT_SQ8,
                    rerank: true,
                    rerank_k_mult: 2,
                    node_cache_mb: 1,
                },
            };
            let mut meta = HnswMeta::new(info);
            meta.entry_point = Some(1);
            meta.count = 1;
            ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
            let mut buf = Vec::new();
            encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(vec![1.0, 2.0]), &[vec![]], &[1]);
            ex.txn().put(&node_key(idx_oid, 1), &buf)?;
            // Intentionally omit TAG_SQ8 for entry point.

            let mut search = HnswSearch::new(ex, idx_oid, info, vec![1.0, 2.0]);
            assert!(search.sq8_query.is_some());
            let res = search.next_batch(ex)?;
            assert_eq!(res, vec![1]);
            assert!(search.sq8_query.is_none(), "missing entry TAG_SQ8 must disable SQ8 to avoid mixed distances");
            Ok(())
        });
    }

    #[test]
    fn push_u32_offset_rejects_overflow() {
        let mut offs = Vec::new();
        assert!(push_u32_offset(&mut offs, 42, "key").is_ok());
        assert_eq!(offs, vec![42]);
        let err = push_u32_offset(&mut offs, (u32::MAX as usize) + 1, "value").unwrap_err();
        assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    }

    fn seed_sq8_graph(
        ex: &mut Executor,
        idx_oid: Oid,
        vecs: &[(u64, Vec<f32>)],
        rerank: bool,
        rerank_k_mult: usize,
    ) -> Result<VectorIndexInfo> {
        let metric = VectorMetric::L2;
        let info = VectorIndexInfo {
            am: VectorAm::Hnsw,
            metric,
            m: 16,
            ef_construction: 64,
            lists: 1,
            quant: crate::vector_sq8::HnswQuantOptions {
                quant_mode: crate::vector_sq8::QUANT_SQ8,
                rerank,
                rerank_k_mult,
                node_cache_mb: 1,
            },
        };
        let mut meta = HnswMeta::new(info);
        meta.entry_point = Some(vecs[0].0);
        meta.max_level = 0;
        meta.count = vecs.len() as u64;
        meta.dim = vecs[0].1.len() as u32;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        let rowids: Vec<u64> = vecs.iter().map(|(r, _)| *r).collect();
        for (rowid, v) in vecs {
            let nbs: Vec<Vec<usize>> =
                vec![(0..vecs.len()).filter(|&j| vecs[j].0 != *rowid).collect()];
            let mut buf = Vec::new();
            encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(v.clone()), &nbs, &rowids);
            ex.txn().put(&node_key(idx_oid, *rowid), &buf)?;
            let qb = crate::vector_sq8::encode_sq8_if_supported(metric, v).expect("sq8");
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, *rowid), &qb)?;
        }
        Ok(info)
    }

    #[test]
    fn sq8_strict_order_across_batch_boundaries() {
        with_test_ex(|ex| {
            let idx_oid = 77703u32;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![1.0f32, 0.0]),
                (3u64, vec![10.0f32, 0.0]),
                (4u64, vec![11.0f32, 0.0]),
                (5u64, vec![3.0f32, 0.0]),
            ];
            let info = seed_sq8_graph(ex, idx_oid, &vecs, true, 1)?;
            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::StrictOrder;
            search.ef = 2;
            search.init(ex)?;
            // Seed stale far leftovers in pending_reranked while closer node 5 remains in candidates.
            search.pending_reranked.push(MinDist { dist: 100.0, id: 3 });
            search.pending_reranked.push(MinDist { dist: 121.0, id: 4 });
            search.visited.insert(3);
            search.visited.insert(4);
            search.visited.insert(5);
            search.candidates.push(MinDist { dist: 9.0, id: 5 });

            let mut all_ids = Vec::new();
            let b1 = search.next_batch(ex)?;
            assert!(!b1.is_empty());
            all_ids.extend(b1);
            // Expand batch size to force merging remaining pending leftovers with newly searched nodes.
            search.ef = 3;
            while !search.exhausted {
                let b = search.next_batch(ex)?;
                if b.is_empty() {
                    assert!(search.exhausted, "must never return empty batch with !exhausted");
                }
                all_ids.extend(b);
            }
            let dist_of = |id: u64| {
                let v = &vecs.iter().find(|(r, _)| *r == id).expect("vec").1;
                crate::vector_sq8::exact_f32_distance(VectorMetric::L2, &[0.0, 0.0], v)
            };
            for pair in all_ids.windows(2) {
                assert!(
                    dist_of(pair[0]) <= dist_of(pair[1]),
                    "strict order violated across batch boundary: {:?} ({}) > {:?} ({})",
                    pair[0], dist_of(pair[0]), pair[1], dist_of(pair[1]),
                );
            }
            assert!(all_ids.contains(&5) && all_ids.contains(&3) && all_ids.contains(&4));
            Ok(())
        });
    }

    #[test]
    fn sq8_vanished_nodes_no_early_stop_and_no_ghost_rowids() {
        with_test_ex(|ex| {
            // Case 1: rerank=true with vanished TAG_NODEs must NOT return Ok(vec![]) with !exhausted.
            let idx_rerank = 77704u32;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![1.0f32, 0.0]),
                (3u64, vec![2.0f32, 0.0]),
                (4u64, vec![3.0f32, 0.0]),
                (5u64, vec![4.0f32, 0.0]),
            ];
            let info_r = seed_sq8_graph(ex, idx_rerank, &vecs, true, 1)?;
            // Vanish nodes 2, 3, 4 while keeping their TAG_SQ8 records.
            for vanished in [2u64, 3, 4] {
                ex.txn().delete(&node_key(idx_rerank, vanished))?;
            }
            let mut s_r = HnswSearch::new(ex, idx_rerank, info_r, vec![0.0f32, 0.0]);
            s_r.mode = IterativeScan::StrictOrder;
            s_r.ef = 2;
            let mut found_r = Vec::new();
            loop {
                let batch = s_r.next_batch(ex)?;
                if batch.is_empty() {
                    assert!(s_r.exhausted, "must never return empty batch with !exhausted");
                    break;
                }
                found_r.extend(batch);
            }
            assert_eq!(found_r, vec![1, 5]);

            // Case 2: rerank=false must NEVER emit vanished ghost rowids.
            let idx_no_rerank = 77705u32;
            let info_nr = seed_sq8_graph(ex, idx_no_rerank, &vecs, false, 1)?;
            for vanished in [2u64, 3, 4] {
                ex.txn().delete(&node_key(idx_no_rerank, vanished))?;
            }
            let mut s_nr = HnswSearch::new(ex, idx_no_rerank, info_nr, vec![0.0f32, 0.0]);
            s_nr.mode = IterativeScan::StrictOrder;
            s_nr.ef = 2;
            let mut found_nr = Vec::new();
            loop {
                let batch = s_nr.next_batch(ex)?;
                if batch.is_empty() {
                    assert!(s_nr.exhausted, "must never return empty batch with !exhausted");
                    break;
                }
                found_nr.extend(batch);
            }
            assert_eq!(found_nr, vec![1, 5]);
            Ok(())
        });
    }

    #[test]
    fn sq8_missing_neighbor_sq8_encodes_on_the_fly_without_error() {
        with_test_ex(|ex| {
            let idx_oid = 77706u32;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![1.0f32, 0.0]),
                (3u64, vec![2.0f32, 0.0]),
            ];
            let info = seed_sq8_graph(ex, idx_oid, &vecs, false, 1)?;
            // Drop TAG_SQ8 for neighbor 2 so beam expansion hits the on-the-fly SQ8 fallback.
            ex.txn().delete(&crate::vector_sq8::sq8_key(idx_oid, 2))?;
            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::StrictOrder;
            search.ef = 3;
            let res = search.next_batch(ex)?;
            assert_eq!(res, vec![1, 2, 3]);
            assert!(
                search.sq8_cache_get_qbytes(2).is_some(),
                "on-the-fly encoded SQ8 bytes must be cached"
            );
            Ok(())
        });
    }

    #[test]
    fn sq8_strict_order_rerank_does_not_skip_closer_candidate_with_higher_sq8_dist() {
        with_test_ex(|ex| {
            let idx_oid = 77707u32;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![3.0f32, 0.0]),   // exact dist = 9.0
                (3u64, vec![2.9f32, 0.0]),   // exact dist = 8.41
                (4u64, vec![10.0f32, 0.0]),  // exact dist = 100.0
            ];
            let info = seed_sq8_graph(ex, idx_oid, &vecs, true, 1)?;
            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::StrictOrder;
            search.ef = 1;
            search.initialized = true;
            // Seed exact pending node 2 (dist 9.0) and un-expanded candidate 3 with SQ8 distance
            // rounded slightly above 9.0 (9.5) while its exact distance is smaller (8.41).
            search.visited.insert(1);
            search.visited.insert(2);
            search.visited.insert(3);
            search.visited.insert(4);
            search.emitted.insert(1);
            search.pending_reranked.push(MinDist { dist: 9.0, id: 2 });
            search.pending_reranked.push(MinDist { dist: 100.0, id: 4 });
            search.candidates.push(MinDist { dist: 9.5, id: 3 });

            let mut all_ids = Vec::new();
            while !search.exhausted {
                let batch = search.next_batch(ex)?;
                all_ids.extend(batch);
            }
            assert_eq!(all_ids, vec![3, 2, 4]);
            Ok(())
        });
    }

    #[test]
    fn sq8_strict_order_no_rerank_refreshes_past_first_expansion() {
        with_test_ex(|ex| {
            let idx_oid = 77708u32;
            let metric = VectorMetric::L2;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![5.0f32, 0.0]),
                (3u64, vec![2.0f32, 0.0]),
                (4u64, vec![1.0f32, 0.0]),
            ];
            let info = VectorIndexInfo {
                am: VectorAm::Hnsw,
                metric,
                m: 16,
                ef_construction: 64,
                lists: 1,
                quant: crate::vector_sq8::HnswQuantOptions {
                    quant_mode: crate::vector_sq8::QUANT_SQ8,
                    rerank: false,
                    rerank_k_mult: 1,
                    node_cache_mb: 1,
                },
            };
            let mut meta = HnswMeta::new(info);
            meta.entry_point = Some(1);
            meta.max_level = 0;
            meta.count = vecs.len() as u64;
            meta.dim = 2;
            ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
            let rowids: Vec<u64> = vecs.iter().map(|(r, _)| *r).collect();
            // Chain: 1 -> 2 -> 3 -> 4 so closer nodes are discovered after the first expansion.
            let adj: [&[usize]; 4] = [&[1], &[2], &[3], &[]];
            for (idx, (rowid, v)) in vecs.iter().enumerate() {
                let mut buf = Vec::new();
                encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(v.clone()), &[adj[idx].to_vec()], &rowids);
                ex.txn().put(&node_key(idx_oid, *rowid), &buf)?;
                let qb = crate::vector_sq8::encode_sq8_if_supported(metric, v).expect("sq8");
                ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, *rowid), &qb)?;
            }
            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::StrictOrder;
            search.ef = 1;
            let mut all_ids = Vec::new();
            while !search.exhausted {
                let batch = search.next_batch(ex)?;
                all_ids.extend(batch);
            }
            // Entry node 1 is emitted first, then expanding 2 discovers 3 then 4; continuing to
            // refresh past the first expansion must visit 4 before emitting 3 or 2.
            assert_eq!(all_ids, vec![1, 4, 3, 2]);
            Ok(())
        });
    }

    #[test]
    fn sq8_upper_layer_missing_sq8_encodes_and_caches() {
        with_test_ex(|ex| {
            let idx_oid = 77709u32;
            let metric = VectorMetric::L2;
            let info = VectorIndexInfo {
                am: VectorAm::Hnsw,
                metric,
                m: 16,
                ef_construction: 64,
                lists: 1,
                quant: crate::vector_sq8::HnswQuantOptions {
                    quant_mode: crate::vector_sq8::QUANT_SQ8,
                    rerank: false,
                    rerank_k_mult: 1,
                    node_cache_mb: 1,
                },
            };
            let mut meta = HnswMeta::new(info);
            meta.entry_point = Some(1);
            meta.max_level = 1;
            meta.count = 2;
            meta.dim = 2;
            ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
            let rowids = vec![1u64, 2u64];
            let mut buf1 = Vec::new();
            encode_hnsw_node_into(&mut buf1, 1, &Elem::Dense(vec![10.0, 0.0]), &[vec![1], vec![1]], &rowids);
            ex.txn().put(&node_key(idx_oid, 1), &buf1)?;
            let qb1 = crate::vector_sq8::encode_sq8_if_supported(metric, &[10.0, 0.0]).expect("sq8");
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, 1), &qb1)?;
            let mut buf2 = Vec::new();
            encode_hnsw_node_into(&mut buf2, 1, &Elem::Dense(vec![0.0, 0.0]), &[vec![0], vec![0]], &rowids);
            ex.txn().put(&node_key(idx_oid, 2), &buf2)?;
            // Intentionally omit TAG_SQ8 for upper-layer neighbor 2.

            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0, 0.0]);
            search.init(ex)?;
            assert!(
                search.sq8_cache_get_qbytes(2).is_some(),
                "upper-layer descent must cache on-the-fly encoded SQ8 bytes"
            );
            assert_eq!(search.candidates.peek().map(|c| c.id), Some(2));
            Ok(())
        });
    }

    #[test]
    fn sq8_strict_order_rerank_persists_expanded_cap_across_batches() {
        with_test_ex(|ex| {
            let idx_oid = 77710u32;
            let vecs = vec![
                (1u64, vec![0.0f32, 0.0]),
                (2u64, vec![2.0f32, 0.0]),
                (3u64, vec![1.0f32, 0.0]),
                (4u64, vec![3.0f32, 0.0]),
                (5u64, vec![4.0f32, 0.0]),
            ];
            let info = seed_sq8_graph(ex, idx_oid, &vecs, true, 1)?;
            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::StrictOrder;
            search.ef = 1;
            search.initialized = true;
            // Pre-consume all but 2 expansions of MAX_SCAN_TUPLES so batch 1 exhausts the cap.
            search.sq8_expanded = MAX_SCAN_TUPLES - 2;
            for id in [1u64, 2, 3, 4, 5] {
                search.visited.insert(id);
            }
            search.emitted.insert(1);
            search.candidates.push(MinDist { dist: 1.0, id: 2 });
            search.candidates.push(MinDist { dist: 2.0, id: 3 });
            search.candidates.push(MinDist { dist: 3.0, id: 4 });
            search.candidates.push(MinDist { dist: 4.0, id: 5 });

            let b1 = search.next_batch(ex)?;
            assert_eq!(b1, vec![3]);
            assert_eq!(search.sq8_expanded, MAX_SCAN_TUPLES);
            assert!(!search.exhausted, "remaining reranked item must still be drained");
            assert_eq!(search.candidates.len(), 2);

            // Second batch must NOT reset expansion counter or pop the remaining candidates.
            let b2 = search.next_batch(ex)?;
            assert_eq!(b2, vec![2]);
            assert_eq!(search.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(search.candidates.len(), 2);
            assert!(search.exhausted, "exhausted once pending is empty and expansion cap reached");

            // Also verify starting at the cap expands zero candidates while still draining pending.
            let mut capped = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            capped.mode = IterativeScan::StrictOrder;
            capped.ef = 1;
            capped.initialized = true;
            capped.sq8_expanded = MAX_SCAN_TUPLES;
            capped.pending_reranked.push(MinDist { dist: 1.0, id: 3 });
            capped.candidates.push(MinDist { dist: 0.5, id: 2 });
            assert_eq!(capped.next_batch(ex)?, vec![3]);
            assert_eq!(capped.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(capped.candidates.len(), 1);
            assert!(capped.exhausted);
            Ok(())
        });
    }

    #[test]
    fn sq8_vanished_nodes_bounded_by_expand_budget() {
        with_test_ex(|ex| {
            let idx_oid = 77711u32;
            let vecs = vec![(1u64, vec![0.0f32, 0.0])];
            let info = seed_sq8_graph(ex, idx_oid, &vecs, false, 1)?;

            // Full budget: MAX_SCAN_TUPLES + 50 vanished candidates must stop at MAX_SCAN_TUPLES.
            let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            search.mode = IterativeScan::RelaxedOrder;
            search.ef = 10;
            search.initialized = true;
            let extra = 50usize;
            for id in 100u64..(100 + MAX_SCAN_TUPLES as u64 + extra as u64) {
                search.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = search.next_batch(ex)?;
            assert!(batch.is_empty());
            assert_eq!(search.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(search.candidates.len(), extra);
            assert!(search.exhausted);

            // Partial remaining budget: total pops must never exceed expand_budget across calls.
            let mut partial = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
            partial.mode = IterativeScan::RelaxedOrder;
            partial.ef = 10;
            partial.initialized = true;
            partial.sq8_expanded = MAX_SCAN_TUPLES - 3;
            for id in 100u64..110 {
                partial.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = partial.next_batch(ex)?;
            assert!(batch.is_empty());
            assert_eq!(partial.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(partial.candidates.len(), 7);
            assert!(partial.exhausted);

            // Mixed live + vanished: 2 live + 10 vanished with expand_budget = 5.
            let mixed_idx = 77712u32;
            let live_vecs = vec![(1u64, vec![0.1f32, 0.0]), (2u64, vec![0.2f32, 0.0])];
            let mixed_info = seed_sq8_graph(ex, mixed_idx, &live_vecs, false, 1)?;
            let mut mixed = HnswSearch::new(ex, mixed_idx, mixed_info, vec![0.0f32, 0.0]);
            mixed.mode = IterativeScan::RelaxedOrder;
            mixed.ef = 10;
            mixed.initialized = true;
            mixed.sq8_expanded = MAX_SCAN_TUPLES - 5;
            mixed.visited.insert(1);
            mixed.visited.insert(2);
            mixed.candidates.push(MinDist { dist: 0.1, id: 1 });
            mixed.candidates.push(MinDist { dist: 0.2, id: 2 });
            for id in 100u64..110 {
                mixed.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = mixed.next_batch(ex)?;
            assert_eq!(batch, vec![1, 2]);
            assert_eq!(mixed.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(mixed.candidates.len(), 7);
            assert!(mixed.exhausted);

            // Already-emitted live nodes also count against expand_budget.
            let mut dup_live = HnswSearch::new(ex, mixed_idx, mixed_info, vec![0.0f32, 0.0]);
            dup_live.mode = IterativeScan::RelaxedOrder;
            dup_live.ef = 10;
            dup_live.initialized = true;
            dup_live.sq8_expanded = MAX_SCAN_TUPLES - 5;
            dup_live.visited.insert(1);
            dup_live.visited.insert(2);
            dup_live.emitted.insert(1);
            dup_live.emitted.insert(2);
            dup_live.candidates.push(MinDist { dist: 0.1, id: 1 });
            dup_live.candidates.push(MinDist { dist: 0.2, id: 2 });
            for id in 100u64..110 {
                dup_live.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = dup_live.next_batch(ex)?;
            assert!(batch.is_empty());
            assert_eq!(dup_live.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(dup_live.candidates.len(), 7);
            assert!(dup_live.exhausted);

            // StrictOrder + rerank=true with mixed live + vanished and expand_budget = 5.
            let strict_idx = 77713u32;
            let strict_info = seed_sq8_graph(ex, strict_idx, &live_vecs, true, 1)?;
            let mut strict = HnswSearch::new(ex, strict_idx, strict_info, vec![0.0f32, 0.0]);
            strict.mode = IterativeScan::StrictOrder;
            strict.ef = 10;
            strict.initialized = true;
            strict.sq8_expanded = MAX_SCAN_TUPLES - 5;
            strict.visited.insert(1);
            strict.visited.insert(2);
            strict.candidates.push(MinDist { dist: 0.1, id: 1 });
            strict.candidates.push(MinDist { dist: 0.2, id: 2 });
            for id in 100u64..110 {
                strict.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = strict.next_batch(ex)?;
            assert_eq!(batch, vec![1, 2]);
            assert_eq!(strict.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(strict.candidates.len(), 7);
            assert!(strict.exhausted);

            // 0-layer node (TAG_NODE present with no layer 0 neighbors, raw_l0 == None):
            // un-emitted node is queued in raw_batch and counted against expand_budget.
            let zero_idx = 77714u32;
            let zero_info = seed_sq8_graph(ex, zero_idx, &live_vecs, false, 1)?;
            let mut zero_buf = Vec::new();
            encode_hnsw_node_into(&mut zero_buf, 0, &Elem::Dense(vec![0.3f32, 0.0]), &[], &[]);
            ex.txn().put(&node_key(zero_idx, 3), &zero_buf)?;
            let zero_qb =
                crate::vector_sq8::encode_sq8_if_supported(VectorMetric::L2, &[0.3f32, 0.0]).expect("sq8");
            ex.txn().put(&crate::vector_sq8::sq8_key(zero_idx, 3), &zero_qb)?;

            let mut zero_unemitted = HnswSearch::new(ex, zero_idx, zero_info, vec![0.0f32, 0.0]);
            zero_unemitted.mode = IterativeScan::RelaxedOrder;
            zero_unemitted.ef = 10;
            zero_unemitted.initialized = true;
            zero_unemitted.sq8_expanded = MAX_SCAN_TUPLES - 5;
            zero_unemitted.visited.insert(3);
            zero_unemitted.candidates.push(MinDist { dist: 0.3, id: 3 });
            for id in 100u64..110 {
                zero_unemitted.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = zero_unemitted.next_batch(ex)?;
            assert_eq!(batch, vec![3]);
            assert_eq!(zero_unemitted.sq8_cache_get_l0(3), Some(Vec::new()));
            assert_eq!(zero_unemitted.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(zero_unemitted.candidates.len(), 6);
            assert!(zero_unemitted.exhausted);

            // Already-emitted 0-layer node is counted in skipped_pops against expand_budget.
            let mut zero_emitted = HnswSearch::new(ex, zero_idx, zero_info, vec![0.0f32, 0.0]);
            zero_emitted.mode = IterativeScan::RelaxedOrder;
            zero_emitted.ef = 10;
            zero_emitted.initialized = true;
            zero_emitted.sq8_expanded = MAX_SCAN_TUPLES - 5;
            zero_emitted.visited.insert(3);
            zero_emitted.emitted.insert(3);
            zero_emitted.candidates.push(MinDist { dist: 0.3, id: 3 });
            for id in 100u64..110 {
                zero_emitted.candidates.push(MinDist { dist: id as f64, id });
            }
            let batch = zero_emitted.next_batch(ex)?;
            assert!(batch.is_empty());
            assert_eq!(zero_emitted.sq8_cache_get_l0(3), Some(Vec::new()));
            assert_eq!(zero_emitted.sq8_expanded, MAX_SCAN_TUPLES);
            assert_eq!(zero_emitted.candidates.len(), 6);
            assert!(zero_emitted.exhausted);
            Ok(())
        });
    }
}
