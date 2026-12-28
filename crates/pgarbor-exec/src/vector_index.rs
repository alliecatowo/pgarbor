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
    decode_f32_bytes, decode_index_vector, dense_cosine_distance, dense_dot, dense_l1,
    dense_l2_squared, encode_f32_bytes,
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
    }
}

fn metric_distance(metric: VectorMetric, a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() {
        return f64::INFINITY;
    }
    let d = match metric {
        VectorMetric::L2 => dense_l2_squared(a, b),
        VectorMetric::Cosine => dense_cosine_distance(a, b),
        VectorMetric::InnerProduct => -dense_dot(a, b),
        VectorMetric::L1 => dense_l1(a, b),
    };
    if d.is_nan() { f64::INFINITY } else { d }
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
    vec: Vec<f32>,
    neighbors: Vec<Vec<u64>>,
}

impl HnswNode {
    fn encode(&self) -> Vec<u8> {
        let vec_bytes = encode_f32_bytes(&self.vec);
        let mut buf = Vec::with_capacity(8 + vec_bytes.len() + self.neighbors.len() * 16);
        buf.extend_from_slice(&self.level.to_le_bytes());
        buf.extend_from_slice(&vec_bytes);
        buf.extend_from_slice(&(self.neighbors.len() as u32).to_le_bytes());
        for layer in &self.neighbors {
            buf.extend_from_slice(&(layer.len() as u32).to_le_bytes());
            for &id in layer {
                buf.extend_from_slice(&id.to_le_bytes());
            }
        }
        buf
    }

    fn decode(buf: &[u8]) -> Result<Self> {
        if buf.len() < 8 {
            return Err(PgError::internal("corrupt HNSW node"));
        }
        let level = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let dim = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]) as usize;
        let vec_end = 8usize
            .checked_add(dim.checked_mul(4).ok_or_else(|| PgError::internal("HNSW node dim overflow"))?)
            .ok_or_else(|| PgError::internal("HNSW node size overflow"))?;
        if buf.len() < vec_end + 4 {
            return Err(PgError::internal("truncated HNSW node"));
        }
        let vec = decode_f32_bytes(&buf[4..vec_end])?;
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
        Ok(Self { level, vec, neighbors })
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
    vec: Vec<f32>,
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

fn load_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64) -> Result<Option<HnswNode>> {
    match ex.txn().get(&node_key(idx_oid, rowid))? {
        Some(bytes) => Ok(Some(HnswNode::decode(&bytes)?)),
        None => Ok(None),
    }
}

fn save_hnsw_node(ex: &mut Executor, idx_oid: Oid, rowid: u64, node: &HnswNode) -> Result<()> {
    ex.txn().put(&node_key(idx_oid, rowid), &node.encode())
}

fn extract_row_vector(ex: &mut Executor, idx: &IndexDesc, row: &[Datum]) -> Result<Option<Vec<f32>>> {
    if !index_key::row_in_index(ex, idx, row)? {
        return Ok(None);
    }
    let vals = index_key::index_values(ex, idx, row)?;
    let Some(val) = vals.first() else {
        return Ok(None);
    };
    match val {
        Datum::Null => Ok(None),
        Datum::Text(s) => Ok(Some(decode_index_vector(s)?)),
        _ => Err(PgError::internal("vector index key is not a vector value")),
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
    query: &[f32],
    mut cur_id: u64,
    mut cur_dist: f64,
    mut cur_vec: Vec<f32>,
    layer: usize,
) -> Result<(u64, f64, Vec<f32>)> {
    loop {
        let Some(cur_node) = load_hnsw_node(ex, idx_oid, cur_id)? else {
            break;
        };
        let Some(neighbors) = cur_node.neighbors.get(layer) else {
            break;
        };
        let mut improved = false;
        for &nb_id in neighbors {
            let Some(nb_node) = load_hnsw_node(ex, idx_oid, nb_id)? else {
                continue;
            };
            let d = metric_distance(metric, query, &nb_node.vec);
            if d < cur_dist {
                cur_dist = d;
                cur_id = nb_id;
                cur_vec = nb_node.vec;
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    Ok((cur_id, cur_dist, cur_vec))
}

/// Beam search at `layer`, returning up to `ef` nearest `(dist, rowid)` sorted ascending
/// alongside the vectors for those surviving candidates.
fn hnsw_search_layer(
    ex: &mut Executor,
    idx_oid: Oid,
    metric: VectorMetric,
    query: &[f32],
    entry_id: u64,
    entry_dist: f64,
    entry_vec: Vec<f32>,
    ef: usize,
    layer: usize,
) -> Result<(Vec<(f64, u64)>, HashMap<u64, Vec<f32>>)> {
    let ef = ef.max(1);
    let mut visited: HashSet<u64> = HashSet::new();
    let mut candidates: BinaryHeap<MinDist> = BinaryHeap::new();
    let mut results: BinaryHeap<ResultCandidate> = BinaryHeap::new();

    visited.insert(entry_id);
    candidates.push(MinDist { dist: entry_dist, id: entry_id });
    results.push(ResultCandidate { dist: entry_dist, id: entry_id, vec: entry_vec });

    while let Some(cur) = candidates.pop() {
        let worst = results.peek().map_or(f64::INFINITY, |w| w.dist);
        if cur.dist > worst && results.len() >= ef {
            break;
        }
        let Some(node) = load_hnsw_node(ex, idx_oid, cur.id)? else {
            continue;
        };
        let Some(neighbors) = node.neighbors.get(layer) else {
            continue;
        };
        for &nb_id in neighbors {
            if !visited.insert(nb_id) {
                continue;
            }
            let Some(nb_node) = load_hnsw_node(ex, idx_oid, nb_id)? else {
                continue;
            };
            let d = metric_distance(metric, query, &nb_node.vec);
            let worst = results.peek().map_or(f64::INFINITY, |w| w.dist);
            if results.len() < ef || d < worst {
                candidates.push(MinDist { dist: d, id: nb_id });
                results.push(ResultCandidate { dist: d, id: nb_id, vec: nb_node.vec });
                if results.len() > ef {
                    results.pop();
                }
            }
        }
    }

    let mut out: Vec<(f64, u64)> = Vec::with_capacity(results.len());
    let mut vecs: HashMap<u64, Vec<f32>> = HashMap::with_capacity(results.len());
    for r in results {
        out.push((r.dist, r.id));
        vecs.insert(r.id, r.vec);
    }
    out.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok((out, vecs))
}

/// HNSW Algorithm 4 (`SELECT-NEIGHBORS-HEURISTIC` with `keepPrunedConnections = true`),
/// matching `pgvector`'s `SelectNeighbors` / `CheckElementCloser`.
///
/// Accepts candidate `e` iff for every already-selected neighbor `r`, `dist(e, r) > dist(q, e)`
/// (ties are pushed to `discarded` so diverse directions are prioritized). Any remaining slots
/// up to `max_m` are filled from `discarded` in ascending distance order.
fn select_neighbors_heuristic(
    metric: VectorMetric,
    mut candidates: Vec<(f64, u64)>,
    max_m: usize,
    vecs: &HashMap<u64, Vec<f32>>,
    extra: Option<(u64, &[f32])>,
) -> Vec<u64> {
    if max_m == 0 || candidates.is_empty() {
        return Vec::new();
    }
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    if candidates.len() <= max_m {
        return candidates.into_iter().map(|(_, id)| id).collect();
    }

    let lookup = |id: u64| -> Option<&[f32]> {
        if let Some((eid, ev)) = extra {
            if id == eid {
                return Some(ev);
            }
        }
        vecs.get(&id).map(Vec::as_slice)
    };

    let mut selected: Vec<(u64, &[f32])> = Vec::with_capacity(max_m);
    let mut discarded: Vec<u64> = Vec::new();

    for (d_qe, e_id) in candidates {
        if selected.len() >= max_m {
            break;
        }
        let Some(e_vec) = lookup(e_id) else {
            continue;
        };
        // Match pgvector CheckElementCloser: reject e if any r in selected has dist(e, r) <= dist(q, e).
        let is_closer = selected
            .iter()
            .all(|&(_, r_vec)| metric_distance(metric, e_vec, r_vec) > d_qe);
        if is_closer {
            selected.push((e_id, e_vec));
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

fn hnsw_insert_vec(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rowid: u64,
    vec: Vec<f32>,
) -> Result<()> {
    // Idempotent overwrite if rowid already exists in the graph.
    if load_hnsw_node(ex, idx_oid, rowid)?.is_some() {
        hnsw_delete_id(ex, idx_oid, info, rowid)?;
    }
    let mut meta = load_hnsw_meta(ex, idx_oid, info)?;
    let level = random_level(meta.m as usize, &mut meta.rng_state);
    let m = meta.m as usize;
    let m0 = m.saturating_mul(2);
    let ef_c = meta.ef_construction as usize;

    let Some(ep_id) = meta.entry_point else {
        let node = HnswNode { level, vec, neighbors: vec![Vec::new(); (level as usize) + 1] };
        save_hnsw_node(ex, idx_oid, rowid, &node)?;
        meta.entry_point = Some(rowid);
        meta.max_level = level;
        meta.count = 1;
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(());
    };

    let Some(ep_node) = load_hnsw_node(ex, idx_oid, ep_id)? else {
        let node = HnswNode { level, vec, neighbors: vec![Vec::new(); (level as usize) + 1] };
        save_hnsw_node(ex, idx_oid, rowid, &node)?;
        meta.entry_point = Some(rowid);
        meta.max_level = level;
        meta.count = 1;
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(());
    };

    let mut cur_id = ep_id;
    let mut cur_dist = metric_distance(info.metric, &vec, &ep_node.vec);
    let mut cur_vec = ep_node.vec;

    // Phase 1: greedy descent on upper layers above `level`.
    if meta.max_level > level {
        for lc in ((level + 1)..=meta.max_level).rev() {
            let (next_id, next_dist, next_vec) = hnsw_search_layer_greedy(
                ex,
                idx_oid,
                info.metric,
                &vec,
                cur_id,
                cur_dist,
                cur_vec,
                lc as usize,
            )?;
            cur_id = next_id;
            cur_dist = next_dist;
            cur_vec = next_vec;
        }
    }

    // Phase 2: beam search and connect on layers `min(level, max_level)` down to 0.
    let mut new_neighbors: Vec<Vec<u64>> = vec![Vec::new(); (level as usize) + 1];
    let top_connect = level.min(meta.max_level);
    for lc in (0..=top_connect).rev() {
        let layer = lc as usize;
        let max_m = if layer == 0 { m0 } else { m };
        let (cands, mut vec_cache) = hnsw_search_layer(
            ex,
            idx_oid,
            info.metric,
            &vec,
            cur_id,
            cur_dist,
            cur_vec,
            ef_c,
            layer,
        )?;
        if let Some(&(d, id)) = cands.first() {
            cur_id = id;
            cur_dist = d;
            cur_vec = vec_cache.get(&id).cloned().unwrap_or_default();
        } else {
            cur_vec = Vec::new();
        }
        let chosen = select_neighbors_heuristic(info.metric, cands, max_m, &vec_cache, None);
        new_neighbors[layer] = chosen.clone();

        for nb_id in chosen {
            let Some(mut nb_node) = load_hnsw_node(ex, idx_oid, nb_id)? else {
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
                        scored.push((metric_distance(info.metric, &nb_node.vec, &vec), other_id));
                    } else if let Some(other_vec) = vec_cache.get(&other_id) {
                        scored.push((metric_distance(info.metric, &nb_node.vec, other_vec), other_id));
                    } else if let Some(other_node) = load_hnsw_node(ex, idx_oid, other_id)? {
                        let d = metric_distance(info.metric, &nb_node.vec, &other_node.vec);
                        vec_cache.insert(other_id, other_node.vec);
                        scored.push((d, other_id));
                    }
                }
                nb_node.neighbors[layer] = select_neighbors_heuristic(
                    info.metric,
                    scored,
                    max_m,
                    &vec_cache,
                    Some((rowid, &vec)),
                );
            }
            save_hnsw_node(ex, idx_oid, nb_id, &nb_node)?;
        }
    }

    let node = HnswNode { level, vec, neighbors: new_neighbors };
    save_hnsw_node(ex, idx_oid, rowid, &node)?;

    if level > meta.max_level {
        meta.entry_point = Some(rowid);
        meta.max_level = level;
    }
    meta.count = meta.count.saturating_add(1);
    save_hnsw_meta(ex, idx_oid, &meta)
}

fn hnsw_delete_id(ex: &mut Executor, idx_oid: Oid, info: VectorIndexInfo, rowid: u64) -> Result<()> {
    let Some(node) = load_hnsw_node(ex, idx_oid, rowid)? else {
        return Ok(());
    };
    for (layer, nbs) in node.neighbors.iter().enumerate() {
        for &nb_id in nbs {
            if nb_id == rowid {
                continue;
            }
            if let Some(mut nb_node) = load_hnsw_node(ex, idx_oid, nb_id)? {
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
                    let n = HnswNode::decode(v)?;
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
    query: Vec<f32>,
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
        let Some(meta_bytes) = ex.txn().get(&meta_key(self.idx_oid))? else {
            self.exhausted = true;
            return Ok(());
        };
        let meta = HnswMeta::decode(&meta_bytes)?;
        let Some(ep_id) = meta.entry_point else {
            self.exhausted = true;
            return Ok(());
        };
        let Some(ep_node) = load_hnsw_node(ex, self.idx_oid, ep_id)? else {
            self.exhausted = true;
            return Ok(());
        };
        let mut cur_id = ep_id;
        let mut cur_dist = metric_distance(self.metric, &self.query, &ep_node.vec);
        let mut cur_vec = ep_node.vec;
        for lc in (1..=meta.max_level).rev() {
            let (next_id, next_dist, next_vec) = hnsw_search_layer_greedy(
                ex,
                self.idx_oid,
                self.metric,
                &self.query,
                cur_id,
                cur_dist,
                cur_vec,
                lc as usize,
            )?;
            cur_id = next_id;
            cur_dist = next_dist;
            cur_vec = next_vec;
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
            let Some(node) = load_hnsw_node(ex, self.idx_oid, cur.id)? else {
                continue;
            };
            if let Some(neighbors) = node.neighbors.first() {
                for &nb_id in neighbors {
                    if !self.visited.insert(nb_id) {
                        continue;
                    }
                    let Some(nb_node) = load_hnsw_node(ex, self.idx_oid, nb_id)? else {
                        continue;
                    };
                    let d = metric_distance(self.metric, &self.query, &nb_node.vec);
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

fn nearest_centroid(metric: VectorMetric, centroids: &[Vec<f32>], vec: &[f32]) -> u32 {
    let mut best_id = 0u32;
    let mut best_dist = f64::INFINITY;
    for (i, c) in centroids.iter().enumerate() {
        let d = metric_distance(metric, vec, c);
        if d < best_dist {
            best_dist = d;
            best_id = i as u32;
        }
    }
    best_id
}

fn load_centroids(ex: &mut Executor, idx_oid: Oid, n_lists: u32) -> Result<Vec<Vec<f32>>> {
    let mut centroids = Vec::with_capacity(n_lists as usize);
    for i in 0..n_lists {
        if let Some(bytes) = ex.txn().get(&centroid_key(idx_oid, i))? {
            centroids.push(decode_f32_bytes(&bytes)?);
        }
    }
    Ok(centroids)
}

fn ivfflat_insert_vec(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rowid: u64,
    vec: Vec<f32>,
) -> Result<()> {
    // Idempotent replace if already indexed.
    ivfflat_delete_id(ex, idx_oid, rowid)?;
    let Some(mut meta) = load_ivfflat_meta(ex, idx_oid)? else {
        let meta = IvfflatMeta {
            lists: info.lists as u32,
            metric: metric_to_u8(info.metric),
            n_lists: 1,
            count: 1,
        };
        ex.txn().put(&centroid_key(idx_oid, 0), &encode_f32_bytes(&vec))?;
        ex.txn().put(&list_entry_key(idx_oid, 0, rowid), &encode_f32_bytes(&vec))?;
        ex.txn().put(&rev_key(idx_oid, rowid), &0u32.to_be_bytes())?;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        return Ok(());
    };
    let centroids = load_centroids(ex, idx_oid, meta.n_lists)?;
    let list_id = if centroids.is_empty() {
        ex.txn().put(&centroid_key(idx_oid, 0), &encode_f32_bytes(&vec))?;
        meta.n_lists = 1;
        0
    } else {
        nearest_centroid(info.metric, &centroids, &vec)
    };
    ex.txn().put(&list_entry_key(idx_oid, list_id, rowid), &encode_f32_bytes(&vec))?;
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
    rows: &[(u64, Vec<f32>)],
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
    let dim = rows[0].1.len();
    let k = info.lists.min(rows.len()).max(1);
    let mut rng = 0xD1B5_4A32_D192_ED03u64;

    // Deterministic k-means++ centroid seeding.
    let mut centroids: Vec<Vec<f32>> = Vec::with_capacity(k);
    let first = (next_rand_u64(&mut rng) as usize) % rows.len();
    centroids.push(rows[first].1.clone());
    while centroids.len() < k {
        let mut dists = Vec::with_capacity(rows.len());
        let mut total = 0.0f64;
        for (_, v) in rows {
            let mut min_d = f64::INFINITY;
            for c in &centroids {
                let d = metric_distance(info.metric, v, c);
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

    // Lloyd iterations.
    let mut assign = vec![0u32; rows.len()];
    for _ in 0..MAX_LLOYD_ITERS {
        let mut changed = false;
        let mut sums = vec![vec![0.0f64; dim]; k];
        let mut counts = vec![0usize; k];
        for (i, (_, v)) in rows.iter().enumerate() {
            if v.len() != dim {
                continue;
            }
            let cid = nearest_centroid(info.metric, &centroids, v);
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
                for (dst, &s) in centroids[c].iter_mut().zip(sums[c].iter()) {
                    *dst = (s * inv) as f32;
                }
            }
        }
        if !changed {
            break;
        }
    }

    for (i, c) in centroids.iter().enumerate() {
        ex.txn().put(&centroid_key(idx_oid, i as u32), &encode_f32_bytes(c))?;
    }
    for (i, &(rowid, ref v)) in rows.iter().enumerate() {
        let list_id = assign[i];
        ex.txn().put(&list_entry_key(idx_oid, list_id, rowid), &encode_f32_bytes(v))?;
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

    let centroids = load_centroids(ex, idx_oid, meta.n_lists)?;
    let mut ranked: Vec<(f64, u32)> = centroids
        .iter()
        .enumerate()
        .map(|(i, c)| (metric_distance(info.metric, query, c), i as u32))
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
                    let vec = decode_f32_bytes(v)?;
                    found.push((metric_distance(info.metric, query, &vec), rowid));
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
    let Some(vec) = extract_row_vector(ex, idx, row)? else {
        return Ok(());
    };
    match vi.am {
        VectorAm::Hnsw => hnsw_insert_vec(ex, idx.oid, vi, rowid, vec),
        VectorAm::Ivfflat => ivfflat_insert_vec(ex, idx.oid, vi, rowid, vec),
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
    let old_v = extract_row_vector(ex, idx, old_row)?;
    let new_v = extract_row_vector(ex, idx, new_row)?;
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
    let mut rows: Vec<(u64, Vec<f32>)> = Vec::new();
    let mut ticks = 0u32;
    while let Some((rowid, row)) = cursor.next(ex, td, None)? {
        ex.tick(&mut ticks)?;
        if let Some(vec) = extract_row_vector(ex, idx, &row)? {
            rows.push((rowid, vec));
        }
    }
    match vi.am {
        VectorAm::Hnsw => {
            let meta = HnswMeta::new(vi);
            save_hnsw_meta(ex, idx.oid, &meta)?;
            for (rowid, vec) in rows.iter() {
                ex.tick(&mut ticks)?;
                hnsw_insert_vec(ex, idx.oid, vi, *rowid, vec.clone())?;
            }
            Ok(rows.len() as u64)
        }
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
        Datum::Text(s) => Ok(Some(decode_index_vector(&s)?)),
        _ => Ok(None),
    }
}
