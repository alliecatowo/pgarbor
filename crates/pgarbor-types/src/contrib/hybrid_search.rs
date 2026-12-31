//! Built-in PGArbor hybrid search primitives: Unicode-aware Okapi BM25 scoring,
//! Reciprocal Rank Fusion (RRF), and 8-bit scalar quantization (SQ8).
//!
//! All functions are pure safe Rust with no external dependencies and compile on
//! `wasm32-unknown-unknown`.

use std::collections::{HashMap, HashSet};

use crate::Datum;
use pgarbor_common::{PgError, Result, SqlState};

/// Default Okapi BM25 term-frequency saturation parameter.
pub const DEFAULT_BM25_K1: f64 = 1.2;
/// Default Okapi BM25 document-length normalization parameter.
pub const DEFAULT_BM25_B: f64 = 0.75;
/// Default Reciprocal Rank Fusion smoothing constant.
pub const DEFAULT_RRF_K: i32 = 60;
/// Byte length of the SQ8 header: `[dim u32 LE][min f32 LE][scale f32 LE]`.
pub const SQ8_HEADER_LEN: usize = 12;

/// Split `text` into lowercase Unicode alphanumeric tokens.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            current.extend(ch.to_lowercase());
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Compute Okapi BM25 score for `query` against `doc`.
///
/// Uses non-negative Lucene-style IDF `ln((N - df + 0.5) / (df + 0.5) + 1.0)` when
/// `doc_count > 0 && doc_freq >= 0`, otherwise `idf = 1.0`. When `avgdl` is non-positive
/// or non-finite, it falls back to the document's token length (length ratio `1.0`).
/// Always returns a finite, non-negative `f64`.
pub fn bm25_score(
    query: &str,
    doc: &str,
    avgdl: f64,
    doc_count: i64,
    doc_freq: i64,
    k1: f64,
    b: f64,
) -> f64 {
    if !k1.is_finite() || k1 < 0.0 || !b.is_finite() || doc_freq < 0 {
        return 0.0;
    }
    let query_tokens = tokenize(query);
    if query_tokens.is_empty() {
        return 0.0;
    }
    let doc_tokens = tokenize(doc);
    let dl = doc_tokens.len() as f64;
    if dl == 0.0 {
        return 0.0;
    }

    let eff_avgdl = if avgdl.is_finite() && avgdl > 0.0 { avgdl } else { dl };
    let b_clamped = b.clamp(0.0, 1.0);
    let len_coeff = if k1 == 0.0 {
        0.0
    } else {
        let ratio = dl / eff_avgdl;
        if ratio.is_finite() { 1.0 - b_clamped + b_clamped * ratio } else { f64::INFINITY }
    };
    if !len_coeff.is_finite() {
        return 0.0;
    }
    let len_norm = k1 * len_coeff;

    let idf = if doc_count > 0 {
        let n = doc_count as f64;
        let df = (doc_freq as f64).min(n);
        let raw = ((n - df + 0.5) / (df + 0.5)).ln_1p();
        if raw.is_finite() && raw > 0.0 { raw } else { 0.0 }
    } else {
        1.0
    };
    if idf == 0.0 {
        return 0.0;
    }

    let mut term_freqs: HashMap<String, usize> = HashMap::with_capacity(doc_tokens.len());
    for tok in doc_tokens {
        *term_freqs.entry(tok).or_insert(0) += 1;
    }

    let mut seen: HashSet<&str> = HashSet::with_capacity(query_tokens.len());
    let mut score = 0.0f64;
    for q in &query_tokens {
        if !seen.insert(q.as_str()) {
            continue;
        }
        if let Some(&count) = term_freqs.get(q.as_str()) {
            let tf = count as f64;
            let num = tf * (k1 + 1.0);
            let denom = tf + len_norm;
            let term = if num.is_finite() && denom.is_finite() && denom > 0.0 {
                idf * (num / denom)
            } else if k1 > 0.0 {
                let inv_k1 = 1.0 / k1;
                let denom_s = tf * inv_k1 + len_coeff;
                if denom_s > 0.0 && denom_s.is_finite() { idf * (tf * (1.0 + inv_k1) / denom_s) } else { 0.0 }
            } else {
                0.0
            };
            if term.is_finite() && term >= 0.0 {
                score += term;
            }
        }
    }
    if score.is_finite() && score >= 0.0 { score } else { 0.0 }
}

#[inline]
fn rrf_term(rank: Option<i32>, k: i32) -> f64 {
    if k < 0 {
        return 0.0;
    }
    match rank {
        Some(r) if r > 0 => {
            let denom = f64::from(k) + f64::from(r);
            if denom > 0.0 && denom.is_finite() { 1.0 / denom } else { 0.0 }
        }
        _ => 0.0,
    }
}

/// Reciprocal Rank Fusion score for two ranks, skipping `None` or non-positive ranks.
pub fn rrf_pair(rank_a: Option<i32>, rank_b: Option<i32>, k: i32) -> f64 {
    rrf_term(rank_a, k) + rrf_term(rank_b, k)
}

/// Reciprocal Rank Fusion score over an arbitrary slice of ranks, skipping `None` or non-positive ranks.
pub fn rrf_list(ranks: &[Option<i32>], k: i32) -> f64 {
    let mut total = 0.0f64;
    for &rank in ranks {
        total += rrf_term(rank, k);
    }
    if total.is_finite() { total } else { 0.0 }
}

/// Quantize an `f32` vector into compact 8-bit SQ8 format:
/// `[dim u32 LE][min f32 LE][scale f32 LE][dim bytes u8]`.
///
/// For constant vectors, `scale` is `0.0` and all quantized bytes are `0`.
/// Non-finite inputs are mapped to `0.0` in the raw helper; SQL callers validate finiteness.
pub fn sq8_quantize(v: &[f32]) -> Vec<u8> {
    let dim = v.len();
    let mut out = Vec::with_capacity(SQ8_HEADER_LEN + dim);
    if dim == 0 {
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0.0f32.to_le_bytes());
        out.extend_from_slice(&0.0f32.to_le_bytes());
        return out;
    }

    let mut min = f32::INFINITY;
    let mut max = f32::NEG_INFINITY;
    for &raw in v {
        let x = if raw.is_finite() { raw } else { 0.0 };
        if x < min {
            min = x;
        }
        if x > max {
            max = x;
        }
    }
    let range = f64::from(max) - f64::from(min);
    let scale_f64 = if range > 0.0 && range.is_finite() { range / 255.0 } else { 0.0 };
    let scale = scale_f64 as f32;
    let eff_scale = if scale > 0.0 && scale.is_finite() { scale } else { 0.0 };

    let dim_u32 = u32::try_from(dim).unwrap_or(u32::MAX);
    out.extend_from_slice(&dim_u32.to_le_bytes());
    out.extend_from_slice(&min.to_le_bytes());
    out.extend_from_slice(&eff_scale.to_le_bytes());

    if eff_scale == 0.0 {
        out.resize(SQ8_HEADER_LEN + dim_u32 as usize, 0u8);
    } else {
        let inv = 1.0 / f64::from(eff_scale);
        let min_f64 = f64::from(min);
        for &raw in v.iter().take(dim_u32 as usize) {
            let x = if raw.is_finite() { raw } else { 0.0 };
            let q = ((f64::from(x) - min_f64) * inv).round().clamp(0.0, 255.0) as u8;
            out.push(q);
        }
    }
    out
}

struct Sq8View<'a> {
    dim: usize,
    min: f64,
    scale: f64,
    data: &'a [u8],
}

fn parse_sq8(buf: &[u8]) -> Result<Sq8View<'_>> {
    if buf.len() < SQ8_HEADER_LEN {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            "invalid SQ8 payload: header shorter than 12 bytes",
        ));
    }
    let dim = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let min = f32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
    let scale = f32::from_le_bytes([buf[8], buf[9], buf[10], buf[11]]);
    if !min.is_finite() || !scale.is_finite() || scale < 0.0 {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            "invalid SQ8 payload: non-finite min/scale or negative scale",
        ));
    }
    let expected = SQ8_HEADER_LEN
        .checked_add(dim)
        .ok_or_else(|| PgError::new(SqlState::DATA_EXCEPTION, "invalid SQ8 payload: dimension overflow"))?;
    if buf.len() != expected {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            format!("invalid SQ8 payload: expected {expected} bytes for {dim} dimensions, got {}", buf.len()),
        ));
    }
    Ok(Sq8View { dim, min: f64::from(min), scale: f64::from(scale), data: &buf[SQ8_HEADER_LEN..] })
}

/// Dequantize an SQ8 byte payload back to `Vec<f32>`.
pub fn sq8_dequantize(buf: &[u8]) -> Result<Vec<f32>> {
    let view = parse_sq8(buf)?;
    let mut out = Vec::with_capacity(view.dim);
    for &b in view.data {
        let x = (view.min + f64::from(b) * view.scale).clamp(f64::from(-f32::MAX), f64::from(f32::MAX));
        out.push(x as f32);
    }
    Ok(out)
}

/// Compute Euclidean (L2) distance between two SQ8 vectors without heap allocation.
pub fn sq8_l2(a: &[u8], b: &[u8]) -> Result<f64> {
    let va = parse_sq8(a)?;
    let vb = parse_sq8(b)?;
    if va.dim != vb.dim {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            format!("different SQ8 vector dimensions {} and {}", va.dim, vb.dim),
        ));
    }
    if va.dim == 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "SQ8 vector must have at least 1 dimension",
        ));
    }
    let mut sum = 0.0f64;
    for (&qa, &qb) in va.data.iter().zip(vb.data.iter()) {
        let xa = va.min + f64::from(qa) * va.scale;
        let xb = vb.min + f64::from(qb) * vb.scale;
        let d = xa - xb;
        sum += d * d;
    }
    let dist = sum.sqrt();
    if dist.is_finite() { Ok(dist) } else { Ok(f64::INFINITY) }
}

/// Compute squared Euclidean (L2²) distance between two SQ8 vectors without heap allocation or `sqrt`.
pub fn sq8_l2_sq(a: &[u8], b: &[u8]) -> Result<f64> {
    let va = parse_sq8(a)?;
    let vb = parse_sq8(b)?;
    if va.dim != vb.dim {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            format!("different SQ8 vector dimensions {} and {}", va.dim, vb.dim),
        ));
    }
    if va.dim == 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "SQ8 vector must have at least 1 dimension",
        ));
    }
    let mut sum = 0.0f64;
    for (&qa, &qb) in va.data.iter().zip(vb.data.iter()) {
        let xa = va.min + f64::from(qa) * va.scale;
        let xb = vb.min + f64::from(qb) * vb.scale;
        let d = xa - xb;
        sum += d * d;
    }
    if sum.is_finite() { Ok(sum) } else { Ok(f64::INFINITY) }
}

/// Compute negative inner product (`-dot(a, b)`, matching pgvector `<#>`) between two SQ8 vectors
/// without heap allocation.
pub fn sq8_ip(a: &[u8], b: &[u8]) -> Result<f64> {
    let va = parse_sq8(a)?;
    let vb = parse_sq8(b)?;
    if va.dim != vb.dim {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            format!("different SQ8 vector dimensions {} and {}", va.dim, vb.dim),
        ));
    }
    if va.dim == 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "SQ8 vector must have at least 1 dimension",
        ));
    }
    let mut dot = 0.0f64;
    for (&qa, &qb) in va.data.iter().zip(vb.data.iter()) {
        let xa = va.min + f64::from(qa) * va.scale;
        let xb = vb.min + f64::from(qb) * vb.scale;
        dot += xa * xb;
    }
    if dot.is_nan() { Ok(f64::INFINITY) } else { Ok(-dot) }
}

/// Compute cosine distance (`1.0 - cosine_similarity`, clamped to `[0.0, 2.0]`) between two SQ8
/// vectors without heap allocation. Returns `1.0` when either vector has zero norm.
pub fn sq8_cosine(a: &[u8], b: &[u8]) -> Result<f64> {
    let va = parse_sq8(a)?;
    let vb = parse_sq8(b)?;
    if va.dim != vb.dim {
        return Err(PgError::new(
            SqlState::DATA_EXCEPTION,
            format!("different SQ8 vector dimensions {} and {}", va.dim, vb.dim),
        ));
    }
    if va.dim == 0 {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "SQ8 vector must have at least 1 dimension",
        ));
    }
    let mut dot = 0.0f64;
    let mut norm_a = 0.0f64;
    let mut norm_b = 0.0f64;
    for (&qa, &qb) in va.data.iter().zip(vb.data.iter()) {
        let xa = va.min + f64::from(qa) * va.scale;
        let xb = vb.min + f64::from(qb) * vb.scale;
        dot += xa * xb;
        norm_a += xa * xa;
        norm_b += xb * xb;
    }
    let denom = (norm_a * norm_b).sqrt();
    if denom == 0.0 || !denom.is_finite() {
        return Ok(1.0);
    }
    let sim = (dot / denom).clamp(-1.0, 1.0);
    Ok(1.0 - sim)
}

fn opt_i32_arg(d: &Datum, name: &str) -> Result<Option<i32>> {
    match d {
        Datum::Null => Ok(None),
        Datum::Int4(v) => Ok(Some(*v)),
        Datum::Int2(v) => Ok(Some(i32::from(*v))),
        _ => Err(PgError::internal(format!("{name}: expected integer argument"))),
    }
}

fn rrf_k_arg(d: &Datum) -> Result<i32> {
    match opt_i32_arg(d, "pgarbor_rrf")? {
        None => Ok(DEFAULT_RRF_K),
        Some(k) if k >= 0 => Ok(k),
        Some(_) => Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            "pgarbor_rrf parameter k must be non-negative",
        )),
    }
}

fn float8_arg(args: &[Datum], i: usize, name: &str) -> Result<f64> {
    match args.get(i) {
        Some(Datum::Float8(v)) => Ok(*v),
        Some(Datum::Float4(v)) => Ok(f64::from(*v)),
        _ => Err(PgError::internal(format!("{name}: expected float8 argument"))),
    }
}

fn int8_arg(args: &[Datum], i: usize, name: &str) -> Result<i64> {
    match args.get(i) {
        Some(Datum::Int8(v)) => Ok(*v),
        Some(Datum::Int4(v)) => Ok(i64::from(*v)),
        _ => Err(PgError::internal(format!("{name}: expected bigint argument"))),
    }
}

fn bytea_arg<'a>(args: &'a [Datum], i: usize, name: &str) -> Result<&'a [u8]> {
    match args.get(i) {
        Some(Datum::Bytea(b)) => Ok(b.as_slice()),
        _ => Err(PgError::internal(format!("{name}: expected bytea argument"))),
    }
}

/// Dispatch PGArbor built-in hybrid search SQL functions (OIDs 9917..=9923).
pub fn dispatch(name: &str, args: &[Datum]) -> Result<Datum> {
    match name {
        "pgarbor_bm25" => {
            let query = args.first().and_then(Datum::as_str)
                .ok_or_else(|| PgError::internal("pgarbor_bm25: query is not text"))?;
            let doc = args.get(1).and_then(Datum::as_str)
                .ok_or_else(|| PgError::internal("pgarbor_bm25: doc is not text"))?;
            if args.len() == 2 {
                return Ok(Datum::Float8(bm25_score(query, doc, 0.0, 0, 0, DEFAULT_BM25_K1, DEFAULT_BM25_B)));
            }
            if args.len() == 7 {
                let avgdl = float8_arg(args, 2, name)?;
                let doc_count = int8_arg(args, 3, name)?;
                let doc_freq = int8_arg(args, 4, name)?;
                let k1 = float8_arg(args, 5, name)?;
                let b = float8_arg(args, 6, name)?;
                if !avgdl.is_finite() || avgdl < 0.0 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "pgarbor_bm25 parameter avgdl must be finite and non-negative",
                    ));
                }
                if doc_count < 0 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "pgarbor_bm25 parameter doc_count must be non-negative",
                    ));
                }
                if doc_freq < 0 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "pgarbor_bm25 parameter doc_freq must be non-negative",
                    ));
                }
                if !k1.is_finite() || k1 < 0.0 {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "pgarbor_bm25 parameter k1 must be finite and non-negative",
                    ));
                }
                if !b.is_finite() {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        "pgarbor_bm25 parameter b must be finite",
                    ));
                }
                return Ok(Datum::Float8(bm25_score(query, doc, avgdl, doc_count, doc_freq, k1, b)));
            }
            Err(PgError::internal("pgarbor_bm25: unexpected argument count"))
        }
        "pgarbor_rrf" => match args {
            [ranks_datum, k_datum] => {
                let k = rrf_k_arg(k_datum)?;
                let Datum::Array(arr) = ranks_datum else {
                    if matches!(ranks_datum, Datum::Null) {
                        return Ok(Datum::Float8(0.0));
                    }
                    return Err(PgError::internal("pgarbor_rrf: expected integer[] argument"));
                };
                let mut ranks = Vec::with_capacity(arr.items.len());
                for item in &arr.items {
                    ranks.push(opt_i32_arg(item, name)?);
                }
                Ok(Datum::Float8(rrf_list(&ranks, k)))
            }
            [rank_a, rank_b, k_datum] => {
                let k = rrf_k_arg(k_datum)?;
                let a = opt_i32_arg(rank_a, name)?;
                let b = opt_i32_arg(rank_b, name)?;
                Ok(Datum::Float8(rrf_pair(a, b, k)))
            }
            _ => Err(PgError::internal("pgarbor_rrf: unexpected argument count")),
        },
        "pgarbor_sq8_quantize" => {
            let Some(Datum::Array(arr)) = args.first() else {
                return Err(PgError::internal("pgarbor_sq8_quantize: expected real[] argument"));
            };
            if arr.items.is_empty() {
                return Err(PgError::new(
                    SqlState::INVALID_PARAMETER_VALUE,
                    "SQ8 vector must have at least 1 dimension",
                ));
            }
            let mut vals = Vec::with_capacity(arr.items.len());
            for item in &arr.items {
                match item {
                    Datum::Float4(v) if v.is_finite() => vals.push(*v),
                    Datum::Float4(_) => {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            "SQ8 vector cannot contain NaN or Infinity",
                        ));
                    }
                    Datum::Null => {
                        return Err(PgError::new(
                            SqlState::INVALID_PARAMETER_VALUE,
                            "SQ8 vector cannot contain NULL elements",
                        ));
                    }
                    _ => return Err(PgError::internal("pgarbor_sq8_quantize: expected real element")),
                }
            }
            Ok(Datum::Bytea(sq8_quantize(&vals)))
        }
        "pgarbor_sq8_l2" => {
            let a = bytea_arg(args, 0, name)?;
            let b = bytea_arg(args, 1, name)?;
            Ok(Datum::Float8(sq8_l2(a, b)?))
        }
        "pgarbor_sq8_cosine" => {
            let a = bytea_arg(args, 0, name)?;
            let b = bytea_arg(args, 1, name)?;
            Ok(Datum::Float8(sq8_cosine(a, b)?))
        }
        other => Err(PgError::internal(format!("unknown hybrid search function {other}"))),
    }
}

#[cfg(test)]
#[path = "hybrid_search_tests.rs"]
mod tests;
