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
        let raw = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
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
mod tests {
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
}
