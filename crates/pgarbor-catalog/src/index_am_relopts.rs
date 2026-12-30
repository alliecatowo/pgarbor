//! `pgvector` access method metadata and index storage parameter (`reloptions`) validation.

use pgarbor_common::{Oid, PgError, Result, SqlState};

use super::opclass_family;
use crate::env::CatalogEnv;
use crate::errors;
use crate::model::IndexMethod;

/// Which `pgvector` index access method `am` represents, if any.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorAm {
    Hnsw,
    Ivfflat,
}

impl VectorAm {
    /// SQL access method name (`hnsw` or `ivfflat`).
    pub fn name(self) -> &'static str {
        match self {
            VectorAm::Hnsw => "hnsw",
            VectorAm::Ivfflat => "ivfflat",
        }
    }
}

/// Distance metric of a `pgvector` operator class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorMetric {
    L2,
    Cosine,
    InnerProduct,
    L1,
    Hamming,
    Jaccard,
}

impl VectorMetric {
    /// Whether this metric operates on binary-quantized `bit` strings (`<~>`, `<%>`).
    pub fn is_bit(self) -> bool {
        matches!(self, VectorMetric::Hamming | VectorMetric::Jaccard)
    }
}

/// Return the [`VectorAm`] implemented by access method `am`, if it is `hnsw` or `ivfflat`.
pub fn vector_am_of(env: &CatalogEnv, am: Oid) -> Option<VectorAm> {
    let user = env.snapshot().user_access_methods().into_iter().find(|a| a.oid == am && a.index)?;
    let sym = env
        .snapshot()
        .function(user.handler)
        .filter(|f| f.language == crate::builtin::LANG_C && f.probin.is_none())
        .map(|f| f.body.as_str())?;
    match sym {
        "hnswhandler" => Some(VectorAm::Hnsw),
        "ivfflathandler" => Some(VectorAm::Ivfflat),
        _ => None,
    }
}

/// Determine the [`VectorMetric`] of a `pgvector` operator class from its ORDER BY operator (strategy 1).
pub fn vector_metric_of(env: &CatalogEnv, opclass: Oid) -> Option<VectorMetric> {
    let class = env.snapshot().user_opclass(opclass)?;
    vector_am_of(env, class.method)?;
    let family = opclass_family(env, opclass)?;
    let op_oid = env
        .family_operators(family)
        .into_iter()
        .find(|o| o.purpose == b'o' && o.strategy == 1)
        .map(|o| o.operator)?;
    let op_info = env.operator_info(op_oid)?;
    match op_info.name.as_str() {
        "<->" => Some(VectorMetric::L2),
        "<=>" => Some(VectorMetric::Cosine),
        "<#>" => Some(VectorMetric::InnerProduct),
        "<+>" => Some(VectorMetric::L1),
        "<~>" => Some(VectorMetric::Hamming),
        "<%>" => Some(VectorMetric::Jaccard),
        _ => None,
    }
}

/// Validate individual `WITH (...)` options for `pgvector` `hnsw` / `ivfflat` indexes without
/// enforcing the cross-option `ef_construction >= 2 * m` invariant (used for partial `ALTER INDEX SET`).
pub fn validate_vector_option_values(am: VectorAm, opts: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(opts.len());
    let mut seen: Vec<&str> = Vec::with_capacity(opts.len());
    if let Some((namespace, _)) = opts.iter().find_map(|o| split_option(o).0.split_once('.')) {
        return Err(errors::unrecognized_parameter_namespace(namespace));
    }
    for raw in opts {
        let (name, value) = split_option(raw);
        if seen.contains(&name) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("parameter \"{name}\" specified more than once"),
            ));
        }
        match (am, name) {
            (VectorAm::Hnsw, "quantization") => {
                let v = value.unwrap_or("").trim().to_ascii_lowercase();
                if !matches!(v.as_str(), "none" | "sq8") {
                    return Err(PgError::new(
                        SqlState::INVALID_PARAMETER_VALUE,
                        format!("invalid value for enum option \"quantization\": \"{v}\" (expected \"none\" or \"sq8\")"),
                    ));
                }
                seen.push(name);
                out.push(format!("{name}={v}"));
                continue;
            }
            (VectorAm::Hnsw, "rerank") => {
                let v = value.unwrap_or("true").trim().to_ascii_lowercase();
                let norm = match v.as_str() {
                    "on" | "true" | "t" | "yes" | "y" | "1" => "on",
                    "off" | "false" | "f" | "no" | "n" | "0" => "off",
                    _ => return Err(bad_value("boolean", name, &v)),
                };
                seen.push(name);
                out.push(format!("{name}={norm}"));
                continue;
            }
            _ => {}
        }
        let (min, max) = match (am, name) {
            (VectorAm::Hnsw, "m") => (2i64, 100i64),
            (VectorAm::Hnsw, "ef_construction") => (4i64, 1000i64),
            (VectorAm::Hnsw, "rerank_k_mult") => (1i64, 64i64),
            (VectorAm::Hnsw, "node_cache_mb") => (1i64, 4096i64),
            (VectorAm::Ivfflat, "lists") => (1i64, 32_768i64),
            _ => return Err(errors::unrecognized_parameter(name)),
        };
        seen.push(name);
        let v = value.unwrap_or("true");
        let n = i64::from(parse_reloption_int(v).ok_or_else(|| bad_value("integer", name, v))?);
        if !(min..=max).contains(&n) {
            return Err(errors::option_out_of_bounds(v, name, &min.to_string(), &max.to_string()));
        }
        out.push(format!("{name}={v}"));
    }
    Ok(out)
}

/// Validate full `WITH (...)` options for `pgvector` `hnsw` / `ivfflat` indexes, including the
/// pgvector 0.8 invariant `ef_construction >= 2 * m` (with defaults `m = 16`, `ef_construction = 64`).
pub fn validate_vector_options(am: VectorAm, opts: &[String]) -> Result<Vec<String>> {
    let out = validate_vector_option_values(am, opts)?;
    if am == VectorAm::Hnsw {
        let m = int_option(&out, "m", 16);
        let ef_construction = int_option(&out, "ef_construction", 64);
        if ef_construction < 2 * m {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                "ef_construction must be greater than or equal to 2 * m",
            ));
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------------------------- reloptions

/// Value domain of a storage parameter (`reloptions.c`).
#[derive(Clone, Copy, Debug, PartialEq)]
enum OptKind {
    Bool,
    Int { min: i64, max: i64 },
    Real { min: f64, max: f64 },
    Enum(&'static [&'static str], &'static str),
}

const FILLFACTOR: OptKind = OptKind::Int { min: 10, max: 100 };

fn option_kind(method: IndexMethod, name: &str) -> Option<OptKind> {
    let kind = match (method, name) {
        (IndexMethod::Btree | IndexMethod::Hash | IndexMethod::Gist | IndexMethod::SpGist, "fillfactor") => FILLFACTOR,
        (IndexMethod::Btree, "deduplicate_items") => OptKind::Bool,
        (IndexMethod::Btree, "vacuum_cleanup_index_scale_factor") => OptKind::Real { min: 0.0, max: 1e10 },
        (IndexMethod::Gist, "buffering") => {
            OptKind::Enum(&["on", "off", "auto"], "Valid values are \"on\", \"off\", and \"auto\".")
        }
        (IndexMethod::Gin, "fastupdate") => OptKind::Bool,
        (IndexMethod::Gin, "gin_pending_list_limit") => OptKind::Int { min: 64, max: i32::MAX as i64 },
        (IndexMethod::Brin, "pages_per_range") => OptKind::Int { min: 1, max: 131_072 },
        (IndexMethod::Brin, "autosummarize") => OptKind::Bool,
        _ => return None,
    };
    Some(kind)
}

/// `name=value` -> (name, value); a bare name has no value.
pub fn split_option(raw: &str) -> (&str, Option<&str>) {
    match raw.split_once('=') {
        Some((n, v)) => (n.trim(), Some(v.trim())),
        None => (raw.trim(), None),
    }
}

/// PG `parse_bool` (case-insensitive; accepts the usual spellings and unambiguous prefixes).
pub fn parse_bool_option(s: &str) -> Option<bool> {
    match s.to_ascii_lowercase().as_str() {
        "t" | "true" | "tr" | "tru" | "y" | "ye" | "yes" | "on" | "1" => Some(true),
        "f" | "false" | "fa" | "fal" | "fals" | "n" | "no" | "of" | "off" | "0" => Some(false),
        _ => None,
    }
}

fn bad_value(kind: &str, name: &str, v: &str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid value for {kind} option \"{name}\": {v}"))
}

/// PG `index_reloptions`: check the storage parameters of an index and return them as `name=value`
/// with the value text as written (`off` stays `off`). A bare name means `true`.
pub fn validate_options(method: IndexMethod, opts: &[String]) -> Result<Vec<String>> {
    let mut out: Vec<String> = Vec::with_capacity(opts.len());
    let mut seen: Vec<&str> = Vec::with_capacity(opts.len());
    // No parameter of an index is in a namespace, not even in `toast`.
    if let Some((namespace, _)) = opts.iter().find_map(|o| split_option(o).0.split_once('.')) {
        return Err(errors::unrecognized_parameter_namespace(namespace));
    }
    for raw in opts {
        let (name, value) = split_option(raw);
        let kind = option_kind(method, name).ok_or_else(|| errors::unrecognized_parameter(name))?;
        if seen.contains(&name) {
            return Err(PgError::new(
                SqlState::INVALID_PARAMETER_VALUE,
                format!("parameter \"{name}\" specified more than once"),
            ));
        }
        seen.push(name);
        let v = value.unwrap_or("true");
        match kind {
            OptKind::Bool => {
                parse_bool_option(v).ok_or_else(|| bad_value("boolean", name, v))?;
            }
            OptKind::Int { min, max } => {
                let n = i64::from(parse_reloption_int(v).ok_or_else(|| bad_value("integer", name, v))?);
                if !(min..=max).contains(&n) {
                    return Err(errors::option_out_of_bounds(v, name, &min.to_string(), &max.to_string()));
                }
            }
            OptKind::Real { min, max } => {
                let x = v.parse::<f64>().ok().filter(|x| x.is_finite());
                let x = x.ok_or_else(|| bad_value("floating point", name, v))?;
                if !(min..=max).contains(&x) {
                    return Err(errors::option_out_of_bounds(v, name, &format!("{min:.6}"), &format!("{max:.6}")));
                }
            }
            OptKind::Enum(values, detail) => {
                if !values.iter().any(|x| x.eq_ignore_ascii_case(v)) {
                    return Err(bad_value("enum", name, v).with_detail(detail));
                }
            }
        }
        out.push(format!("{name}={v}"));
    }
    Ok(out)
}

/// The value of an integer storage parameter (PG `parse_int` without units): decimal, `0x` hexadecimal
/// or leading-zero octal, or a fraction/exponent spelling rounded half to even. `None` when the text is
/// not a number or does not fit an `integer`.
pub fn parse_reloption_int(s: &str) -> Option<i32> {
    let t = s.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    let (negative, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let (radix, digits) = match body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        Some(hex) => (16, hex),
        None if body.len() > 1 && body.starts_with('0') => (8, &body[1..]),
        None => (10, body),
    };
    if !digits.is_empty() && digits.chars().all(|c| c.is_digit(radix)) {
        let n = i64::from_str_radix(digits, radix).ok()?;
        return i32::try_from(if negative { -n } else { n }).ok();
    }
    if !t.contains(['.', 'e', 'E']) || !body.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let f = t.parse::<f64>().ok()?.round_ties_even();
    (f >= f64::from(i32::MIN) && f <= f64::from(i32::MAX)).then_some(f as i32)
}

/// Boolean storage parameter `name` of an index, `default` when it is not set.
pub fn bool_option(opts: &[String], name: &str, default: bool) -> bool {
    opts.iter()
        .find_map(|o| match split_option(o) {
            (n, v) if n == name => parse_bool_option(v.unwrap_or("true")),
            _ => None,
        })
        .unwrap_or(default)
}

/// Integer storage parameter `name` of an index, `default` when it is not set.
pub fn int_option(opts: &[String], name: &str, default: i64) -> i64 {
    opts.iter()
        .find_map(|o| match split_option(o) {
            (n, Some(v)) if n == name => parse_reloption_int(v).map(i64::from),
            _ => None,
        })
        .unwrap_or(default)
}
