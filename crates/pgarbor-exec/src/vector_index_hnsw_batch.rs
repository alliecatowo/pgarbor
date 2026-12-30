//! `HnswSearch` batch-iteration routines (`next_batch_sq8`, `next_batch_cached`, `next_batch`).

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::Result;

use super::cache::{search_cached_flat_f32, CachedFlatQuery, HnswSearchScratch, HNSW_SCRATCH};
use super::codec::node_key_stack;
use super::hnsw_mem::{MaxDistIdx, MinDistIdx, METRIC_COSINE, METRIC_IP, METRIC_L1, METRIC_L2};
use super::hnsw_search::HnswSearch;
use super::meta::MinDist;
use super::query::{
    bitset_test_and_set, decode_neighbor_ids, raw_layer_neighbors, split_hnsw_node_raw,
    PreparedQuery,
};
use super::{Executor, IterativeScan, MAX_SCAN_TUPLES};

impl HnswSearch {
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
                                graph, CachedFlatQuery { q: unit, query_is_zero: *is_zero, ef }, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        (VectorMetric::L2, PreparedQuery::Dense(q)) => {
                            search_cached_flat_f32::<METRIC_L2>(
                                graph, CachedFlatQuery { q, query_is_zero: false, ef }, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        (VectorMetric::InnerProduct, PreparedQuery::Dense(q)) => {
                            search_cached_flat_f32::<METRIC_IP>(
                                graph, CachedFlatQuery { q, query_is_zero: false, ef }, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        (VectorMetric::L1, PreparedQuery::Dense(q)) => {
                            search_cached_flat_f32::<METRIC_L1>(
                                graph, CachedFlatQuery { q, query_is_zero: false, ef }, vis, cands_f32, results_f32, out_keys_f32,
                            )
                        }
                        _ => {
                            search_cached_flat_f32::<METRIC_L2>(
                                graph, CachedFlatQuery { q: &[], query_is_zero: true, ef }, vis, cands_f32, results_f32, out_keys_f32,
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
