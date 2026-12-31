use super::*;

fn l2_f32(a: &[f32], b: &[f32]) -> f64 {
    a.iter().zip(b.iter()).map(|(&x, &y)| {
        let d = f64::from(x) - f64::from(y);
        d * d
    }).sum::<f64>().sqrt()
}

fn cosine_dist_f32(a: &[f32], b: &[f32]) -> f64 {
    let mut dot = 0.0f64;
    let mut na = 0.0f64;
    let mut nb = 0.0f64;
    for (&x, &y) in a.iter().zip(b.iter()) {
        let (fx, fy) = (f64::from(x), f64::from(y));
        dot += fx * fy;
        na += fx * fx;
        nb += fy * fy;
    }
    1.0 - (dot / (na * nb).sqrt()).clamp(-1.0, 1.0)
}

#[test]
fn tokenize_unicode_lowercase_and_split() {
    assert_eq!(tokenize("Hello, PGArbor! Café-2026."), vec!["hello", "pgarbor", "café", "2026"]);
    assert!(tokenize("   --- !!! ").is_empty());
    assert_eq!(tokenize("Über_Vector\nSearch"), vec!["über", "vector", "search"]);
}

#[test]
fn bm25_properties_and_guards() {
    let s_match = bm25_score("postgres vector", "postgres vector search engine", 4.0, 100, 10, 1.2, 0.75);
    let s_partial = bm25_score("postgres vector", "postgres storage engine", 4.0, 100, 10, 1.2, 0.75);
    let s_none = bm25_score("postgres vector", "gardening tomatoes", 4.0, 100, 10, 1.2, 0.75);
    assert!(s_match > s_partial && s_partial > 0.0);
    assert_eq!(s_none, 0.0);

    // Higher term frequency increases score; shorter document scores higher when b > 0.
    let tf1 = bm25_score("rust", "rust database engine", 3.0, 50, 5, 1.2, 0.75);
    let tf3 = bm25_score("rust", "rust rust rust", 3.0, 50, 5, 1.2, 0.75);
    assert!(tf3 > tf1);

    let short = bm25_score("rust", "rust", 5.0, 50, 5, 1.2, 0.75);
    let long = bm25_score("rust", "rust a b c d e f g h", 5.0, 50, 5, 1.2, 0.75);
    assert!(short > long);

    // Rare terms outscore common terms.
    let rare = bm25_score("hnsw", "hnsw index", 2.0, 100, 2, 1.2, 0.75);
    let common = bm25_score("hnsw", "hnsw index", 2.0, 100, 80, 1.2, 0.75);
    assert!(rare > common);

    // Duplicate query terms do not inflate score.
    assert!((bm25_score("rust rust", "rust engine", 2.0, 10, 2, 1.2, 0.75)
        - bm25_score("rust", "rust engine", 2.0, 10, 2, 1.2, 0.75)).abs() < 1e-12);

    // Zero/NaN/Inf guards never return NaN or Inf.
    for bad in [
        bm25_score("", "doc", 1.0, 10, 1, 1.2, 0.75),
        bm25_score("q", "", 1.0, 10, 1, 1.2, 0.75),
        bm25_score("q", "q", 0.0, 10, 1, 1.2, 0.75),
        bm25_score("q", "q", f64::NAN, 10, 1, 1.2, 0.75),
        bm25_score("q", "q", f64::INFINITY, 10, 1, 1.2, 0.75),
        bm25_score("q", "q", 1.0, 0, 0, 1.2, 0.75),
        bm25_score("q", "q", 1.0, 10, 100, 1.2, 0.75),
        bm25_score("q", "q", 1.0, -5, -1, 1.2, 0.75),
        bm25_score("q", "q", 1.0, 10, 1, f64::NAN, 0.75),
        bm25_score("q", "q", 1.0, 10, 1, -1.0, 0.75),
        bm25_score("q", "q", 1.0, 10, 1, 1.2, f64::INFINITY),
        bm25_score("q", "q", 1.0, 10, 1, 0.0, 0.0),
        bm25_score("q", "q", f64::MIN_POSITIVE / 1e10, 10, 1, 1.2, 0.75),
        bm25_score("q", "q", f64::MIN_POSITIVE / 1e10, 10, 1, 0.0, 0.75),
        bm25_score("q", "q q", 10.0, 100, 10, f64::MAX, 0.75),
        bm25_score("q", "q q", 1.0, 100, 10, f64::MAX, 0.75),
    ] {
        assert!(bad.is_finite() && bad >= 0.0, "expected finite non-negative, got {bad}");
    }
    assert_eq!(bm25_score("q", "q", 1.0, 10, -1, 1.2, 0.75), 0.0);
    assert_eq!(rrf_pair(Some(1), Some(2), -1), 0.0);
    assert_eq!(rrf_list(&[Some(1), Some(2)], -1), 0.0);

    let neg_df = dispatch("pgarbor_bm25", &[
        Datum::Text("q".into()), Datum::Text("q".into()), Datum::Float8(1.0),
        Datum::Int8(10), Datum::Int8(-1), Datum::Float8(1.2), Datum::Float8(0.75),
    ]);
    assert_eq!(neg_df.unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    let neg_k1 = dispatch("pgarbor_bm25", &[
        Datum::Text("q".into()), Datum::Text("q".into()), Datum::Float8(1.0),
        Datum::Int8(10), Datum::Int8(1), Datum::Float8(-0.5), Datum::Float8(0.75),
    ]);
    assert_eq!(neg_k1.unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    for (avgdl, n, b_val) in [
        (-1.0, 10, 0.75),
        (f64::NAN, 10, 0.75),
        (f64::INFINITY, 10, 0.75),
        (1.0, -1, 0.75),
        (1.0, 10, f64::NAN),
        (1.0, 10, f64::INFINITY),
    ] {
        let res = dispatch("pgarbor_bm25", &[
            Datum::Text("q".into()), Datum::Text("q".into()), Datum::Float8(avgdl),
            Datum::Int8(n), Datum::Int8(1), Datum::Float8(1.2), Datum::Float8(b_val),
        ]);
        assert_eq!(res.unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
    }
    let max_k1_tf1 = bm25_score("q", "q", 10.0, 100, 10, f64::MAX, 0.75);
    let max_k1_tf2 = bm25_score("q", "q q", 10.0, 100, 10, f64::MAX, 0.75);
    let max_k1_long = bm25_score("q", "q q", 1.0, 100, 10, f64::MAX, 0.75);
    assert!(max_k1_tf2 > max_k1_tf1 && max_k1_tf1 > 0.0 && max_k1_long > 0.0);
    assert!((max_k1_tf2 / max_k1_tf1 - (2.0 * (1.0 - 0.75 + 0.75 * 0.1)) / (1.0 - 0.75 + 0.75 * 0.2)).abs() < 1e-9);
    let neg_k = dispatch("pgarbor_rrf", &[Datum::Int4(1), Datum::Int4(2), Datum::Int4(-1)]);
    assert_eq!(neg_k.unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn rrf_pair_and_list_edge_cases() {
    assert!((rrf_pair(Some(1), Some(2), 60) - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
    assert!((rrf_pair(None, Some(2), 60) - 1.0 / 62.0).abs() < 1e-12);
    assert_eq!(rrf_pair(None, None, 60), 0.0);
    assert_eq!(rrf_pair(Some(0), Some(-3), 60), 0.0);
    assert!((rrf_pair(Some(1), Some(1), 0) - 2.0).abs() < 1e-12);

    let list = rrf_list(&[Some(1), None, Some(0), Some(-2), Some(4)], 60);
    assert!((list - (1.0 / 61.0 + 1.0 / 64.0)).abs() < 1e-12);
    assert_eq!(rrf_list(&[], 60), 0.0);
    assert!(rrf_pair(Some(i32::MAX), Some(i32::MAX), i32::MAX).is_finite());
}

#[test]
fn sq8_size_ratio_accuracy_and_errors() {
    // 4x RAM reduction check for 1536-d vector (6144 bytes f32 vs 1548 bytes SQ8).
    let dim = 1536usize;
    let a: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.013).sin()).collect();
    let b: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.013 + 0.4).sin()).collect();
    let qa = sq8_quantize(&a);
    let qb = sq8_quantize(&b);
    assert_eq!(qa.len(), SQ8_HEADER_LEN + dim);
    let raw_bytes = dim * std::mem::size_of::<f32>();
    let ratio = (raw_bytes as f64) / (qa.len() as f64);
    assert!(ratio > 3.95 && ratio < 4.0, "expected ~4x compression, got {ratio:.3}x");

    // Dequantization accuracy.
    let da = sq8_dequantize(&qa).unwrap();
    let max_err = a.iter().zip(da.iter()).map(|(x, y)| (x - y).abs()).fold(0.0f32, f32::max);
    assert!(max_err < 0.01, "max dequant error too large: {max_err}");

    // L2 and cosine accuracy vs exact f32.
    let exact_l2 = l2_f32(&a, &b);
    let approx_l2 = sq8_l2(&qa, &qb).unwrap();
    assert!((approx_l2 - exact_l2).abs() / exact_l2 < 0.01, "l2 {approx_l2} vs {exact_l2}");

    let exact_cos = cosine_dist_f32(&a, &b);
    let approx_cos = sq8_cosine(&qa, &qb).unwrap();
    assert!((approx_cos - exact_cos).abs() < 0.005, "cos {approx_cos} vs {exact_cos}");

    // Constant vectors and zero vectors.
    let c1 = sq8_quantize(&[3.5, 3.5, 3.5, 3.5]);
    let c2 = sq8_quantize(&[7.0, 7.0, 7.0, 7.0]);
    assert_eq!(sq8_dequantize(&c1).unwrap(), vec![3.5; 4]);
    assert!(sq8_l2(&c1, &c1).unwrap().abs() < 1e-12);
    assert!((sq8_l2(&c1, &c2).unwrap() - 7.0).abs() < 1e-9);
    assert!(sq8_cosine(&c1, &c2).unwrap().abs() < 1e-12);
    let z = sq8_quantize(&[0.0, 0.0, 0.0, 0.0]);
    assert_eq!(sq8_cosine(&z, &c1).unwrap(), 1.0);

    // Empty vector handling.
    let empty = sq8_quantize(&[]);
    assert_eq!(empty.len(), SQ8_HEADER_LEN);
    assert!(sq8_dequantize(&empty).unwrap().is_empty());
    assert_eq!(sq8_l2(&empty, &empty).unwrap_err().sqlstate.code(), "22023");
    assert_eq!(sq8_cosine(&empty, &empty).unwrap_err().sqlstate.code(), "22023");

    // Mismatched dimensions and corrupt payloads -> 22000.
    let short = sq8_quantize(&[1.0, 2.0]);
    assert_eq!(sq8_l2(&c1, &short).unwrap_err().sqlstate.code(), "22000");
    assert_eq!(sq8_cosine(&c1, &short).unwrap_err().sqlstate.code(), "22000");
    assert_eq!(sq8_dequantize(&[1, 2, 3]).unwrap_err().sqlstate.code(), "22000");
    let mut bad_len = qa.clone();
    bad_len.pop();
    assert_eq!(sq8_l2(&bad_len, &qa).unwrap_err().sqlstate.code(), "22000");
    let mut bad_scale = [0u8; SQ8_HEADER_LEN + 1];
    bad_scale[0..4].copy_from_slice(&1u32.to_le_bytes());
    bad_scale[8..12].copy_from_slice(&(-1.0f32).to_le_bytes());
    assert_eq!(sq8_dequantize(&bad_scale).unwrap_err().sqlstate.code(), "22000");

    // Extreme finite values must never collapse to 0.0 and must preserve sign for IP.
    let mk_extreme = |min: f32, scale: f32, q: u8| {
        let mut buf = Vec::with_capacity(SQ8_HEADER_LEN + 4);
        buf.extend_from_slice(&4u32.to_le_bytes());
        buf.extend_from_slice(&min.to_le_bytes());
        buf.extend_from_slice(&scale.to_le_bytes());
        buf.extend_from_slice(&[q; 4]);
        buf
    };
    let pos = mk_extreme(f32::MAX, f32::MAX, 255);
    let neg = mk_extreme(-f32::MAX, 0.0, 0);
    let l2 = sq8_l2(&pos, &neg).unwrap();
    let l2_sq = sq8_l2_sq(&pos, &neg).unwrap();
    let ip_same = sq8_ip(&pos, &pos).unwrap();
    let ip_opp = sq8_ip(&pos, &neg).unwrap();
    assert!(l2 > 0.0 && l2 != 0.0, "expected positive l2, got {l2}");
    assert!(l2_sq > 0.0 && l2_sq != 0.0, "expected positive l2_sq, got {l2_sq}");
    assert!(ip_same < 0.0, "expected negative -dot for same-sign extreme vectors, got {ip_same}");
    assert!(ip_opp > 0.0, "expected positive -dot for opposite-sign extreme vectors, got {ip_opp}");
    let pos_deq = sq8_dequantize(&pos).unwrap();
    let neg_deq = sq8_dequantize(&neg).unwrap();
    assert!(pos_deq.iter().all(|x| x.is_finite()), "sq8_dequantize overflowed to inf: {pos_deq:?}");
    assert!(neg_deq.iter().all(|x| x.is_finite()), "sq8_dequantize overflowed to inf: {neg_deq:?}");
    assert_eq!(pos_deq, vec![f32::MAX; 4]);
}
