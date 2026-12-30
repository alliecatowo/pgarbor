use super::*;
use super::vector_metrics::{
    halfvec_cosine_distance, halfvec_dot, halfvec_l1, halfvec_l2, halfvec_l2_squared,
    halfvec_norm,
};
use super::vector_simd::{
    dense_cosine_distance_scalar, dense_dot_scalar, dense_l1_scalar, dense_l2_squared_scalar,
};
use crate::contrib::Output;
use crate::datum::Datum;
use crate::tsearch::query::TsQuery;
use crate::tsearch::vector::TsVector;

    #[test]
    fn vector_text_and_binary_roundtrip() {
        let v = Vector::parse(" [ 1.0, -2.5, 0 ] ").unwrap();
        assert_eq!(v.to_text(), "[1,-2.5,0]");
        let bin = v.send();
        assert_eq!(bin.len(), 4 + 3 * 4);
        assert_eq!(&bin[..4], &[0, 3, 0, 0]);
        let rt = Vector::receive(&bin).unwrap();
        assert_eq!(rt.to_text(), "[1,-2.5,0]");
    }

    #[test]
    fn vector_rejects_nan_inf_empty_and_overdim() {
        assert!(Vector::parse("[]").is_err());
        assert!(Vector::parse("[NaN,1]").is_err());
        assert!(Vector::parse("[inf,1]").is_err());
        assert!(Vector::parse("[-inf,1]").is_err());
        let big = vec![1.0f32; VECTOR_MAX_DIM + 1];
        assert!(Vector::new(big).is_err());
        // Bad binary unused field
        let mut bin = Vector::parse("[1,2]").unwrap().send();
        bin[3] = 1;
        assert!(Vector::receive(&bin).is_err());
        // NaN in binary
        let mut nan_bin = vec![0, 1, 0, 0];
        nan_bin.extend_from_slice(&f32::NAN.to_be_bytes());
        assert!(Vector::receive(&nan_bin).is_err());
    }

    #[test]
    fn halfvec_f16_roundtrip_and_binary() {
        let h = Halfvec::parse("[1, 2.5, -0.5]").unwrap();
        assert_eq!(h.to_text(), "[1,2.5,-0.5]");
        let bin = h.send();
        assert_eq!(bin.len(), 4 + 3 * 2);
        assert_eq!(Halfvec::receive(&bin).unwrap().to_text(), "[1,2.5,-0.5]");
        assert!(Halfvec::parse("[70000]").is_err()); // overflows f16 to inf
        assert!(Halfvec::parse("[NaN]").is_err());
    }

    #[test]
    fn sparsevec_text_and_binary_roundtrip() {
        let s = Sparsevec::parse("{3:2.0, 1:1.5, 2:0}/5").unwrap();
        assert_eq!(s.to_text(), "{1:1.5,3:2}/5");
        let bin = s.send();
        assert_eq!(bin.len(), 12 + 2 * 8);
        assert_eq!(i32::from_be_bytes([bin[0], bin[1], bin[2], bin[3]]), 5);
        assert_eq!(i32::from_be_bytes([bin[4], bin[5], bin[6], bin[7]]), 2);
        assert_eq!(i32::from_be_bytes([bin[8], bin[9], bin[10], bin[11]]), 0);
        // 0-based indices
        assert_eq!(i32::from_be_bytes([bin[12], bin[13], bin[14], bin[15]]), 0);
        assert_eq!(i32::from_be_bytes([bin[16], bin[17], bin[18], bin[19]]), 2);
        assert_eq!(Sparsevec::receive(&bin).unwrap().to_text(), "{1:1.5,3:2}/5");
        assert!(Sparsevec::parse("{0:1}/5").is_err());
        assert!(Sparsevec::parse("{6:1}/5").is_err());
        assert!(Sparsevec::parse("{1:1,1:2}/5").is_err());
        assert_eq!(Sparsevec::parse("{}/5").unwrap().to_text(), "{}/5");
    }

    #[test]
    fn distances_and_negative_ip() {
        let a = [1.0f32, 0.0, 0.0];
        let b = [0.0f32, 1.0, 0.0];
        assert!((dense_l2(&a, &b) - std::f64::consts::SQRT_2).abs() < 1e-12);
        assert!((dense_cosine_distance(&a, &b) - 1.0).abs() < 1e-12);
        assert!((dense_dot(&a, &b) - 0.0).abs() < 1e-12);
        assert!((dense_l1(&a, &b) - 2.0).abs() < 1e-12);
        assert!(dense_cosine_distance(&[0.0, 0.0], &a).is_nan());
    }

    #[test]
    fn unrolled_kernels_match_scalar_across_tail_lengths() {
        for len in [1usize, 2, 3, 4, 5, 7, 8, 13, 64, 1536] {
            let a: Vec<f32> = (0..len).map(|i| (i as f32 * 0.37 + 0.25).sin()).collect();
            let b: Vec<f32> = (0..len).map(|i| (i as f32 * 0.53 + 0.15).cos()).collect();
            let l2sq: f64 = a.iter().zip(&b).map(|(&x, &y)| { let d = f64::from(x) - f64::from(y); d * d }).sum();
            let dot: f64 = a.iter().zip(&b).map(|(&x, &y)| f64::from(x) * f64::from(y)).sum();
            let na: f64 = a.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
            let nb: f64 = b.iter().map(|&y| f64::from(y) * f64::from(y)).sum();
            let l1: f64 = a.iter().zip(&b).map(|(&x, &y)| (f64::from(x) - f64::from(y)).abs()).sum();
            assert!((dense_l2_squared(&a, &b) - l2sq).abs() < 1e-10, "len={len}");
            assert!((dense_dot(&a, &b) - dot).abs() < 1e-10, "len={len}");
            assert!((dense_norm(&a) - na.sqrt()).abs() < 1e-10, "len={len}");
            assert!((dense_cosine_distance(&a, &b) - (1.0 - (dot / (na * nb).sqrt()).clamp(-1.0, 1.0))).abs() < 1e-10, "len={len}");
            assert!((dense_l1(&a, &b) - l1).abs() < 1e-10, "len={len}");
        }
    }

    fn assert_rel_eq(actual: f64, expected: f64, label: &str) {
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
        let err = (actual - expected).abs() / scale;
        assert!(err < 1e-10, "{label}: actual={actual} expected={expected} rel_err={err}");
    }

    #[test]
    fn simd_kernels_match_scalar_0_to_2048() {
        let mut a = Vec::with_capacity(2048);
        let mut b = Vec::with_capacity(2048);
        for i in 0..2048usize {
            a.push(((i as f32) * 0.371 + 0.25).sin() * 1.7 + ((i % 13) as f32) * 0.125 - 0.75);
            b.push(((i as f32) * 0.531 + 0.15).cos() * 1.3 - ((i % 11) as f32) * 0.09 + 0.4);
        }
        // Exhaustively check every length 0..=2048 (covers all odd tails plus 384, 768, 1536).
        for len in 0..=2048usize {
            let sa = &a[..len];
            let sb = &b[..len];
            assert_rel_eq(dense_l2_squared(sa, sb), dense_l2_squared_scalar(sa, sb), &format!("l2sq len={len}"));
            assert_rel_eq(dense_dot(sa, sb), dense_dot_scalar(sa, sb), &format!("dot len={len}"));
            assert_rel_eq(dense_cosine_distance(sa, sb), dense_cosine_distance_scalar(sa, sb), &format!("cos len={len}"));
            assert_rel_eq(dense_l1(sa, sb), dense_l1_scalar(sa, sb), &format!("l1 len={len}"));
        }
        // Explicit mismatched lengths honor min(a.len(), b.len()).
        for (la, lb) in [(0, 17), (17, 0), (5, 384), (768, 385), (1536, 1533)] {
            assert_rel_eq(dense_l2_squared(&a[..la], &b[..lb]), dense_l2_squared_scalar(&a[..la], &b[..lb]), "mismatch l2sq");
            assert_rel_eq(dense_dot(&a[..la], &b[..lb]), dense_dot_scalar(&a[..la], &b[..lb]), "mismatch dot");
            assert_rel_eq(dense_cosine_distance(&a[..la], &b[..lb]), dense_cosine_distance_scalar(&a[..la], &b[..lb]), "mismatch cos");
            assert_rel_eq(dense_l1(&a[..la], &b[..lb]), dense_l1_scalar(&a[..la], &b[..lb]), "mismatch l1");
        }
    }

    #[test]
    fn simd_kernels_edge_cases_nan_inf_zero_and_bit_vectors() {
        let zeros_384 = vec![0.0f32; 384];
        let ones_384 = vec![1.0f32; 384];
        for len in [1usize, 3, 4, 7, 8, 9, 15, 384] {
            let z = &zeros_384[..len];
            let o = &ones_384[..len];
            assert_eq!(dense_l2_squared(z, z), 0.0);
            assert_eq!(dense_dot(z, o), 0.0);
            assert_eq!(dense_l1(z, z), 0.0);
            assert!(dense_cosine_distance(z, o).is_nan());
            assert!(dense_cosine_distance(o, z).is_nan());
            assert!(dense_cosine_distance(z, z).is_nan());

            // NaN in first, middle, and tail lanes.
            for nan_pos in [0usize, len / 2, len - 1] {
                let mut nan_v = o.to_vec();
                nan_v[nan_pos] = f32::NAN;
                assert!(dense_l2_squared(&nan_v, o).is_nan());
                assert!(dense_dot(&nan_v, o).is_nan());
                assert!(dense_cosine_distance(&nan_v, o).is_nan());
                assert!(dense_l1(&nan_v, o).is_nan());
            }

            // Inf / -Inf propagation matches scalar exactly.
            for inf_val in [f32::INFINITY, f32::NEG_INFINITY] {
                let mut inf_v = o.to_vec();
                inf_v[len - 1] = inf_val;
                assert_rel_eq(dense_l2_squared(&inf_v, o), dense_l2_squared_scalar(&inf_v, o), "inf l2sq");
                assert_rel_eq(dense_dot(&inf_v, o), dense_dot_scalar(&inf_v, o), "inf dot");
                assert_rel_eq(dense_cosine_distance(&inf_v, o), dense_cosine_distance_scalar(&inf_v, o), "inf cos");
                assert_rel_eq(dense_l1(&inf_v, o), dense_l1_scalar(&inf_v, o), "inf l1");
                assert_rel_eq(dense_l2_squared(&inf_v, &inf_v), dense_l2_squared_scalar(&inf_v, &inf_v), "inf-inf l2sq");
                assert_rel_eq(dense_l1(&inf_v, &inf_v), dense_l1_scalar(&inf_v, &inf_v), "inf-inf l1");
            }
        }

        // Bit-vector Hamming & Jaccard across word/tail boundaries (incl. 0, odd bits, 384, 768, 1536, 2048).
        let bit_lens = [
            0u32, 1, 7, 8, 9, 63, 64, 65, 127, 128, 255, 256, 257, 319, 320, 321, 384, 768, 1536, 2048,
        ];
        for blen in bit_lens {
            let nbytes = (blen as usize).div_ceil(8);
            let mut ba = vec![0u8; nbytes];
            let mut bb = vec![0u8; nbytes];
            for i in 0..nbytes {
                ba[i] = (i.wrapping_mul(73).wrapping_add(19)) as u8;
                bb[i] = (i.wrapping_mul(41).wrapping_add(211)) as u8;
            }
            // Deliberately dirty unused trailing bits in final byte to prove masking works.
            if blen % 8 != 0 && nbytes > 0 {
                let tail_dirty = !(0xFFu8 << (8 - (blen % 8)));
                ba[nbytes - 1] |= tail_dirty;
                bb[nbytes - 1] &= !tail_dirty;
            }
            let mut ref_ham = 0u64;
            let mut ref_inter = 0u64;
            let mut ref_union = 0u64;
            for bit in 0..blen as usize {
                let byte_idx = bit / 8;
                let mask = 0x80u8 >> (bit % 8);
                let xa = (ba[byte_idx] & mask) != 0;
                let xb = (bb[byte_idx] & mask) != 0;
                if xa != xb {
                    ref_ham += 1;
                }
                if xa && xb {
                    ref_inter += 1;
                }
                if xa || xb {
                    ref_union += 1;
                }
            }
            let ref_jac = if ref_union == 0 { 0.0 } else { 1.0 - (ref_inter as f64) / (ref_union as f64) };
            assert_eq!(bit_hamming_bytes(&ba, &bb, blen), ref_ham as f64, "hamming blen={blen}");
            assert!((bit_jaccard_bytes(&ba, &bb, blen) - ref_jac).abs() < 1e-12, "jaccard blen={blen}");
        }
        // Zero bit vectors return 0.0 for Jaccard and Hamming.
        let zbits = vec![0u8; 64];
        assert_eq!(bit_hamming_bytes(&zbits, &zbits, 512), 0.0);
        assert_eq!(bit_jaccard_bytes(&zbits, &zbits, 512), 0.0);
    }

    #[test]
    fn typmod_validation_and_rrf_score() {
        assert_eq!(vector_typmod_in("vector_in", &[3]).unwrap(), 3);
        assert_eq!(vector_typmod_in("halfvec_in", &[16_000]).unwrap(), 16_000);
        assert_eq!(vector_typmod_in("sparsevec_in", &[1_000_000_000]).unwrap(), 1_000_000_000);
        assert_eq!(vector_typmod_in("vector_in", &[0]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("vector_in", &[16_001]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("halfvec_in", &[16_001]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("sparsevec_in", &[1_000_000_001]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_in("vector_in", &[3, 4]).unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        assert_eq!(vector_typmod_out(3), "(3)");
        assert_eq!(vector_typmod_out(-1), "");

        check_vector_typmod_text("vector_in", "[1,2,3]", 3).unwrap();
        let err = check_vector_typmod_text("vector_in", "[1,2]", 3).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::DATA_EXCEPTION);
        assert_eq!(err.message, "expected 3 dimensions, not 2");
        check_vector_typmod_text("sparsevec_in", "{1:2.5}/30522", 30522).unwrap();
        let serr = check_vector_typmod_text("sparsevec_in", "{1:2.5}/5", 30522).unwrap_err();
        assert_eq!(serr.sqlstate, SqlState::DATA_EXCEPTION);
        assert_eq!(serr.message, "expected 30522 dimensions, not 5");

        assert!((rrf_score(Some(1), 60.0).unwrap() - 1.0 / 61.0).abs() < 1e-12);
        assert_eq!(rrf_score(None, 60.0).unwrap(), 0.0);
        assert_eq!(rrf_score(Some(0), 60.0).unwrap(), 0.0);
        assert!((rrf_score_pair(Some(1), Some(2), 60.0).unwrap() - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
        assert!((rrf_score_pair(None, Some(2), 60.0).unwrap() - 1.0 / 62.0).abs() < 1e-12);
        assert!(rrf_score(Some(1), -1.0).is_err());
        assert!(rrf_score(Some(1), f64::NAN).is_err());
    }

    #[test]
    fn bm25_score_properties_and_validation() {
        let doc = TsVector::parse("'postgres':1 'vector':2 'search':3").unwrap();
        let q_single = TsQuery::parse("postgres").unwrap();
        let q_two = TsQuery::parse("postgres | vector").unwrap();
        let q_neg = TsQuery::parse("postgres & !vector").unwrap();
        let q_prefix = TsQuery::parse("post:*").unwrap();

        // Exact 1.0 when tf=1, doc_len == avg_doc_len, k1=1.2, b=0.75.
        let s1 = bm25_score(&doc, &q_single, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s1 - 1.0).abs() < 1e-12, "got {s1}");

        // Multiple matching terms sum their BM25 contributions.
        let s2 = bm25_score(&doc, &q_two, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s2 - 2.0).abs() < 1e-12, "got {s2}");

        // Negated terms do not contribute positively.
        let s_neg = bm25_score(&doc, &q_neg, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s_neg - 1.0).abs() < 1e-12, "got {s_neg}");

        // Prefix query matches 'postgres'.
        let s_pre = bm25_score(&doc, &q_prefix, 10, 10.0, DEFAULT_BM25_K1, DEFAULT_BM25_B).unwrap();
        assert!((s_pre - 1.0).abs() < 1e-12, "got {s_pre}");

        // Length normalization: shorter doc scores higher than longer doc when b > 0.
        let short_s = bm25_score(&doc, &q_single, 5, 10.0, 1.2, 0.75).unwrap();
        let long_s = bm25_score(&doc, &q_single, 20, 10.0, 1.2, 0.75).unwrap();
        assert!(short_s > s1 && s1 > long_s, "short={short_s} mid={s1} long={long_s}");

        // When b = 0, doc_len has no effect.
        let b0_short = bm25_score(&doc, &q_single, 2, 10.0, 1.2, 0.0).unwrap();
        let b0_long = bm25_score(&doc, &q_single, 100, 10.0, 1.2, 0.0).unwrap();
        assert!((b0_short - b0_long).abs() < 1e-12);

        // When k1 = 0, any match saturates to 1.0.
        let doc_rep = TsVector::parse("'postgres':1,2,3").unwrap();
        let k0 = bm25_score(&doc_rep, &q_single, 10, 10.0, 0.0, 0.75).unwrap();
        assert!((k0 - 1.0).abs() < 1e-12);

        // Higher term frequency and higher weight (A vs D) increase score.
        let doc_a = TsVector::parse("'postgres':1A").unwrap();
        let doc_d = TsVector::parse("'postgres':1D").unwrap();
        let sa = bm25_score(&doc_a, &q_single, 10, 10.0, 1.2, 0.75).unwrap();
        let sd = bm25_score(&doc_d, &q_single, 10, 10.0, 1.2, 0.75).unwrap();
        assert!(sa > sd, "weight A ({sa}) must outscore weight D ({sd})");

        // Parameter filtering in tsquery ('postgres':A).
        let q_a = TsQuery::parse("postgres:A").unwrap();
        assert!(bm25_score(&doc_a, &q_a, 10, 10.0, 1.2, 0.75).unwrap() > 0.0);
        assert_eq!(bm25_score(&doc_d, &q_a, 10, 10.0, 1.2, 0.75).unwrap(), 0.0);

        // Zero-length or empty document/query returns 0.0.
        assert_eq!(bm25_score(&doc, &q_single, 0, 10.0, 1.2, 0.75).unwrap(), 0.0);
        assert_eq!(bm25_score(&doc, &q_single, 10, 0.0, 1.2, 0.75).unwrap(), 0.0);
        for res in [bm25_score(&doc, &q_single, 1, f64::MIN_POSITIVE / 1e10, 1.2, 0.75), bm25_score(&doc, &q_single, 1, f64::MIN_POSITIVE / 1e10, 0.0, 0.75), bm25_score(&doc_rep, &q_single, 10, 100.0, f64::MAX, 0.75), bm25_score(&doc_rep, &q_single, 10, 10.0, f64::MAX, 0.75)] {
            let v = res.unwrap(); assert!(v.is_finite() && v >= 0.0, "got {v}"); }

        // Invalid parameters rejected with 22023.
        for res in [
            bm25_score(&doc, &q_single, 10, 10.0, -0.1, 0.75),
            bm25_score(&doc, &q_single, 10, 10.0, f64::NAN, 0.75),
            bm25_score(&doc, &q_single, 10, 10.0, 1.2, -0.01),
            bm25_score(&doc, &q_single, 10, 10.0, 1.2, 1.01),
            bm25_score(&doc, &q_single, 10, 10.0, 1.2, f64::INFINITY),
            bm25_score(&doc, &q_single, -1, 10.0, 1.2, 0.75),
            bm25_score(&doc, &q_single, 10, -1.0, 1.2, 0.75),
        ] {
            assert_eq!(res.unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
        }
    }

    #[test]
    fn sparsevec_l2_normalize_keeps_indices_aligned_on_underflow() {
        let out = call("sparsevec_l2_normalize", &[Datum::Text("{1:1e-30,2:1e20}/5".to_string())])
            .expect("call ok")
            .expect("handled");
        let Output::Scalar(Datum::Text(text)) = out else {
            panic!("expected scalar text");
        };
        assert_eq!(text, "{2:1}/5");
        let parsed = Sparsevec::parse(&text).expect("valid sparsevec");
        assert_eq!(parsed.indices, vec![1]);
        assert_eq!(parsed.values, vec![1.0]);
    }

    fn dense_norm_scalar_ref(a: &[f32]) -> f64 {
        dense_dot_scalar(a, a).sqrt()
    }

    #[test]
    fn simd_and_chunked_halfvec_match_scalar_across_dims_and_specials() {
        let dims = [0usize, 1, 3, 4, 7, 8, 15, 16, 127, 128, 1536];
        for dim in dims {
            let a_f32: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.213 + 0.1).sin() * 3.5).collect();
            let b_f32: Vec<f32> = (0..dim).map(|i| ((i as f32) * 0.317 - 0.2).cos() * 2.75).collect();
            assert_rel_eq(dense_norm(&a_f32), dense_norm_scalar_ref(&a_f32), &format!("norm dim={dim}"));
            assert_rel_eq(dense_l2_squared(&a_f32, &b_f32), dense_l2_squared_scalar(&a_f32, &b_f32), &format!("l2sq dim={dim}"));
            assert_rel_eq(dense_dot(&a_f32, &b_f32), dense_dot_scalar(&a_f32, &b_f32), &format!("dot dim={dim}"));
            assert_rel_eq(dense_cosine_distance(&a_f32, &b_f32), dense_cosine_distance_scalar(&a_f32, &b_f32), &format!("cos dim={dim}"));
            assert_rel_eq(dense_l1(&a_f32, &b_f32), dense_l1_scalar(&a_f32, &b_f32), &format!("l1 dim={dim}"));

            let a_h: Vec<u16> = a_f32.iter().map(|&v| f32_to_f16(v).unwrap()).collect();
            let b_h: Vec<u16> = b_f32.iter().map(|&v| f32_to_f16(v).unwrap()).collect();
            let a_ref: Vec<f32> = a_h.iter().map(|&h| f16_to_f32(h)).collect();
            let b_ref: Vec<f32> = b_h.iter().map(|&h| f16_to_f32(h)).collect();
            assert_rel_eq(halfvec_l2_squared(&a_h, &b_h), dense_l2_squared_scalar(&a_ref, &b_ref), &format!("hv l2sq dim={dim}"));
            assert_rel_eq(halfvec_l2(&a_h, &b_h), dense_l2_squared_scalar(&a_ref, &b_ref).sqrt(), &format!("hv l2 dim={dim}"));
            assert_rel_eq(halfvec_dot(&a_h, &b_h), dense_dot_scalar(&a_ref, &b_ref), &format!("hv dot dim={dim}"));
            assert_rel_eq(halfvec_norm(&a_h), dense_norm_scalar_ref(&a_ref), &format!("hv norm dim={dim}"));
            assert_rel_eq(halfvec_cosine_distance(&a_h, &b_h), dense_cosine_distance_scalar(&a_ref, &b_ref), &format!("hv cos dim={dim}"));
            assert_rel_eq(halfvec_l1(&a_h, &b_h), dense_l1_scalar(&a_ref, &b_ref), &format!("hv l1 dim={dim}"));
        }

        // dense_norm extreme finite f32 values do not overflow/underflow in f64.
        assert_rel_eq(dense_norm(&[f32::MAX, f32::MAX]), f64::from(f32::MAX) * std::f64::consts::SQRT_2, "norm f32::MAX");
        let f32_sub = f32::from_bits(1);
        assert_rel_eq(dense_norm(&[f32_sub, f32_sub]), f64::from(f32_sub) * std::f64::consts::SQRT_2, "norm f32 subnormal");
        assert_eq!(dense_norm(&[]), 0.0);
        assert!(dense_norm(&[f32::NAN, 1.0]).is_nan());
        assert_eq!(dense_norm(&[f32::INFINITY, 1.0]), f64::INFINITY);
        assert_eq!(dense_norm(&[f32::NEG_INFINITY, 1.0]), f64::INFINITY);

        // halfvec raw f16 NaN, ±Inf, and subnormals across chunk boundaries.
        let h_sub: u16 = 0x0001; // smallest positive f16 subnormal (2^-24)
        let h_one: u16 = 0x3C00; // 1.0
        let h_nan: u16 = 0x7E00; // quiet NaN
        let h_pinf: u16 = 0x7C00; // +Inf
        let h_ninf: u16 = 0xFC00; // -Inf
        for dim in [1usize, 7, 8, 63, 64, 65, 128] {
            let sub_a = vec![h_sub; dim];
            let sub_b = vec![h_one; dim];
            let sub_ar: Vec<f32> = sub_a.iter().map(|&h| f16_to_f32(h)).collect();
            let sub_br: Vec<f32> = sub_b.iter().map(|&h| f16_to_f32(h)).collect();
            assert_rel_eq(halfvec_l2_squared(&sub_a, &sub_b), dense_l2_squared_scalar(&sub_ar, &sub_br), "hv sub l2sq");
            assert_rel_eq(halfvec_dot(&sub_a, &sub_b), dense_dot_scalar(&sub_ar, &sub_br), "hv sub dot");
            assert_rel_eq(halfvec_norm(&sub_a), dense_norm_scalar_ref(&sub_ar), "hv sub norm");
            assert_rel_eq(halfvec_cosine_distance(&sub_a, &sub_b), dense_cosine_distance_scalar(&sub_ar, &sub_br), "hv sub cos");
            assert_rel_eq(halfvec_l1(&sub_a, &sub_b), dense_l1_scalar(&sub_ar, &sub_br), "hv sub l1");

            let mut nan_a = sub_b.clone();
            nan_a[dim - 1] = h_nan;
            assert!(halfvec_l2(&nan_a, &sub_b).is_nan());
            assert!(halfvec_l2_squared(&nan_a, &sub_b).is_nan());
            assert!(halfvec_dot(&nan_a, &sub_b).is_nan());
            assert!(halfvec_norm(&nan_a).is_nan());
            assert!(halfvec_cosine_distance(&nan_a, &sub_b).is_nan());
            assert!(halfvec_l1(&nan_a, &sub_b).is_nan());

            for inf_h in [h_pinf, h_ninf] {
                let mut inf_a = sub_b.clone();
                inf_a[dim - 1] = inf_h;
                let inf_ar: Vec<f32> = inf_a.iter().map(|&h| f16_to_f32(h)).collect();
                assert_rel_eq(halfvec_l2_squared(&inf_a, &sub_b), dense_l2_squared_scalar(&inf_ar, &sub_br), "hv inf l2sq");
                assert_rel_eq(halfvec_dot(&inf_a, &sub_b), dense_dot_scalar(&inf_ar, &sub_br), "hv inf dot");
                assert_rel_eq(halfvec_norm(&inf_a), dense_norm_scalar_ref(&inf_ar), "hv inf norm");
                assert_rel_eq(halfvec_cosine_distance(&inf_a, &sub_b), dense_cosine_distance_scalar(&inf_ar, &sub_br), "hv inf cos");
                assert_rel_eq(halfvec_l1(&inf_a, &sub_b), dense_l1_scalar(&inf_ar, &sub_br), "hv inf l1");
            }
        }

        // halfvec dimension mismatch error preserved on all distance functions.
        for sym in [
            "halfvec_l2_distance",
            "halfvec_l2_squared_distance",
            "halfvec_inner_product",
            "halfvec_negative_inner_product",
            "halfvec_cosine_distance",
            "halfvec_l1_distance",
        ] {
            let err = match call(sym, &[Datum::Text("[1,2]".into()), Datum::Text("[1,2,3]".into())]) {
                Err(e) => e,
                Ok(_) => panic!("{sym}: expected dimension mismatch error"),
            };
            assert_eq!(err.sqlstate, SqlState::DATA_EXCEPTION, "{sym}");
        }
    }
