//! `pgvector` SQL function dispatch.

use pgarbor_common::{PgError, Result, SqlState};

use super::super::{array, array_of, comparison, int4, scalar, text, Output};
use super::vector_metrics::{
    accum_f32, array_to_f32s, avg_from_state, binary_quantize_f32, bits_arg, bm25_score,
    combine_state, halfvec_cosine_distance, halfvec_dot, halfvec_l1, halfvec_l2,
    halfvec_l2_squared, halfvec_norm, hamming, jaccard, opt_bm25_float, opt_rank, opt_rrf_k,
    rrf_score, rrf_score_pair, sparse_cosine_distance, sparse_dot, sparse_l1, sparse_l2_squared,
    sparse_norm, subvector_slice, tsquery_arg, tsvector_arg,
};
use super::vector_simd::{
    dense_cosine_distance, dense_dot, dense_l1, dense_l2, dense_l2_squared, dense_norm,
};
use super::{
    check_f32, check_same_dim, limit_err, Halfvec, Sparsevec, Vector, DEFAULT_BM25_B,
    DEFAULT_BM25_K1, HALFVEC_MAX_DIM, VECTOR_MAX_DIM,
};
use crate::datum::Datum;
use crate::oids;

pub fn call(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    // Index AM handlers are never called directly as SQL functions.
    if matches!(symbol, "hnswhandler" | "ivfflathandler") {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            format!("index access method handler \"{symbol}\" cannot be called directly"),
        ));
    }
    if let Some(out) = call_vector(symbol, args)? {
        return Ok(Some(out));
    }
    if let Some(out) = call_halfvec(symbol, args)? {
        return Ok(Some(out));
    }
    if let Some(out) = call_sparsevec(symbol, args)? {
        return Ok(Some(out));
    }
    call_misc(symbol, args)
}

fn call_vector(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // ---------------- vector distance & ops ----------------
        "l2_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_l2(&a.data, &b.data)))
        }
        "vector_l2_squared_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_l2_squared(&a.data, &b.data)))
        }
        "inner_product" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_dot(&a.data, &b.data)))
        }
        "vector_negative_inner_product" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(-dense_dot(&a.data, &b.data)))
        }
        "cosine_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_cosine_distance(&a.data, &b.data)))
        }
        "l1_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            scalar(Datum::Float8(dense_l1(&a.data, &b.data)))
        }
        "vector_dims" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Int4(a.data.len() as i32))
        }
        "vector_norm" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Float8(dense_norm(&a.data)))
        }
        "l2_normalize" => {
            let a = Vector::parse(text(args, 0)?)?;
            let norm = dense_norm(&a.data);
            if norm == 0.0 {
                return scalar(Datum::Text(a.to_text()));
            }
            let out = Vector::new(a.data.into_iter().map(|v| (f64::from(v) / norm) as f32).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "subvector" => {
            let a = Vector::parse(text(args, 0)?)?;
            let sub = subvector_slice(&a.data, int4(args, 1)?, int4(args, 2)?, "vector")?;
            scalar(Datum::Text(Vector::new(sub)?.to_text()))
        }
        "binary_quantize" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(binary_quantize_f32(&a.data)?)
        }
        "vector_add" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let out = Vector::new(a.data.into_iter().zip(b.data).map(|(x, y)| x + y).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "vector_sub" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let out = Vector::new(a.data.into_iter().zip(b.data).map(|(x, y)| x - y).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "vector_mul" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let out = Vector::new(a.data.into_iter().zip(b.data).map(|(x, y)| x * y).collect())?;
            scalar(Datum::Text(out.to_text()))
        }
        "vector_concat" => {
            let (mut a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            if a.data.len() + b.data.len() > VECTOR_MAX_DIM {
                return Err(limit_err(format!("vector cannot have more than {VECTOR_MAX_DIM} dimensions")));
            }
            a.data.extend(b.data);
            scalar(Datum::Text(a.to_text()))
        }
        "vector_eq" | "vector_ne" | "vector_lt" | "vector_le" | "vector_gt" | "vector_ge" | "vector_cmp" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            let suffix = symbol.trim_start_matches("vector_");
            Ok(comparison(suffix, a.compare(&b)))
        }
        "vector_spherical_distance" => {
            let (a, b) = (Vector::parse(text(args, 0)?)?, Vector::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "vector")?;
            let denom = dense_norm(&a.data) * dense_norm(&b.data);
            let d = if denom == 0.0 { f64::NAN } else { (dense_dot(&a.data, &b.data) / denom).clamp(-1.0, 1.0).acos() / std::f64::consts::PI };
            scalar(Datum::Float8(d))
        }

        // ---------------- vector casts ----------------
        "array_to_vector" => {
            let vals = array_to_f32s(array(args, 0)?)?;
            scalar(Datum::Text(Vector::new(vals)?.to_text()))
        }
        "vector_to_float4" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(array_of(oids::FLOAT4, a.data.into_iter().map(Datum::Float4).collect()))
        }
        "vector_to_text" => scalar(Datum::Text(Vector::parse(text(args, 0)?)?.to_text())),
        "text_to_vector" => scalar(Datum::Text(Vector::parse(text(args, 0)?)?.to_text())),

        // ---------------- vector aggregates ----------------
        "vector_accum" => {
            let v = Vector::parse(text(args, 1)?)?;
            scalar(accum_f32(array(args, 0)?, &v.data)?)
        }
        "vector_combine" => scalar(combine_state(array(args, 0)?, array(args, 1)?)?),
        "vector_avg" => match avg_from_state(array(args, 0)?)? {
            Some(vals) => scalar(Datum::Text(Vector::new(vals)?.to_text())),
            None => scalar(Datum::Null),
        },
        _ => Ok(None),
    }
}

fn call_halfvec(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // ---------------- halfvec distance & ops ----------------
        "halfvec_l2_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_l2(&a.data, &b.data)))
        }
        "halfvec_l2_squared_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_l2_squared(&a.data, &b.data)))
        }
        "halfvec_inner_product" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_dot(&a.data, &b.data)))
        }
        "halfvec_negative_inner_product" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(-halfvec_dot(&a.data, &b.data)))
        }
        "halfvec_cosine_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_cosine_distance(&a.data, &b.data)))
        }
        "halfvec_l1_distance" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            scalar(Datum::Float8(halfvec_l1(&a.data, &b.data)))
        }
        "halfvec_dims" => scalar(Datum::Int4(Halfvec::parse(text(args, 0)?)?.data.len() as i32)),
        "halfvec_l2_norm" => scalar(Datum::Float8(halfvec_norm(&Halfvec::parse(text(args, 0)?)?.data))),
        "halfvec_l2_normalize" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            let f = a.to_f32_vec();
            let norm = dense_norm(&f);
            if norm == 0.0 {
                return scalar(Datum::Text(a.to_text()));
            }
            let norm_f32: Vec<f32> = f.into_iter().map(|v| (f64::from(v) / norm) as f32).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&norm_f32)?.to_text()))
        }
        "halfvec_subvector" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            let sub = subvector_slice(&a.to_f32_vec(), int4(args, 1)?, int4(args, 2)?, "halfvec")?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&sub)?.to_text()))
        }
        "halfvec_binary_quantize" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(binary_quantize_f32(&a.to_f32_vec())?)
        }
        "halfvec_add" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            let sum: Vec<f32> = a.to_f32_vec().into_iter().zip(b.to_f32_vec()).map(|(x, y)| x + y).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&sum)?.to_text()))
        }
        "halfvec_sub" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            let diff: Vec<f32> = a.to_f32_vec().into_iter().zip(b.to_f32_vec()).map(|(x, y)| x - y).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&diff)?.to_text()))
        }
        "halfvec_mul" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            check_same_dim(a.data.len(), b.data.len(), "halfvec")?;
            let prod: Vec<f32> = a.to_f32_vec().into_iter().zip(b.to_f32_vec()).map(|(x, y)| x * y).collect();
            scalar(Datum::Text(Halfvec::from_f32_slice(&prod)?.to_text()))
        }
        "halfvec_concat" => {
            let (mut a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            if a.data.len() + b.data.len() > HALFVEC_MAX_DIM {
                return Err(limit_err(format!("halfvec cannot have more than {HALFVEC_MAX_DIM} dimensions")));
            }
            a.data.extend(b.data);
            scalar(Datum::Text(a.to_text()))
        }
        "halfvec_eq" | "halfvec_ne" | "halfvec_lt" | "halfvec_le" | "halfvec_gt" | "halfvec_ge" | "halfvec_cmp" => {
            let (a, b) = (Halfvec::parse(text(args, 0)?)?, Halfvec::parse(text(args, 1)?)?);
            let suffix = symbol.trim_start_matches("halfvec_");
            Ok(comparison(suffix, a.compare(&b)))
        }
        "halfvec_accum" => {
            let v = Halfvec::parse(text(args, 1)?)?;
            scalar(accum_f32(array(args, 0)?, &v.to_f32_vec())?)
        }
        "halfvec_avg" => match avg_from_state(array(args, 0)?)? {
            Some(vals) => scalar(Datum::Text(Halfvec::from_f32_slice(&vals)?.to_text())),
            None => scalar(Datum::Null),
        },
        "array_to_halfvec" => {
            let vals = array_to_f32s(array(args, 0)?)?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&vals)?.to_text()))
        }
        "halfvec_to_float4" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(array_of(oids::FLOAT4, a.to_f32_vec().into_iter().map(Datum::Float4).collect()))
        }
        "vector_to_halfvec" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&a.data)?.to_text()))
        }
        "halfvec_to_vector" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Vector::new(a.to_f32_vec())?.to_text()))
        }
        "halfvec_to_text" | "text_to_halfvec" => scalar(Datum::Text(Halfvec::parse(text(args, 0)?)?.to_text())),
        _ => Ok(None),
    }
}

fn call_sparsevec(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // ---------------- sparsevec distance & ops ----------------
        "sparsevec_l2_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_l2_squared(&a, &b).sqrt()))
        }
        "sparsevec_l2_squared_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_l2_squared(&a, &b)))
        }
        "sparsevec_inner_product" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_dot(&a, &b)))
        }
        "sparsevec_negative_inner_product" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(-sparse_dot(&a, &b)))
        }
        "sparsevec_cosine_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_cosine_distance(&a, &b)))
        }
        "sparsevec_l1_distance" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            check_same_dim(a.dim as usize, b.dim as usize, "sparsevec")?;
            scalar(Datum::Float8(sparse_l1(&a, &b)))
        }
        "sparsevec_dims" => scalar(Datum::Int4(Sparsevec::parse(text(args, 0)?)?.dim)),
        "sparsevec_l2_norm" => scalar(Datum::Float8(sparse_norm(&Sparsevec::parse(text(args, 0)?)?))),
        "sparsevec_l2_normalize" => {
            let mut a = Sparsevec::parse(text(args, 0)?)?;
            let norm = sparse_norm(&a);
            if norm == 0.0 {
                return scalar(Datum::Text(a.to_text()));
            }
            let mut indices = Vec::with_capacity(a.indices.len());
            let mut values = Vec::with_capacity(a.values.len());
            for (&idx, &v) in a.indices.iter().zip(a.values.iter()) {
                let nv = check_f32((f64::from(v) / norm) as f32, "sparsevec")?;
                if nv != 0.0 {
                    indices.push(idx);
                    values.push(nv);
                }
            }
            a.indices = indices;
            a.values = values;
            scalar(Datum::Text(a.to_text()))
        }
        "sparsevec_eq" | "sparsevec_ne" | "sparsevec_lt" | "sparsevec_le" | "sparsevec_gt" | "sparsevec_ge" | "sparsevec_cmp" => {
            let (a, b) = (Sparsevec::parse(text(args, 0)?)?, Sparsevec::parse(text(args, 1)?)?);
            let suffix = symbol.trim_start_matches("sparsevec_");
            Ok(comparison(suffix, a.compare(&b)))
        }
        "vector_to_sparsevec" => {
            let a = Vector::parse(text(args, 0)?)?;
            scalar(Datum::Text(Sparsevec::from_dense(&a.data)?.to_text()))
        }
        "sparsevec_to_vector" => {
            let a = Sparsevec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Vector::new(a.to_dense()?)?.to_text()))
        }
        "halfvec_to_sparsevec" => {
            let a = Halfvec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Sparsevec::from_dense(&a.to_f32_vec())?.to_text()))
        }
        "sparsevec_to_halfvec" => {
            let a = Sparsevec::parse(text(args, 0)?)?;
            scalar(Datum::Text(Halfvec::from_f32_slice(&a.to_dense()?)?.to_text()))
        }
        "array_to_sparsevec" => {
            let vals = array_to_f32s(array(args, 0)?)?;
            scalar(Datum::Text(Sparsevec::from_dense(&vals)?.to_text()))
        }
        "sparsevec_to_text" | "text_to_sparsevec" => scalar(Datum::Text(Sparsevec::parse(text(args, 0)?)?.to_text())),
        _ => Ok(None),
    }
}

fn call_misc(symbol: &str, args: &[Datum]) -> Result<Option<Output>> {
    match symbol {
        // ---------------- bit distances ----------------
        "hamming_distance" => scalar(Datum::Float8(hamming(bits_arg(args, 0)?, bits_arg(args, 1)?)?)),
        "jaccard_distance" => scalar(Datum::Float8(jaccard(bits_arg(args, 0)?, bits_arg(args, 1)?)?)),

        // ---------------- hybrid search helpers (Reciprocal Rank Fusion & BM25) ----------------
        "rrf_score" => {
            let rank = opt_rank(args, 0)?;
            let k = opt_rrf_k(args, 1)?;
            scalar(Datum::Float8(rrf_score(rank, k)?))
        }
        "rrf_score_pair" => {
            let rank1 = opt_rank(args, 0)?;
            let rank2 = opt_rank(args, 1)?;
            let k = opt_rrf_k(args, 2)?;
            scalar(Datum::Float8(rrf_score_pair(rank1, rank2, k)?))
        }
        "bm25_score" => {
            let doc = tsvector_arg(args, 0)?;
            let query = tsquery_arg(args, 1)?;
            let doc_len = int4(args, 2)?;
            let avg_doc_len = opt_bm25_float(args, 3, 0.0, "avg_doc_len")?;
            let k1 = opt_bm25_float(args, 4, DEFAULT_BM25_K1, "k1")?;
            let b = opt_bm25_float(args, 5, DEFAULT_BM25_B, "b")?;
            scalar(Datum::Float8(bm25_score(doc, query, doc_len, avg_doc_len, k1, b)?))
        }

        _ => Ok(None),
    }
}
