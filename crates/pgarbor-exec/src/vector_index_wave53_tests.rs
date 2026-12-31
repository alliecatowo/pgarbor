use super::*;
use crate::context::{ExecContext, NoGuc, NoServices, SessionEnv};
use crate::memtxn::MemTxn;
use crate::runtime::Runtime;
use pgarbor_types::context::IoConfig;
use std::cell::Cell;

fn with_test_ex<T>(f: impl FnOnce(&mut Executor) -> Result<T>) -> T {
    let (_kv, env) = pgarbor_catalog::testing::bootstrapped().expect("bootstrap");
    let mut txn = MemTxn::new();
    let guc = NoGuc;
    let services = NoServices;
    let rng = Cell::new(1u128);
    let se = SessionEnv::new(env, IoConfig::default(), &guc, &services, &rng, 0, 0);
    let mut cx = ExecContext::new(&mut txn, se);
    let mut rt = Runtime::default();
    let mut ex = Executor::new(&mut rt, &mut cx);
    f(&mut ex).expect("exec")
}

#[test]
fn sq8_iterative_scan_retains_reranked_overflow_and_drops_vanished_nodes() {
    with_test_ex(|ex| {
        let idx_oid = 77701u32;
        let metric = VectorMetric::L2;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![1.0f32, 0.0]),
            (3u64, vec![2.0f32, 0.0]),
            (4u64, vec![3.0f32, 0.0]),
            (5u64, vec![4.0f32, 0.0]),
        ];
        let info = VectorIndexInfo {
            am: VectorAm::Hnsw,
            metric,
            m: 16,
            ef_construction: 64,
            lists: 1,
            quant: crate::vector_sq8::HnswQuantOptions {
                quant_mode: crate::vector_sq8::QUANT_SQ8,
                rerank: true,
                rerank_k_mult: 4,
                node_cache_mb: 1,
            },
        };
        let mut meta = HnswMeta::new(info);
        meta.entry_point = Some(1);
        meta.max_level = 0;
        meta.count = vecs.len() as u64;
        meta.dim = 2;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        let rowids: Vec<u64> = vecs.iter().map(|(r, _)| *r).collect();
        for (rowid, v) in &vecs {
            let nbs: Vec<Vec<usize>> = vec![(0..vecs.len()).filter(|&j| vecs[j].0 != *rowid).collect()];
            let mut buf = Vec::new();
            encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(v.clone()), &nbs, &rowids)?;
            ex.txn().put(&node_key(idx_oid, *rowid), &buf)?;
            let qb = crate::vector_sq8::encode_sq8_if_supported(metric, v).expect("sq8");
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, *rowid), &qb)?;
        }
        // Delete TAG_NODE for rowid 3 while leaving its TAG_SQ8 record behind to simulate vanished node.
        ex.txn().delete(&node_key(idx_oid, 3))?;

        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::StrictOrder;
        search.ef = 2;

        let b1 = search.next_batch(ex)?;
        assert_eq!(b1, vec![1, 2]);
        assert_eq!(search.scanned, 2);
        assert!(!search.exhausted, "overflow entries must remain pending");
        assert_eq!(search.pending_reranked.len(), 2, "rowids 4 and 5 should be retained (3 dropped)");

        let b2 = search.next_batch(ex)?;
        assert_eq!(b2, vec![4, 5]);
        assert_eq!(search.scanned, 4);
        assert!(search.exhausted);
        assert!(search.next_batch(ex)?.is_empty());
        Ok(())
    });
}

#[test]
fn sq8_init_falls_back_cleanly_when_entry_point_lacks_sq8() {
    with_test_ex(|ex| {
        let idx_oid = 77702u32;
        let metric = VectorMetric::L2;
        let info = VectorIndexInfo {
            am: VectorAm::Hnsw,
            metric,
            m: 16,
            ef_construction: 64,
            lists: 1,
            quant: crate::vector_sq8::HnswQuantOptions {
                quant_mode: crate::vector_sq8::QUANT_SQ8,
                rerank: true,
                rerank_k_mult: 2,
                node_cache_mb: 1,
            },
        };
        let mut meta = HnswMeta::new(info);
        meta.entry_point = Some(1);
        meta.count = 1;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        let mut buf = Vec::new();
        encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(vec![1.0, 2.0]), &[vec![]], &[1])?;
        ex.txn().put(&node_key(idx_oid, 1), &buf)?;
        // Intentionally omit TAG_SQ8 for entry point.

        let mut search = HnswSearch::new(ex, idx_oid, info, vec![1.0, 2.0]);
        assert!(search.sq8_query.is_some());
        let res = search.next_batch(ex)?;
        assert_eq!(res, vec![1]);
        assert!(search.sq8_query.is_none(), "missing entry TAG_SQ8 must disable SQ8 to avoid mixed distances");
        Ok(())
    });
}

#[test]
fn push_u32_offset_rejects_overflow() {
    let mut offs = Vec::new();
    assert!(push_u32_offset(&mut offs, 42, "key").is_ok());
    assert_eq!(offs, vec![42]);
    let err = push_u32_offset(&mut offs, (u32::MAX as usize) + 1, "value").unwrap_err();
    assert_eq!(err.sqlstate, SqlState::PROGRAM_LIMIT_EXCEEDED);
}

fn seed_sq8_graph(
    ex: &mut Executor,
    idx_oid: Oid,
    vecs: &[(u64, Vec<f32>)],
    rerank: bool,
    rerank_k_mult: usize,
) -> Result<VectorIndexInfo> {
    let metric = VectorMetric::L2;
    let info = VectorIndexInfo {
        am: VectorAm::Hnsw,
        metric,
        m: 16,
        ef_construction: 64,
        lists: 1,
        quant: crate::vector_sq8::HnswQuantOptions {
            quant_mode: crate::vector_sq8::QUANT_SQ8,
            rerank,
            rerank_k_mult,
            node_cache_mb: 1,
        },
    };
    let mut meta = HnswMeta::new(info);
    meta.entry_point = Some(vecs[0].0);
    meta.max_level = 0;
    meta.count = vecs.len() as u64;
    meta.dim = vecs[0].1.len() as u32;
    ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
    let rowids: Vec<u64> = vecs.iter().map(|(r, _)| *r).collect();
    for (rowid, v) in vecs {
        let nbs: Vec<Vec<usize>> =
            vec![(0..vecs.len()).filter(|&j| vecs[j].0 != *rowid).collect()];
        let mut buf = Vec::new();
        encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(v.clone()), &nbs, &rowids)?;
        ex.txn().put(&node_key(idx_oid, *rowid), &buf)?;
        let qb = crate::vector_sq8::encode_sq8_if_supported(metric, v).expect("sq8");
        ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, *rowid), &qb)?;
    }
    Ok(info)
}

#[test]
fn sq8_strict_order_across_batch_boundaries() {
    with_test_ex(|ex| {
        let idx_oid = 77703u32;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![1.0f32, 0.0]),
            (3u64, vec![10.0f32, 0.0]),
            (4u64, vec![11.0f32, 0.0]),
            (5u64, vec![3.0f32, 0.0]),
        ];
        let info = seed_sq8_graph(ex, idx_oid, &vecs, true, 1)?;
        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::StrictOrder;
        search.ef = 2;
        search.init(ex)?;
        // Seed stale far leftovers in pending_reranked while closer node 5 remains in candidates.
        search.pending_reranked.push(MinDist { dist: 100.0, id: 3 });
        search.pending_reranked.push(MinDist { dist: 121.0, id: 4 });
        search.visited.insert(3);
        search.visited.insert(4);
        search.visited.insert(5);
        search.candidates.push(MinDist { dist: 9.0, id: 5 });

        let mut all_ids = Vec::new();
        let b1 = search.next_batch(ex)?;
        assert!(!b1.is_empty());
        all_ids.extend(b1);
        // Expand batch size to force merging remaining pending leftovers with newly searched nodes.
        search.ef = 3;
        while !search.exhausted {
            let b = search.next_batch(ex)?;
            if b.is_empty() {
                assert!(search.exhausted, "must never return empty batch with !exhausted");
            }
            all_ids.extend(b);
        }
        let dist_of = |id: u64| {
            let v = &vecs.iter().find(|(r, _)| *r == id).expect("vec").1;
            crate::vector_sq8::exact_f32_distance(VectorMetric::L2, &[0.0, 0.0], v)
        };
        for pair in all_ids.windows(2) {
            assert!(
                dist_of(pair[0]) <= dist_of(pair[1]),
                "strict order violated across batch boundary: {:?} ({}) > {:?} ({})",
                pair[0], dist_of(pair[0]), pair[1], dist_of(pair[1]),
            );
        }
        assert!(all_ids.contains(&5) && all_ids.contains(&3) && all_ids.contains(&4));
        Ok(())
    });
}

#[test]
fn sq8_vanished_nodes_no_early_stop_and_no_ghost_rowids() {
    with_test_ex(|ex| {
        // Case 1: rerank=true with vanished TAG_NODEs must NOT return Ok(vec![]) with !exhausted.
        let idx_rerank = 77704u32;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![1.0f32, 0.0]),
            (3u64, vec![2.0f32, 0.0]),
            (4u64, vec![3.0f32, 0.0]),
            (5u64, vec![4.0f32, 0.0]),
        ];
        let info_r = seed_sq8_graph(ex, idx_rerank, &vecs, true, 1)?;
        // Vanish nodes 2, 3, 4 while keeping their TAG_SQ8 records.
        for vanished in [2u64, 3, 4] {
            ex.txn().delete(&node_key(idx_rerank, vanished))?;
        }
        let mut s_r = HnswSearch::new(ex, idx_rerank, info_r, vec![0.0f32, 0.0]);
        s_r.mode = IterativeScan::StrictOrder;
        s_r.ef = 2;
        let mut found_r = Vec::new();
        loop {
            let batch = s_r.next_batch(ex)?;
            if batch.is_empty() {
                assert!(s_r.exhausted, "must never return empty batch with !exhausted");
                break;
            }
            found_r.extend(batch);
        }
        assert_eq!(found_r, vec![1, 5]);

        // Case 2: rerank=false must NEVER emit vanished ghost rowids.
        let idx_no_rerank = 77705u32;
        let info_nr = seed_sq8_graph(ex, idx_no_rerank, &vecs, false, 1)?;
        for vanished in [2u64, 3, 4] {
            ex.txn().delete(&node_key(idx_no_rerank, vanished))?;
        }
        let mut s_nr = HnswSearch::new(ex, idx_no_rerank, info_nr, vec![0.0f32, 0.0]);
        s_nr.mode = IterativeScan::StrictOrder;
        s_nr.ef = 2;
        let mut found_nr = Vec::new();
        loop {
            let batch = s_nr.next_batch(ex)?;
            if batch.is_empty() {
                assert!(s_nr.exhausted, "must never return empty batch with !exhausted");
                break;
            }
            found_nr.extend(batch);
        }
        assert_eq!(found_nr, vec![1, 5]);
        Ok(())
    });
}

#[test]
fn sq8_missing_neighbor_sq8_encodes_on_the_fly_without_error() {
    with_test_ex(|ex| {
        let idx_oid = 77706u32;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![1.0f32, 0.0]),
            (3u64, vec![2.0f32, 0.0]),
        ];
        let info = seed_sq8_graph(ex, idx_oid, &vecs, false, 1)?;
        // Drop TAG_SQ8 for neighbor 2 so beam expansion hits the on-the-fly SQ8 fallback.
        ex.txn().delete(&crate::vector_sq8::sq8_key(idx_oid, 2))?;
        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::StrictOrder;
        search.ef = 3;
        let res = search.next_batch(ex)?;
        assert_eq!(res, vec![1, 2, 3]);
        assert!(
            search.sq8_cache_get_qbytes(2).is_some(),
            "on-the-fly encoded SQ8 bytes must be cached"
        );
        Ok(())
    });
}

#[test]
fn sq8_strict_order_rerank_does_not_skip_closer_candidate_with_higher_sq8_dist() {
    with_test_ex(|ex| {
        let idx_oid = 77707u32;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![3.0f32, 0.0]),   // exact dist = 9.0
            (3u64, vec![2.9f32, 0.0]),   // exact dist = 8.41
            (4u64, vec![10.0f32, 0.0]),  // exact dist = 100.0
        ];
        let info = seed_sq8_graph(ex, idx_oid, &vecs, true, 1)?;
        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::StrictOrder;
        search.ef = 1;
        search.initialized = true;
        // Seed exact pending node 2 (dist 9.0) and un-expanded candidate 3 with SQ8 distance
        // rounded slightly above 9.0 (9.5) while its exact distance is smaller (8.41).
        search.visited.insert(1);
        search.visited.insert(2);
        search.visited.insert(3);
        search.visited.insert(4);
        search.emitted.insert(1);
        search.pending_reranked.push(MinDist { dist: 9.0, id: 2 });
        search.pending_reranked.push(MinDist { dist: 100.0, id: 4 });
        search.candidates.push(MinDist { dist: 9.5, id: 3 });

        let mut all_ids = Vec::new();
        while !search.exhausted {
            let batch = search.next_batch(ex)?;
            all_ids.extend(batch);
        }
        assert_eq!(all_ids, vec![3, 2, 4]);
        Ok(())
    });
}

#[test]
fn sq8_strict_order_no_rerank_refreshes_past_first_expansion() {
    with_test_ex(|ex| {
        let idx_oid = 77708u32;
        let metric = VectorMetric::L2;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![5.0f32, 0.0]),
            (3u64, vec![2.0f32, 0.0]),
            (4u64, vec![1.0f32, 0.0]),
        ];
        let info = VectorIndexInfo {
            am: VectorAm::Hnsw,
            metric,
            m: 16,
            ef_construction: 64,
            lists: 1,
            quant: crate::vector_sq8::HnswQuantOptions {
                quant_mode: crate::vector_sq8::QUANT_SQ8,
                rerank: false,
                rerank_k_mult: 1,
                node_cache_mb: 1,
            },
        };
        let mut meta = HnswMeta::new(info);
        meta.entry_point = Some(1);
        meta.max_level = 0;
        meta.count = vecs.len() as u64;
        meta.dim = 2;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        let rowids: Vec<u64> = vecs.iter().map(|(r, _)| *r).collect();
        // Chain: 1 -> 2 -> 3 -> 4 so closer nodes are discovered after the first expansion.
        let adj: [&[usize]; 4] = [&[1], &[2], &[3], &[]];
        for (idx, (rowid, v)) in vecs.iter().enumerate() {
            let mut buf = Vec::new();
            encode_hnsw_node_into(&mut buf, 0, &Elem::Dense(v.clone()), &[adj[idx].to_vec()], &rowids)?;
            ex.txn().put(&node_key(idx_oid, *rowid), &buf)?;
            let qb = crate::vector_sq8::encode_sq8_if_supported(metric, v).expect("sq8");
            ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, *rowid), &qb)?;
        }
        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::StrictOrder;
        search.ef = 1;
        let mut all_ids = Vec::new();
        while !search.exhausted {
            let batch = search.next_batch(ex)?;
            all_ids.extend(batch);
        }
        // Entry node 1 is emitted first, then expanding 2 discovers 3 then 4; continuing to
        // refresh past the first expansion must visit 4 before emitting 3 or 2.
        assert_eq!(all_ids, vec![1, 4, 3, 2]);
        Ok(())
    });
}

#[test]
fn sq8_upper_layer_missing_sq8_encodes_and_caches() {
    with_test_ex(|ex| {
        let idx_oid = 77709u32;
        let metric = VectorMetric::L2;
        let info = VectorIndexInfo {
            am: VectorAm::Hnsw,
            metric,
            m: 16,
            ef_construction: 64,
            lists: 1,
            quant: crate::vector_sq8::HnswQuantOptions {
                quant_mode: crate::vector_sq8::QUANT_SQ8,
                rerank: false,
                rerank_k_mult: 1,
                node_cache_mb: 1,
            },
        };
        let mut meta = HnswMeta::new(info);
        meta.entry_point = Some(1);
        meta.max_level = 1;
        meta.count = 2;
        meta.dim = 2;
        ex.txn().put(&meta_key(idx_oid), &meta.encode())?;
        let rowids = vec![1u64, 2u64];
        let mut buf1 = Vec::new();
        encode_hnsw_node_into(&mut buf1, 1, &Elem::Dense(vec![10.0, 0.0]), &[vec![1], vec![1]], &rowids)?;
        ex.txn().put(&node_key(idx_oid, 1), &buf1)?;
        let qb1 = crate::vector_sq8::encode_sq8_if_supported(metric, &[10.0, 0.0]).expect("sq8");
        ex.txn().put(&crate::vector_sq8::sq8_key(idx_oid, 1), &qb1)?;
        let mut buf2 = Vec::new();
        encode_hnsw_node_into(&mut buf2, 1, &Elem::Dense(vec![0.0, 0.0]), &[vec![0], vec![0]], &rowids)?;
        ex.txn().put(&node_key(idx_oid, 2), &buf2)?;
        // Intentionally omit TAG_SQ8 for upper-layer neighbor 2.

        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0, 0.0]);
        search.init(ex)?;
        assert!(
            search.sq8_cache_get_qbytes(2).is_some(),
            "upper-layer descent must cache on-the-fly encoded SQ8 bytes"
        );
        assert_eq!(search.candidates.peek().map(|c| c.id), Some(2));
        Ok(())
    });
}

#[test]
fn sq8_strict_order_rerank_persists_expanded_cap_across_batches() {
    with_test_ex(|ex| {
        let idx_oid = 77710u32;
        let vecs = vec![
            (1u64, vec![0.0f32, 0.0]),
            (2u64, vec![2.0f32, 0.0]),
            (3u64, vec![1.0f32, 0.0]),
            (4u64, vec![3.0f32, 0.0]),
            (5u64, vec![4.0f32, 0.0]),
        ];
        let info = seed_sq8_graph(ex, idx_oid, &vecs, true, 1)?;
        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::StrictOrder;
        search.ef = 1;
        search.initialized = true;
        // Pre-consume all but 2 expansions of MAX_SCAN_TUPLES so batch 1 exhausts the cap.
        search.sq8_expanded = MAX_SCAN_TUPLES - 2;
        for id in [1u64, 2, 3, 4, 5] {
            search.visited.insert(id);
        }
        search.emitted.insert(1);
        search.candidates.push(MinDist { dist: 1.0, id: 2 });
        search.candidates.push(MinDist { dist: 2.0, id: 3 });
        search.candidates.push(MinDist { dist: 3.0, id: 4 });
        search.candidates.push(MinDist { dist: 4.0, id: 5 });

        let b1 = search.next_batch(ex)?;
        assert_eq!(b1, vec![3]);
        assert_eq!(search.sq8_expanded, MAX_SCAN_TUPLES);
        assert!(!search.exhausted, "remaining reranked item must still be drained");
        assert_eq!(search.candidates.len(), 2);

        // Second batch must NOT reset expansion counter or pop the remaining candidates.
        let b2 = search.next_batch(ex)?;
        assert_eq!(b2, vec![2]);
        assert_eq!(search.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(search.candidates.len(), 2);
        assert!(search.exhausted, "exhausted once pending is empty and expansion cap reached");

        // Also verify starting at the cap expands zero candidates while still draining pending.
        let mut capped = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        capped.mode = IterativeScan::StrictOrder;
        capped.ef = 1;
        capped.initialized = true;
        capped.sq8_expanded = MAX_SCAN_TUPLES;
        capped.pending_reranked.push(MinDist { dist: 1.0, id: 3 });
        capped.candidates.push(MinDist { dist: 0.5, id: 2 });
        assert_eq!(capped.next_batch(ex)?, vec![3]);
        assert_eq!(capped.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(capped.candidates.len(), 1);
        assert!(capped.exhausted);
        Ok(())
    });
}

#[test]
fn sq8_vanished_nodes_bounded_by_expand_budget() {
    with_test_ex(|ex| {
        let idx_oid = 77711u32;
        let vecs = vec![(1u64, vec![0.0f32, 0.0])];
        let info = seed_sq8_graph(ex, idx_oid, &vecs, false, 1)?;

        // Full budget: MAX_SCAN_TUPLES + 50 vanished candidates must stop at MAX_SCAN_TUPLES.
        let mut search = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        search.mode = IterativeScan::RelaxedOrder;
        search.ef = 10;
        search.initialized = true;
        let extra = 50usize;
        for id in 100u64..(100 + MAX_SCAN_TUPLES as u64 + extra as u64) {
            search.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = search.next_batch(ex)?;
        assert!(batch.is_empty());
        assert_eq!(search.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(search.candidates.len(), extra);
        assert!(search.exhausted);

        // Partial remaining budget: total pops must never exceed expand_budget across calls.
        let mut partial = HnswSearch::new(ex, idx_oid, info, vec![0.0f32, 0.0]);
        partial.mode = IterativeScan::RelaxedOrder;
        partial.ef = 10;
        partial.initialized = true;
        partial.sq8_expanded = MAX_SCAN_TUPLES - 3;
        for id in 100u64..110 {
            partial.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = partial.next_batch(ex)?;
        assert!(batch.is_empty());
        assert_eq!(partial.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(partial.candidates.len(), 7);
        assert!(partial.exhausted);

        // Mixed live + vanished: 2 live + 10 vanished with expand_budget = 5.
        let mixed_idx = 77712u32;
        let live_vecs = vec![(1u64, vec![0.1f32, 0.0]), (2u64, vec![0.2f32, 0.0])];
        let mixed_info = seed_sq8_graph(ex, mixed_idx, &live_vecs, false, 1)?;
        let mut mixed = HnswSearch::new(ex, mixed_idx, mixed_info, vec![0.0f32, 0.0]);
        mixed.mode = IterativeScan::RelaxedOrder;
        mixed.ef = 10;
        mixed.initialized = true;
        mixed.sq8_expanded = MAX_SCAN_TUPLES - 5;
        mixed.visited.insert(1);
        mixed.visited.insert(2);
        mixed.candidates.push(MinDist { dist: 0.1, id: 1 });
        mixed.candidates.push(MinDist { dist: 0.2, id: 2 });
        for id in 100u64..110 {
            mixed.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = mixed.next_batch(ex)?;
        assert_eq!(batch, vec![1, 2]);
        assert_eq!(mixed.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(mixed.candidates.len(), 7);
        assert!(mixed.exhausted);

        // Already-emitted live nodes also count against expand_budget.
        let mut dup_live = HnswSearch::new(ex, mixed_idx, mixed_info, vec![0.0f32, 0.0]);
        dup_live.mode = IterativeScan::RelaxedOrder;
        dup_live.ef = 10;
        dup_live.initialized = true;
        dup_live.sq8_expanded = MAX_SCAN_TUPLES - 5;
        dup_live.visited.insert(1);
        dup_live.visited.insert(2);
        dup_live.emitted.insert(1);
        dup_live.emitted.insert(2);
        dup_live.candidates.push(MinDist { dist: 0.1, id: 1 });
        dup_live.candidates.push(MinDist { dist: 0.2, id: 2 });
        for id in 100u64..110 {
            dup_live.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = dup_live.next_batch(ex)?;
        assert!(batch.is_empty());
        assert_eq!(dup_live.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(dup_live.candidates.len(), 7);
        assert!(dup_live.exhausted);

        // StrictOrder + rerank=true with mixed live + vanished and expand_budget = 5.
        let strict_idx = 77713u32;
        let strict_info = seed_sq8_graph(ex, strict_idx, &live_vecs, true, 1)?;
        let mut strict = HnswSearch::new(ex, strict_idx, strict_info, vec![0.0f32, 0.0]);
        strict.mode = IterativeScan::StrictOrder;
        strict.ef = 10;
        strict.initialized = true;
        strict.sq8_expanded = MAX_SCAN_TUPLES - 5;
        strict.visited.insert(1);
        strict.visited.insert(2);
        strict.candidates.push(MinDist { dist: 0.1, id: 1 });
        strict.candidates.push(MinDist { dist: 0.2, id: 2 });
        for id in 100u64..110 {
            strict.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = strict.next_batch(ex)?;
        assert_eq!(batch, vec![1, 2]);
        assert_eq!(strict.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(strict.candidates.len(), 7);
        assert!(strict.exhausted);

        // 0-layer node (TAG_NODE present with no layer 0 neighbors, raw_l0 == None):
        // un-emitted node is queued in raw_batch and counted against expand_budget.
        let zero_idx = 77714u32;
        let zero_info = seed_sq8_graph(ex, zero_idx, &live_vecs, false, 1)?;
        let mut zero_buf = Vec::new();
        encode_hnsw_node_into(&mut zero_buf, 0, &Elem::Dense(vec![0.3f32, 0.0]), &[], &[])?;
        ex.txn().put(&node_key(zero_idx, 3), &zero_buf)?;
        let zero_qb =
            crate::vector_sq8::encode_sq8_if_supported(VectorMetric::L2, &[0.3f32, 0.0]).expect("sq8");
        ex.txn().put(&crate::vector_sq8::sq8_key(zero_idx, 3), &zero_qb)?;

        let mut zero_unemitted = HnswSearch::new(ex, zero_idx, zero_info, vec![0.0f32, 0.0]);
        zero_unemitted.mode = IterativeScan::RelaxedOrder;
        zero_unemitted.ef = 10;
        zero_unemitted.initialized = true;
        zero_unemitted.sq8_expanded = MAX_SCAN_TUPLES - 5;
        zero_unemitted.visited.insert(3);
        zero_unemitted.candidates.push(MinDist { dist: 0.3, id: 3 });
        for id in 100u64..110 {
            zero_unemitted.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = zero_unemitted.next_batch(ex)?;
        assert_eq!(batch, vec![3]);
        assert_eq!(zero_unemitted.sq8_cache_get_l0(3), Some(Vec::new()));
        assert_eq!(zero_unemitted.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(zero_unemitted.candidates.len(), 6);
        assert!(zero_unemitted.exhausted);

        // Already-emitted 0-layer node is counted in skipped_pops against expand_budget.
        let mut zero_emitted = HnswSearch::new(ex, zero_idx, zero_info, vec![0.0f32, 0.0]);
        zero_emitted.mode = IterativeScan::RelaxedOrder;
        zero_emitted.ef = 10;
        zero_emitted.initialized = true;
        zero_emitted.sq8_expanded = MAX_SCAN_TUPLES - 5;
        zero_emitted.visited.insert(3);
        zero_emitted.emitted.insert(3);
        zero_emitted.candidates.push(MinDist { dist: 0.3, id: 3 });
        for id in 100u64..110 {
            zero_emitted.candidates.push(MinDist { dist: id as f64, id });
        }
        let batch = zero_emitted.next_batch(ex)?;
        assert!(batch.is_empty());
        assert_eq!(zero_emitted.sq8_cache_get_l0(3), Some(Vec::new()));
        assert_eq!(zero_emitted.sq8_expanded, MAX_SCAN_TUPLES);
        assert_eq!(zero_emitted.candidates.len(), 6);
        assert!(zero_emitted.exhausted);
        Ok(())
    });
}
