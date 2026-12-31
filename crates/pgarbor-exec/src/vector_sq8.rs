//! Disk-backed SQ8 quantization helpers for HNSW vector indexes (Pillar 6).
//!
//! Keeps `TAG_META` v1 (39 bytes) untouched for `quantization = 'none'`. For
//! `quantization = 'sq8'`, stores `TAG_META` v2 (`buf[0] == 2`, `quant_mode = 1`, `dim`)
//! and `TAG_SQ8 = b'Q'` (`idx_prefix || b'Q' || rowid_be` -> `sq8_quantize` bytes)
//! alongside existing `TAG_NODE` records.
//!
//! This module is `wasm32`-clean: no threads, no `std::fs`, and zero `unsafe`.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashSet};

use pgarbor_catalog::index_am::{self, VectorMetric};
use pgarbor_common::{KvRead, Oid, PgError, Result};
use pgarbor_types::contrib::hybrid_search::{sq8_cosine, sq8_ip, sq8_l2_sq, sq8_quantize};

use crate::index_key;

#[path = "vector_sq8_cache.rs"]
mod cache;

pub use cache::{
    global_disk_node_cache, invalidate_global_node_cache, CachedDiskNode, DiskHnswNodeCache,
    DiskNodeCacheKey, DiskNodeCacheScope,
};

/// KV tag for per-node quantized vector bytes (`idx_prefix || b'Q' || rowid_be`).
pub const TAG_SQ8: u8 = b'Q';

/// Unquantized `TAG_META` version (39 bytes, untouched for `quantization = 'none'`).
pub const META_VERSION_V1: u8 = 1;
/// Quantized `TAG_META` version (44 bytes: v1 fields + `quant_mode: u8` + `dim: u32` LE).
pub const META_VERSION_V2: u8 = 2;
/// Serialized length of `TAG_META` v1.
pub const META_V1_LEN: usize = 39;
/// Serialized length of `TAG_META` v2.
pub const META_V2_LEN: usize = 44;

/// No quantization (exact `f32` vectors in `TAG_NODE`, `TAG_META` v1).
pub const QUANT_NONE: u8 = 0;
/// 8-bit scalar quantization (`TAG_SQ8` + `TAG_META` v2).
pub const QUANT_SQ8: u8 = 1;
/// Reserved quantization mode code for future product quantization (PQ).
pub const QUANT_PQ_RESERVED: u8 = 2;

/// Default exact reranking multiplier (`top k * rerank_k_mult` candidates).
pub const DEFAULT_RERANK_K_MULT: usize = 4;
/// Default bounded node cache budget in MiB.
pub const DEFAULT_NODE_CACHE_MB: usize = 32;

/// Parsed HNSW quantization and disk-backed cache reloptions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HnswQuantOptions {
    pub quant_mode: u8,
    pub rerank: bool,
    pub rerank_k_mult: usize,
    pub node_cache_mb: usize,
}

impl Default for HnswQuantOptions {
    fn default() -> Self {
        Self {
            quant_mode: QUANT_NONE,
            rerank: false,
            rerank_k_mult: DEFAULT_RERANK_K_MULT,
            node_cache_mb: DEFAULT_NODE_CACHE_MB,
        }
    }
}

impl HnswQuantOptions {
    /// Parse `quantization`, `rerank`, `rerank_k_mult`, and `node_cache_mb` from index reloptions.
    pub fn from_options(opts: &[String]) -> Self {
        let mut quant_mode = QUANT_NONE;
        for raw in opts {
            let trimmed = raw.trim();
            if let Some((k, v)) = trimmed.split_once('=')
                && k.trim().eq_ignore_ascii_case("quantization")
            {
                quant_mode = match v.trim().to_ascii_lowercase().as_str() {
                    "sq8" => QUANT_SQ8,
                    _ => QUANT_NONE,
                };
            }
        }
        let rerank_default = quant_mode == QUANT_SQ8;
        let rerank = index_am::bool_option(opts, "rerank", rerank_default);
        let rerank_k_mult = index_am::int_option(opts, "rerank_k_mult", DEFAULT_RERANK_K_MULT as i64)
            .clamp(1, 64) as usize;
        let node_cache_mb = index_am::int_option(opts, "node_cache_mb", DEFAULT_NODE_CACHE_MB as i64)
            .clamp(1, 4096) as usize;
        Self { quant_mode, rerank, rerank_k_mult, node_cache_mb }
    }

    #[inline]
    pub fn is_sq8(self) -> bool { self.quant_mode == QUANT_SQ8 }
    #[inline]
    pub fn cache_budget_bytes(self) -> usize { self.node_cache_mb.saturating_mul(1024 * 1024) }
}

/// Build the 5-byte prefix for all `TAG_SQ8` records of `index_oid`.
#[inline]
pub fn sq8_prefix(index_oid: Oid) -> [u8; 5] {
    let p = index_key::index_prefix(index_oid);
    [p[0], p[1], p[2], p[3], TAG_SQ8]
}

/// Build the 13-byte stack key `idx_prefix || b'Q' || rowid_be`.
#[inline]
pub fn sq8_key(index_oid: Oid, rowid: u64) -> [u8; 13] {
    let p = index_key::index_prefix(index_oid);
    let r = rowid.to_be_bytes();
    [p[0], p[1], p[2], p[3], TAG_SQ8, r[0], r[1], r[2], r[3], r[4], r[5], r[6], r[7]]
}

/// Decoded header fields shared between `TAG_META` v1 and v2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodedHnswMeta {
    pub version: u8,
    pub m: u32,
    pub ef_construction: u32,
    pub metric: u8,
    pub entry_point: Option<u64>,
    pub max_level: u32,
    pub count: u64,
    pub rng_state: u64,
    pub quant_mode: u8,
    pub dim: u32,
}

impl DecodedHnswMeta {
    /// Encode as v1 (39 bytes) when `quant_mode == QUANT_NONE`, or v2 (44 bytes) otherwise.
    pub fn encode(&self) -> Vec<u8> {
        let is_v2 = self.quant_mode != QUANT_NONE;
        let mut buf = Vec::with_capacity(if is_v2 { META_V2_LEN } else { META_V1_LEN });
        buf.push(if is_v2 { META_VERSION_V2 } else { META_VERSION_V1 });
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
        if is_v2 {
            buf.push(self.quant_mode);
            buf.extend_from_slice(&self.dim.to_le_bytes());
        }
        buf
    }

    /// Decode either `TAG_META` v1 (39 bytes) or v2 (44 bytes).
    pub fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < META_V1_LEN {
            return Err(PgError::internal("corrupt HNSW metadata"));
        }
        let version = buf[0];
        let (quant_mode, dim) = match version {
            META_VERSION_V1 if buf.len() == META_V1_LEN => (QUANT_NONE, 0),
            META_VERSION_V2 if buf.len() == META_V2_LEN => {
                let qm = buf[39];
                if qm != QUANT_NONE && qm != QUANT_SQ8 {
                    return Err(PgError::internal(format!("unsupported HNSW quantization mode {qm}")));
                }
                let dim = u32::from_le_bytes([buf[40], buf[41], buf[42], buf[43]]);
                (qm, dim)
            }
            _ => return Err(PgError::internal("corrupt HNSW metadata")),
        };
        let (has_ep, ep) = (buf[10] != 0, u64::from_le_bytes([buf[11], buf[12], buf[13], buf[14], buf[15], buf[16], buf[17], buf[18]]));
        Ok(Self {
            version,
            m: u32::from_le_bytes([buf[1], buf[2], buf[3], buf[4]]),
            ef_construction: u32::from_le_bytes([buf[5], buf[6], buf[7], buf[8]]),
            metric: buf[9],
            entry_point: has_ep.then_some(ep),
            max_level: u32::from_le_bytes([buf[19], buf[20], buf[21], buf[22]]),
            count: u64::from_le_bytes([buf[23], buf[24], buf[25], buf[26], buf[27], buf[28], buf[29], buf[30]]),
            rng_state: u64::from_le_bytes([buf[31], buf[32], buf[33], buf[34], buf[35], buf[36], buf[37], buf[38]]),
            quant_mode,
            dim,
        })
    }
}

/// Extensible vector quantizer trait (`Sq8Quantizer` today; `QUANT_PQ_RESERVED = 2` for PQ).
pub trait Quantizer {
    /// Stored metadata quantization mode identifier.
    fn mode(&self) -> u8;
    /// Quantize a dense `f32` vector to compact bytes.
    fn encode(&self, vec: &[f32]) -> Vec<u8>;
    /// Compute approximate distance (lower is closer) between two quantized vectors.
    fn distance(&self, metric: VectorMetric, a: &[u8], b: &[u8]) -> Result<f64>;
}

/// 8-bit scalar quantizer backed by `pgarbor_types::contrib::hybrid_search`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Sq8Quantizer;

impl Quantizer for Sq8Quantizer {
    #[inline]
    fn mode(&self) -> u8 {
        QUANT_SQ8
    }

    #[inline]
    fn encode(&self, vec: &[f32]) -> Vec<u8> {
        sq8_quantize(vec)
    }

    #[inline]
    fn distance(&self, metric: VectorMetric, a: &[u8], b: &[u8]) -> Result<f64> {
        match metric {
            VectorMetric::L2 => sq8_l2_sq(a, b),
            VectorMetric::Cosine => sq8_cosine(a, b),
            VectorMetric::InnerProduct => sq8_ip(a, b),
            _ => Err(PgError::unimplemented(
                "VECTOR-SQ8-METRIC",
                format!("SQ8 quantization does not support distance metric {metric:?}"),
            )),
        }
    }
}

/// Quantize a dense `f32` vector to SQ8 bytes when `metric` supports SQ8 scoring and all elements
/// are finite.
pub fn encode_sq8_if_supported(metric: VectorMetric, vec: &[f32]) -> Option<Vec<u8>> {
    if vec.is_empty()
        || !matches!(metric, VectorMetric::L2 | VectorMetric::Cosine | VectorMetric::InnerProduct)
        || !vec.iter().all(|v| v.is_finite())
    {
        return None;
    }
    Some(Sq8Quantizer.encode(vec))
}

/// Exact `f32` distance used during optional reranking (lower is closer).
pub fn exact_f32_distance(metric: VectorMetric, a: &[f32], b: &[f32]) -> f64 {
    let n = a.len().min(b.len());
    match metric {
        VectorMetric::L2 => {
            let sum: f64 = (0..n).map(|i| { let d = f64::from(a[i]) - f64::from(b[i]); d * d }).sum();
            if sum.is_finite() { sum } else { f64::INFINITY }
        }
        VectorMetric::InnerProduct => {
            let dot: f64 = (0..n).map(|i| f64::from(a[i]) * f64::from(b[i])).sum();
            if dot.is_nan() { f64::INFINITY } else { -dot }
        }
        VectorMetric::Cosine => {
            let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
            for i in 0..n {
                let (xa, xb) = (f64::from(a[i]), f64::from(b[i]));
                dot += xa * xb; na += xa * xa; nb += xb * xb;
            }
            let denom = (na * nb).sqrt();
            if denom > 0.0 && denom.is_finite() { 1.0 - (dot / denom).clamp(-1.0, 1.0) } else { 1.0 }
        }
        VectorMetric::L1 => {
            let sum: f64 = (0..n).map(|i| (f64::from(a[i]) - f64::from(b[i])).abs()).sum();
            if sum.is_finite() { sum } else { f64::INFINITY }
        }
        _ => f64::INFINITY,
    }
}

#[derive(Clone, Copy, Debug)]
struct MinCand { dist: f64, id: u64 }
impl PartialEq for MinCand {
    fn eq(&self, other: &Self) -> bool { self.dist.to_bits() == other.dist.to_bits() && self.id == other.id }
}
impl Eq for MinCand {}
impl PartialOrd for MinCand {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}
impl Ord for MinCand {
    fn cmp(&self, other: &Self) -> Ordering { other.dist.total_cmp(&self.dist).then_with(|| other.id.cmp(&self.id)) }
}

/// Read SQ8 bytes for `(idx_oid, rowid)` from any `KvRead` store (MVCC-snapshot aware).
pub fn load_sq8_bytes<K: KvRead + ?Sized>(kv: &K, idx_oid: Oid, rowid: u64) -> Result<Option<Vec<u8>>> {
    kv.get(&sq8_key(idx_oid, rowid))
}

type NodePayload = (Vec<u8>, Vec<Vec<u64>>);

/// Search parameters for [`beam_search_quantized`].
#[derive(Clone, Copy, Debug)]
pub struct QuantizedSearchParams<'a> {
    pub idx_oid: Oid,
    pub metric: VectorMetric,
    pub entry_point: u64,
    pub max_level: u32,
    pub query_vec: &'a [f32],
    pub ef: usize,
}

/// Run disk-backed greedy descent + layer-0 beam search using quantized distance scoring.
///
/// `load_node` returns `(quantized_bytes, neighbor_layers)` for a rowid under the caller's MVCC
/// snapshot; results are cached in `cache` within its byte budget.
pub fn beam_search_quantized<Q, F>(
    quantizer: &Q,
    params: QuantizedSearchParams<'_>,
    cache: &mut DiskHnswNodeCache,
    mut load_node: F,
) -> Result<Vec<(f64, u64)>>
where
    Q: Quantizer,
    F: FnMut(u64) -> Result<Option<NodePayload>>,
{
    let QuantizedSearchParams { idx_oid, metric, entry_point, max_level, query_vec, ef } = params;
    let q_query = quantizer.encode(query_vec);
    let mut fetch_node = |rowid: u64| -> Result<Option<NodePayload>> {
        if let Some(hit) = cache.get(idx_oid, rowid) {
            return Ok(Some((hit.qbytes.clone(), hit.neighbors.clone())));
        }
        let Some((qb, nbs)) = load_node(rowid)? else {
            return Ok(None);
        };
        cache.insert(idx_oid, rowid, CachedDiskNode::new(qb.clone(), nbs.clone()));
        Ok(Some((qb, nbs)))
    };

    let Some((ep_q, ep_nbs)) = fetch_node(entry_point)? else {
        return Ok(Vec::new());
    };
    let mut cur_id = entry_point;
    let mut cur_dist = quantizer.distance(metric, &q_query, &ep_q)?;
    let mut cur_nbs = ep_nbs;

    for lc in (1..=max_level).rev() {
        let layer = lc as usize;
        while let Some(nbs) = cur_nbs.get(layer) {
            let nbs_copy = nbs.clone();
            let mut improved = false;
            for nb_id in nbs_copy {
                let Some((nb_q, nb_nbs)) = fetch_node(nb_id)? else {
                    continue;
                };
                let d = quantizer.distance(metric, &q_query, &nb_q)?;
                if d < cur_dist {
                    cur_dist = d;
                    cur_id = nb_id;
                    cur_nbs = nb_nbs;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }

    let mut visited: HashSet<u64> = HashSet::with_capacity(ef.saturating_mul(2));
    let mut candidates: BinaryHeap<MinCand> = BinaryHeap::new();
    let mut results: Vec<(f64, u64)> = Vec::with_capacity(ef);
    visited.insert(cur_id);
    candidates.push(MinCand { dist: cur_dist, id: cur_id });

    while results.len() < ef {
        let Some(cur) = candidates.pop() else {
            break;
        };
        results.push((cur.dist, cur.id));
        let Some((_, nbs)) = fetch_node(cur.id)? else {
            continue;
        };
        let Some(l0) = nbs.first() else {
            continue;
        };
        for &nb_id in l0 {
            if !visited.insert(nb_id) {
                continue;
            }
            let Some((nb_q, _)) = fetch_node(nb_id)? else {
                continue;
            };
            let d = quantizer.distance(metric, &q_query, &nb_q)?;
            candidates.push(MinCand { dist: d, id: nb_id });
        }
    }
    results.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(results)
}

/// Rerank quantized candidates with exact `f32` vectors loaded via `load_exact`.
pub fn rerank_candidates<F>(
    metric: VectorMetric,
    query_vec: &[f32],
    candidates: &[(f64, u64)],
    limit: usize,
    mut load_exact: F,
) -> Result<Vec<(f64, u64)>>
where
    F: FnMut(u64) -> Result<Option<Vec<f32>>>,
{
    let mut scored = Vec::with_capacity(candidates.len().min(limit));
    for &(_, rowid) in candidates.iter().take(limit) {
        if let Some(exact) = load_exact(rowid)? {
            let d = exact_f32_distance(metric, query_vec, &exact);
            scored.push((d, rowid));
        }
    }
    scored.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(scored)
}

#[cfg(test)]
#[path = "vector_sq8_tests.rs"]
mod tests;
