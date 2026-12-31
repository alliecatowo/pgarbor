use super::*;

/// Verifies the full dense `f32` builder produces the exact same layer-0 neighbor sets as
/// the naive `select_neighbors_heuristic_idx` reference builder, with strictly sorted lists
/// and exact `sel_mask`/`tested_mask` invariants.
#[test]
fn vector_hnsw_incremental_prune_matches_naive_algorithm_4() {
    let n = 200usize;
    let dim = 32usize;
    let m = 8usize;
    let m0 = 2 * m;
    let ef_c = 48usize;
    let mut rng = 0xDEAD_BEEF_1380_0001u64;
    let vecs: Vec<Vec<f32>> = (0..n)
        .map(|_| normalize_f32((0..dim).map(|_| (rand_unit_f64(&mut rng) * 2.0 - 1.0) as f32).collect()))
        .collect();
    let store = MemVecStore::new(VectorMetric::Cosine, vecs.iter().cloned().map(Elem::Dense).collect());
    let flat = &store.flat_f32;

    let mut l0_edges = vec![0u32; n * m0];
    let mut l0_dists = vec![0.0f32; n * m0];
    let mut l0_len = vec![0u8; n];
    let mut l0_sel_mask = vec![0u128; n];
    let mut l0_tested_mask = vec![0u128; n];
    let mut upper_slot = vec![u32::MAX; n];
    let mut upper_nodes: Vec<Vec<Vec<u32>>> = Vec::new();
    let mut visited = vec![0u32; n];
    let mut visit_gen = 0u32;
    let mut candidates = BinaryHeap::new();
    let mut results = BinaryHeap::new();
    let mut cands_buf = Vec::new();
    let mut chosen_buf = Vec::new();
    let mut selected_buf = Vec::new();
    let mut discarded_buf = Vec::new();
    let mut keep_flags_buf = Vec::new();
    let mut merged_ids = Vec::new();
    let mut merged_dists = Vec::new();
    let mut upper_scored = Vec::new();
    let mut upper_out_tmp = Vec::new();

    let mut ref_neighbors: Vec<Vec<Vec<usize>>> = Vec::with_capacity(n);
    let mut ref_visited = vec![0u32; n];
    let mut ref_gen = 0u32;
    let mut ref_cands_heap = BinaryHeap::new();
    let mut ref_results_heap = BinaryHeap::new();
    let mut ref_cands = Vec::new();
    let mut ref_scored = Vec::new();
    let mut ref_discarded = Vec::new();
    let mut ref_selected = Vec::new();
    let mut ref_chosen = Vec::new();
    let mut ref_pruned = Vec::new();

    let mut rng_state = 0x517C_C1B7_2722_0A95u64;
    let mut ep = 0usize;
    let mut max_level = 0u32;

    for idx_usize in 0..n {
        let idx = idx_usize as u32;
        let level = random_level(m, &mut rng_state);
        if level > 0 {
            upper_slot[idx_usize] = upper_nodes.len() as u32;
            upper_nodes.push(vec![Vec::new(); level as usize]);
        }
        ref_neighbors.push(vec![Vec::new(); level as usize + 1]);
        if idx_usize == 0 {
            ep = 0;
            max_level = level;
            continue;
        }
        let mut cur_id = ep as u32;
        let mut cur_dist = metric_dist_f32::<METRIC_COSINE>(row_slice(flat, dim, idx), row_slice(flat, dim, cur_id));
        let mut r_cur = ep;
        let mut r_dist = store.dist(idx_usize, r_cur);
        let vecs = FlatVecs { flat, dim };
        if max_level > level {
            (cur_id, cur_dist) = search_upper_greedy_f32::<METRIC_COSINE>(
                vecs, FlatUpperGraph { slot: &upper_slot, nodes: &upper_nodes },
                LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
                max_level as usize, (level + 1) as usize,
            );
            for lc in ((level + 1)..=max_level).rev() {
                (r_cur, r_dist) = hnsw_search_layer_greedy_idx(
                    &store, &ref_neighbors, idx_usize, r_cur, r_dist, lc as usize,
                );
            }
        }
        for lc in (1..=level.min(max_level)).rev() {
            let layer = lc as usize;
            search_upper_layer_f32::<METRIC_COSINE>(
                vecs, FlatUpperGraph { slot: &upper_slot, nodes: &upper_nodes },
                LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
                ef_c, layer,
                BeamScratchF32 { visited: &mut visited, visit_gen: &mut visit_gen, candidates: &mut candidates, results: &mut results, out_cands: &mut cands_buf },
            );
            let _ = select_neighbors_forward_f32::<METRIC_COSINE>(
                vecs, &mut cands_buf, m,
                SelectScratchF32 { selected: &mut selected_buf, discarded: &mut discarded_buf, keep_flags: &mut keep_flags_buf, out_pairs: &mut chosen_buf },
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
                        let d = if other_id == idx { d_nb } else { metric_dist_f32::<METRIC_COSINE>(nb_row, row_slice(flat, dim, other_id)) };
                        upper_scored.push((d, other_id));
                    }
                    let _ = select_neighbors_forward_f32::<METRIC_COSINE>(
                        vecs, &mut upper_scored, m,
                        SelectScratchF32 { selected: &mut selected_buf, discarded: &mut discarded_buf, keep_flags: &mut keep_flags_buf, out_pairs: &mut upper_out_tmp },
                    );
                    nb_list.clear();
                    nb_list.extend(upper_out_tmp.iter().map(|&(_, id)| id));
                }
            }
            hnsw_search_layer_idx(
                &store, &ref_neighbors, LayerEntryIdx { query_idx: idx_usize, entry_id: r_cur, entry_dist: r_dist },
                ef_c, layer,
                BeamScratchIdx { visited: &mut ref_visited, visit_gen: &mut ref_gen, candidates: &mut ref_cands_heap, results: &mut ref_results_heap, out_cands: &mut ref_cands },
            );
            select_neighbors_heuristic_idx(
                &store, &mut ref_cands, m, &mut ref_discarded, &mut ref_selected, &mut ref_chosen,
            );
            if let Some(&(d, id)) = ref_cands.first() {
                r_cur = id;
                r_dist = d;
            }
            ref_neighbors[idx_usize][layer].extend_from_slice(&ref_chosen);
            for &nb_id in &ref_chosen {
                let nb_list = &mut ref_neighbors[nb_id][layer];
                if !nb_list.contains(&idx_usize) {
                    nb_list.push(idx_usize);
                }
                if nb_list.len() > m {
                    ref_scored.clear();
                    for &other_id in nb_list.iter() {
                        ref_scored.push((store.dist(nb_id, other_id), other_id));
                    }
                    select_neighbors_heuristic_idx(
                        &store, &mut ref_scored, m, &mut ref_discarded, &mut ref_selected, &mut ref_pruned,
                    );
                    nb_list.clear();
                    nb_list.extend_from_slice(&ref_pruned);
                }
            }
        }
        search_layer0_f32::<METRIC_COSINE>(
            vecs, FlatL0Graph { edges: &l0_edges, len: &l0_len, m0 },
            LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
            ef_c,
            BeamScratchF32 { visited: &mut visited, visit_gen: &mut visit_gen, candidates: &mut candidates, results: &mut results, out_cands: &mut cands_buf },
        );
        let (sel_mask, tested_mask) = select_neighbors_forward_f32::<METRIC_COSINE>(
            vecs, &mut cands_buf, m0,
            SelectScratchF32 { selected: &mut selected_buf, discarded: &mut discarded_buf, keep_flags: &mut keep_flags_buf, out_pairs: &mut chosen_buf },
        );
        let my_base = idx_usize * m0;
        for (j, &(d, nb_id)) in chosen_buf.iter().enumerate() {
            l0_edges[my_base + j] = nb_id;
            l0_dists[my_base + j] = d;
        }
        l0_len[idx_usize] = chosen_buf.len() as u8;
        l0_sel_mask[idx_usize] = sel_mask;
        l0_tested_mask[idx_usize] = tested_mask;
        for &(d_nb, nb_id) in &chosen_buf {
            add_reverse_edge_l0_f32::<METRIC_COSINE>(
                vecs,
                L0AdjMut { edges: &mut l0_edges, dists: &mut l0_dists, len: &mut l0_len, sel_mask: &mut l0_sel_mask, tested_mask: &mut l0_tested_mask, m0 },
                ReverseEdgeF32 { nb_id, new_id: idx, d_new: d_nb },
                ReverseEdgeScratch { selected: &mut selected_buf, discarded: &mut discarded_buf, merged_ids: &mut merged_ids, merged_dists: &mut merged_dists },
            );
        }
        hnsw_search_layer_idx(
            &store, &ref_neighbors, LayerEntryIdx { query_idx: idx_usize, entry_id: r_cur, entry_dist: r_dist },
            ef_c, 0,
            BeamScratchIdx { visited: &mut ref_visited, visit_gen: &mut ref_gen, candidates: &mut ref_cands_heap, results: &mut ref_results_heap, out_cands: &mut ref_cands },
        );
        select_neighbors_heuristic_idx(
            &store, &mut ref_cands, m0, &mut ref_discarded, &mut ref_selected, &mut ref_chosen,
        );
        ref_neighbors[idx_usize][0].extend_from_slice(&ref_chosen);
        for &nb_id in &ref_chosen {
            let nb_list = &mut ref_neighbors[nb_id][0];
            if !nb_list.contains(&idx_usize) {
                nb_list.push(idx_usize);
            }
            if nb_list.len() > m0 {
                ref_scored.clear();
                for &other_id in nb_list.iter() {
                    ref_scored.push((store.dist(nb_id, other_id), other_id));
                }
                select_neighbors_heuristic_idx(
                    &store, &mut ref_scored, m0, &mut ref_discarded, &mut ref_selected, &mut ref_pruned,
                );
                nb_list.clear();
                nb_list.extend_from_slice(&ref_pruned);
            }
        }
        if level > max_level {
            ep = idx_usize;
            max_level = level;
        }
    }

    for i in 0..n {
        let base = i * m0;
        let deg = l0_len[i] as usize;
        let mut fast_ids: Vec<usize> = l0_edges[base..base + deg].iter().map(|&x| x as usize).collect();
        let mut ref_ids: Vec<usize> = ref_neighbors[i][0].clone();
        fast_ids.sort_unstable();
        ref_ids.sort_unstable();
        assert_eq!(fast_ids, ref_ids, "node {i}: layer-0 neighbor set diverged from reference");
        for w in 1..deg {
            let prev = (f32_to_ord_key(l0_dists[base + w - 1]), l0_edges[base + w - 1]);
            let cur = (f32_to_ord_key(l0_dists[base + w]), l0_edges[base + w]);
            assert!(prev < cur, "node {i}: l0 not strictly sorted at {w}");
        }
        if l0_sel_mask[i] != 0 || l0_tested_mask[i] != 0 {
            let mut expected_sel = 0u128;
            let mut sel_rows: Vec<u32> = Vec::new();
            for j in 0..deg {
                let e_id = l0_edges[base + j];
                let d_qe = l0_dists[base + j];
                let e_row = row_slice(flat, dim, e_id);
                if sel_rows.iter().all(|&r_id| metric_dist_f32::<METRIC_COSINE>(e_row, row_slice(flat, dim, r_id)) > d_qe) {
                    expected_sel |= 1u128 << j;
                    sel_rows.push(e_id);
                }
            }
            let tested = l0_tested_mask[i];
            assert_eq!(l0_sel_mask[i] & tested, expected_sel & tested, "node {i}: sel_mask mismatch");
        }
    }
}

#[test]
#[ignore = "micro-benchmark; run explicitly with --ignored --nocapture"]
fn vector_micro_bench_simd_vs_scalar_and_hnsw() {
    use std::time::Instant;
    let dim = 384usize;
    let n_pairs = 20_000usize;
    let mut rng = 0x1234_5678_9ABC_DEF0u64;
    let a: Vec<f32> = (0..dim).map(|_| (rand_unit_f64(&mut rng) * 2.0 - 1.0) as f32).collect();
    let b: Vec<f32> = (0..dim).map(|_| (rand_unit_f64(&mut rng) * 2.0 - 1.0) as f32).collect();

    let t0 = Instant::now();
    let mut acc_s = 0.0f32;
    for _ in 0..n_pairs {
        acc_s += fast_l2_sq_f32_scalar(std::hint::black_box(&a), std::hint::black_box(&b));
    }
    let scalar_l2_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t1 = Instant::now();
    let mut acc_v = 0.0f32;
    for _ in 0..n_pairs {
        acc_v += fast_l2_sq_f32(std::hint::black_box(&a), std::hint::black_box(&b));
    }
    let simd_l2_ms = t1.elapsed().as_secs_f64() * 1000.0;

    let t2 = Instant::now();
    let mut acc_ds = 0.0f32;
    for _ in 0..n_pairs {
        acc_ds += fast_dot_f32_scalar(std::hint::black_box(&a), std::hint::black_box(&b));
    }
    let scalar_dot_ms = t2.elapsed().as_secs_f64() * 1000.0;

    let t3 = Instant::now();
    let mut acc_dv = 0.0f32;
    for _ in 0..n_pairs {
        acc_dv += fast_dot_f32(std::hint::black_box(&a), std::hint::black_box(&b));
    }
    let simd_dot_ms = t3.elapsed().as_secs_f64() * 1000.0;

    let n_nodes = 1000usize;
    let vecs: Vec<Vec<f32>> = (0..n_nodes)
        .map(|_| (0..128).map(|_| (rand_unit_f64(&mut rng) * 2.0 - 1.0) as f32).collect())
        .collect();
    let tb = Instant::now();
    let graph = build_test_hnsw_graph::<METRIC_L2>(VectorMetric::L2, &vecs, 16, 64);
    let build_ms = tb.elapsed().as_secs_f64() * 1000.0;

    let words = n_nodes.div_ceil(64);
    let mut vis = vec![0u64; words];
    let mut cands = BinaryHeap::new();
    let mut results = BinaryHeap::new();
    let mut out_keys = Vec::new();
    let ts = Instant::now();
    let mut sink = 0u64;
    for i in 0..100usize {
        vis.fill(0);
        let res = search_cached_flat_f32::<METRIC_L2>(
            &graph, CachedFlatQuery { q: &vecs[i], query_is_zero: false, ef: 40 }, &mut vis, &mut cands, &mut results, &mut out_keys,
        );
        sink ^= res.first().copied().unwrap_or(0);
    }
    let search_ms = ts.elapsed().as_secs_f64() * 1000.0;
    println!(
        "l2(384) scalar={scalar_l2_ms:.2}ms simd={simd_l2_ms:.2}ms ({:.2}x) | \
         dot(384) scalar={scalar_dot_ms:.2}ms simd={simd_dot_ms:.2}ms ({:.2}x) | \
         hnsw_build(1000x128)={build_ms:.2}ms search_100q={search_ms:.2}ms \
         (accs={acc_s:.1}/{acc_v:.1}/{acc_ds:.1}/{acc_dv:.1} sink={sink})",
        scalar_l2_ms / simd_l2_ms.max(1e-9),
        scalar_dot_ms / simd_dot_ms.max(1e-9),
    );
}
