//! Generic HNSW bulk build, bulk flush, incremental insert, and delete routines.

use std::collections::{BinaryHeap, HashMap};
use std::ops::Bound;

use pgarbor_catalog::index_am::VectorMetric;
use pgarbor_common::kv::prefix_upper_bound;
use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::codec::{elem_distance, node_key, node_key_stack, node_prefix, Elem};
use super::hnsw_build::{hnsw_build_dense_f32, push_u32_offset, DenseBuildInput};
use super::hnsw_mem::{
    hnsw_search_layer_greedy_idx, hnsw_search_layer_idx, select_neighbors_heuristic_idx,
    BeamScratchIdx, LayerEntryIdx, MaxDistIdx, MemVecStore, MinDistIdx, METRIC_COSINE, METRIC_IP,
    METRIC_L1, METRIC_L2,
};
use super::meta::{
    hnsw_search_layer, hnsw_search_layer_greedy, load_hnsw_meta, load_hnsw_node, random_level,
    save_hnsw_meta, save_hnsw_node, select_neighbors_heuristic, HnswMeta, HnswNode,
    LayerEntryElem,
};
use super::{index_key, kv_scan_vec, Executor, VectorIndexInfo, TAG_META};

pub(super) fn prepare_hnsw_rows(rows: Vec<(u64, Elem)>) -> (Vec<u64>, Vec<Elem>) {
    // Fast path: HeapCursor yields strictly ascending unique rowids, avoiding HashMap dedup and sort.
    let strictly_sorted = rows.windows(2).all(|w| w[0].0 < w[1].0);
    if strictly_sorted {
        let mut r = Vec::with_capacity(rows.len());
        let mut e = Vec::with_capacity(rows.len());
        for (rowid, elem) in rows {
            r.push(rowid);
            e.push(elem);
        }
        return (r, e);
    }
    // Deduplicate by rowid keeping last occurrence, then sort ascending by rowid.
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
    unique_rows.sort_unstable_by_key(|(id, _)| *id);
    let mut r = Vec::with_capacity(unique_rows.len());
    let mut e = Vec::with_capacity(unique_rows.len());
    for (rowid, elem) in unique_rows {
        r.push(rowid);
        e.push(elem);
    }
    (r, e)
}

/// Bulk-build the entire multi-layer HNSW graph in memory (Algorithm 4 with
/// `keep_pruned_connections = true`), using dense node indices and a generation-stamped
/// visited table for zero-hashing graph construction, then flush all `TAG_NODE` and `TAG_META`
/// records once into the persistent CoW B+tree in ascending `rowid` order.
pub(super) fn hnsw_build_from_rows(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    rows: Vec<(u64, Elem)>,
    is_fresh: bool,
) -> Result<u64> {
    let mut meta = HnswMeta::new(info);
    if rows.is_empty() {
        save_hnsw_meta(ex, idx_oid, &meta)?;
        return Ok(0);
    }

    let (rowids, elems) = prepare_hnsw_rows(rows);

    let n = rowids.len();
    let store = MemVecStore::new(info.metric, elems);
    if meta.quant_mode == crate::vector_sq8::QUANT_SQ8 {
        meta.dim = if store.flat_dim > 0 {
            u32::try_from(store.flat_dim).map_err(|_| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "vector dimension exceeds u32 limit")
            })?
        } else {
            let dim = store
                .elems
                .iter()
                .find_map(|e| match e {
                    Elem::Dense(v) if !v.is_empty() => Some(v.len()),
                    _ => None,
                })
                .unwrap_or(0);
            u32::try_from(dim).map_err(|_| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "vector dimension exceeds u32 limit")
            })?
        };
    }
    if store.safe_f32 && u32::try_from(n).is_ok() {
        let input = DenseBuildInput {
            rowids: &rowids,
            elems: &store.elems,
            flat: &store.flat_f32,
            dim: store.flat_dim,
            is_fresh,
        };
        match info.metric {
            VectorMetric::L2 => {
                return hnsw_build_dense_f32::<METRIC_L2>(ex, idx_oid, &mut meta, input);
            }
            VectorMetric::Cosine => {
                return hnsw_build_dense_f32::<METRIC_COSINE>(ex, idx_oid, &mut meta, input);
            }
            VectorMetric::InnerProduct => {
                return hnsw_build_dense_f32::<METRIC_IP>(ex, idx_oid, &mut meta, input);
            }
            VectorMetric::L1 => {
                return hnsw_build_dense_f32::<METRIC_L1>(ex, idx_oid, &mut meta, input);
            }
            VectorMetric::Hamming | VectorMetric::Jaccard => {}
        }
    }

    let m = meta.m as usize;
    let m0 = m.saturating_mul(2);
    let ef_c = meta.ef_construction as usize;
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
                LayerEntryIdx { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
                ef_c,
                layer,
                BeamScratchIdx {
                    visited: &mut visited,
                    visit_gen: &mut visit_gen,
                    candidates: &mut candidates,
                    results: &mut results,
                    out_cands: &mut cands_buf,
                },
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

    flush_hnsw_generic(
        ex,
        idx_oid,
        info,
        &meta,
        &GenericHnswGraph { rowids: &rowids, store: &store, levels: &levels, neighbors: &neighbors, m0, is_fresh },
        &mut ticks,
    )
}

pub(super) struct GenericHnswGraph<'a> {
    rowids: &'a [u64],
    store: &'a MemVecStore,
    levels: &'a [u32],
    neighbors: &'a [Vec<Vec<usize>>],
    m0: usize,
    is_fresh: bool,
}

pub(super) fn flush_hnsw_generic(
    ex: &mut Executor,
    idx_oid: Oid,
    info: VectorIndexInfo,
    meta: &HnswMeta,
    graph: &GenericHnswGraph<'_>,
    ticks: &mut u32,
) -> Result<u64> {
    let rowids = graph.rowids;
    let store = graph.store;
    let levels = graph.levels;
    let neighbors = graph.neighbors;
    let m0 = graph.m0;
    let is_fresh = graph.is_fresh;
    let n = rowids.len();
    // Flush all TAG_NODE records once in ascending rowid order (rowids is already sorted ascending).
    let avg_node_bytes = store.elems.first().map_or(64, Elem::encoded_len) + 12 + m0 * 8;
    if is_fresh && ex.txn().can_bulk_insert() {
        let is_sq8 = meta.quant_mode == crate::vector_sq8::QUANT_SQ8;
        let extra = if is_sq8 { n } else { 0 };
        let cap = n.saturating_add(extra).saturating_add(2);
        let avg_sq8_bytes = if is_sq8 {
            store.elems.first().map_or(64, |e| match e { Elem::Dense(v) => v.len().saturating_add(12), _ => 0 })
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

        let pfx = index_key::index_prefix(idx_oid);
        keys.extend_from_slice(&pfx);
        keys.push(TAG_META);
        vals.extend_from_slice(&meta.encode());
        push_u32_offset(&mut key_offsets, keys.len(), "key")?;
        push_u32_offset(&mut val_offsets, vals.len(), "value")?;

        for i in 0..n {
            ex.tick(ticks)?;
            keys.extend_from_slice(&node_key_stack(idx_oid, rowids[i]));
            encode_hnsw_node_into(&mut vals, levels[i], &store.elems[i], &neighbors[i], rowids)?;
            push_u32_offset(&mut key_offsets, keys.len(), "key")?;
            push_u32_offset(&mut val_offsets, vals.len(), "value")?;
        }
        if is_sq8 {
            for (&rowid, elem) in rowids.iter().zip(store.elems.iter()).take(n) {
                if let Elem::Dense(v) = elem
                    && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
                {
                    keys.extend_from_slice(&crate::vector_sq8::sq8_key(idx_oid, rowid));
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
    for i in 0..n {
        ex.tick(ticks)?;
        encode_buf.clear();
        encode_hnsw_node_into(
            &mut encode_buf,
            levels[i],
            &store.elems[i],
            &neighbors[i],
            rowids,
        )?;
        ex.txn().put(&node_key_stack(idx_oid, rowids[i]), &encode_buf)?;
        if meta.quant_mode == crate::vector_sq8::QUANT_SQ8
            && let Elem::Dense(v) = &store.elems[i]
            && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
        {
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, rowids[i]), &qb)?;
        }
    }
    save_hnsw_meta(ex, idx_oid, meta)?;
    Ok(n as u64)
}

pub(super) fn encode_hnsw_node_into(
    buf: &mut Vec<u8>,
    level: u32,
    elem: &Elem,
    layers: &[Vec<usize>],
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
    buf.reserve(4 + elem.encoded_len() + 4 + layers.len() * 16);
    buf.extend_from_slice(&level.to_le_bytes());
    elem.encode_into(buf)?;
    buf.extend_from_slice(&len_u32(layers.len(), "layer count")?.to_le_bytes());
    for layer in layers {
        buf.extend_from_slice(&len_u32(layer.len(), "edge count")?.to_le_bytes());
        for &nb_idx in layer {
            buf.extend_from_slice(&rowids[nb_idx].to_le_bytes());
        }
    }
    Ok(())
}

pub(super) fn hnsw_insert_elem(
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
    if info.quant.is_sq8()
        && let Elem::Dense(v) = &elem
        && let Some(qb) = crate::vector_sq8::encode_sq8_if_supported(info.metric, v)
    {
        meta.quant_mode = crate::vector_sq8::QUANT_SQ8;
        if meta.dim == 0 {
            meta.dim = u32::try_from(v.len()).map_err(|_| {
                PgError::new(SqlState::PROGRAM_LIMIT_EXCEEDED, "vector dimension exceeds u32 limit")
            })?;
        }
        ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, rowid), &qb)?;
    }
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
                LayerEntryElem { id: cur_id, dist: cur_dist, elem: cur_elem },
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
            LayerEntryElem { id: cur_id, dist: cur_dist, elem: cur_elem.clone() },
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

pub(super) fn hnsw_delete_id(ex: &mut Executor, idx_oid: Oid, info: VectorIndexInfo, rowid: u64) -> Result<()> {
    let is_bit = info.metric.is_bit();
    let Some(node) = load_hnsw_node(ex, idx_oid, rowid, is_bit)? else {
        return Ok(());
    };
    for (layer, nbs) in node.neighbors.iter().enumerate() {
        for &nb_id in nbs {
            if nb_id == rowid {
                continue;
            }
            if let Some(mut nb_node) = load_hnsw_node(ex, idx_oid, nb_id, is_bit)?
                && let Some(nb_list) = nb_node.neighbors.get_mut(layer) {
                    nb_list.retain(|&id| id != rowid);
                    save_hnsw_node(ex, idx_oid, nb_id, &nb_node)?;
                }
        }
    }
    ex.txn().delete(&node_key(idx_oid, rowid))?;
    if info.quant.is_sq8() {
        ex.txn().delete(&crate::vector_sq8::sq8_key(idx_oid, rowid))?;
    }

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
