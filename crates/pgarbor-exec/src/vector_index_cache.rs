//! Snapshot-keyed in-process CSR HNSW graph cache and SQ8 snapshot scoping.

use std::cmp::Ordering;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{BranchId, CommitSeq, Oid, PageId, Result};
use pgarbor_core::types::IsolationLevel;
use pgarbor_core::Engine;

use super::codec::{metric_to_u8, Elem};
use super::hnsw_mem::{MaxDistIdx, MinDistIdx, METRIC_COSINE, METRIC_IP, METRIC_L2};
use super::query::{bitset_test_and_set, PreparedQuery};
use super::simd::{fast_dot_f32, fast_l1_f32, fast_l2_sq_f32};
use super::{index_key, Executor};

pub(super) const HNSW_CACHE_MAX_ENTRIES: usize = 16;
pub(super) const HNSW_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;
pub(super) const HNSW_CACHE_MAX_NODES: usize = 500_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct HnswCacheKey {
    pub(super) engine_addr: usize,
    pub(super) branch: BranchId,
    pub(super) db_oid: Oid,
    pub(super) idx_oid: Oid,
    pub(super) metric: u8,
}

pub(super) struct HnswCacheEntry {
    pub(super) engine: Weak<Engine>,
    pub(super) commit_seq: CommitSeq,
    pub(super) root: PageId,
    pub(super) graph: Arc<CachedHnswGraph>,
    pub(super) last_used: u64,
}

pub(super) struct HnswGraphCache {
    pub(super) entries: HashMap<HnswCacheKey, HnswCacheEntry>,
    pub(super) total_bytes: usize,
    pub(super) clock: u64,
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

    pub(super) fn get(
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

    pub(super) fn insert(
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

pub(super) fn hnsw_cache() -> &'static Mutex<HnswGraphCache> {
    static CACHE: OnceLock<Mutex<HnswGraphCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HnswGraphCache::new()))
}

pub(super) struct CachedHnswGraph {
    pub(super) metric: VectorMetric,
    pub(super) entry_idx: usize,
    pub(super) max_level: u32,
    pub(super) rowids: Vec<u64>,
    pub(super) flat_dim: usize,
    pub(super) flat_f32: Vec<f32>,
    pub(super) is_zero: Vec<bool>,
    pub(super) fallback_elems: Vec<Elem>,
    pub(super) l0_offsets: Vec<u32>,
    pub(super) l0_edges: Vec<u32>,
    /// Maps dense node index -> index into `upper_nodes`, or `u32::MAX` if node has level 0.
    pub(super) upper_slot: Vec<u32>,
    /// Upper layers (`layer >= 1`), indexed by `layer - 1`.
    pub(super) upper_nodes: Vec<Vec<Vec<u32>>>,
    pub(super) approx_bytes: usize,
}

#[inline]
pub(super) fn f32_to_ord_key(v: f32) -> u32 {
    let bits = if v == 0.0 { 0.0f32.to_bits() } else { v.to_bits() };
    if (bits & 0x8000_0000) != 0 { !bits } else { bits ^ 0x8000_0000 }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct MinDistF32 {
    pub(super) key: u32,
    pub(super) id: u32,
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
pub(super) struct MaxDistF32 {
    pub(super) key: u32,
    pub(super) id: u32,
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
pub(super) struct HnswSearchScratch {
    pub(super) visited: Vec<u64>,
    pub(super) cands_f32: BinaryHeap<MinDistF32>,
    pub(super) results_f32: BinaryHeap<MaxDistF32>,
    pub(super) cands_f64: BinaryHeap<MinDistIdx>,
    pub(super) results_f64: BinaryHeap<MaxDistIdx>,
    pub(super) out_keys_f32: Vec<(u32, u64)>,
}

thread_local! {
    pub(super) static HNSW_SCRATCH: std::cell::RefCell<HnswSearchScratch> =
        std::cell::RefCell::new(HnswSearchScratch::default());
}

/// Query parameters for [`search_cached_flat_f32`].
#[derive(Clone, Copy)]
pub(super) struct CachedFlatQuery<'a> {
    pub(super) q: &'a [f32],
    pub(super) query_is_zero: bool,
    pub(super) ef: usize,
}

/// Hoisted monomorphized flat `f32` search over a cached CSR HNSW graph: validates query
/// dimension and zero-vector flag once outside the neighbor loop, tracks `worst_key`/`res_len`
/// without redundant heap peeks, and reuses `out_keys` to return a single output `Vec<u64>`.
pub(super) fn search_cached_flat_f32<const M: u8>(
    graph: &CachedHnswGraph,
    query: CachedFlatQuery<'_>,
    vis: &mut [u64],
    cands_f32: &mut BinaryHeap<MinDistF32>,
    results_f32: &mut BinaryHeap<MaxDistF32>,
    out_keys: &mut Vec<(u32, u64)>,
) -> Vec<u64> {
    let CachedFlatQuery { q, query_is_zero, ef } = query;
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
    pub(super) fn dist(&self, query: &PreparedQuery, node_idx: usize) -> f64 {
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
    pub(super) fn l0_neighbors(&self, node_idx: usize) -> &[u32] {
        let s = self.l0_offsets[node_idx] as usize;
        let e = self.l0_offsets[node_idx + 1] as usize;
        &self.l0_edges[s..e]
    }

    #[inline]
    pub(super) fn upper_neighbors(&self, node_idx: usize, layer: usize) -> Option<&[u32]> {
        if layer == 0 {
            return Some(self.l0_neighbors(node_idx));
        }
        let slot = self.upper_slot[node_idx];
        if slot == u32::MAX {
            return None;
        }
        self.upper_nodes[slot as usize].get(layer - 1).map(Vec::as_slice)
    }

}

/// Look up or populate the snapshot-keyed HNSW graph cache iff 100% safe and invalidation-exact.
pub(super) fn acquire_cached_hnsw_graph(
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

pub(super) fn sq8_engines() -> &'static Mutex<HashMap<usize, Weak<Engine>>> {
    static ENGINES: OnceLock<Mutex<HashMap<usize, Weak<Engine>>>> = OnceLock::new();
    ENGINES.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn register_sq8_engine(engine_addr: usize, engine: &Arc<Engine>) {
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
pub(super) fn sq8_snapshot_scope(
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
