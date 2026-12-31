//! Halfvec, sparsevec, bit-distance, hybrid-search (RRF/BM25), and aggregate helpers.

use std::cmp::Ordering;

use pgarbor_common::{PgError, Result, SqlState};

use super::super::arg;
use super::vector_simd::{
    dense_cosine_parts, dense_dot, dense_l1, dense_l2_squared, finalize_cosine,
};
use super::{f16_to_f32, syntax_err, Sparsevec, Vector, DEFAULT_RRF_K};
use crate::datum::Datum;
use crate::tsearch::query::{Node as TsQueryNode, Operand as TsQueryOperand, TsQuery};
use crate::tsearch::vector::{weight_of as tsv_weight_of, TsVector};

const HALFVEC_CHUNK: usize = 64;

#[inline]
pub(super) fn halfvec_l2_squared(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        sum += dense_l2_squared(&ba[..len], &bb[..len]);
        off += len;
    }
    sum
}

#[inline]
pub(super) fn halfvec_l2(a: &[u16], b: &[u16]) -> f64 {
    halfvec_l2_squared(a, b).sqrt()
}

#[inline]
pub(super) fn halfvec_dot(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        sum += dense_dot(&ba[..len], &bb[..len]);
        off += len;
    }
    sum
}

#[inline]
pub(super) fn halfvec_norm(a: &[u16]) -> f64 {
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < a.len() {
        let len = (a.len() - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
        }
        sum += dense_dot(&ba[..len], &ba[..len]);
        off += len;
    }
    sum.sqrt()
}

#[inline]
pub(super) fn halfvec_cosine_distance(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        let (cd, ca, cb) = dense_cosine_parts(&ba[..len], &bb[..len]);
        dot += cd;
        na += ca;
        nb += cb;
        off += len;
    }
    finalize_cosine(dot, na, nb)
}

#[inline]
pub(super) fn halfvec_l1(a: &[u16], b: &[u16]) -> f64 {
    let n = a.len().min(b.len());
    let mut ba = [0.0f32; HALFVEC_CHUNK];
    let mut bb = [0.0f32; HALFVEC_CHUNK];
    let mut sum = 0.0f64;
    let mut off = 0usize;
    while off < n {
        let len = (n - off).min(HALFVEC_CHUNK);
        for i in 0..len {
            ba[i] = f16_to_f32(a[off + i]);
            bb[i] = f16_to_f32(b[off + i]);
        }
        sum += dense_l1(&ba[..len], &bb[..len]);
        off += len;
    }
    sum
}

/// Validate smoothing constant `k` and compute single-list Reciprocal Rank Fusion score
/// `1.0 / (k + rank)` (`0.0` when `rank` is `None` or `<= 0`).
pub fn rrf_score(rank: Option<i64>, k: f64) -> Result<f64> {
    if k.is_nan() || k.is_infinite() || k < 0.0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "rrf_score parameter k must be finite and non-negative",
        ));
    }
    match rank {
        Some(r) if r > 0 => Ok(1.0 / (k + r as f64)),
        _ => Ok(0.0),
    }
}

/// Compute two-list Reciprocal Rank Fusion score `rrf_score(rank1, k) + rrf_score(rank2, k)`.
pub fn rrf_score_pair(rank1: Option<i64>, rank2: Option<i64>, k: f64) -> Result<f64> {
    Ok(rrf_score(rank1, k)? + rrf_score(rank2, k)?)
}

pub(super) fn opt_rank(args: &[Datum], i: usize) -> Result<Option<i64>> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(None),
        Some(Datum::Int8(n)) => Ok(Some(*n)),
        Some(Datum::Int4(n)) => Ok(Some(i64::from(*n))),
        Some(Datum::Int2(n)) => Ok(Some(i64::from(*n))),
        Some(_) => Err(PgError::internal("rrf_score rank argument is not an integer")),
    }
}

pub(super) fn opt_rrf_k(args: &[Datum], i: usize) -> Result<f64> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(DEFAULT_RRF_K),
        Some(Datum::Float8(v)) => Ok(*v),
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        Some(_) => Err(PgError::internal("rrf_score k argument is not a floating point number")),
    }
}

/// Relative BM25 term-frequency boost for PostgreSQL `tsvector` weights:
/// `D` (default/unweighted) = 1.0, `C` = 1.5, `B` = 2.0, `A` = 4.0.
fn bm25_weight_factor(weight: u16) -> f64 {
    match weight {
        3 => 4.0,
        2 => 2.0,
        1 => 1.5,
        _ => 1.0,
    }
}

/// Collect positive (non-negated) query operands iteratively without recursion.
fn positive_query_operands<'a>(query: &'a TsQuery) -> Vec<&'a TsQueryOperand> {
    let Some(root) = query.root.as_ref() else {
        return Vec::new();
    };
    let mut stack: Vec<(&'a TsQueryNode, bool)> = vec![(root, false)];
    let mut out = Vec::new();
    while let Some((node, negated)) = stack.pop() {
        match node {
            TsQueryNode::Val(op) => {
                if !negated {
                    out.push(op);
                }
            }
            TsQueryNode::Not(inner) => {
                stack.push((inner, !negated));
            }
            TsQueryNode::And(a, b) | TsQueryNode::Or(a, b) | TsQueryNode::Phrase(a, b, _) => {
                stack.push((b, negated));
                stack.push((a, negated));
            }
        }
    }
    out.sort_by(|a, b| a.word.cmp(&b.word).then_with(|| a.prefix.cmp(&b.prefix)).then_with(|| a.weight.cmp(&b.weight)));
    out.dedup();
    out
}

/// Compute Okapi BM25 term-frequency and length-normalization score over a `tsvector` and
/// `tsquery` (IDF = 1.0 per matched term; callers can apply corpus IDF externally or rank directly):
/// `sum_t (tf(t, doc) * (k1 + 1)) / (tf(t, doc) + k1 * (1 - b + b * doc_len / avg_doc_len))`.
///
/// Honors `tsvector` positions/weights (`D=1.0, C=1.5, B=2.0, A=4.0`), `tsquery` prefix matching,
/// operand weight masks, and skips negated operands (`!term`).
pub fn bm25_score(
    doc: &TsVector,
    query: &TsQuery,
    doc_len: i32,
    avg_doc_len: f64,
    k1: f64,
    b: f64,
) -> Result<f64> {
    if k1.is_nan() || k1.is_infinite() || k1 < 0.0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter k1 must be finite and non-negative")); }
    if b.is_nan() || b.is_infinite() || !(0.0..=1.0).contains(&b) { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter b must be finite and between 0 and 1")); }
    if avg_doc_len.is_nan() || avg_doc_len.is_infinite() || avg_doc_len < 0.0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter avg_doc_len must be finite and non-negative")); }
    if doc_len < 0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "bm25_score parameter doc_len must be non-negative")); }
    if doc_len == 0 || avg_doc_len == 0.0 || doc.is_empty() || query.root.is_none() {
        return Ok(0.0);
    }

    let ops = positive_query_operands(query);
    if ops.is_empty() {
        return Ok(0.0);
    }

    let len_norm = if k1 == 0.0 { 0.0 } else { k1 * (1.0 - b + b * (f64::from(doc_len) / avg_doc_len)) };
    if !len_norm.is_finite() { return Ok(0.0); }
    let mut score = 0.0f64;
    for op in ops {
        let mut tf = 0.0f64;
        for lexeme in doc.matching(&op.word, op.prefix) {
            if lexeme.positions.is_empty() {
                if op.weight == 0 {
                    tf += 1.0;
                }
            } else {
                for &pos in &lexeme.positions {
                    let w = tsv_weight_of(pos);
                    if op.weight != 0 && (op.weight & (1u8 << w)) == 0 {
                        continue;
                    }
                    tf += bm25_weight_factor(w);
                }
            }
        }
        if tf > 0.0 {
            let (denom, num) = (tf + len_norm, tf * (k1 + 1.0));
            let term = if num.is_finite() { num / denom } else { tf * (k1 / denom) };
            if term.is_finite() { score += term; }
        }
    }
    Ok(if score.is_finite() { score } else { 0.0 })
}

pub(super) fn tsvector_arg(args: &[Datum], i: usize) -> Result<&TsVector> {
    match arg(args, i)? {
        Datum::TsVector(v) => Ok(v.as_ref()),
        _ => Err(PgError::internal("bm25_score doc argument is not a tsvector")),
    }
}

pub(super) fn tsquery_arg(args: &[Datum], i: usize) -> Result<&TsQuery> {
    match arg(args, i)? {
        Datum::TsQuery(q) => Ok(q.as_ref()),
        _ => Err(PgError::internal("bm25_score query argument is not a tsquery")),
    }
}

pub(super) fn opt_bm25_float(args: &[Datum], i: usize, default: f64, name: &str) -> Result<f64> {
    match args.get(i) {
        None | Some(Datum::Null) => Ok(default),
        Some(Datum::Float8(v)) => Ok(*v),
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        Some(_) => Err(PgError::internal(format!("bm25_score {name} argument is not a floating point number"))),
    }
}

pub fn sparse_l2_squared(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let mut sum = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            Ordering::Less => {
                let v = f64::from(a.values[i]);
                sum += v * v;
                i += 1;
            }
            Ordering::Greater => {
                let v = f64::from(b.values[j]);
                sum += v * v;
                j += 1;
            }
            Ordering::Equal => {
                let d = f64::from(a.values[i]) - f64::from(b.values[j]);
                sum += d * d;
                i += 1;
                j += 1;
            }
        }
    }
    while i < a.indices.len() {
        let v = f64::from(a.values[i]);
        sum += v * v;
        i += 1;
    }
    while j < b.indices.len() {
        let v = f64::from(b.values[j]);
        sum += v * v;
        j += 1;
    }
    sum
}

pub fn sparse_dot(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let mut dot = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                dot += f64::from(a.values[i]) * f64::from(b.values[j]);
                i += 1;
                j += 1;
            }
        }
    }
    dot
}

pub fn sparse_norm(a: &Sparsevec) -> f64 {
    a.values.iter().map(|&v| f64::from(v) * f64::from(v)).sum::<f64>().sqrt()
}

pub fn sparse_cosine_distance(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let denom = sparse_norm(a) * sparse_norm(b);
    if denom == 0.0 {
        return f64::NAN;
    }
    let sim = (sparse_dot(a, b) / denom).clamp(-1.0, 1.0);
    1.0 - sim
}

pub fn sparse_l1(a: &Sparsevec, b: &Sparsevec) -> f64 {
    let mut sum = 0.0f64;
    let (mut i, mut j) = (0usize, 0usize);
    while i < a.indices.len() && j < b.indices.len() {
        match a.indices[i].cmp(&b.indices[j]) {
            Ordering::Less => {
                sum += f64::from(a.values[i]).abs();
                i += 1;
            }
            Ordering::Greater => {
                sum += f64::from(b.values[j]).abs();
                j += 1;
            }
            Ordering::Equal => {
                sum += (f64::from(a.values[i]) - f64::from(b.values[j])).abs();
                i += 1;
                j += 1;
            }
        }
    }
    while i < a.indices.len() {
        sum += f64::from(a.values[i]).abs();
        i += 1;
    }
    while j < b.indices.len() {
        sum += f64::from(b.values[j]).abs();
        j += 1;
    }
    sum
}

/// Extract a vector representation (as `Vec<f32>`) from a canonical text datum of `vector`, `halfvec`,
/// or `sparsevec` (used by `pgarbor-exec::vector_index`).
pub fn decode_index_vector(text: &str) -> Result<Vec<f32>> {
    let t = text.trim();
    if t.starts_with('[') {
        Vector::parse(t).map(|v| v.data)
    } else if t.starts_with('{') {
        Sparsevec::parse(t)?.to_dense()
    } else {
        Err(syntax_err(format!("invalid vector representation: \"{t}\"")))
    }
}

/// Compactly encode a `f32` vector slice as little-endian bytes for KV index storage.
pub fn encode_f32_bytes(data: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + data.len() * 4);
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    for &v in data {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Decode bytes produced by [`encode_f32_bytes`].
pub fn decode_f32_bytes(buf: &[u8]) -> Result<Vec<f32>> {
    if buf.len() < 4 {
        return Err(PgError::internal("truncated vector index bytes"));
    }
    let dim = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    if buf.len() != 4 + dim * 4 {
        return Err(PgError::internal("corrupt vector index bytes"));
    }
    let mut out = Vec::with_capacity(dim);
    for i in 0..dim {
        let off = 4 + i * 4;
        out.push(f32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]]));
    }
    Ok(out)
}

#[path = "vector_bits.rs"]
mod vector_bits;
pub use vector_bits::{bit_hamming_bytes, bit_jaccard_bytes};
pub(super) use vector_bits::{
    accum_f32, array_to_f32s, avg_from_state, binary_quantize_f32, bits_arg, combine_state,
    hamming, jaccard, subvector_slice,
};
