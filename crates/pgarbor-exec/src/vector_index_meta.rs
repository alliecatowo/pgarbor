//! HNSW/IVFFlat KV metadata, node serialization, and graph-layer search helpers.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::ops::Bound;

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};
use pgarbor_types::Datum;

use super::codec::{
    decode_text_elem, elem_distance, hnsw_payload_end, mask_trailing_bits, meta_key,
    metric_to_u8, node_key_stack, rand_unit_f64, Elem,
};
use super::query::FastU64Set;
use super::{index_key, kv_scan_vec, Executor, IndexDesc, VectorIndexInfo};

// ---------------------------------------------------------------------------------------------
// Serialization
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) struct HnswMeta {
    pub(super) m: u32,
    pub(super) ef_construction: u32,
    pub(super) metric: u8,
    pub(super) entry_point: Option<u64>,
    pub(super) max_level: u32,
    pub(super) count: u64,
    pub(super) rng_state: u64,
    pub(super) quant_mode: u8,
    pub(super) dim: u32,
}

impl HnswMeta {
    pub(super) fn new(info: VectorIndexInfo) -> Self {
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

    pub(super) fn encode(&self) -> Vec<u8> {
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

    pub(super) fn decode(buf: &[u8]) -> Result<Self> {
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

pub(super) fn metric_from_u8(code: u8) -> VectorMetric {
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
pub(super) struct HnswNode {
    pub(super) level: u32,
    pub(super) elem: Elem,
    pub(super) neighbors: Vec<Vec<u64>>,
}

impl HnswNode {
    pub(super) fn encode(&self) -> Result<Vec<u8>> {
        let payload = self.elem.encode_bytes()?;
        let mut buf = Vec::with_capacity(4 + payload.len() + 4 + self.neighbors.len() * 16);
        buf.extend_from_slice(&self.level.to_le_bytes());
        buf.extend_from_slice(&payload);
        let n_layers = u32::try_from(self.neighbors.len()).map_err(|_| {
            PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "HNSW node layer count exceeds u32 limit")
        })?;
        buf.extend_from_slice(&n_layers.to_le_bytes());
        for layer in &self.neighbors {
            let n_edges = u32::try_from(layer.len()).map_err(|_| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "HNSW node neighbor count exceeds u32 limit")
            })?;
            buf.extend_from_slice(&n_edges.to_le_bytes());
            for &id in layer {
                buf.extend_from_slice(&id.to_le_bytes());
            }
        }
        Ok(buf)
    }

    pub(super) fn decode(buf: &[u8], is_bit: bool) -> Result<Self> {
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
pub(super) struct IvfflatMeta {
    pub(super) lists: u32,
    pub(super) metric: u8,
    pub(super) n_lists: u32,
    pub(super) count: u64,
}

impl IvfflatMeta {
    pub(super) fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(18);
        buf.push(1);
        buf.extend_from_slice(&self.lists.to_le_bytes());
        buf.push(self.metric);
        buf.extend_from_slice(&self.n_lists.to_le_bytes());
        buf.extend_from_slice(&self.count.to_le_bytes());
        buf
    }

    pub(super) fn decode(buf: &[u8]) -> Result<Self> {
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
pub(super) struct MinDist {
    pub(super) dist: f64,
    pub(super) id: u64,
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
pub(super) struct ResultCandidate {
    pub(super) dist: f64,
    pub(super) id: u64,
    pub(super) elem: Elem,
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

pub(super) fn load_hnsw_meta(ex: &mut Executor, idx_oid: Oid, info: VectorIndexInfo) -> Result<HnswMeta> {
    match ex.txn().get(&meta_key(idx_oid))? {
        Some(bytes) => HnswMeta::decode(&bytes),
        None => Ok(HnswMeta::new(info)),
    }
}

pub(super) fn save_hnsw_meta(ex: &mut Executor, idx_oid: Oid, meta: &HnswMeta) -> Result<()> {
    ex.txn().put(&meta_key(idx_oid), &meta.encode())
}

pub(super) fn load_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64, is_bit: bool) -> Result<Option<HnswNode>> {
    match ex.txn().get(&node_key_stack(idx_oid, rowid))? {
        Some(bytes) => Ok(Some(HnswNode::decode(&bytes, is_bit)?)),
        None => Ok(None),
    }
}

pub(super) fn save_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64, node: &HnswNode) -> Result<()> {
    ex.txn().put(&node_key_stack(idx_oid, rowid), &node.encode()?)
}

pub(super) fn extract_row_elem(ex: &mut Executor, idx: &IndexDesc, metric: VectorMetric, row: &[Datum]) -> Result<Option<Elem>> {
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

pub(super) fn clear_prefix(ex: &mut Executor, prefix: &[u8]) -> Result<()> {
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

pub(super) fn random_level(m: usize, rng: &mut u64) -> u32 {
    let m_l = 1.0 / (m.max(2) as f64).ln();
    let u = rand_unit_f64(rng).clamp(1e-12, 1.0);
    (-u.ln() * m_l).floor().min(16.0) as u32
}

/// Entry point for disk-backed HNSW layer search.
pub(super) struct LayerEntryElem {
    pub(super) id: u64,
    pub(super) dist: f64,
    pub(super) elem: Elem,
}

/// Greedy search for the single nearest neighbor at `layer`.
pub(super) fn hnsw_search_layer_greedy(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
    query: &Elem,
    entry: LayerEntryElem,
    layer: usize,
) -> Result<(u64, f64, Elem)> {
    let LayerEntryElem { id: mut cur_id, dist: mut cur_dist, elem: mut cur_elem } = entry;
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
pub(super) type LayerSearchResult = (Vec<(f64, u64)>, HashMap<u64, Elem>);

pub(super) fn hnsw_search_layer(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
    query: &Elem,
    entry: LayerEntryElem,
    ef: usize,
    layer: usize,
) -> Result<LayerSearchResult> {
    let LayerEntryElem { id: entry_id, dist: entry_dist, elem: entry_elem } = entry;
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
pub(super) fn select_neighbors_heuristic_with<'a>(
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

pub(super) fn select_neighbors_heuristic(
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
