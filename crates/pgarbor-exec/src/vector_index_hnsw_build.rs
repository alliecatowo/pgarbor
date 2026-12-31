//! Monomorphized flat-`f32` HNSW graph builder and bulk KV flush routines.

use std::collections::BinaryHeap;

use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::cache::{MaxDistF32, MinDistF32};
use super::codec::{node_key_stack, Elem};
use super::hnsw_mem::{
    metric_dist_f32, row_slice, search_layer0_f32, search_upper_greedy_f32,
    search_upper_layer_f32, select_neighbors_forward_f32, BeamScratchF32, FlatL0Graph,
    FlatUpperGraph, FlatVecs, LayerEntryF32, SelectScratchF32,
};
pub(super) use super::hnsw_prune::{
    add_reverse_edge_l0_f32, L0AdjMut, ReverseEdgeF32, ReverseEdgeScratch,
};
use super::meta::{metric_from_u8, random_level, save_hnsw_meta, HnswMeta};
use super::{index_key, Executor, TAG_META};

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

/// Validate layer-0 neighbor capacity and node count bounds before dense HNSW build.
fn validate_dense_build_bounds(m0: usize, n: usize) -> Result<()> {
    if u8::try_from(m0).is_err() {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "HNSW layer-0 neighbor capacity exceeds u8 limit",
        ));
    }
    if n >= u32::MAX as usize {
        return Err(PgError::new(
            SqlState::PROGRAM_LIMIT_EXCEEDED,
            "HNSW node count exceeds u32 limit",
        ));
    }
    Ok(())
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
    validate_dense_build_bounds(m0, n)?;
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
        let idx = u32::try_from(idx_usize).map_err(|_| {
            PgError::new(
                SqlState::PROGRAM_LIMIT_EXCEEDED,
                "HNSW node index exceeds u32 limit",
            )
        })?;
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
        l0_len[idx_usize] = u8::try_from(chosen_buf.len())
            .map_err(|_| PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "HNSW layer-0 neighbor count exceeds u8 limit"))?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
    use crate::memtxn::MemTxn;
    use crate::runtime::Runtime;
    use pgarbor_types::context::IoConfig;
    use std::cell::Cell;

    #[test]
    fn hnsw_build_dense_f32_rejects_m0_exceeding_u8() {
        let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
        let mut txn = MemTxn::new();
        let guc = NoGuc;
        let services = NoServices;
        let rng = Cell::new(1u128);
        let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
        let mut cx = ExecContext::new(&mut txn, se);
        let mut rt = Runtime::default();
        let mut ex = Executor::new(&mut rt, &mut cx);
        let mut meta = HnswMeta {
            m: 128,
            ef_construction: 16,
            metric: 0,
            entry_point: None,
            max_level: 0,
            count: 0,
            rng_state: 1,
            quant_mode: 0,
            dim: 2,
        };
        let input = DenseBuildInput {
            rowids: &[1],
            elems: &[Elem::Dense(vec![0.0, 0.0])],
            flat: &[0.0, 0.0],
            dim: 2,
            is_fresh: true,
        };
        let err = hnsw_build_dense_f32::<0>(&mut ex, 99999, &mut meta, input).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
    }
}
