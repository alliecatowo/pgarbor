use super::*;

fn assert_rel_eq_f32(actual: f32, expected: f32, label: &str) {
    if expected.is_nan() {
        assert!(actual.is_nan(), "{label}: expected NaN, got {actual}");
        return;
    }
    if expected.is_infinite() {
        assert!(
            actual.is_infinite() && actual.is_sign_positive() == expected.is_sign_positive(),
            "{label}: expected {expected}, got {actual}"
        );
        return;
    }
    let scale = expected.abs().max(1.0);
    let rel = (actual - expected).abs() / scale;
    assert!(rel < 1e-5, "{label}: actual={actual} expected={expected} rel={rel}");
}

fn rand_gauss(rng: &mut u64) -> f64 {
    let u1 = rand_unit_f64(rng).clamp(1e-12, 1.0);
    let u2 = rand_unit_f64(rng);
    (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).cos()
}

fn normalize_f32(mut v: Vec<f32>) -> Vec<f32> {
    let norm = dense_dot(&v, &v).sqrt();
    if norm > 0.0 && norm.is_finite() {
        let inv = 1.0 / norm;
        for x in &mut v {
            *x = (f64::from(*x) * inv) as f32;
        }
    }
    v
}

#[test]
fn vector_fast_f32_simd_matches_scalar_0_to_2048() {
    let mut a = Vec::with_capacity(2048);
    let mut b = Vec::with_capacity(2048);
    for i in 0..2048usize {
        a.push(((i as f32) * 0.371 + 0.25).sin() * 1.7 + ((i % 13) as f32) * 0.125 - 0.75);
        b.push(((i as f32) * 0.531 + 0.15).cos() * 1.3 - ((i % 11) as f32) * 0.09 + 0.4);
    }
    for len in 0..=2048usize {
        let sa = &a[..len];
        let sb = &b[..len];
        assert_rel_eq_f32(fast_dot_f32(sa, sb), fast_dot_f32_scalar(sa, sb), &format!("dot len={len}"));
        assert_rel_eq_f32(fast_l2_sq_f32(sa, sb), fast_l2_sq_f32_scalar(sa, sb), &format!("l2 len={len}"));
        assert_rel_eq_f32(fast_l1_f32(sa, sb), fast_l1_f32_scalar(sa, sb), &format!("l1 len={len}"));
    }
    // NaN / Inf edge cases
    let o = vec![1.0f32; 131];
    let mut nan_v = o.clone();
    nan_v[130] = f32::NAN;
    assert!(fast_dot_f32(&nan_v, &o).is_nan());
    assert!(fast_l2_sq_f32(&nan_v, &o).is_nan());
    assert!(fast_l1_f32(&nan_v, &o).is_nan());

    let mut inf_v = o.clone();
    inf_v[130] = f32::INFINITY;
    assert_rel_eq_f32(fast_dot_f32(&inf_v, &o), fast_dot_f32_scalar(&inf_v, &o), "inf dot");
    assert_rel_eq_f32(fast_l2_sq_f32(&inf_v, &o), fast_l2_sq_f32_scalar(&inf_v, &o), "inf l2");
    assert_rel_eq_f32(fast_l1_f32(&inf_v, &o), fast_l1_f32_scalar(&inf_v, &o), "inf l1");
}

fn build_test_hnsw_graph<const M: u8>(
    metric: VectorMetric,
    vecs: &[Vec<f32>],
    m: usize,
    ef_c: usize,
) -> CachedHnswGraph {
    let n = vecs.len();
    let dim = vecs[0].len();
    let m0 = m * 2;
    let mut flat = Vec::with_capacity(n * dim);
    let mut is_zero = if metric == VectorMetric::Cosine { Vec::with_capacity(n) } else { Vec::new() };
    for v in vecs {
        if metric == VectorMetric::Cosine {
            let norm = dense_dot(v, v).sqrt();
            if norm > 0.0 && norm.is_finite() {
                let inv = 1.0 / norm;
                for &x in v {
                    flat.push((f64::from(x) * inv) as f32);
                }
                is_zero.push(false);
            } else {
                flat.resize(flat.len() + dim, 0.0);
                is_zero.push(true);
            }
        } else {
            flat.extend_from_slice(v);
        }
    }

    let mut l0_edges: Vec<u32> = vec![0u32; n * m0];
    let mut l0_dists: Vec<f32> = vec![0.0f32; n * m0];
    let mut l0_len: Vec<u8> = vec![0u8; n];
    let mut l0_sel_mask: Vec<u128> = vec![0u128; n];
    let mut l0_tested_mask: Vec<u128> = vec![0u128; n];
    let mut upper_slot: Vec<u32> = vec![u32::MAX; n];
    let mut upper_nodes: Vec<Vec<Vec<u32>>> = Vec::new();
    let mut visited: Vec<u32> = vec![0u32; n];
    let mut visit_gen: u32 = 0;
    let mut candidates: BinaryHeap<MinDistF32> = BinaryHeap::with_capacity(ef_c * 2);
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
    let mut rng_state = 0x517C_C1B7_2722_0A95u64;
    let mut entry_idx = 0u32;
    let mut max_level = 0u32;

    for idx_usize in 0..n {
        let idx = idx_usize as u32;
        let level = random_level(m, &mut rng_state);
        if level > 0 {
            upper_slot[idx_usize] = upper_nodes.len() as u32;
            upper_nodes.push(vec![Vec::new(); level as usize]);
        }
        if idx_usize == 0 {
            entry_idx = idx;
            max_level = level;
            continue;
        }
        let mut cur_id = entry_idx;
        let mut cur_dist = metric_dist_f32::<M>(
            row_slice(&flat, dim, idx),
            row_slice(&flat, dim, entry_idx),
        );
        let vecs = FlatVecs { flat: &flat, dim };
        if max_level > level {
            (cur_id, cur_dist) = search_upper_greedy_f32::<M>(
                vecs, FlatUpperGraph { slot: &upper_slot, nodes: &upper_nodes },
                LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
                max_level as usize, (level + 1) as usize,
            );
        }
        let top_connect = level.min(max_level);
        for lc in (1..=top_connect).rev() {
            let layer = lc as usize;
            search_upper_layer_f32::<M>(
                vecs, FlatUpperGraph { slot: &upper_slot, nodes: &upper_nodes },
                LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
                ef_c, layer,
                BeamScratchF32 { visited: &mut visited, visit_gen: &mut visit_gen, candidates: &mut candidates, results: &mut results, out_cands: &mut cands_buf },
            );
            let _ = select_neighbors_forward_f32::<M>(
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
                    let nb_row = row_slice(&flat, dim, nb_id);
                    upper_scored.clear();
                    for &other_id in nb_list.iter() {
                        let d = if other_id == idx {
                            d_nb
                        } else {
                            metric_dist_f32::<M>(nb_row, row_slice(&flat, dim, other_id))
                        };
                        upper_scored.push((d, other_id));
                    }
                    let _ = select_neighbors_forward_f32::<M>(
                        vecs, &mut upper_scored, m,
                        SelectScratchF32 { selected: &mut selected_buf, discarded: &mut discarded_buf, keep_flags: &mut keep_flags_buf, out_pairs: &mut upper_out_tmp },
                    );
                    nb_list.clear();
                    nb_list.extend(upper_out_tmp.iter().map(|&(_, id)| id));
                }
            }
        }
        search_layer0_f32::<M>(
            vecs, FlatL0Graph { edges: &l0_edges, len: &l0_len, m0 },
            LayerEntryF32 { query_idx: idx, entry_id: cur_id, entry_dist: cur_dist },
            ef_c,
            BeamScratchF32 { visited: &mut visited, visit_gen: &mut visit_gen, candidates: &mut candidates, results: &mut results, out_cands: &mut cands_buf },
        );
        let (sel_mask, tested_mask) = select_neighbors_forward_f32::<M>(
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
            add_reverse_edge_l0_f32::<M>(
                vecs,
                L0AdjMut { edges: &mut l0_edges, dists: &mut l0_dists, len: &mut l0_len, sel_mask: &mut l0_sel_mask, tested_mask: &mut l0_tested_mask, m0 },
                ReverseEdgeF32 { nb_id, new_id: idx, d_new: d_nb },
                ReverseEdgeScratch { selected: &mut selected_buf, discarded: &mut discarded_buf, merged_ids: &mut merged_ids, merged_dists: &mut merged_dists },
            );
        }
        if level > max_level {
            entry_idx = idx;
            max_level = level;
        }
    }

    let mut l0_offsets = Vec::with_capacity(n + 1);
    let mut csr_edges = Vec::with_capacity(n * m0);
    l0_offsets.push(0);
    for i in 0..n {
        let base = i * m0;
        let deg = l0_len[i] as usize;
        csr_edges.extend_from_slice(&l0_edges[base..base + deg]);
        l0_offsets.push(csr_edges.len() as u32);
    }
    let rowids: Vec<u64> = (1..=n as u64).collect();
    CachedHnswGraph {
        metric,
        entry_idx: entry_idx as usize,
        max_level,
        rowids,
        flat_dim: dim,
        flat_f32: flat,
        is_zero,
        fallback_elems: Vec::new(),
        l0_offsets,
        l0_edges: csr_edges,
        upper_slot,
        upper_nodes,
        approx_bytes: 0,
    }
}

#[test]
fn vector_hnsw_cached_search_recall_at_10_is_exact() {
    let n = 400usize;
    let dim = 128usize;
    let mut rng = 0xCAFE_BABE_1234_5678u64;
    let vecs: Vec<Vec<f32>> = (0..n)
        .map(|_| (0..dim).map(|_| (rand_unit_f64(&mut rng) * 2.0 - 1.0) as f32).collect())
        .collect();
    let queries: Vec<Vec<f32>> = (0..10)
        .map(|i| {
            let mut q = vecs[(i * 37) % n].clone();
            for (j, x) in q.iter_mut().enumerate() {
                *x += (((j as f64 * 0.13).sin()) * 0.01) as f32;
            }
            q
        })
        .collect();

    let cases: &[(VectorMetric, u8)] = &[
        (VectorMetric::L2, METRIC_L2),
        (VectorMetric::Cosine, METRIC_COSINE),
        (VectorMetric::InnerProduct, METRIC_IP),
        (VectorMetric::L1, METRIC_L1),
    ];
    for &(metric, m_tag) in cases {
        let graph = match m_tag {
            METRIC_L2 => build_test_hnsw_graph::<METRIC_L2>(metric, &vecs, 16, 128),
            METRIC_COSINE => build_test_hnsw_graph::<METRIC_COSINE>(metric, &vecs, 16, 128),
            METRIC_IP => build_test_hnsw_graph::<METRIC_IP>(metric, &vecs, 16, 128),
            _ => build_test_hnsw_graph::<METRIC_L1>(metric, &vecs, 16, 128),
        };
        let words = n.div_ceil(64);
        let mut vis = vec![0u64; words];
        let mut cands = BinaryHeap::new();
        let mut results = BinaryHeap::new();
        let mut out_keys = Vec::new();
        let mut hits = 0usize;
        let total = queries.len() * 10;

        for q in &queries {
            vis.fill(0);
            let mut exact: Vec<(f64, u64)> = vecs
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    let d = match metric {
                        VectorMetric::L2 => dense_l2_squared(q, v),
                        VectorMetric::Cosine => dense_cosine_distance(q, v),
                        VectorMetric::InnerProduct => -dense_dot(q, v),
                        VectorMetric::L1 => dense_l1(q, v),
                        _ => unreachable!(),
                    };
                    (d, (i + 1) as u64)
                })
                .collect();
            exact.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let truth: Vec<u64> = exact.iter().take(10).map(|&(_, id)| id).collect();

            let approx = match m_tag {
                METRIC_L2 => search_cached_flat_f32::<METRIC_L2>(
                    &graph, CachedFlatQuery { q, query_is_zero: false, ef: 128 }, &mut vis, &mut cands, &mut results, &mut out_keys,
                ),
                METRIC_COSINE => {
                    let unit = normalize_f32(q.clone());
                    search_cached_flat_f32::<METRIC_COSINE>(
                        &graph, CachedFlatQuery { q: &unit, query_is_zero: false, ef: 128 }, &mut vis, &mut cands, &mut results, &mut out_keys,
                    )
                }
                METRIC_IP => search_cached_flat_f32::<METRIC_IP>(
                    &graph, CachedFlatQuery { q, query_is_zero: false, ef: 128 }, &mut vis, &mut cands, &mut results, &mut out_keys,
                ),
                _ => search_cached_flat_f32::<METRIC_L1>(
                    &graph, CachedFlatQuery { q, query_is_zero: false, ef: 128 }, &mut vis, &mut cands, &mut results, &mut out_keys,
                ),
            };
            for id in &truth {
                if approx[..10].contains(id) {
                    hits += 1;
                }
            }
        }
        let recall = hits as f64 / total as f64;
        assert!(
            (recall - 1.0).abs() < 1e-12,
            "metric={metric:?}: expected recall@10 = 1.0000, got {recall:.4} ({hits}/{total})"
        );
    }
}

/// Verifies clustered 128-dim cosine recall@10 >= 0.95 at both `ef_search=40` and `ef_search=100`
/// (with `m=16, ef_construction=64`), plus exact non-decreasing distance ordering.
///
/// Reference 10k x 128 cosine measurements (Wave 37, release mode, `m=16, ef_construction=64`):
/// - Isotropic Gaussian unit vectors (`d1=0.6700, d10=0.7274, d100=0.7957, d10/d100=0.914`):
///   `ef_s=40`: 0.5400, `ef_s=100`: 0.7960, `ef_s=200`: 0.9440, `ef_s=400`: 0.9910
///   (matches textbook f64 HNSW Algorithm 1-4 exactly to 4 decimal places).
/// - Clustered unit vectors (50 clusters, sigma=0.08):
///   `ef_s=40`: 1.0000, `ef_s=100`: 1.0000, `ef_s=200`: 1.0000.
#[test]
fn vector_hnsw_clustered_recall_and_distance_ordering() {
    let n = 600usize;
    let dim = 128usize;
    let n_clusters = 20usize;
    let k = 10usize;
    let mut rng = 777u64;
    let centers: Vec<Vec<f32>> = (0..n_clusters)
        .map(|_| normalize_f32((0..dim).map(|_| rand_gauss(&mut rng) as f32).collect()))
        .collect();
    let vecs: Vec<Vec<f32>> = (0..n)
        .map(|i| {
            let c = &centers[i % n_clusters];
            normalize_f32(c.iter().map(|&x| x + (rand_gauss(&mut rng) * 0.08) as f32).collect())
        })
        .collect();
    let queries: Vec<Vec<f32>> = (0..25)
        .map(|i| {
            let c = &centers[(i * 7) % n_clusters];
            normalize_f32(c.iter().map(|&x| x + (rand_gauss(&mut rng) * 0.08) as f32).collect())
        })
        .collect();

    let graph = build_test_hnsw_graph::<METRIC_COSINE>(VectorMetric::Cosine, &vecs, 16, 64);
    let words = n.div_ceil(64);
    let mut vis = vec![0u64; words];
    let mut cands = BinaryHeap::new();
    let mut results = BinaryHeap::new();
    let mut out_keys = Vec::new();

    for ef_s in [40usize, 100usize] {
        let mut hits = 0usize;
        let total = queries.len() * k;
        for q in &queries {
            vis.fill(0);
            let mut exact: Vec<(f64, u64)> = vecs
                .iter()
                .enumerate()
                .map(|(i, v)| (dense_cosine_distance(q, v), (i + 1) as u64))
                .collect();
            exact.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let truth: Vec<u64> = exact.iter().take(k).map(|&(_, id)| id).collect();

            let approx = search_cached_flat_f32::<METRIC_COSINE>(
                &graph, CachedFlatQuery { q, query_is_zero: false, ef: ef_s }, &mut vis, &mut cands, &mut results, &mut out_keys,
            );
            assert!(approx.len() >= k, "ef_s={ef_s}: returned fewer than {k} results");
            let mut prev_d = f64::NEG_INFINITY;
            for &id in &approx[..k] {
                let d = dense_cosine_distance(q, &vecs[(id - 1) as usize]);
                assert!(
                    d + 1e-6 >= prev_d,
                    "ef_s={ef_s}: distance ordering violation: {prev_d} -> {d}"
                );
                prev_d = prev_d.max(d);
            }
            for id in &truth {
                if approx[..k].contains(id) {
                    hits += 1;
                }
            }
        }
        let recall = hits as f64 / total as f64;
        assert!(
            recall >= 0.95,
            "clustered 600x128 cosine ef_s={ef_s}: expected recall@10 >= 0.95, got {recall:.4}"
        );
    }
}

/// Fuzzes `add_reverse_edge_l0_f32` directly against a fresh `select_neighbors_forward_f32`
/// pass on the full `m0 + 1` merged candidate list on every single reverse insertion.
#[test]
fn vector_hnsw_add_reverse_edge_exact_fuzz() {
    let n = 160usize;
    let dim = 16usize;
    let mut rng = 0x9999_1380_BEEF_4242u64;
    let mut flat = Vec::with_capacity(n * dim);
    for _ in 0..n {
        let v = normalize_f32((0..dim).map(|_| (rand_unit_f64(&mut rng) * 2.0 - 1.0) as f32).collect());
        flat.extend_from_slice(&v);
    }
    let mut sel = Vec::new();
    let mut disc = Vec::new();
    let mut flags = Vec::new();
    let mut merged_ids = Vec::new();
    let mut merged_dists = Vec::new();
    let mut out_pairs = Vec::new();

    // Test m0=16, m0=64 (m=32, crosses u64 boundary), and m0=126 (m=63, max u128 mask).
    for m0 in [16usize, 64usize, 126usize] {
        let mut l0_edges = vec![0u32; m0];
        let mut l0_dists = vec![0.0f32; m0];
        let mut l0_len = vec![0u8; 1];
        let mut l0_sel_mask = vec![0u128; 1];
        let mut l0_tested_mask = vec![0u128; 1];
        for new_id in 1..n as u32 {
            let d_new = metric_dist_f32::<METRIC_COSINE>(row_slice(&flat, dim, 0), row_slice(&flat, dim, new_id));
            let cur_len = l0_len[0] as usize;
            let mut expected_cands: Vec<(f32, u32)> = (0..cur_len).map(|j| (l0_dists[j], l0_edges[j])).collect();
            expected_cands.push((d_new, new_id));
            let vecs = FlatVecs { flat: &flat, dim };
            let (exp_sel, exp_tested) = select_neighbors_forward_f32::<METRIC_COSINE>(
                vecs, &mut expected_cands, m0,
                SelectScratchF32 { selected: &mut sel, discarded: &mut disc, keep_flags: &mut flags, out_pairs: &mut out_pairs },
            );
            add_reverse_edge_l0_f32::<METRIC_COSINE>(
                vecs,
                L0AdjMut { edges: &mut l0_edges, dists: &mut l0_dists, len: &mut l0_len, sel_mask: &mut l0_sel_mask, tested_mask: &mut l0_tested_mask, m0 },
                ReverseEdgeF32 { nb_id: 0, new_id, d_new },
                ReverseEdgeScratch { selected: &mut sel, discarded: &mut disc, merged_ids: &mut merged_ids, merged_dists: &mut merged_dists },
            );
            let got_len = l0_len[0] as usize;
            let got_pairs: Vec<(f32, u32)> = (0..got_len).map(|j| (l0_dists[j], l0_edges[j])).collect();
            assert_eq!(got_pairs, out_pairs, "m0={m0} step new_id={new_id}: pruned list mismatch");
            if got_len == m0 {
                assert_eq!(l0_sel_mask[0] & l0_tested_mask[0], exp_sel & exp_tested, "m0={m0} step {new_id}: sel_mask");
                assert_eq!(l0_tested_mask[0], exp_tested, "m0={m0} step {new_id}: tested_mask");
            }
        }
    }
}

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
