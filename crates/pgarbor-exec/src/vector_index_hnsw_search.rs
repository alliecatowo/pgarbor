//! `HnswSearch` state, initialization, SQ8 node caching, and beam expansion.

use std::collections::{BinaryHeap, HashMap};
use std::sync::{Arc, PoisonError};

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::{Oid, Result};
use pgarbor_types::contrib::vector::decode_f32_bytes;

use super::cache::{acquire_cached_hnsw_graph, sq8_snapshot_scope, CachedHnswGraph};
use super::codec::{elem_from_query_f32, meta_key, metric_to_u8, node_key_stack, Elem, SPARSE_ELEM_TAG};
use super::hnsw_mem::MinDistIdx;
use super::meta::{HnswMeta, MinDist};
use super::query::{
    bitset_test_and_set, decode_neighbor_ids, raw_layer_neighbors, split_hnsw_node_raw,
    FastU64Set, PreparedQuery,
};
use super::{Executor, IterativeScan, VectorIndexInfo, DEFAULT_HNSW_EF_SEARCH, MAX_SCAN_TUPLES};

/// Stateful HNSW search supporting `hnsw.ef_search` and `hnsw.iterative_scan`
/// (`off` / `relaxed_order` / `strict_order`).
///
/// Uses a bounded, snapshot-keyed, 100% invalidation-exact in-process CSR graph cache when safe
/// (core `Txn` snapshot present, no `LaterCatalog`, non-`SERIALIZABLE` isolation, and zero
/// uncommitted overlay writes overlapping the index keyspace). Falls back cleanly to a zero-alloc
/// uncached KV search path otherwise.
pub struct HnswSearch {
    pub(super) idx_oid: Oid,
    pub(super) metric: VectorMetric,
    pub(super) query: Result<PreparedQuery>,
    pub(super) mode: IterativeScan,
    pub(super) ef: usize,
    pub(super) quant: crate::vector_sq8::HnswQuantOptions,
    pub(super) sq8_query: Option<Vec<u8>>,
    pub(super) sq8_cache: Option<crate::vector_sq8::DiskHnswNodeCache>,
    pub(super) sq8_cache_scope: Option<crate::vector_sq8::DiskNodeCacheScope>,
    pub(super) pending_reranked: BinaryHeap<MinDist>,
    pub(super) sq8_watermark: Option<f64>,
    pub(super) sq8_expanded: usize,
    /// Immutable snapshot graph when served from `HNSW_CACHE`.
    pub(super) cached_graph: Option<Arc<CachedHnswGraph>>,
    pub(super) cached_visited: Vec<u64>,
    pub(super) cached_emitted: Vec<u64>,
    pub(super) cached_candidates: BinaryHeap<MinDistIdx>,
    /// Uncached fallback state (used for dirty overlays, SSI, `LaterCatalog`, or non-core KV).
    pub(super) emitted: FastU64Set,
    pub(super) visited: FastU64Set,
    pub(super) candidates: BinaryHeap<MinDist>,
    pub(super) node_l0_cache: HashMap<u64, Vec<u64>>,
    pub(super) initialized: bool,
    pub(super) exhausted: bool,
    pub(super) scanned: usize,
}


pub(super) struct LoadedSq8 {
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

    pub(super) fn init(&mut self, ex: &mut Executor) -> Result<()> {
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

    pub(super) fn sq8_cache_get_qbytes(&mut self, rowid: u64) -> Option<Vec<u8>> {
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

    pub(super) fn sq8_cache_get_l0(&mut self, rowid: u64) -> Option<Vec<u64>> {
        if let Some(key) = self.sq8_cache_key(rowid) {
            return crate::vector_sq8::global_disk_node_cache()
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_l0(key);
        }
        let key = self.sq8_local_key(rowid);
        self.sq8_cache.as_mut()?.get_l0(key)
    }

    pub(super) fn sq8_cache_put_l0(&mut self, rowid: u64, l0: Vec<u64>) {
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
    pub(super) fn load_or_encode_sq8_bytes(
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
    pub(super) fn expand_sq8_beam(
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

    pub(super) fn drain_pending_sq8(&mut self, emitted_batch: &mut Vec<u64>, target: usize) {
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

}
