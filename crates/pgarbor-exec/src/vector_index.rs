//! Persistent KV-backed `pgvector` HNSW and IVFFlat indexes.
//!
//! All graph nodes, centroids, and posting lists live inside the index's own KV keyspace
//! (`index_key::index_prefix(idx.oid)`), using `KvRead`/`KvWrite` exclusively. That gives:
//! - Zero-copy CoW branching (`CREATE BRANCH`) for vector indexes automatically.
//! - Full MVCC snapshot consistency and transactional rollback.
//! - Synchronous execution compatible with `wasm32-unknown-unknown`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::ops::Bound;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use pgarbor_catalog::index_am::{self, VectorAm, VectorMetric};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{BranchId, CommitSeq, Oid, PageId, PgError, Result, SqlState};
use pgarbor_core::types::IsolationLevel;
use pgarbor_core::Engine;
use pgarbor_sql::ir::{BoundExpr, ExprKind};
use pgarbor_types::contrib::vector::{
    bit_hamming_bytes, bit_jaccard_bytes, decode_f32_bytes, decode_index_vector,
    dense_cosine_distance, dense_dot, dense_l1, dense_l2_squared, encode_f32_bytes,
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
    Some(VectorIndexInfo { am, metric, m, ef_construction, lists })
}

fn validate_build_options(ex: &Executor, idx: &IndexDesc, am: VectorAm) -> Result<()> {
    let opts = ex
        .cx
        .se
        .env
        .snapshot()
        .index(idx.oid)
        .map(|ci| ci.options.as_slice())
        .unwrap_or(&[]);
    if opts.is_empty() {
        return Ok(());
    }
    index_am::validate_vector_options(am, opts).map(|_| ()).map_err(|e| {
        if e.sqlstate == SqlState::INVALID_PARAMETER_VALUE {
            e
        } else {
            PgError::new(SqlState::INVALID_PARAMETER_VALUE, e.message.clone())
        }
    })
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
    if rem != 0 {
        if let Some(last) = bytes.last_mut() {
            *last &= 0xFFu8 << (8 - rem);
        }
    }
}

/// Internal element representation stored in HNSW/IVFFlat graphs.
/// Dense vectors use `f32` slices (100% compatible with existing KV layout);
/// binary-quantized bit vectors use MSB-first packed bytes with exact popcount distances.
#[derive(Clone, Debug, PartialEq)]
enum Elem {
    Dense(Vec<f32>),
    Bits { bit_len: u32, bytes: Vec<u8> },
}

impl Elem {
    fn encode_bytes(&self) -> Vec<u8> {
        match self {
            Elem::Dense(v) => encode_f32_bytes(v),
            Elem::Bits { bit_len, bytes } => encode_bit_bytes(*bit_len, bytes),
        }
    }

    fn decode_bytes(buf: &[u8], is_bit: bool) -> Result<Self> {
        if is_bit {
            let (bit_len, bytes) = decode_bit_bytes(buf)?;
            Ok(Elem::Bits { bit_len, bytes })
        } else {
            Ok(Elem::Dense(decode_f32_bytes(buf)?))
        }
    }
}

fn encode_bit_bytes(bit_len: u32, bytes: &[u8]) -> Vec<u8> {
    let nbytes = (bit_len as usize).div_ceil(8);
    let mut out = Vec::with_capacity(4 + nbytes);
    out.extend_from_slice(&bit_len.to_le_bytes());
    let take = bytes.len().min(nbytes);
    out.extend_from_slice(&bytes[..take]);
    if take < nbytes {
        out.resize(4 + nbytes, 0);
    }
    mask_trailing_bits(bit_len, &mut out[4..]);
    out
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
        if !lane.is_finite() || lane < 0.0 || lane > 16_777_215.0 || lane.fract() != 0.0 {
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
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(39);
        buf.push(1); // version
        buf.extend_from_slice(&self.m.to_le_bytes());
        buf.extend_from_slice(&self.ef_construction.to_le_bytes());
        buf.push(self.metric);
        match self.entry_point {
            Some(ep) => {
                buf.push(1);
                buf.extend_from_slice(&ep.to_le_bytes());
            }
            None => {
                buf.push(0);
                buf.extend_from_slice(&0u64.to_le_bytes());
            }
        }
        buf.extend_from_slice(&self.max_level.to_le_bytes());
        buf.extend_from_slice(&self.count.to_le_bytes());
        buf.extend_from_slice(&self.rng_state.to_le_bytes());
        buf
    }

    fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() != 39 || buf[0] != 1 {
            return Err(PgError::internal("corrupt HNSW metadata"));
        }
        let m = u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]);
        let ef_construction = u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]);
        let metric = buf[9];
        let has_ep = buf[10] != 0;
        let ep = u64::from_le_bytes([buf[11], buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18]]);
        let max_level = u32::from_le_bytes([buf[19], buf[20], buf[21], buf[22]]);
        let count = u64::from_le_bytes([buf[23], buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30]]);
        let rng_state = u64::from_le_bytes([buf[31], buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38]]);
        Ok(Self {
            m,
            ef_construction,
            metric,
            entry_point: has_ep.then_some(ep),
            max_level,
            count,
            rng_state,
        })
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
        let len_hdr = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let payload_body = if is_bit {
            len_hdr.div_ceil(8)
        } else {
            len_hdr.checked_mul(4).ok_or_else(|| PgError::internal("HNSW node dim overflow"))?
        };
        let vec_end = 8usize
            .checked_add(payload_body)
            .ok_or_else(|| PgError::internal("HNSW node size overflow"))?;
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
    match ex.txn().get(&node_key(idx_oid, rowid))? {
        Some(bytes) => Ok(Some(HnswNode::decode(&bytes, is_bit)?)),
        None => Ok(None),
    }
}

fn save_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64, node: &HnswNode) -> Result<()> {
    ex.txn().put(&node_key(idx_oid, rowid), &node.encode())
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
            Datum::Text(s) => Ok(Some(Elem::Dense(decode_index_vector(s)?))),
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
    loop {
        let Some(cur_node) = load_hnsw_node(ex, idx_oid, cur_id, is_bit)? else {
            break;
        };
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
) -> Result<(Vec<(f64, u64)>, HashMap<u64, Elem>)> {
    let is_bit = metric.is_bit();
    let ef = ef.max(1);
    let mut visited: HashSet<u64> = HashSet::new();
    let mut candidates: BinaryHeap<MinDist> = BinaryHeap::new();
    let mut results: BinaryHeap<ResultCandidate> = BinaryHeap::new();

    visited.insert(entry_id);
    candidates.push(MinDist { dist: entry_dist, id: entry_id });
    results.push(ResultCandidate { dist: entry_dist, id: entry_id, elem: entry_elem });

    while let Some(cur) = candidates.pop() {
        let worst = results.peek().map_or(f64::INFINITY, |w| w.dist);
        if cur.dist > worst && results.len() >= ef {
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
            let worst = results.peek().map_or(f64::INFINITY, |w| w.dist);
            if results.len() < ef || d < worst {
                candidates.push(MinDist { dist: d, id: nb_id });
                results.push(ResultCandidate { dist: d, id: nb_id, elem: nb_node.elem });
                if results.len() > ef {
                    results.pop();
                }
            }
        }
    }

    let mut out: Vec<(f64, u64)> = Vec::with_capacity(results.len());
    let mut elems: HashMap<u64, Elem> = HashMap::with_capacity(results.len());
    for r in results {
        out.push((r.dist, r.id));
        elems.insert(r.id, r.elem);
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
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
        if let Some((eid, ev)) = extra {
            if id == eid {
                return Some(ev);
            }
        }
        elems.get(&id)
    })
}

/// In-crate SIMD-friendly 8-way unrolled `f32` dot product (no cross-crate call, auto-vectorizes
/// to NEON/AVX/WASM-SIMD).
#[inline]
fn fast_dot_f32(a: &[f32], b: &[f32]) -> f32 {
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

/// In-crate SIMD-friendly 8-way unrolled `f32` squared L2 distance.
#[inline]
fn fast_l2_sq_f32(a: &[f32], b: &[f32]) -> f32 {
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

/// In-crate SIMD-friendly 4-way unrolled `f32` L1 distance.
#[inline]
fn fast_l1_f32(a: &[f32], b: &[f32]) -> f32 {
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
}

impl MemVecStore {
    fn new(metric: VectorMetric, elems: Vec<Elem>) -> Self {
        let mut flat_dim = 0usize;
        let mut flat_f32 = Vec::new();
        let mut is_zero = Vec::new();

        if !metric.is_bit() {
            if let Some(Elem::Dense(first)) = elems.first() {
                let dim = first.len();
                if dim > 0 && elems.iter().all(|e| matches!(e, Elem::Dense(v) if v.len() == dim)) {
                    if let Some(total) = elems.len().checked_mul(dim) {
                        flat_dim = dim;
                        flat_f32 = Vec::with_capacity(total);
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
                                    }
                                } else {
                                    flat_f32.extend_from_slice(v);
                                }
                            }
                        }
                    }
                }
            }
        }

        Self { metric, elems, flat_dim, flat_f32, is_zero }
    }

    #[inline]
    fn dist(&self, a: usize, b: usize) -> f64 {
        if self.flat_dim > 0 {
            let dim = self.flat_dim;
            let xa = &self.flat_f32[a * dim..(a + 1) * dim];
            let xb = &self.flat_f32[b * dim..(b + 1) * dim];
            let d = match self.metric {
                VectorMetric::Cosine => {
                    if self.is_zero[a] || self.is_zero[b] {
                        return f64::INFINITY;
                    }
                    let dot = f64::from(fast_dot_f32(xa, xb));
                    if dot.is_finite() {
                        1.0 - dot.clamp(-1.0, 1.0)
                    } else {
                        elem_distance(self.metric, &self.elems[a], &self.elems[b])
                    }
                }
                VectorMetric::L2 => {
                    let v = f64::from(fast_l2_sq_f32(xa, xb));
                    if v.is_finite() { v } else { elem_distance(self.metric, &self.elems[a], &self.elems[b]) }
                }
                VectorMetric::InnerProduct => {
                    let v = -f64::from(fast_dot_f32(xa, xb));
                    if v.is_finite() { v } else { elem_distance(self.metric, &self.elems[a], &self.elems[b]) }
                }
                VectorMetric::L1 => {
                    let v = f64::from(fast_l1_f32(xa, xb));
                    if v.is_finite() { v } else { elem_distance(self.metric, &self.elems[a], &self.elems[b]) }
                }
                _ => elem_distance(self.metric, &self.elems[a], &self.elems[b]),
            };
            if d.is_nan() { f64::INFINITY } else { d }
        } else {
            elem_distance(self.metric, &self.elems[a], &self.elems[b])
        }
    }
}

/// Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC` with `keepPrunedConnections = true`) over dense
/// in-memory node indices (`usize`), matching `select_neighbors_heuristic_with` exactly.
fn select_neighbors_heuristic_idx(
    store: &MemVecStore,
    candidates: &mut Vec<(f64, usize)>,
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
    loop {
        let Some(nbs) = neighbors[cur_id].get(layer) else {
            break;
        };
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

    while let Some(cur) = candidates.pop() {
        let worst = results.peek().map_or(f64::INFINITY, |w| w.dist);
        if cur.dist > worst && results.len() >= ef {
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
            let worst = results.peek().map_or(f64::INFINITY, |w| w.dist);
            if results.len() < ef || d < worst {
                candidates.push(MinDistIdx { dist: d, id: nb_id });
                results.push(MaxDistIdx { dist: d, id: nb_id });
                if results.len() > ef {
                    results.pop();
                }
            }
        }
    }

    out_cands.clear();
    out_cands.extend(results.drain().map(|r| (r.dist, r.id)));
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
) -> Result<u64> {
    let mut meta = HnswMeta::new(info);
    if rows.is_empty() {
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(0);
    }

    // Deduplicate by rowid keeping last occurrence (matches idempotent insert semantics).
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
    drop(seen);

    let n = unique_rows.len();
    let mut rowids: Vec<u64> = Vec::with_capacity(n);
    let mut elems: Vec<Elem> = Vec::with_capacity(n);
    for (rowid, elem) in unique_rows {
        rowids.push(rowid);
        elems.push(elem);
    }

    let m = meta.m as usize;
    let m0 = m.saturating_mul(2);
    let ef_c = meta.ef_construction as usize;
    let store = MemVecStore::new(info.metric, elems);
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

    // Flush all TAG_NODE records once in ascending rowid order for sequential B+tree locality.
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_unstable_by_key(|&i| rowids[i]);
    let mut encode_buf: Vec<u8> = Vec::with_capacity(256);
    for i in order {
        ex.tick(&mut ticks)?;
        encode_buf.clear();
        encode_hnsw_node_into(
            &mut encode_buf,
            levels[i],
            &store.elems[i],
            &neighbors[i],
            &rowids,
        );
        ex.txn().put(&node_key(idx_oid, rowids[i]), &encode_buf)?;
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
    let payload = elem.encode_bytes();
    buf.reserve(4 + payload.len() + 4 + layers.len() * 16);
    buf.extend_from_slice(&level.to_le_bytes());
    buf.extend_from_slice(&payload);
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
            if let Some(mut nb_node) = load_hnsw_node(ex, idx_oid, nb_id, is_bit)? {
                if let Some(nb_list) = nb_node.neighbors.get_mut(layer) {
                    nb_list.retain(|&id| id != rowid);
                    save_hnsw_node(ex, idx_oid, nb_id, &nb_node)?;
                }
            }
        }
    }
    ex.txn().delete(&node_key(idx_oid, rowid))?;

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
    let len_hdr = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
    let payload_body = if is_bit {
        len_hdr.div_ceil(8)
    } else {
        len_hdr.checked_mul(4).ok_or_else(|| PgError::internal("HNSW node dim overflow"))?
    };
    let vec_end = 8usize
        .checked_add(payload_body)
        .ok_or_else(|| PgError::internal("HNSW node size overflow"))?;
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
}

thread_local! {
    static HNSW_SCRATCH: std::cell::RefCell<HnswSearchScratch> =
        std::cell::RefCell::new(HnswSearchScratch::default());
}

impl CachedHnswGraph {
    #[inline]
    fn dist_f32_key(&self, query: &PreparedQuery, node_idx: usize) -> u32 {
        let dim = self.flat_dim;
        let row = &self.flat_f32[node_idx * dim..(node_idx + 1) * dim];
        let d = match (self.metric, query) {
            (VectorMetric::Cosine, PreparedQuery::CosineUnit { unit, is_zero, .. }) => {
                if *is_zero || self.is_zero[node_idx] || unit.len() != dim {
                    return f32_to_ord_key(f32::INFINITY);
                }
                let dot = fast_dot_f32(unit, row);
                if dot.is_finite() { 1.0 - dot } else { f32::INFINITY }
            }
            (VectorMetric::L2, PreparedQuery::Dense(q)) => {
                if q.len() != dim {
                    return f32_to_ord_key(f32::INFINITY);
                }
                fast_l2_sq_f32(q, row)
            }
            (VectorMetric::InnerProduct, PreparedQuery::Dense(q)) => {
                if q.len() != dim {
                    return f32_to_ord_key(f32::INFINITY);
                }
                -fast_dot_f32(q, row)
            }
            (VectorMetric::L1, PreparedQuery::Dense(q)) => {
                if q.len() != dim {
                    return f32_to_ord_key(f32::INFINITY);
                }
                fast_l1_f32(q, row)
            }
            _ => f32::INFINITY,
        };
        f32_to_ord_key(if d.is_nan() { f32::INFINITY } else { d })
    }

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
                if let Some((dim, data)) = raw_dense_parts(payload) {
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
        drop(push_entry);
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

    if let Ok(mut guard) = hnsw_cache().lock() {
        if let Some(hit) = guard.get(&key, &engine_arc, commit_seq, root) {
            return Ok(Some(hit));
        }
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

impl HnswSearch {
    pub fn new(ex: &Executor, idx_oid: Oid, info: VectorIndexInfo, query: Vec<f32>) -> Self {
        let ef = ex
            .se()
            .guc
            .get("hnsw.ef_search")
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_HNSW_EF_SEARCH)
            .clamp(1, 1000);
        let mode = IterativeScan::from_guc(ex.se().guc.get("hnsw.iterative_scan").as_deref());
        let query = elem_from_query_f32(info.metric, &query)
            .map(|elem| PreparedQuery::from_elem(info.metric, elem));
        Self {
            idx_oid,
            metric: info.metric,
            query,
            mode,
            ef,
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
        if let Some(graph) = acquire_cached_hnsw_graph(ex, self.idx_oid, self.metric)? {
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
                loop {
                    let Some(nbs) = graph.upper_neighbors(cur_idx, layer) else {
                        break;
                    };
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
        let query = self.query.as_ref().map_err(Clone::clone)?;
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
        let (ep_payload, _) = split_hnsw_node_raw(&ep_bytes, is_bit)?;
        let mut cur_id = ep_id;
        let mut cur_dist = query.dist_to_raw(self.metric, ep_payload);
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
                    let Some(nb_bytes) = ex.txn().get(&node_key_stack(self.idx_oid, nb_id))? else {
                        continue;
                    };
                    let (nb_payload, _) = split_hnsw_node_raw(&nb_bytes, is_bit)?;
                    let d = query.dist_to_raw(self.metric, nb_payload);
                    if d < cur_dist {
                        cur_dist = d;
                        cur_id = nb_id;
                        cur_bytes = nb_bytes;
                        improved = true;
                    }
                }
                if !improved {
                    break;
                }
            }
        }
        // Seed local layer-0 neighbor cache for the entry node so first pop avoids a re-read.
        let (_, entry_layers) = split_hnsw_node_raw(&cur_bytes, is_bit)?;
        if let Some(raw_l0) = raw_layer_neighbors(entry_layers, 0)? {
            let mut l0 = Vec::with_capacity(raw_l0.len() / 8);
            decode_neighbor_ids(raw_l0, &mut l0);
            self.node_l0_cache.insert(cur_id, l0);
        }
        self.visited.insert(cur_id);
        self.candidates.push(MinDist { dist: cur_dist, id: cur_id });
        Ok(())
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
                } = &mut *sc;
                let vis = &mut visited[..words];

                if graph.flat_dim > 0 {
                    let mut cur_idx = graph.entry_idx;
                    let mut cur_key = graph.dist_f32_key(query, cur_idx);
                    for lc in (1..=graph.max_level).rev() {
                        let layer = lc as usize;
                        loop {
                            let Some(nbs) = graph.upper_neighbors(cur_idx, layer) else {
                                break;
                            };
                            let mut improved = false;
                            for &nb in nbs {
                                let nb_idx = nb as usize;
                                let k = graph.dist_f32_key(query, nb_idx);
                                if k < cur_key {
                                    cur_key = k;
                                    cur_idx = nb_idx;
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
                    while let Some(cur) = cands_f32.pop() {
                        let worst = results_f32.peek().map_or(u32::MAX, |w| w.key);
                        if cur.key > worst && results_f32.len() >= ef {
                            break;
                        }
                        for &nb in graph.l0_neighbors(cur.id as usize) {
                            let nb_idx = nb as usize;
                            if !bitset_test_and_set(vis, nb_idx) {
                                continue;
                            }
                            let k = graph.dist_f32_key(query, nb_idx);
                            let worst = results_f32.peek().map_or(u32::MAX, |w| w.key);
                            if results_f32.len() < ef || k < worst {
                                cands_f32.push(MinDistF32 { key: k, id: nb });
                                results_f32.push(MaxDistF32 { key: k, id: nb });
                                if results_f32.len() > ef {
                                    results_f32.pop();
                                }
                            }
                        }
                    }
                    let mut out: Vec<(u32, u64)> = results_f32
                        .drain()
                        .map(|r| (r.key, graph.rowids[r.id as usize]))
                        .collect();
                    out.sort_unstable();
                    out.into_iter().map(|(_, id)| id).collect::<Vec<u64>>()
                } else {
                    let mut cur_idx = graph.entry_idx;
                    let mut cur_dist = graph.dist(query, cur_idx);
                    for lc in (1..=graph.max_level).rev() {
                        let layer = lc as usize;
                        loop {
                            let Some(nbs) = graph.upper_neighbors(cur_idx, layer) else {
                                break;
                            };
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

pub fn ivfflat_search(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    query: &[f32],
) -> Result<Vec<u64>> {
    let is_bit = info.metric.is_bit();
    let q_elem = elem_from_query_f32(info.metric, query)?;
    let Some(meta) = load_ivfflat_meta(ex, idx_oid)? else {
        return Ok(Vec::new());
    };
    if meta.n_lists == 0 {
        return Ok(Vec::new());
    }
    let probes = ex
        .se()
        .guc
        .get("ivfflat.probes")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_IVFFLAT_PROBES)
        .clamp(1, meta.n_lists as usize);

    let centroids = load_centroids(ex, idx_oid, meta.n_lists, is_bit)?;
    let mut ranked: Vec<(f64, u32)> = centroids
        .iter()
        .enumerate()
        .map(|(i, c)| (elem_distance(info.metric, &q_elem, c), i as u32))
        .collect();
    ranked.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut found: Vec<(f64, u64)> = Vec::new();
    for &(_, list_id) in ranked.iter().take(probes) {
        let lp = list_prefix(idx_oid, list_id);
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
                    found.push((elem_distance(info.metric, &q_elem, &elem), rowid));
                }
            }
            after = batch.last().map(|(k, _)| k.clone());
        }
    }
    found.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(found.into_iter().map(|(_, id)| id).collect())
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
    let prefix = index_key::index_prefix(idx.oid);
    clear_prefix(ex, &prefix)?;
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
        VectorAm::Hnsw => hnsw_build_from_rows(ex, idx.oid, vi, rows),
        VectorAm::Ivfflat => ivfflat_build_from_rows(ex, idx.oid, vi, &rows),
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
