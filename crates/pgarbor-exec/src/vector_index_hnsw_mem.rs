//! In-memory vector store and search helpers for bulk HNSW construction.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_types::contrib::vector::dense_dot;

use super::cache::{f32_to_ord_key, MaxDistF32, MinDistF32};
use super::codec::{elem_distance, Elem};
use super::simd::{fast_dot_f32, fast_l1_f32, fast_l2_sq_f32, resolve_dist_fn, F32DistFn};

/// Dense-index in-memory distance evaluator for bulk HNSW construction.
/// For `VectorMetric::Cosine`, pre-normalizes copies into a flat `f32` buffer so each distance
/// check is a single SIMD-friendly dot product while exact original `Elem` values are stored
/// untouched in the final KV flush.
pub(super) struct MemVecStore {
    pub(super) metric: VectorMetric,
    pub(super) elems: Vec<Elem>,
    /// Fixed dimension when all dense rows share the same length (enables flat contiguous layout).
    pub(super) flat_dim: usize,
    /// Flat row-major `f32` buffer (`elems.len() * flat_dim`) when `flat_dim > 0`.
    /// For `Cosine`, rows are unit-normalized (with `is_zero[i] == true` for zero/invalid vectors).
    pub(super) flat_f32: Vec<f32>,
    /// Marks zero/invalid vectors when `metric == Cosine` and `flat_dim > 0`.
    pub(super) is_zero: Vec<bool>,
    /// Resolved distance function pointer for `flat_f32` (hoists feature detection + metric dispatch).
    pub(super) dist_fn: Option<F32DistFn>,
    /// True when all rows fit in the branch-free `f32` distance fast path (no zero vectors for
    /// Cosine, no magnitudes >= 1e15 for L2/IP/L1).
    pub(super) safe_f32: bool,
}

impl MemVecStore {
    pub(super) fn new(metric: VectorMetric, elems: Vec<Elem>) -> Self {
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
    pub(super) fn dist(&self, a: usize, b: usize) -> f64 {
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
pub(super) fn select_neighbors_heuristic_idx(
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
pub(super) struct MinDistIdx {
    pub(super) dist: f64,
    pub(super) id: usize,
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
pub(super) struct MaxDistIdx {
    pub(super) dist: f64,
    pub(super) id: usize,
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
pub(super) fn hnsw_search_layer_greedy_idx(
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

/// Entry point for in-memory `f64` layer search.
#[derive(Clone, Copy)]
pub(super) struct LayerEntryIdx {
    pub(super) query_idx: usize,
    pub(super) entry_id: usize,
    pub(super) entry_dist: f64,
}

/// Reusable scratch buffers for [`hnsw_search_layer_idx`].
pub(super) struct BeamScratchIdx<'a> {
    pub(super) visited: &'a mut [u32],
    pub(super) visit_gen: &'a mut u32,
    pub(super) candidates: &'a mut BinaryHeap<MinDistIdx>,
    pub(super) results: &'a mut BinaryHeap<MaxDistIdx>,
    pub(super) out_cands: &'a mut Vec<(f64, usize)>,
}

/// In-memory beam search at `layer` using generation-stamped `visited` array (O(1), zero hashing).
pub(super) fn hnsw_search_layer_idx(
    store: &MemVecStore,
    neighbors: &[Vec<Vec<usize>>],
    entry: LayerEntryIdx,
    ef: usize,
    layer: usize,
    scratch: BeamScratchIdx<'_>,
) {
    let LayerEntryIdx { query_idx, entry_id, entry_dist } = entry;
    let BeamScratchIdx { visited, visit_gen, candidates, results, out_cands } = scratch;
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

pub(super) const METRIC_L2: u8 = 0;
pub(super) const METRIC_COSINE: u8 = 1;
pub(super) const METRIC_IP: u8 = 2;
pub(super) const METRIC_L1: u8 = 3;

#[inline(always)]
pub(super) fn metric_dist_f32<const M: u8>(a: &[f32], b: &[f32]) -> f32 {
    match M {
        METRIC_COSINE => 1.0 - fast_dot_f32(a, b),
        METRIC_L2 => fast_l2_sq_f32(a, b),
        METRIC_IP => -fast_dot_f32(a, b),
        _ => fast_l1_f32(a, b),
    }
}

#[inline(always)]
pub(super) fn row_slice(flat: &[f32], dim: usize, idx: u32) -> &[f32] {
    let start = (idx as usize) * dim;
    &flat[start..start + dim]
}

/// Flat row-major `f32` vector storage view.
#[derive(Clone, Copy)]
pub(super) struct FlatVecs<'a> {
    pub(super) flat: &'a [f32],
    pub(super) dim: usize,
}

/// Read-only view of upper HNSW layers (`layer >= 1`).
#[derive(Clone, Copy)]
pub(super) struct FlatUpperGraph<'a> {
    pub(super) slot: &'a [u32],
    pub(super) nodes: &'a [Vec<Vec<u32>>],
}

/// Read-only view of flat layer-0 adjacency storage.
#[derive(Clone, Copy)]
pub(super) struct FlatL0Graph<'a> {
    pub(super) edges: &'a [u32],
    pub(super) len: &'a [u8],
    pub(super) m0: usize,
}

/// Entry point for flat `f32` HNSW layer search.
#[derive(Clone, Copy)]
pub(super) struct LayerEntryF32 {
    pub(super) query_idx: u32,
    pub(super) entry_id: u32,
    pub(super) entry_dist: f32,
}

/// Reusable scratch buffers for flat `f32` beam searches.
pub(super) struct BeamScratchF32<'a> {
    pub(super) visited: &'a mut [u32],
    pub(super) visit_gen: &'a mut u32,
    pub(super) candidates: &'a mut BinaryHeap<MinDistF32>,
    pub(super) results: &'a mut BinaryHeap<MaxDistF32>,
    pub(super) out_cands: &'a mut Vec<(f32, u32)>,
}

/// Reusable scratch buffers for [`select_neighbors_forward_f32`].
pub(super) struct SelectScratchF32<'a> {
    pub(super) selected: &'a mut Vec<u32>,
    pub(super) discarded: &'a mut Vec<usize>,
    pub(super) keep_flags: &'a mut Vec<u8>,
    pub(super) out_pairs: &'a mut Vec<(f32, u32)>,
}

/// Layer-0 greedy descent on flat `f32` vectors and flat CSR/fixed-stride `u32` upper layers.
#[inline]
pub(super) fn search_upper_greedy_f32<const M: u8>(
    vecs: FlatVecs<'_>,
    upper: FlatUpperGraph<'_>,
    entry: LayerEntryF32,
    top_layer: usize,
    bottom_layer: usize,
) -> (u32, f32) {
    let FlatVecs { flat, dim } = vecs;
    let FlatUpperGraph { slot: upper_slot, nodes: upper_nodes } = upper;
    let LayerEntryF32 { query_idx, entry_id: mut cur_id, entry_dist: mut cur_dist } = entry;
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
pub(super) fn search_layer0_f32<const M: u8>(
    vecs: FlatVecs<'_>,
    l0: FlatL0Graph<'_>,
    entry: LayerEntryF32,
    ef: usize,
    scratch: BeamScratchF32<'_>,
) {
    let FlatVecs { flat, dim } = vecs;
    let FlatL0Graph { edges: l0_edges, len: l0_len, m0 } = l0;
    let LayerEntryF32 { query_idx, entry_id, entry_dist } = entry;
    let BeamScratchF32 { visited, visit_gen, candidates, results, out_cands } = scratch;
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
pub(super) fn ord_key_to_f32(key: u32) -> f32 {
    let bits = if (key & 0x8000_0000) != 0 { key ^ 0x8000_0000 } else { !key };
    f32::from_bits(bits)
}

pub(super) fn search_upper_layer_f32<const M: u8>(
    vecs: FlatVecs<'_>,
    upper: FlatUpperGraph<'_>,
    entry: LayerEntryF32,
    ef: usize,
    layer: usize,
    scratch: BeamScratchF32<'_>,
) {
    let FlatVecs { flat, dim } = vecs;
    let FlatUpperGraph { slot: upper_slot, nodes: upper_nodes } = upper;
    let LayerEntryF32 { query_idx, entry_id, entry_dist } = entry;
    let BeamScratchF32 { visited, visit_gen, candidates, results, out_cands } = scratch;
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
pub(super) fn cmp_dist_id_f32(a: &(f32, u32), b: &(f32, u32)) -> Ordering {
    f32_to_ord_key(a.0).cmp(&f32_to_ord_key(b.0)).then_with(|| a.1.cmp(&b.1))
}

/// Forward-pass Algorithm 4 heuristic over `f32` candidates. Returns survivors in ascending
/// `(dist, id)` order alongside exact `(sel_mask, tested_mask)` bitmasks (valid when `max_m <= 126`).
pub(super) fn select_neighbors_forward_f32<const M: u8>(
    vecs: FlatVecs<'_>,
    candidates: &mut [(f32, u32)],
    max_m: usize,
    scratch: SelectScratchF32<'_>,
) -> (u128, u128) {
    let FlatVecs { flat, dim } = vecs;
    let SelectScratchF32 { selected, discarded, keep_flags, out_pairs } = scratch;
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
