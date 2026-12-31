// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! TLS cipher policy parsing for `ssl_ciphers`, `ssl_tls13_ciphers`, and
//! `ssl_prefer_server_ciphers` (PG 18.7 defaults, rustls/aws-lc-rs suites).
use pgarbor_common::{PgError, Result, SqlState};
use rustls::CipherSuite;

/// PG 18.7 default value for `ssl_ciphers`.
pub const DEFAULT_SSL_CIPHERS: &str = "HIGH:MEDIUM:+3DES:!aNULL";

/// TLS cipher suite selection and server-preference policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TlsCipherPolicy {
    pub ssl_ciphers: String,
    pub ssl_tls13_ciphers: String,
    pub prefer_server_ciphers: bool,
}

impl Default for TlsCipherPolicy {
    fn default() -> Self {
        Self {
            ssl_ciphers: DEFAULT_SSL_CIPHERS.to_owned(),
            ssl_tls13_ciphers: String::new(),
            prefer_server_ciphers: true,
        }
    }
}

fn invalid_param(message: impl Into<String>) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, message)
}

fn is_tls13(suite: CipherSuite) -> bool {
    matches!(
        suite,
        CipherSuite::TLS13_AES_128_GCM_SHA256
            | CipherSuite::TLS13_AES_256_GCM_SHA384
            | CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
    )
}

fn suite_names(suite: CipherSuite) -> Option<(&'static str, &'static str, &'static [&'static str])> {
    Some(match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => (
            "TLS_AES_128_GCM_SHA256",
            "TLS_AES_128_GCM_SHA256",
            &["ALL", "HIGH", "DEFAULT", "AES", "AES128", "AESGCM", "GCM", "SHA256"],
        ),
        CipherSuite::TLS13_AES_256_GCM_SHA384 => (
            "TLS_AES_256_GCM_SHA384",
            "TLS_AES_256_GCM_SHA384",
            &["ALL", "HIGH", "DEFAULT", "AES", "AES256", "AESGCM", "GCM", "SHA384"],
        ),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => (
            "TLS_CHACHA20_POLY1305_SHA256",
            "TLS_CHACHA20_POLY1305_SHA256",
            &["ALL", "HIGH", "DEFAULT", "CHACHA20", "CHACHA20-POLY1305", "POLY1305", "SHA256"],
        ),
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => (
            "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
            "ECDHE-RSA-AES128-GCM-SHA256",
            &["ALL", "HIGH", "DEFAULT", "ECDHE", "ECDHE-RSA", "RSA", "AES", "AES128", "AESGCM", "GCM", "SHA256"],
        ),
        CipherSuite::TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384 => (
            "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
            "ECDHE-RSA-AES256-GCM-SHA384",
            &["ALL", "HIGH", "DEFAULT", "ECDHE", "ECDHE-RSA", "RSA", "AES", "AES256", "AESGCM", "GCM", "SHA384"],
        ),
        CipherSuite::TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256 => (
            "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
            "ECDHE-RSA-CHACHA20-POLY1305",
            &["ALL", "HIGH", "DEFAULT", "ECDHE", "ECDHE-RSA", "RSA", "CHACHA20", "CHACHA20-POLY1305", "POLY1305", "SHA256"],
        ),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256 => (
            "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
            "ECDHE-ECDSA-AES128-GCM-SHA256",
            &["ALL", "HIGH", "DEFAULT", "ECDHE", "ECDHE-ECDSA", "ECDSA", "AES", "AES128", "AESGCM", "GCM", "SHA256"],
        ),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384 => (
            "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
            "ECDHE-ECDSA-AES256-GCM-SHA384",
            &["ALL", "HIGH", "DEFAULT", "ECDHE", "ECDHE-ECDSA", "ECDSA", "AES", "AES256", "AESGCM", "GCM", "SHA384"],
        ),
        CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256 => (
            "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
            "ECDHE-ECDSA-CHACHA20-POLY1305",
            &["ALL", "HIGH", "DEFAULT", "ECDHE", "ECDHE-ECDSA", "ECDSA", "CHACHA20", "CHACHA20-POLY1305", "POLY1305", "SHA256"],
        ),
        _ => return None,
    })
}

fn is_empty_match_alias(upper: &str) -> bool {
    matches!(
        upper,
        "MEDIUM" | "3DES" | "LOW" | "EXPORT" | "EXP" | "NULL" | "ANULL" | "ENULL"
            | "MD5" | "RC4" | "SSLV2" | "SSLV3" | "DSS" | "ADH" | "AECDH" | "PSK"
            | "SRP" | "DHE" | "KRSA" | "COMPLEMENTOFALL" | "COMPLEMENTOFDEFAULT"
    )
}

fn matches_token(suite: CipherSuite, upper: &str) -> bool {
    let Some((iana, openssl, tags)) = suite_names(suite) else { return false };
    iana == upper || openssl == upper || tags.contains(&upper)
}

fn is_known_token(pool: &[rustls::SupportedCipherSuite], upper: &str, allow_empty_alias: bool) -> bool {
    (allow_empty_alias && is_empty_match_alias(upper)) || pool.iter().any(|s| matches_token(s.suite(), upper))
}

fn apply_spec(
    pool: &[rustls::SupportedCipherSuite],
    spec: &str,
    guc_name: &str,
    allow_empty_alias: bool,
) -> Result<Vec<rustls::SupportedCipherSuite>> {
    let tokens: Vec<&str> = spec.split(':').map(str::trim).filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return Err(invalid_param(format!("{guc_name} must specify at least one cipher suite")));
    }
    let has_positive = tokens.iter().any(|t| !t.starts_with('!'));
    let mut selected: Vec<rustls::SupportedCipherSuite> = if has_positive { Vec::new() } else { pool.to_vec() };
    let mut excluded: Vec<String> = Vec::new();
    for raw in tokens {
        let (negate, rest) = match raw.strip_prefix('!') {
            Some(r) => (true, r.trim()),
            None => (false, raw.strip_prefix('+').unwrap_or(raw).trim()),
        };
        let upper = rest.to_ascii_uppercase();
        if upper.is_empty() || !is_known_token(pool, &upper, allow_empty_alias) {
            return Err(invalid_param(format!("invalid cipher \"{raw}\" in {guc_name}")));
        }
        if negate {
            excluded.push(upper);
        } else {
            for candidate in pool {
                if matches_token(candidate.suite(), &upper)
                    && !selected.iter().any(|s| s.suite() == candidate.suite())
                {
                    selected.push(*candidate);
                }
            }
        }
    }
    for upper in &excluded {
        selected.retain(|s| !matches_token(s.suite(), upper));
    }
    if selected.is_empty() {
        return Err(invalid_param(format!("{guc_name} matched no supported cipher suites")));
    }
    Ok(selected)
}

/// Filter `default_suites` according to `policy`, preserving TLS 1.3 before TLS 1.2 order.
pub fn filter_cipher_suites(
    default_suites: &[rustls::SupportedCipherSuite],
    policy: &TlsCipherPolicy,
) -> Result<Vec<rustls::SupportedCipherSuite>> {
    let tls13_pool: Vec<_> = default_suites.iter().copied().filter(|s| is_tls13(s.suite())).collect();
    let tls12_pool: Vec<_> = default_suites.iter().copied().filter(|s| !is_tls13(s.suite())).collect();

    let tls13_spec = policy.ssl_tls13_ciphers.trim();
    let tls13 = if tls13_spec.is_empty() {
        tls13_pool
    } else {
        apply_spec(&tls13_pool, tls13_spec, "ssl_tls13_ciphers", false)?
    };

    let tls12_spec = policy.ssl_ciphers.trim();
    let tls12 = if tls12_spec.eq_ignore_ascii_case(DEFAULT_SSL_CIPHERS) {
        tls12_pool
    } else {
        apply_spec(&tls12_pool, tls12_spec, "ssl_ciphers", true)?
    };

    let mut out = tls13;
    out.extend(tls12);
    if out.is_empty() {
        return Err(invalid_param("TLS cipher configuration matched no supported cipher suites"));
    }
    Ok(out)
}
