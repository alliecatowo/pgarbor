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

use pgarbor_catalog::index_am::{self, VectorAm, VectorMetric};
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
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
pub struct HnswSearch {
    idx_oid: Oid,
    metric: VectorMetric,
    query: Result<Elem>,
    mode: IterativeScan,
    ef: usize,
    emitted: HashSet<u64>,
    visited: HashSet<u64>,
    candidates: BinaryHeap<MinDist>,
    initialized: bool,
    exhausted: bool,
    scanned: usize,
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
        let query = elem_from_query_f32(info.metric, &query);
        Self {
            idx_oid,
            metric: info.metric,
            query,
            mode,
            ef,
            emitted: HashSet::new(),
            visited: HashSet::new(),
            candidates: BinaryHeap::new(),
            initialized: false,
            exhausted: false,
            scanned: 0,
        }
    }

    fn init(&mut self, ex: &mut Executor) -> Result<()> {
        self.initialized = true;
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
        let Some(ep_node) = load_hnsw_node(ex, self.idx_oid, ep_id, is_bit)? else {
            self.exhausted = true;
            return Ok(());
        };
        let mut cur_id = ep_id;
        let mut cur_dist = elem_distance(self.metric, query, &ep_node.elem);
        let mut cur_elem = ep_node.elem;
        for lc in (1..=meta.max_level).rev() {
            let (next_id, next_dist, next_elem) = hnsw_search_layer_greedy(
                ex,
                self.idx_oid,
                self.metric,
                query,
                cur_id,
                cur_dist,
                cur_elem,
                lc as usize,
            )?;
            cur_id = next_id;
            cur_dist = next_dist;
            cur_elem = next_elem;
        }
        self.visited.insert(cur_id);
        self.candidates.push(MinDist { dist: cur_dist, id: cur_id });
        Ok(())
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

        // Best-first expansion over the layer-0 graph (supports seamless iterative resumption).
        let mut batch: Vec<(f64, u64)> = Vec::new();
        while batch.len() < target {
            let Some(cur) = self.candidates.pop() else {
                self.exhausted = true;
                break;
            };
            if self.emitted.insert(cur.id) {
                batch.push((cur.dist, cur.id));
                self.scanned += 1;
            }
            let Some(node) = load_hnsw_node(ex, self.idx_oid, cur.id, is_bit)? else {
                continue;
            };
            if let Some(neighbors) = node.neighbors.first() {
                for &nb_id in neighbors {
                    if !self.visited.insert(nb_id) {
                        continue;
                    }
                    let Some(nb_node) = load_hnsw_node(ex, self.idx_oid, nb_id, is_bit)? else {
                        continue;
                    };
                    let d = elem_distance(self.metric, query, &nb_node.elem);
                    self.candidates.push(MinDist { dist: d, id: nb_id });
                }
            }
            if self.scanned >= MAX_SCAN_TUPLES {
                self.exhausted = true;
                break;
            }
        }
        if self.mode == IterativeScan::Off {
            self.exhausted = true;
        } else if self.candidates.is_empty() {
            self.exhausted = true;
        }
        batch.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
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
