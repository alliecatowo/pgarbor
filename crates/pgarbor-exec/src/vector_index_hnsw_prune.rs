//! Flat layer-0 reverse-edge insertion with exact incremental Algorithm 4 pruning.

use super::cache::f32_to_ord_key;
use super::hnsw_mem::{metric_dist_f32, row_slice, FlatVecs};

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
    debug_assert!(u8::try_from(m0).is_ok());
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
        l0_len[nb] = u8::try_from(len + 1).unwrap_or(u8::MAX);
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
