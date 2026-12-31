//! Monomorphized flat-`f32` HNSW graph builder and bulk KV flush routines.

use std::collections::BinaryHeap;

use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::cache::{f32_to_ord_key, MaxDistF32, MinDistF32};
use super::codec::{node_key_stack, Elem};
use super::hnsw_mem::{
    metric_dist_f32, row_slice, search_layer0_f32, search_upper_greedy_f32,
    search_upper_layer_f32, select_neighbors_forward_f32, BeamScratchF32, FlatL0Graph,
    FlatUpperGraph, FlatVecs, LayerEntryF32, SelectScratchF32,
};
use super::meta::{metric_from_u8, random_level, save_hnsw_meta, HnswMeta};
use super::{index_key, Executor, TAG_META};

/// Mutable flat layer-0 adjacency state updated by [`add_reverse_edge_l0_f32`].
pub(super) struct L0AdjMut<'a> {
    pub(super) edges: &'a mut [u32],
    pub(super) dists: &'a mut [f32],
    pub(super) len: &'a mut [u8],
    pub(super) sel_mask: &'a mut [u128],
    pub(super) tested_mask: &'a mut [u128],
    pub(super) m0: usize,
}

/// Candidate reverse edge to insert into `nb_id`'s layer-0 list.
#[derive(Clone, Copy)]
pub(super) struct ReverseEdgeF32 {
    pub(super) nb_id: u32,
    pub(super) new_id: u32,
    pub(super) d_new: f32,
}

/// Reusable scratch buffers for [`add_reverse_edge_l0_f32`].
pub(super) struct ReverseEdgeScratch<'a> {
    pub(super) selected: &'a mut Vec<u32>,
    pub(super) discarded: &'a mut Vec<usize>,
    pub(super) merged_ids: &'a mut Vec<u32>,
    pub(super) merged_dists: &'a mut Vec<f32>,
}

/// Input buffers for [`hnsw_build_dense_f32`].
pub(super) struct DenseBuildInput<'a> {
    pub(super) rowids: &'a [u64],
    pub(super) elems: &'a [Elem],
    pub(super) flat: &'a [f32],
    pub(super) dim: usize,
    pub(super) is_fresh: bool,
}

/// Built flat HNSW graph buffers for [`flush_hnsw_flat`].
pub(super) struct FlatHnswGraph<'a> {
    rowids: &'a [u64],
    elems: &'a [Elem],
    levels: &'a [u32],
    l0_edges: &'a [u32],
    l0_len: &'a [u8],
    m0: usize,
    upper_slot: &'a [u32],
    upper_nodes: &'a [Vec<Vec<u32>>],
    is_fresh: bool,
}

/// Insert `(d_new, new_id)` into neighbor `nb`'s layer-0 adjacency list in exact ascending
/// `(dist, id)` order, applying mathematically exact incremental Algorithm 4 pruning when full.
pub(super) fn add_reverse_edge_l0_f32<const M: u8>(
    vecs: FlatVecs<'_>,
    l0: L0AdjMut<'_>,
    edge: ReverseEdgeF32,
    scratch: ReverseEdgeScratch<'_>,
) {
    let FlatVecs { flat, dim } = vecs;
    let L0AdjMut {
        edges: l0_edges,
        dists: l0_dists,
        len: l0_len,
        sel_mask: l0_sel_mask,
        tested_mask: l0_tested_mask,
        m0,
    } = l0;
    let ReverseEdgeF32 { nb_id, new_id, d_new } = edge;
    let ReverseEdgeScratch { selected, discarded, merged_ids, merged_dists } = scratch;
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
pub(super) fn hnsw_build_dense_f32<const M: u8>(
    ex: &mut Executor,
    idx_oid: Oid,
    meta: &mut HnswMeta,
    input: DenseBuildInput<'_>,
) -> Result<u64> {
    let DenseBuildInput { rowids, elems, flat, dim, is_fresh } = input;
    let vecs = FlatVecs { flat, dim };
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
            let slot = u32::try_from(upper_nodes.len()).ok().filter(|&v| v != u32::MAX).ok_or_else(|| {
                PgError::new(
                    SqlState::PROGRAM_LIMIT_EXCEEDED,
                    "HNSW upper-layer node slot exceeds u32 limit",
                )
            })?;
            upper_slot[idx_usize] = slot;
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
                vecs,
                FlatUpperGraph { slot: &upper_slot, nodes: &upper_nodes },
                LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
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
                    vecs,
                    FlatUpperGraph { slot: &upper_slot, nodes: &upper_nodes },
                    LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
                    ef_c,
                    layer,
                    BeamScratchF32 {
                        visited: &mut visited,
                        visit_gen: &mut visit_gen,
                        candidates: &mut candidates,
                        results: &mut results,
                        out_cands: &mut cands_buf,
                    },
                );
                let _ = select_neighbors_forward_f32::<M>(
                    vecs,
                    &mut cands_buf,
                    m,
                    SelectScratchF32 {
                        selected: &mut selected_buf,
                        discarded: &mut discarded_buf,
                        keep_flags: &mut keep_flags_buf,
                        out_pairs: &mut chosen_buf,
                    },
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
                            vecs,
                            &mut upper_scored,
                            m,
                            SelectScratchF32 {
                                selected: &mut selected_buf,
                                discarded: &mut discarded_buf,
                                keep_flags: &mut keep_flags_buf,
                                out_pairs: &mut upper_out_tmp,
                            },
                        );
                        nb_list.clear();
                        nb_list.extend(upper_out_tmp.iter().map(|&(_, id)| id));
                    }
                }
            }
        }

        // Phase 3: layer 0 beam search + flat contiguous adjacency + exact incremental prune.
        search_layer0_f32::<M>(
            vecs,
            FlatL0Graph { edges: &l0_edges, len: &l0_len, m0 },
            LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
            ef_c,
            BeamScratchF32 {
                visited: &mut visited,
                visit_gen: &mut visit_gen,
                candidates: &mut candidates,
                results: &mut results,
                out_cands: &mut cands_buf,
            },
        );
        let (sel_mask, tested_mask) = select_neighbors_forward_f32::<M>(
            vecs,
            &mut cands_buf,
            m0,
            SelectScratchF32 {
                selected: &mut selected_buf,
                discarded: &mut discarded_buf,
                keep_flags: &mut keep_flags_buf,
                out_pairs: &mut chosen_buf,
            },
        );
        let my_base = idx_usize * m0;
        for (j, &(d, nb_id)) in chosen_buf.iter().enumerate() {
            l0_edges[my_base + j] = nb_id;
            l0_dists[my_base + j] = d;
        }
        l0_len[idx_usize] = u8::try_from(chosen_buf.len()).map_err(|_| {
            PgError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "HNSW layer-0 neighbor count exceeds u8 limit",
            )
        })?;
        if m0 <= 126 {
            l0_sel_mask[idx_usize] = sel_mask;
            l0_tested_mask[idx_usize] = tested_mask;
        }

        let sel_slice: &mut [u128] = &mut l0_sel_mask;
        let tested_slice: &mut [u128] = &mut l0_tested_mask;
        for &(d_nb, nb_id) in &chosen_buf {
            add_reverse_edge_l0_f32::<M>(
                vecs,
                L0AdjMut {
                    edges: &mut l0_edges,
                    dists: &mut l0_dists,
                    len: &mut l0_len,
                    sel_mask: sel_slice,
                    tested_mask: tested_slice,
                    m0,
                },
                ReverseEdgeF32 { nb_id, new_id: idx, d_new: d_nb },
                ReverseEdgeScratch {
                    selected: &mut selected_buf,
                    discarded: &mut discarded_buf,
                    merged_ids: &mut merged_ids,
                    merged_dists: &mut merged_dists,
                },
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
        &FlatHnswGraph {
            rowids,
            elems,
            levels: &levels,
            l0_edges: &l0_edges,
            l0_len: &l0_len,
            m0,
            upper_slot: &upper_slot,
            upper_nodes: &upper_nodes,
            is_fresh,
        },
    )
}

pub(super) fn encode_hnsw_node_flat_into(
    buf: &mut Vec<u8>,
    level: u32,
    elem: &Elem,
    l0_nbs: &[u32],
    upper_layers: Option<&[Vec<u32>]>,
    rowids: &[u64],
) -> Result<()> {
    let len_u32 = |len: usize, what: &str| {
        u32::try_from(len).map_err(|_| {
            PgError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                format!("HNSW node {what} exceeds u32 limit"),
            )
        })
    };
    let n_layers = 1 + upper_layers.map_or(0, <[Vec<u32>]>::len);
    buf.extend_from_slice(&level.to_le_bytes());
    elem.encode_into(buf)?;
    buf.extend_from_slice(&len_u32(n_layers, "layer count")?.to_le_bytes());
    buf.extend_from_slice(&len_u32(l0_nbs.len(), "layer-0 edge count")?.to_le_bytes());
    for &nb_idx in l0_nbs {
        buf.extend_from_slice(&rowids[nb_idx as usize].to_le_bytes());
    }
    if let Some(layers) = upper_layers {
        for layer in layers {
            buf.extend_from_slice(&len_u32(layer.len(), "upper-layer edge count")?.to_le_bytes());
            for &nb_idx in layer {
                buf.extend_from_slice(&rowids[nb_idx as usize].to_le_bytes());
            }
        }
    }
    Ok(())
}

pub(super) fn push_u32_offset(offsets: &mut Vec<u32>, len: usize, what: &str) -> Result<()> {
    let off = u32::try_from(len).map_err(|_| {
        PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            format!("HNSW bulk {what} buffer exceeds u32 offset limit ({len} bytes)"),
        )
    })?;
    offsets.push(off);
    Ok(())
}

pub(super) fn flush_hnsw_flat(
    ex: &mut Executor,
    idx_oid: Oid,
    meta: &HnswMeta,
    graph: &FlatHnswGraph<'_>,
) -> Result<u64> {
    let &FlatHnswGraph {
        rowids,
        elems,
        levels,
        l0_edges,
        l0_len,
        m0,
        upper_slot,
        upper_nodes,
        is_fresh,
    } = graph;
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
            )?;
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
        )?;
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
