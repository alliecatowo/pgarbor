use std::sync::PoisonError;

use pgarbor_common::{BranchId, KvWrite};

use super::*;
use crate::memtxn::MemTxn;
use crate::txn::ExecTxn;

fn next_u64(state: &mut u64) -> u64 {
    *state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    *state
}

fn rand_vec(state: &mut u64, dim: usize) -> Vec<f32> {
    (0..dim).map(|_| ((next_u64(state) >> 40) as f32 / (1u32 << 24) as f32) * 2.0 - 1.0).collect()
}

fn build_simple_graph(vecs: &[Vec<f32>], metric: VectorMetric, degree: usize) -> Vec<Vec<Vec<u64>>> {
    let n = vecs.len();
    (0..n).map(|i| {
        let mut d: Vec<(f64, u64)> = (0..n).filter(|&j| j != i)
            .map(|j| (exact_f32_distance(metric, &vecs[i], &vecs[j]), j as u64)).collect();
        d.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        vec![d.into_iter().take(degree).map(|(_, id)| id).collect()]
    }).collect()
}

#[test]
fn quant_options_and_meta_v1_v2_roundtrip() {
    let d = HnswQuantOptions::from_options(&[]);
    assert!(!d.is_sq8() && !d.rerank && d.rerank_k_mult == DEFAULT_RERANK_K_MULT && d.node_cache_mb == DEFAULT_NODE_CACHE_MB);
    let s = HnswQuantOptions::from_options(&["quantization=sq8".into(), "rerank=on".into(), "rerank_k_mult=6".into(), "node_cache_mb=16".into()]);
    assert!(s.is_sq8() && s.rerank && s.rerank_k_mult == 6 && s.node_cache_mb == 16);
    let v1 = DecodedHnswMeta {
        version: META_VERSION_V1, m: 16, ef_construction: 64, metric: 0, entry_point: Some(7),
        max_level: 2, count: 42, rng_state: 12345, quant_mode: QUANT_NONE, dim: 0,
    };
    let b1 = v1.encode();
    assert_eq!((b1.len(), b1[0]), (META_V1_LEN, META_VERSION_V1));
    assert_eq!(DecodedHnswMeta::decode(&b1).expect("decode v1"), v1);
    let v2 = DecodedHnswMeta { version: META_VERSION_V2, quant_mode: QUANT_SQ8, dim: 128, ..v1 };
    let b2 = v2.encode();
    assert_eq!((b2.len(), b2[0]), (META_V2_LEN, META_VERSION_V2));
    assert_eq!(DecodedHnswMeta::decode(&b2).expect("decode v2"), v2);
}

#[test]
fn sq8_plus_rerank_recall_at_10_ge_095() {
    let (mut rng, n, dim, k, queries) = (0xCAFE_BABE_1234_5678u64, 120usize, 16usize, 10usize, 20usize);
    let vecs: Vec<Vec<f32>> = (0..n).map(|_| rand_vec(&mut rng, dim)).collect();
    let qvecs: Vec<Vec<f32>> = (0..queries).map(|_| rand_vec(&mut rng, dim)).collect();
    for metric in [VectorMetric::L2, VectorMetric::Cosine, VectorMetric::InnerProduct] {
        let graph = build_simple_graph(&vecs, metric, 24);
        let qbytes: Vec<Vec<u8>> = vecs.iter().map(|v| Sq8Quantizer.encode(v)).collect();
        let mut cache = DiskHnswNodeCache::with_mb(4);
        let mut total_recall = 0.0f64;
        for q in &qvecs {
            let mut truth: Vec<(f64, u64)> = vecs.iter().enumerate()
                .map(|(i, v)| (exact_f32_distance(metric, q, v), i as u64)).collect();
            truth.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let truth_top: HashSet<u64> = truth.into_iter().take(k).map(|(_, id)| id).collect();
            let params = QuantizedSearchParams {
                idx_oid: 16500, metric, entry_point: 0, max_level: 0, query_vec: q, ef: k * 4,
            };
            let cands = beam_search_quantized(&Sq8Quantizer, params, &mut cache, |rowid| {
                let i = rowid as usize;
                Ok(Some((qbytes[i].clone(), graph[i].clone())))
            }).expect("beam search");
            let reranked = rerank_candidates(metric, q, &cands, k * 4, |rowid| Ok(Some(vecs[rowid as usize].clone())))
                .expect("rerank");
            let hits = reranked.into_iter().take(k).filter(|(_, id)| truth_top.contains(id)).count();
            total_recall += hits as f64 / k as f64;
        }
        let mean_recall = total_recall / queries as f64;
        assert!(mean_recall >= 0.95, "metric {metric:?} mean recall@10 = {mean_recall:.3} < 0.95");
    }
}

#[test]
fn lru_cache_evicts_under_small_budget() {
    let sample = CachedDiskNode::new(vec![0u8; 64], vec![vec![1, 2, 3, 4]]);
    let mut cache = DiskHnswNodeCache::with_max_bytes(sample.bytes * 2);
    cache.insert(100, 1, sample.clone());
    cache.insert(100, 2, sample.clone());
    assert!(cache.get(100, 1).is_some()); // touch 1 so 2 is LRU
    cache.insert(100, 3, sample);
    assert_eq!(cache.len(), 2);
    assert!(cache.evictions() >= 1 && cache.used_bytes() <= cache.max_bytes());
    assert!(cache.get(100, 1).is_some() && cache.get(100, 2).is_none() && cache.get(100, 3).is_some());
}

#[test]
fn mvcc_rollback_and_snapshot_isolation() {
    let mut txn = MemTxn::new();
    let idx_oid = 16600;
    let q1 = Sq8Quantizer.encode(&[1.0, 2.0, 3.0, 4.0]);
    let q2 = Sq8Quantizer.encode(&[5.0, 6.0, 7.0, 8.0]);
    txn.put(&sq8_key(idx_oid, 1), &q1).expect("put q1");

    let sp = txn.subxact_begin().expect("subxact_begin");
    txn.put(&sq8_key(idx_oid, 2), &q2).expect("put q2");
    assert_eq!(load_sq8_bytes(&txn, idx_oid, 2).expect("load q2"), Some(q2));

    txn.subxact_rollback(sp).expect("subxact_rollback");
    assert_eq!(load_sq8_bytes(&txn, idx_oid, 1).expect("load q1"), Some(q1));
    assert_eq!(load_sq8_bytes(&txn, idx_oid, 2).expect("q2 absent"), None);
}

#[test]
fn sq8_rejects_unsupported_metrics_and_non_finite() {
    let q = Sq8Quantizer.encode(&[1.0, 2.0, 3.0]);
    for metric in [VectorMetric::L1, VectorMetric::Hamming, VectorMetric::Jaccard] {
        let err = Sq8Quantizer.distance(metric, &q, &q).unwrap_err();
        assert_eq!(err.sqlstate, pgarbor_common::SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.detail.as_deref().unwrap_or("").contains("VECTOR-SQ8-METRIC"));
        assert!(encode_sq8_if_supported(metric, &[1.0, 2.0]).is_none());
    }
    assert!(encode_sq8_if_supported(VectorMetric::L2, &[1.0, f32::NAN]).is_none());
    assert!(encode_sq8_if_supported(VectorMetric::L2, &[1.0, f32::INFINITY]).is_none());
    assert!(encode_sq8_if_supported(VectorMetric::L2, &[1.0, f32::NEG_INFINITY]).is_none());
}

#[test]
fn shared_lru_cache_snapshot_branch_isolation_and_invalidation() {
    let b1 = BranchId([1u8; 16]);
    let b2 = BranchId([2u8; 16]);
    let idx = 99001u32;
    let base = DiskNodeCacheScope {
        engine_addr: 1, db_oid: 5, branch: b1, branch_generation: 1, root: 100, idx_oid: idx, metric: 0, snap_seq: 10,
    };
    let k1 = DiskNodeCacheKey::from_scope(base, 1);
    let k2 = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { snap_seq: 11, ..base }, 1);
    let k3 = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { branch: b2, ..base }, 1);
    let k_eng = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { engine_addr: 2, ..base }, 1);
    let k_db = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { db_oid: 6, ..base }, 1);
    let k_gen = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { branch_generation: 2, ..base }, 1);
    let k_root = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { root: 101, ..base }, 1);
    let k_metric = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { metric: 1, ..base }, 1);
    let mut cache = DiskHnswNodeCache::with_max_bytes(8192);
    cache.upsert_qbytes(k1, vec![1, 2, 3]);
    cache.insert_keyed(k2, CachedDiskNode::new(vec![4, 5, 6], vec![vec![7]]));
    cache.upsert_qbytes(k3, vec![8, 9]);
    cache.upsert_qbytes(k_eng, vec![10]);
    cache.upsert_qbytes(k_db, vec![11]);
    cache.upsert_qbytes(k_gen, vec![12]);
    cache.upsert_qbytes(k_root, vec![13]);
    cache.upsert_qbytes(k_metric, vec![14]);
    // Full isolation across engine, db, branch, generation, root, metric, and snapshot.
    assert_eq!(cache.get_qbytes(k1), Some(vec![1, 2, 3]));
    assert_eq!(cache.get_l0(k1), None); // neighbors not yet loaded
    cache.upsert_l0(k1, vec![42]);
    assert_eq!(cache.get_qbytes(k1), Some(vec![1, 2, 3]));
    assert_eq!(cache.get_l0(k1), Some(vec![42]));
    assert_eq!(cache.get_qbytes(k2), Some(vec![4, 5, 6]));
    assert_eq!(cache.get_qbytes(k3), Some(vec![8, 9]));
    assert_eq!(cache.get_qbytes(k_eng), Some(vec![10]));
    assert_eq!(cache.get_qbytes(k_db), Some(vec![11]));
    assert_eq!(cache.get_qbytes(k_gen), Some(vec![12]));
    assert_eq!(cache.get_qbytes(k_root), Some(vec![13]));
    assert_eq!(cache.get_qbytes(k_metric), Some(vec![14]));
    // Engine-scoped invalidation removes only engine 2.
    cache.invalidate_engine(2);
    assert!(cache.get_keyed(k_eng).is_none() && cache.get_keyed(k1).is_some());
    // Branch-scoped invalidation keeps other branch alive.
    cache.invalidate_branch_index(b1, idx);
    assert!(cache.get_keyed(k1).is_none() && cache.get_keyed(k2).is_none());
    assert!(cache.get_keyed(k_db).is_none() && cache.get_keyed(k_gen).is_none());
    assert!(cache.get_keyed(k_root).is_none() && cache.get_keyed(k_metric).is_none());
    assert!(cache.get_keyed(k3).is_some());
    // Full index invalidation clears remaining branch.
    cache.invalidate_index(idx);
    assert!(cache.is_empty() && cache.used_bytes() == 0);
    // Global singleton invalidation smoke test.
    let gk = DiskNodeCacheKey::from_scope(DiskNodeCacheScope { idx_oid: 99002, snap_seq: 5, ..base }, 1);
    global_disk_node_cache().lock().unwrap_or_else(PoisonError::into_inner).upsert_qbytes(gk, vec![10, 20]);
    invalidate_global_node_cache(99002);
    assert!(global_disk_node_cache().lock().unwrap_or_else(PoisonError::into_inner).get_keyed(gk).is_none());
}

#[test]
fn lru_hardening_oversized_replacement_upper_layers_and_resize() {
    let key = DiskNodeCacheKey::local(1001, 0, 7);
    let small = CachedDiskNode::new(vec![1u8; 8], vec![vec![1, 2], vec![3, 4], vec![5]]);
    let mut cache = DiskHnswNodeCache::with_max_bytes(small.bytes * 2);
    cache.insert_keyed(key, small.clone());
    // upsert_l0 must preserve upper layers (l1, l2) and qbytes.
    cache.upsert_l0(key, vec![9, 10]);
    let entry = cache.get_keyed(key).expect("entry present");
    assert_eq!(entry.qbytes, vec![1u8; 8]);
    assert_eq!(entry.layer_neighbors(0), Some([9u64, 10].as_slice()));
    assert_eq!(entry.layer_neighbors(1), Some([3u64, 4].as_slice()));
    assert_eq!(entry.layer_neighbors(2), Some([5u64].as_slice()));
    // Replacing with an entry larger than max_bytes must evict the stale entry.
    let oversized = CachedDiskNode::new(vec![9u8; small.bytes * 4], vec![]);
    cache.insert_keyed(key, oversized);
    assert!(cache.get_keyed(key).is_none() && cache.is_empty() && cache.used_bytes() == 0);
    // set_max_bytes shrinks and evicts existing entries down to the new budget.
    let k1 = DiskNodeCacheKey::local(1001, 0, 1);
    let k2 = DiskNodeCacheKey::local(1001, 0, 2);
    cache.insert_keyed(k1, small.clone());
    cache.insert_keyed(k2, small.clone());
    cache.set_max_bytes(small.bytes);
    assert_eq!(cache.len(), 1);
    assert!(cache.used_bytes() <= small.bytes && cache.get_keyed(k1).is_none() && cache.get_keyed(k2).is_some());
}

#[test]
fn exact_f32_distance_ip_matches_sign_semantics() {
    assert_eq!(exact_f32_distance(VectorMetric::InnerProduct, &[f32::INFINITY], &[1.0]), f64::NEG_INFINITY);
    assert_eq!(exact_f32_distance(VectorMetric::InnerProduct, &[f32::NEG_INFINITY], &[1.0]), f64::INFINITY);
    assert_eq!(exact_f32_distance(VectorMetric::InnerProduct, &[f32::NAN], &[1.0]), f64::INFINITY);
}
