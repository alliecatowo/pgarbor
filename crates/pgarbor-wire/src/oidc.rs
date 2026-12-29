// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Zero-dependency RFC 7519 JWT/OIDC token verifier.
//!
//! Provides constant-time HS256 verification and the pluggable [`SignatureVerifier`]
//! trait for RS256/ES256 KMS or JWKS hooks without adding cryptographic dependencies.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use pgarbor_common::{PgError, Result, SqlState};

const MAX_TOKEN_LEN: usize = 16 * 1024;
const MAX_JSON_DEPTH: usize = 16;
/// Maximum allowed clock-skew leeway in seconds (5 minutes).
pub const MAX_LEEWAY_SECS: i64 = 300;

/// Minimal JSON value parsed from JWT header/payload objects.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

/// Parsed RFC 7515/7519 JOSE header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JwtHeader {
    pub alg: String,
    pub typ: Option<String>,
    pub kid: Option<String>,
}

/// Validated RFC 7519 / OpenID Connect claims set.
#[derive(Clone, Debug, PartialEq)]
pub struct OidcClaims {
    pub iss: String,
    pub aud: Vec<String>,
    pub sub: Option<String>,
    pub preferred_username: Option<String>,
    pub email: Option<String>,
    pub email_verified: Option<bool>,
    pub exp: i64,
    pub nbf: Option<i64>,
    pub iat: Option<i64>,
    pub extra: BTreeMap<String, JsonValue>,
}

/// Claim precedence option used by [`OidcConfig::resolve_role`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoleClaim {
    PreferredUsername,
    Email,
    Sub,
}

/// Pluggable signature verifier for JWT algorithms (HS256, or RS256/ES256 via KMS/JWKS).
pub trait SignatureVerifier: Send + Sync {
    /// Return true if this verifier accepts the JOSE header `alg` (never `"none"`).
    fn supports_alg(&self, alg: &str) -> bool;

    /// Verify `signature` over `signing_input` (`"<header_b64>.<payload_b64>"`).
    fn verify(&self, alg: &str, kid: Option<&str>, signing_input: &[u8], signature: &[u8]) -> Result<()>;
}

/// Constant-time HS256 (`HMAC-SHA-256`) JWT signature verifier.
#[derive(Clone)]
pub struct Hs256Verifier {
    secret: Vec<u8>,
    kid: Option<String>,
}

impl std::fmt::Debug for Hs256Verifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hs256Verifier").field("kid", &self.kid).finish_non_exhaustive()
    }
}

impl Hs256Verifier {
    /// Construct a verifier from a non-empty shared secret.
    pub fn new(secret: impl Into<Vec<u8>>) -> Result<Self> {
        let secret = secret.into();
        if secret.is_empty() {
            return Err(config_error("OIDC HS256 secret must not be empty"));
        }
        Ok(Self { secret, kid: None })
    }

    /// Require tokens to carry a matching JOSE `kid` header.
    pub fn with_kid(mut self, kid: impl Into<String>) -> Self {
        self.kid = Some(kid.into());
        self
    }
}

impl SignatureVerifier for Hs256Verifier {
    fn supports_alg(&self, alg: &str) -> bool {
        alg == "HS256"
    }

    fn verify(&self, alg: &str, kid: Option<&str>, signing_input: &[u8], signature: &[u8]) -> Result<()> {
        if alg != "HS256" {
            return Err(auth_error("unsupported JWT algorithm"));
        }
        if let Some(expected_kid) = self.kid.as_deref()
            && kid != Some(expected_kid)
        {
            return Err(auth_error("JWT key identifier (kid) mismatch"));
        }
        let expected = pgarbor_common::crypto::hmac_sha256(&self.secret, signing_input);
        if !pgarbor_common::crypto::ct_eq(&expected, signature) {
            return Err(auth_error("JWT signature verification failed"));
        }
        Ok(())
    }
}

/// Asymmetric RS256/ES256 JWT signature verifier loaded from PEM (SPKI/cert) or JWKS JSON.
#[derive(Clone, Debug)]
pub struct AsymmetricVerifier {
    keys: Vec<JwkEntry>,
    expected_kid: Option<String>,
}

#[derive(Clone, Debug)]
struct JwkEntry {
    kid: Option<String>,
    key: AsymmetricKey,
}

#[derive(Clone, Debug)]
enum AsymmetricKey {
    /// DER-encoded PKCS#1 `RSAPublicKey` (`SEQUENCE { INTEGER n, INTEGER e }`), 2048..=8192 bits.
    Rsa256(Vec<u8>),
    /// 65-byte SEC1 uncompressed P-256 point (`0x04 || X || Y`).
    EcP256([u8; 65]),
}

impl AsymmetricKey {
    fn matches_alg(&self, alg: &str) -> bool {
        matches!((self, alg), (Self::Rsa256(_), "RS256") | (Self::EcP256(_), "ES256"))
    }
}

const MAX_PEM_BYTES: usize = 64 * 1024;
const MAX_JWKS_BYTES: usize = 256 * 1024;
const OID_RSA_ENCRYPTION: &str = "1.2.840.113549.1.1.1";
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_PRIME256V1: &str = "1.2.840.10045.3.1.7";
const RSA_MIN_MODULUS_BYTES: usize = 256;
const RSA_MAX_MODULUS_BYTES: usize = 1024;

impl AsymmetricVerifier {
    /// Load an RSA (>= 2048-bit) or P-256 ECDSA public key from a PEM SPKI or X.509 certificate.
    pub fn from_pem(pem_bytes: &[u8], expected_kid: Option<String>) -> Result<Self> {
        use rustls::pki_types::pem::{SectionKind, from_buf};
        use x509_parser::prelude::FromDer;
        use x509_parser::x509::SubjectPublicKeyInfo;

        if pem_bytes.is_empty() || pem_bytes.len() > MAX_PEM_BYTES {
            return Err(config_error("OIDC PEM input is empty or exceeds size limit"));
        }
        let mut cursor = std::io::Cursor::new(pem_bytes);
        let mut parsed_key: Option<AsymmetricKey> = None;
        loop {
            let section = from_buf(&mut cursor)
                .map_err(|_| config_error("invalid PEM encoding in OIDC public key"))?;
            let Some((kind, der)) = section else { break };
            if parsed_key.is_some() {
                return Err(config_error("OIDC PEM input must contain exactly one public key or certificate"));
            }
            let key = match kind {
                SectionKind::PublicKey => {
                    let (rem, spki) = SubjectPublicKeyInfo::from_der(&der)
                        .map_err(|_| config_error("invalid SPKI DER in OIDC PEM"))?;
                    if !rem.is_empty() {
                        return Err(config_error("trailing bytes in OIDC SPKI DER"));
                    }
                    parse_spki(&spki)?
                }
                SectionKind::Certificate => {
                    let (rem, cert) = x509_parser::parse_x509_certificate(&der)
                        .map_err(|_| config_error("invalid X.509 certificate DER in OIDC PEM"))?;
                    if !rem.is_empty() {
                        return Err(config_error("trailing bytes in OIDC X.509 certificate DER"));
                    }
                    parse_spki(cert.public_key())?
                }
                _ => return Err(config_error("unsupported PEM section kind for OIDC public key")),
            };
            parsed_key = Some(key);
        }
        let key = parsed_key.ok_or_else(|| config_error("OIDC PEM input contained no public key or certificate"))?;
        Ok(Self {
            keys: vec![JwkEntry { kid: expected_kid.clone(), key }],
            expected_kid,
        })
    }

    /// Load RSA (>= 2048-bit) and P-256 ECDSA signing keys from an RFC 7517 JWKS JSON document.
    pub fn from_jwks_json(jwks_json: &[u8], expected_kid: Option<String>) -> Result<Self> {
        if jwks_json.is_empty() || jwks_json.len() > MAX_JWKS_BYTES {
            return Err(config_error("OIDC JWKS document is empty or exceeds size limit"));
        }
        let text = std::str::from_utf8(jwks_json)
            .map_err(|_| config_error("OIDC JWKS document is not valid UTF-8"))?;
        let mut root = parse_json_object(text)
            .map_err(|_| config_error("OIDC JWKS document is not valid JSON"))?;
        let items = match root.remove("keys") {
            Some(JsonValue::Array(items)) => items,
            _ => return Err(config_error("OIDC JWKS missing 'keys' array")),
        };

        let mut keys = Vec::new();
        let mut seen_kids = BTreeSet::new();
        for item in items {
            let JsonValue::Object(mut obj) = item else {
                return Err(config_error("OIDC JWKS 'keys' entries must be JSON objects"));
            };
            if !is_signing_jwk(&mut obj)? {
                continue;
            }
            let kid = match obj.remove("kid") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::Str(s)) if !s.is_empty() => Some(s),
                Some(_) => return Err(config_error("OIDC JWK 'kid' must be a non-empty string")),
            };
            if let Some(ref k) = kid
                && !seen_kids.insert(k.clone())
            {
                return Err(config_error("OIDC JWKS contains duplicate signing key 'kid'"));
            }
            let key = parse_jwk_key(&mut obj)?;
            keys.push(JwkEntry { kid, key });
        }

        if let Some(ref req_kid) = expected_kid {
            let matched = keys.into_iter().find(|entry| entry.kid.as_deref() == Some(req_kid.as_str()));
            let Some(entry) = matched else {
                return Err(config_error("OIDC JWKS does not contain a signing key matching expected kid"));
            };
            return Ok(Self { keys: vec![entry], expected_kid });
        }
        if keys.is_empty() {
            return Err(config_error("OIDC JWKS contains no usable RS256/ES256 signing keys"));
        }
        Ok(Self { keys, expected_kid: None })
    }

    fn select_key(&self, kid: Option<&str>) -> Result<&AsymmetricKey> {
        if let Some(expected_kid) = self.expected_kid.as_deref() {
            if kid != Some(expected_kid) {
                return Err(auth_error("JWT key identifier (kid) mismatch"));
            }
            return self
                .keys
                .iter()
                .find(|entry| entry.kid.as_deref() == Some(expected_kid))
                .map(|entry| &entry.key)
                .ok_or_else(|| auth_error("JWT key identifier (kid) not found"));
        }
        if self.keys.len() > 1 {
            let req_kid = kid.ok_or_else(|| auth_error("JWT missing required 'kid' header for multi-key JWKS"))?;
            return self
                .keys
                .iter()
                .find(|entry| entry.kid.as_deref() == Some(req_kid))
                .map(|entry| &entry.key)
                .ok_or_else(|| auth_error("JWT key identifier (kid) not found in JWKS"));
        }
        let Some(entry) = self.keys.first() else {
            return Err(auth_error("no OIDC verification key configured"));
        };
        if let (Some(token_kid), Some(key_kid)) = (kid, entry.kid.as_deref())
            && token_kid != key_kid
        {
            return Err(auth_error("JWT key identifier (kid) mismatch"));
        }
        Ok(&entry.key)
    }
}

impl SignatureVerifier for AsymmetricVerifier {
    fn supports_alg(&self, alg: &str) -> bool {
        self.keys.iter().any(|entry| entry.key.matches_alg(alg))
    }

    fn verify(&self, alg: &str, kid: Option<&str>, signing_input: &[u8], signature: &[u8]) -> Result<()> {
        if !matches!(alg, "RS256" | "ES256") {
            return Err(auth_error("unsupported JWT algorithm"));
        }
        let key = self.select_key(kid)?;
        if !key.matches_alg(alg) {
            return Err(auth_error("JWT algorithm does not match key type"));
        }
        match (key, alg) {
            (AsymmetricKey::Rsa256(pub_der), "RS256") => {
                let verifier = lookup_sig_alg(
                    rustls::SignatureScheme::RSA_PKCS1_SHA256,
                    rustls::pki_types::alg_id::RSA_ENCRYPTION,
                    rustls::pki_types::alg_id::RSA_PKCS1_SHA256,
                )?;
                verifier
                    .verify_signature(pub_der, signing_input, signature)
                    .map_err(|_| auth_error("JWT RS256 signature verification failed"))
            }
            (AsymmetricKey::EcP256(point), "ES256") => {
                let der_sig = p1363_to_der_es256(signature)?;
                let verifier = lookup_sig_alg(
                    rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
                    rustls::pki_types::alg_id::ECDSA_P256,
                    rustls::pki_types::alg_id::ECDSA_SHA256,
                )?;
                verifier
                    .verify_signature(point, signing_input, &der_sig)
                    .map_err(|_| auth_error("JWT ES256 signature verification failed"))
            }
            _ => Err(auth_error("JWT algorithm does not match key type")),
        }
    }
}

fn lookup_sig_alg(
    scheme: rustls::SignatureScheme,
    pub_alg: rustls::pki_types::AlgorithmIdentifier,
    sig_alg: rustls::pki_types::AlgorithmIdentifier,
) -> Result<&'static dyn rustls::pki_types::SignatureVerificationAlgorithm> {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .signature_verification_algorithms
        .mapping
        .iter()
        .find(|(s, _)| *s == scheme)
        .and_then(|(_, algs)| {
            algs.iter()
                .copied()
                .find(|a| a.public_key_alg_id() == pub_alg && a.signature_alg_id() == sig_alg)
        })
        .ok_or_else(|| auth_error("required signature verification algorithm is unavailable"))
}

fn parse_spki(spki: &x509_parser::x509::SubjectPublicKeyInfo<'_>) -> Result<AsymmetricKey> {
    use x509_parser::prelude::FromDer;
    use x509_parser::public_key::RSAPublicKey;

    if spki.subject_public_key.unused_bits != 0 {
        return Err(config_error("OIDC SPKI public key bitstring has non-zero unused bits"));
    }
    let alg_oid = spki.algorithm.algorithm.to_id_string();
    let key_bytes = spki.subject_public_key.data.as_ref();
    match alg_oid.as_str() {
        OID_RSA_ENCRYPTION => {
            let (rem, rsa) = RSAPublicKey::from_der(key_bytes)
                .map_err(|_| config_error("invalid RSA public key DER in OIDC SPKI"))?;
            if !rem.is_empty() {
                return Err(config_error("trailing bytes in RSA public key DER"));
            }
            validate_rsa_params(rsa.modulus, rsa.exponent)?;
            Ok(AsymmetricKey::Rsa256(key_bytes.to_vec()))
        }
        OID_EC_PUBLIC_KEY => {
            let curve_oid = spki
                .algorithm
                .parameters
                .as_ref()
                .and_then(|p| p.clone().oid().ok())
                .ok_or_else(|| config_error("OIDC EC public key missing curve OID parameter"))?;
            if curve_oid.to_id_string() != OID_PRIME256V1 {
                return Err(config_error("unsupported EC curve in OIDC public key (only P-256 is supported)"));
            }
            let point: [u8; 65] = key_bytes
                .try_into()
                .map_err(|_| config_error("OIDC P-256 public key must be a 65-byte uncompressed SEC1 point"))?;
            if point[0] != 0x04 {
                return Err(config_error("OIDC P-256 public key must use uncompressed SEC1 format (0x04)"));
            }
            Ok(AsymmetricKey::EcP256(point))
        }
        _ => Err(config_error("unsupported OIDC public key algorithm (only RSA and EC P-256 are supported)")),
    }
}

fn validate_rsa_params(modulus: &[u8], exponent: &[u8]) -> Result<()> {
    let n = strip_leading_zeros(modulus);
    if n.len() < RSA_MIN_MODULUS_BYTES || n.len() > RSA_MAX_MODULUS_BYTES {
        return Err(config_error("OIDC RSA modulus must be between 2048 and 8192 bits"));
    }
    if n[n.len() - 1] & 1 == 0 {
        return Err(config_error("OIDC RSA modulus must be odd"));
    }
    let e = strip_leading_zeros(exponent);
    if e.is_empty() || (e.len() == 1 && e[0] < 3) || (e[e.len() - 1] & 1 == 0) {
        return Err(config_error("OIDC RSA public exponent must be an odd integer >= 3"));
    }
    Ok(())
}

fn is_signing_jwk(obj: &mut BTreeMap<String, JsonValue>) -> Result<bool> {
    if let Some(use_val) = obj.remove("use") {
        let JsonValue::Str(u) = use_val else {
            return Err(config_error("OIDC JWK 'use' must be a string"));
        };
        if u != "sig" {
            return Ok(false);
        }
    }
    if let Some(ops_val) = obj.remove("key_ops") {
        let JsonValue::Array(ops) = ops_val else {
            return Err(config_error("OIDC JWK 'key_ops' must be an array of strings"));
        };
        let mut has_verify = false;
        for op in ops {
            let JsonValue::Str(s) = op else {
                return Err(config_error("OIDC JWK 'key_ops' entries must be strings"));
            };
            if s == "verify" {
                has_verify = true;
            }
        }
        if !has_verify {
            return Ok(false);
        }
    }
    Ok(true)
}

fn parse_jwk_key(obj: &mut BTreeMap<String, JsonValue>) -> Result<AsymmetricKey> {
    let kty = match obj.remove("kty") {
        Some(JsonValue::Str(s)) => s,
        _ => return Err(config_error("OIDC JWK missing string 'kty'")),
    };
    let alg = match obj.remove("alg") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Str(s)) => Some(s),
        Some(_) => return Err(config_error("OIDC JWK 'alg' must be a string")),
    };
    match kty.as_str() {
        "RSA" => {
            if let Some(ref a) = alg
                && a != "RS256"
            {
                return Err(config_error("OIDC RSA JWK 'alg' must be 'RS256'"));
            }
            let n = decode_jwk_uint(obj, "n")?;
            let e = decode_jwk_uint(obj, "e")?;
            validate_rsa_params(&n, &e)?;
            Ok(AsymmetricKey::Rsa256(encode_rsa_public_key_der(&n, &e)))
        }
        "EC" => {
            if let Some(ref a) = alg
                && a != "ES256"
            {
                return Err(config_error("OIDC EC JWK 'alg' must be 'ES256'"));
            }
            match obj.remove("crv") {
                Some(JsonValue::Str(ref crv)) if crv == "P-256" => {}
                _ => return Err(config_error("OIDC EC JWK 'crv' must be 'P-256'")),
            }
            let x = decode_jwk_b64url(obj, "x")?;
            let y = decode_jwk_b64url(obj, "y")?;
            if x.len() != 32 || y.len() != 32 {
                return Err(config_error("OIDC P-256 JWK 'x' and 'y' coordinates must be exactly 32 bytes"));
            }
            let mut point = [0u8; 65];
            point[0] = 0x04;
            point[1..33].copy_from_slice(&x);
            point[33..65].copy_from_slice(&y);
            Ok(AsymmetricKey::EcP256(point))
        }
        _ => Err(config_error("unsupported OIDC JWK 'kty' (only 'RSA' and 'EC' are supported)")),
    }
}

fn decode_jwk_b64url(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<Vec<u8>> {
    let raw = match obj.remove(field) {
        Some(JsonValue::Str(s)) if !s.is_empty() => s,
        _ => return Err(config_error("OIDC JWK missing required base64url coordinate")),
    };
    URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| config_error("OIDC JWK field contains invalid base64url"))
}

fn decode_jwk_uint(obj: &mut BTreeMap<String, JsonValue>, field: &str) -> Result<Vec<u8>> {
    let bytes = decode_jwk_b64url(obj, field)?;
    if bytes.first() == Some(&0x00) {
        return Err(config_error("OIDC RSA JWK integer must use minimal big-endian encoding"));
    }
    Ok(bytes)
}

fn strip_leading_zeros(bytes: &[u8]) -> &[u8] {
    let first_nonzero = bytes.iter().position(|&b| b != 0).unwrap_or(bytes.len());
    &bytes[first_nonzero..]
}

fn encode_der_len(len: usize, out: &mut Vec<u8>) {
    if len < 0x80 {
        out.push(len as u8);
    } else if len <= 0xff {
        out.push(0x81);
        out.push(len as u8);
    } else {
        let be = len.to_be_bytes();
        let start = be.iter().position(|&b| b != 0).unwrap_or(be.len() - 1);
        let slice = &be[start..];
        out.push(0x80 | slice.len() as u8);
        out.extend_from_slice(slice);
    }
}

fn encode_der_uint(bytes: &[u8], out: &mut Vec<u8>) {
    let stripped = strip_leading_zeros(bytes);
    if stripped.is_empty() {
        out.extend_from_slice(&[0x02, 0x01, 0x00]);
        return;
    }
    let need_pad = (stripped[0] & 0x80) != 0;
    out.push(0x02);
    encode_der_len(stripped.len() + usize::from(need_pad), out);
    if need_pad {
        out.push(0x00);
    }
    out.extend_from_slice(stripped);
}

fn encode_rsa_public_key_der(n: &[u8], e: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(n.len() + e.len() + 16);
    encode_der_uint(n, &mut body);
    encode_der_uint(e, &mut body);
    let mut out = Vec::with_capacity(body.len() + 8);
    out.push(0x30);
    encode_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    out
}

fn p1363_to_der_es256(sig: &[u8]) -> Result<Vec<u8>> {
    if sig.len() != 64 {
        return Err(auth_error("JWT ES256 signature must be exactly 64 bytes"));
    }
    let (r, s) = sig.split_at(32);
    if r.iter().all(|&b| b == 0) || s.iter().all(|&b| b == 0) {
        return Err(auth_error("JWT ES256 signature components must be non-zero"));
    }
    let mut body = Vec::with_capacity(70);
    encode_der_uint(r, &mut body);
    encode_der_uint(s, &mut body);
    let mut out = Vec::with_capacity(body.len() + 4);
    out.push(0x30);
    encode_der_len(body.len(), &mut out);
    out.extend_from_slice(&body);
    Ok(out)
}

/// Ready-to-use OIDC token authenticator pairing validation policy with a signature verifier.
#[derive(Clone)]
pub struct OidcAuth {
    config: OidcConfig,
    verifier: Arc<dyn SignatureVerifier>,
}

impl std::fmt::Debug for OidcAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OidcAuth")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl OidcAuth {
    /// Construct an authenticator from policy config and a signature verifier.
    pub fn new(config: OidcConfig, verifier: Arc<dyn SignatureVerifier>) -> Result<Self> {
        if config.issuer.is_empty() || config.audience.is_empty() {
            return Err(config_error("OIDC issuer and audience must not be empty"));
        }
        Ok(Self { config, verifier })
    }

    /// Construct a constant-time HS256 authenticator with default strict policy.
    pub fn hs256(
        issuer: impl Into<String>,
        audience: impl Into<String>,
        secret: impl Into<Vec<u8>>,
    ) -> Result<Self> {
        Self::hs256_with_config(OidcConfig::new(issuer, audience), secret)
    }

    /// Construct a constant-time HS256 authenticator with custom [`OidcConfig`].
    pub fn hs256_with_config(config: OidcConfig, secret: impl Into<Vec<u8>>) -> Result<Self> {
        let verifier = Hs256Verifier::new(secret)?;
        Self::new(config, Arc::new(verifier))
    }

    /// Return the underlying validation policy.
    pub fn config(&self) -> &OidcConfig {
        &self.config
    }

    /// Verify a JWT at the specified Unix timestamp (seconds).
    pub fn verify_token(&self, token: &str, now_unix_secs: i64) -> Result<OidcClaims> {
        self.config.verify_token(token, self.verifier.as_ref(), now_unix_secs)
    }

    /// Verify a JWT at the specified Unix timestamp and resolve its mapped role claim.
    pub fn verify_and_resolve_role(&self, token: &str, now_unix_secs: i64) -> Result<(OidcClaims, String)> {
        let claims = self.verify_token(token, now_unix_secs)?;
        let role = self.config.resolve_role(&claims)?;
        Ok((claims, role))
    }

    /// Verify a JWT against the current wall-clock time without checking `allowed_roles`.
    pub fn verify_identity_now(&self, token: &str) -> Result<(OidcClaims, String)> {
        let claims = self.verify_token(token, now_unix_secs()?)?;
        let identity = self.config.extract_role_claim(&claims)?;
        Ok((claims, identity))
    }

    /// Enforce `allowed_roles` against the mapped PostgreSQL role name.
    pub fn check_allowed_role(&self, role: &str) -> Result<()> {
        self.config.check_allowed_role(role)
    }

    /// Verify a JWT against the current wall-clock time (fails closed on clock error).
    pub fn verify_now(&self, token: &str) -> Result<(OidcClaims, String)> {
        let (claims, role) = self.verify_identity_now(token)?;
        self.check_allowed_role(&role)?;
        Ok((claims, role))
    }
}

fn now_unix_secs() -> Result<i64> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| auth_error("system clock precedes Unix epoch"))?;
    i64::try_from(now.as_secs()).map_err(|_| auth_error("system clock overflow"))
}

/// Validation policy and role-mapping configuration for OIDC/JWT authentication.
#[derive(Clone, Debug)]
pub struct OidcConfig {
    pub issuer: String,
    pub audience: String,
    pub leeway_secs: i64,
    pub role_claim_order: Vec<RoleClaim>,
    pub allowed_roles: Option<BTreeSet<String>>,
    pub require_email_verified: bool,
    pub require_typ_jwt: bool,
}

impl OidcConfig {
    /// Create a strict config expecting exact `issuer` and `audience` matches with 60s leeway.
    pub fn new(issuer: impl Into<String>, audience: impl Into<String>) -> Self {
        Self {
            issuer: issuer.into(),
            audience: audience.into(),
            leeway_secs: 60,
            role_claim_order: vec![RoleClaim::PreferredUsername, RoleClaim::Email, RoleClaim::Sub],
            allowed_roles: None,
            require_email_verified: true,
            require_typ_jwt: false,
        }
    }

    /// Override clock-skew leeway in seconds (clamped to `0..=MAX_LEEWAY_SECS`).
    pub fn with_leeway_secs(mut self, leeway_secs: i64) -> Self {
        self.leeway_secs = leeway_secs.clamp(0, MAX_LEEWAY_SECS);
        self
    }

    /// Restrict mapped PostgreSQL roles to an explicit allowlist.
    pub fn with_allowed_roles<I, S>(mut self, roles: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.allowed_roles = Some(roles.into_iter().map(Into::into).collect());
        self
    }

    /// Require `email_verified: true` when mapping a role from the `email` claim.
    pub fn with_require_email_verified(mut self, require: bool) -> Self {
        self.require_email_verified = require;
        self
    }

    /// Require the JOSE header to include `typ: "JWT"` (case-insensitive).
    pub fn with_require_typ_jwt(mut self, require: bool) -> Self {
        self.require_typ_jwt = require;
        self
    }

    /// Parse, verify signature, and strictly validate header and claims for a compact JWS JWT.
    pub fn verify_token(
        &self,
        token: &str,
        verifier: &dyn SignatureVerifier,
        now_unix_secs: i64,
    ) -> Result<OidcClaims> {
        if self.issuer.is_empty() || self.audience.is_empty() {
            return Err(config_error("OIDC issuer and audience must not be empty"));
        }
        if token.is_empty() || token.len() > MAX_TOKEN_LEN {
            return Err(auth_error("invalid JWT length"));
        }
        let mut parts = token.split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(auth_error("JWT must contain exactly three dot-separated segments"));
        };
        if header_b64.is_empty() || payload_b64.is_empty() || sig_b64.is_empty() {
            return Err(auth_error("JWT segments must not be empty"));
        }

        let header = parse_header(&decode_b64url(header_b64, "JWT header")?)?;
        if header.alg.is_empty() || header.alg.eq_ignore_ascii_case("none") {
            return Err(auth_error("JWT alg 'none' is not permitted"));
        }
        match header.typ.as_deref() {
            Some(typ) if typ.eq_ignore_ascii_case("JWT") || typ.eq_ignore_ascii_case("at+jwt") => {}
            Some(_) => return Err(auth_error("unsupported JWT typ header")),
            None if self.require_typ_jwt => return Err(auth_error("missing JWT typ header")),
            None => {}
        }
        if !verifier.supports_alg(&header.alg) {
            return Err(auth_error("unsupported or disallowed JWT algorithm"));
        }

        let sig = decode_b64url(sig_b64, "JWT signature")?;
        let signing_input = &token.as_bytes()[..header_b64.len() + 1 + payload_b64.len()];
        verifier.verify(&header.alg, header.kid.as_deref(), signing_input, &sig)?;

        let claims = parse_claims(&decode_b64url(payload_b64, "JWT payload")?)?;
        self.validate_claims(&claims, now_unix_secs)?;
        Ok(claims)
    }

    fn validate_claims(&self, claims: &OidcClaims, now_unix_secs: i64) -> Result<()> {
        if claims.iss != self.issuer {
            return Err(auth_error("JWT issuer (iss) mismatch"));
        }
        if !claims.aud.iter().any(|a| a == &self.audience) {
            return Err(auth_error("JWT audience (aud) mismatch"));
        }
        let leeway = self.leeway_secs.clamp(0, MAX_LEEWAY_SECS);
        if now_unix_secs.saturating_sub(leeway) >= claims.exp {
            return Err(auth_error("JWT has expired"));
        }
        if let Some(nbf) = claims.nbf
            && nbf > now_unix_secs.saturating_add(leeway)
        {
            return Err(auth_error("JWT is not yet valid (nbf)"));
        }
        if let Some(iat) = claims.iat
            && iat > now_unix_secs.saturating_add(leeway)
        {
            return Err(auth_error("JWT issued-at (iat) is in the future"));
        }
        Ok(())
    }

    /// Extract the first usable role claim without checking `allowed_roles`.
    pub fn extract_role_claim(&self, claims: &OidcClaims) -> Result<String> {
        for claim in &self.role_claim_order {
            let value = match claim {
                RoleClaim::PreferredUsername => claims.preferred_username.as_deref(),
                RoleClaim::Email if !self.require_email_verified || claims.email_verified == Some(true) => {
                    claims.email.as_deref()
                }
                RoleClaim::Email => None,
                RoleClaim::Sub => claims.sub.as_deref(),
            };
            let Some(raw) = value else { continue };
            if raw.chars().any(|c| c == '\0' || c.is_control()) {
                return Err(auth_error("JWT role claim contains invalid control characters"));
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            if raw != trimmed {
                return Err(auth_error("JWT role claim must not have leading or trailing whitespace"));
            }
            return Ok(raw.to_owned());
        }
        Err(auth_error("JWT does not contain a usable role claim"))
    }

    /// Enforce `allowed_roles` against the given PostgreSQL role name.
    pub fn check_allowed_role(&self, role: &str) -> Result<()> {
        if let Some(allowed) = &self.allowed_roles
            && !allowed.contains(role)
        {
            return Err(auth_error("OIDC role is not permitted by allowlist"));
        }
        Ok(())
    }

    /// Map validated claims to a PostgreSQL role name using `role_claim_order` and allowlist.
    pub fn resolve_role(&self, claims: &OidcClaims) -> Result<String> {
        let role = self.extract_role_claim(claims)?;
        self.check_allowed_role(&role)?;
        Ok(role)
    }
}

fn auth_error(msg: &'static str) -> PgError {
    PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION, msg)
}

fn config_error(msg: &'static str) -> PgError {
    PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg)
}

fn decode_b64url(input: &str, label: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(input.as_bytes()).map_err(|_| {
        PgError::new(SqlState::INVALID_AUTHORIZATION_SPECIFICATION, format!("invalid base64url in {label}"))
    })
}

fn parse_header(bytes: &[u8]) -> Result<JwtHeader> {
    let text = std::str::from_utf8(bytes).map_err(|_| auth_error("JWT header is not valid UTF-8"))?;
    let mut obj = parse_json_object(text).map_err(|_| auth_error("JWT header is not a valid JSON object"))?;
    if obj.contains_key("crit") || obj.contains_key("b64") {
        return Err(auth_error("unsupported JWT critical header parameter"));
    }
    let alg = match obj.remove("alg") {
        Some(JsonValue::Str(s)) => s,
        _ => return Err(auth_error("JWT header missing string 'alg'")),
    };
    let typ = remove_opt_str(&mut obj, "typ", "JWT header 'typ' must be a string")?;
    let kid = remove_opt_str(&mut obj, "kid", "JWT header 'kid' must be a string")?;
    Ok(JwtHeader { alg, typ, kid })
}

fn parse_claims(bytes: &[u8]) -> Result<OidcClaims> {
    let text = std::str::from_utf8(bytes).map_err(|_| auth_error("JWT payload is not valid UTF-8"))?;
    let mut obj = parse_json_object(text).map_err(|_| auth_error("JWT payload is not a valid JSON object"))?;
    let iss = match obj.remove("iss") {
        Some(JsonValue::Str(s)) if !s.is_empty() => s,
        _ => return Err(auth_error("JWT missing required string claim 'iss'")),
    };
    let aud = match obj.remove("aud") {
        Some(JsonValue::Str(s)) if !s.is_empty() => vec![s],
        Some(JsonValue::Array(items)) if !items.is_empty() => items
            .into_iter()
            .map(|item| match item {
                JsonValue::Str(s) if !s.is_empty() => Ok(s),
                _ => Err(auth_error("JWT claim 'aud' array must contain non-empty strings")),
            })
            .collect::<Result<Vec<_>>>()?,
        _ => return Err(auth_error("JWT missing required claim 'aud'")),
    };
    let exp = match obj.remove("exp") {
        Some(JsonValue::Int(v)) => v,
        _ => return Err(auth_error("JWT missing required integer claim 'exp'")),
    };
    let nbf = remove_opt_int(&mut obj, "nbf", "JWT claim 'nbf' must be an integer")?;
    let iat = remove_opt_int(&mut obj, "iat", "JWT claim 'iat' must be an integer")?;
    let sub = remove_opt_str(&mut obj, "sub", "JWT claim 'sub' must be a string")?;
    let preferred_username =
        remove_opt_str(&mut obj, "preferred_username", "JWT claim 'preferred_username' must be a string")?;
    let email = remove_opt_str(&mut obj, "email", "JWT claim 'email' must be a string")?;
    let email_verified = match obj.remove("email_verified") {
        None | Some(JsonValue::Null) => None,
        Some(JsonValue::Bool(b)) => Some(b),
        Some(_) => return Err(auth_error("JWT claim 'email_verified' must be a boolean")),
    };
    Ok(OidcClaims { iss, aud, sub, preferred_username, email, email_verified, exp, nbf, iat, extra: obj })
}

fn remove_opt_str(obj: &mut BTreeMap<String, JsonValue>, key: &str, err: &'static str) -> Result<Option<String>> {
    match obj.remove(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Str(s)) => Ok(Some(s)),
        Some(_) => Err(auth_error(err)),
    }
}

fn remove_opt_int(obj: &mut BTreeMap<String, JsonValue>, key: &str, err: &'static str) -> Result<Option<i64>> {
    match obj.remove(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Int(v)) => Ok(Some(v)),
        Some(_) => Err(auth_error(err)),
    }
}

// Strict zero-dependency RFC 8259 JSON parser (rejects duplicate keys and trailing bytes).
fn parse_json_object(input: &str) -> std::result::Result<BTreeMap<String, JsonValue>, ()> {
    let mut parser = JsonParser { bytes: input.as_bytes(), pos: 0 };
    let value = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() { return Err(()); }
    match value { JsonValue::Object(map) => Ok(map), _ => Err(()) }
}

struct JsonParser<'a> { bytes: &'a [u8], pos: usize }

impl<'a> JsonParser<'a> {
    fn peek(&self) -> Option<u8> { self.bytes.get(self.pos).copied() }
    fn next(&mut self) -> Option<u8> { let b = self.peek()?; self.pos += 1; Some(b) }
    fn skip_ws(&mut self) { while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) { self.pos += 1; } }

    fn expect(&mut self, expected: &[u8]) -> std::result::Result<(), ()> {
        if self.bytes.get(self.pos..self.pos + expected.len()) == Some(expected) {
            self.pos += expected.len();
            Ok(())
        } else {
            Err(())
        }
    }

    fn parse_value(&mut self, depth: usize) -> std::result::Result<JsonValue, ()> {
        if depth > MAX_JSON_DEPTH { return Err(()); }
        self.skip_ws();
        match self.peek().ok_or(())? {
            b'{' => self.parse_object(depth + 1).map(JsonValue::Object),
            b'[' => self.parse_array(depth + 1).map(JsonValue::Array),
            b'"' => self.parse_string().map(JsonValue::Str),
            b't' => { self.expect(b"true")?; Ok(JsonValue::Bool(true)) }
            b'f' => { self.expect(b"false")?; Ok(JsonValue::Bool(false)) }
            b'n' => { self.expect(b"null")?; Ok(JsonValue::Null) }
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(()),
        }
    }

    fn parse_object(&mut self, depth: usize) -> std::result::Result<BTreeMap<String, JsonValue>, ()> {
        self.next();
        self.skip_ws();
        let mut map = BTreeMap::new();
        if self.peek() == Some(b'}') { self.next(); return Ok(map); }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') { return Err(()); }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.next() != Some(b':') { return Err(()); }
            if map.insert(key, self.parse_value(depth)?).is_some() { return Err(()); }
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b'}') => return Ok(map),
                _ => return Err(()),
            }
        }
    }

    fn parse_array(&mut self, depth: usize) -> std::result::Result<Vec<JsonValue>, ()> {
        self.next();
        self.skip_ws();
        let mut out = Vec::new();
        if self.peek() == Some(b']') { self.next(); return Ok(out); }
        loop {
            out.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.next() {
                Some(b',') => continue,
                Some(b']') => return Ok(out),
                _ => return Err(()),
            }
        }
    }

    fn parse_string(&mut self) -> std::result::Result<String, ()> {
        if self.next() != Some(b'"') { return Err(()); }
        let mut out = String::new();
        loop {
            match self.next().ok_or(())? {
                b'"' => return Ok(out),
                0x00..=0x1f => return Err(()),
                b'\\' => match self.next().ok_or(())? {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' | b'f' | b'n' | b'r' | b't' => return Err(()),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        let code = if (0xd800..=0xdbff).contains(&first) {
                            if self.next() != Some(b'\\') || self.next() != Some(b'u') { return Err(()); }
                            let second = self.parse_hex4()?;
                            if !(0xdc00..=0xdfff).contains(&second) { return Err(()); }
                            0x10000 + ((u32::from(first - 0xd800)) << 10) + u32::from(second - 0xdc00)
                        } else if (0xdc00..=0xdfff).contains(&first) {
                            return Err(());
                        } else {
                            u32::from(first)
                        };
                        if code < 0x20 { return Err(()); }
                        out.push(char::from_u32(code).ok_or(())?);
                    }
                    _ => return Err(()),
                },
                b @ 0x20..=0x7f => out.push(b as char),
                b => {
                    let start = self.pos - 1;
                    let width = match b { 0xc0..=0xdf => 2, 0xe0..=0xef => 3, 0xf0..=0xf7 => 4, _ => return Err(()) };
                    let end = start.checked_add(width).ok_or(())?;
                    out.push_str(std::str::from_utf8(self.bytes.get(start..end).ok_or(())?).map_err(|_| ())?);
                    self.pos = end;
                }
            }
        }
    }

    fn parse_hex4(&mut self) -> std::result::Result<u16, ()> {
        let slice = self.bytes.get(self.pos..self.pos + 4).ok_or(())?;
        if !slice.iter().all(u8::is_ascii_hexdigit) { return Err(()); }
        self.pos += 4;
        u16::from_str_radix(std::str::from_utf8(slice).map_err(|_| ())?, 16).map_err(|_| ())
    }

    fn parse_digits(&mut self) -> usize {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) { self.pos += 1; }
        self.pos - start
    }

    fn parse_number(&mut self) -> std::result::Result<JsonValue, ()> {
        let start = self.pos;
        if self.peek() == Some(b'-') { self.next(); }
        match self.next() {
            Some(b'0') => {}
            Some(b'1'..=b'9') => { self.parse_digits(); }
            _ => return Err(()),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.next();
            if self.parse_digits() == 0 { return Err(()); }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.next();
            if matches!(self.peek(), Some(b'+' | b'-')) { self.next(); }
            if self.parse_digits() == 0 { return Err(()); }
        }
        let s = std::str::from_utf8(&self.bytes[start..self.pos]).map_err(|_| ())?;
        if is_float {
            let f = s.parse::<f64>().map_err(|_| ())?;
            f.is_finite().then_some(JsonValue::Float(f)).ok_or(())
        } else {
            s.parse::<i64>().map(JsonValue::Int).map_err(|_| ())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &[u8] = b"super-secret-hs256-key-for-tests";
    const NOW: i64 = 1_700_000_000;

    fn sign_hs256(header_json: &str, payload_json: &str, secret: &[u8]) -> String {
        let input = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(header_json.as_bytes()),
            URL_SAFE_NO_PAD.encode(payload_json.as_bytes())
        );
        let sig = pgarbor_common::crypto::hmac_sha256(secret, input.as_bytes());
        format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig))
    }

    fn base_config() -> OidcConfig {
        OidcConfig::new("https://idp.example.com", "pgarbor")
    }

    #[test]
    fn valid_hs256_token_with_string_and_array_aud() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config();
        let p1 = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"u-1","preferred_username":"alice","exp":{}}}"#, NOW + 300);
        let c1 = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256","typ":"JWT"}"#, &p1, SECRET), &verifier, NOW).expect("valid");
        assert_eq!(c1.iss, "https://idp.example.com");
        assert_eq!(c1.aud, vec!["pgarbor"]);
        assert_eq!(cfg.resolve_role(&c1).expect("role"), "alice");

        let p2 = format!(r#"{{"iss":"https://idp.example.com","aud":["other","pgarbor"],"sub":"u-2","exp":{}}}"#, NOW + 300);
        let c2 = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p2, SECRET), &verifier, NOW).expect("valid arr");
        assert_eq!(c2.aud, vec!["other", "pgarbor"]);
        assert_eq!(cfg.resolve_role(&c2).expect("role"), "u-2");
    }

    #[test]
    fn rejects_alg_none_and_unsupported_algorithms() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config();
        let payload = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW + 300);
        for alg in ["none", "NONE", "None", "RS256", "HS384"] {
            let tok = sign_hs256(&format!(r#"{{"alg":"{alg}","typ":"JWT"}}"#), &payload, SECRET);
            assert_eq!(cfg.verify_token(&tok, &verifier, NOW).expect_err("reject").sqlstate.code(), "28000", "alg={alg}");
        }
    }

    #[test]
    fn rejects_malformed_base64_and_structure() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config();
        for bad in ["", "only.two", "a.b.c.d", "..", "!!!.!!!.!!!", "eyJhbGciOiJIUzI1NiJ9=.e30=.abc="] {
            assert_eq!(cfg.verify_token(bad, &verifier, NOW).expect_err("reject").sqlstate.code(), "28000", "tok={bad}");
        }
        let dup = format!(r#"{{"iss":"https://evil","iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW + 300);
        assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &dup, SECRET), &verifier, NOW).is_err());
    }

    #[test]
    fn rejects_tampered_payload_signature_and_wrong_secret() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config();
        let payload = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"alice","exp":{}}}"#, NOW + 300);
        let tok = sign_hs256(r#"{"alg":"HS256"}"#, &payload, SECRET);
        let parts: Vec<&str> = tok.split('.').collect();

        let forged_p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"postgres","exp":{}}}"#, NOW + 300);
        let forged = format!("{}.{}.{}", parts[0], URL_SAFE_NO_PAD.encode(forged_p.as_bytes()), parts[2]);
        assert!(cfg.verify_token(&forged, &verifier, NOW).is_err());

        let mut sig = URL_SAFE_NO_PAD.decode(parts[2]).expect("sig");
        sig[0] ^= 0x01;
        assert!(cfg.verify_token(&format!("{}.{}.{}", parts[0], parts[1], URL_SAFE_NO_PAD.encode(&sig)), &verifier, NOW).is_err());
        assert!(cfg.verify_token(&tok, &Hs256Verifier::new(b"wrong-secret-key").expect("v"), NOW).is_err());
        assert!(Hs256Verifier::new(Vec::<u8>::new()).is_err());
    }

    #[test]
    fn rejects_missing_or_wrong_iss_and_aud() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config();
        for payload in [
            format!(r#"{{"aud":"pgarbor","exp":{}}}"#, NOW + 300),
            format!(r#"{{"iss":"https://other.example","aud":"pgarbor","exp":{}}}"#, NOW + 300),
            format!(r#"{{"iss":"https://idp.example.com","exp":{}}}"#, NOW + 300),
            format!(r#"{{"iss":"https://idp.example.com","aud":"other","exp":{}}}"#, NOW + 300),
            format!(r#"{{"iss":"https://idp.example.com","aud":[],"exp":{}}}"#, NOW + 300),
        ] {
            let tok = sign_hs256(r#"{"alg":"HS256"}"#, &payload, SECRET);
            assert!(cfg.verify_token(&tok, &verifier, NOW).is_err(), "payload={payload}");
        }
    }

    #[test]
    fn enforces_exp_nbf_future_iat_and_leeway_cap() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config().with_leeway_secs(30);
        let mk = |p: String| sign_hs256(r#"{"alg":"HS256"}"#, &p, SECRET);
        assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - 30)), &verifier, NOW).is_err());
        assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - 29)), &verifier, NOW).is_ok());
        assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"nbf":{}}}"#, NOW + 600, NOW + 31)), &verifier, NOW).is_err());
        assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"nbf":{}}}"#, NOW + 600, NOW + 30)), &verifier, NOW).is_ok());
        assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"iat":{}}}"#, NOW + 600, NOW + 31)), &verifier, NOW).is_err());
        assert!(cfg.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{},"iat":{}}}"#, NOW + 600, NOW + 30)), &verifier, NOW).is_ok());

        let capped = base_config().with_leeway_secs(99_999);
        assert_eq!(capped.leeway_secs, MAX_LEEWAY_SECS);
        assert!(capped.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - MAX_LEEWAY_SECS - 1)), &verifier, NOW).is_err());
        assert!(capped.verify_token(&mk(format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","exp":{}}}"#, NOW - MAX_LEEWAY_SECS + 1)), &verifier, NOW).is_ok());
    }

    #[test]
    fn default_requires_email_verified_and_rejects_control_escapes() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config();
        assert!(cfg.require_email_verified);
        let p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","email":"bob@example.com","exp":{}}}"#, NOW + 60);
        let claims = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p, SECRET), &verifier, NOW).expect("tok");
        assert!(cfg.resolve_role(&claims).is_err());
        for esc in [r"\u0000", r"\u0001", r"\u001f"] {
            let bad = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"a{esc}b","exp":{}}}"#, NOW + 60);
            assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &bad, SECRET), &verifier, NOW).is_err(), "esc={esc}");
        }
    }

    #[test]
    fn role_mapping_precedence_email_verified_and_allowlist() {
        let verifier = Hs256Verifier::new(SECRET).expect("verifier");
        let cfg = base_config()
            .with_require_email_verified(true)
            .with_allowed_roles(["alice", "bob@example.com", "sub-99"]);
        let check = |body: &str| {
            let p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor",{body},"exp":{}}}"#, NOW + 60);
            let c = cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &p, SECRET), &verifier, NOW).expect("tok");
            cfg.resolve_role(&c)
        };
        assert_eq!(check(r#""preferred_username":"alice","email":"bob@example.com","email_verified":true,"sub":"sub-99""#).expect("r1"), "alice");
        assert_eq!(check(r#""preferred_username":"  ","email":"bob@example.com","email_verified":false,"sub":"sub-99""#).expect("r2"), "sub-99");
        assert!(check(r#""preferred_username":"mallory""#).is_err());
        let nul_p = format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","preferred_username":"alice\u0000admin","exp":{}}}"#, NOW + 60);
        assert!(cfg.verify_token(&sign_hs256(r#"{"alg":"HS256"}"#, &nul_p, SECRET), &verifier, NOW).is_err());
    }

    #[test]
    fn pluggable_signature_verifier_supports_custom_kms_hook() {
        struct MockRs256Verifier;
        impl SignatureVerifier for MockRs256Verifier {
            fn supports_alg(&self, alg: &str) -> bool { alg == "RS256" }
            fn verify(&self, alg: &str, kid: Option<&str>, _input: &[u8], sig: &[u8]) -> Result<()> {
                if alg == "RS256" && kid == Some("kms-key-1") && sig == b"kms-ok" {
                    Ok(())
                } else {
                    Err(auth_error("mock kms rejected"))
                }
            }
        }
        let cfg = base_config().with_require_typ_jwt(true);
        let hdr = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","typ":"JWT","kid":"kms-key-1"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            format!(r#"{{"iss":"https://idp.example.com","aud":"pgarbor","sub":"svc","exp":{}}}"#, NOW + 60).as_bytes(),
        );
        let claims = cfg.verify_token(&format!("{hdr}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-ok")), &MockRs256Verifier, NOW).expect("ok");
        assert_eq!(cfg.resolve_role(&claims).expect("role"), "svc");
        assert!(cfg.verify_token(&format!("{hdr}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-no")), &MockRs256Verifier, NOW).is_err());
        let no_typ = URL_SAFE_NO_PAD.encode(br#"{"alg":"RS256","kid":"kms-key-1"}"#);
        assert!(cfg.verify_token(&format!("{no_typ}.{payload}.{}", URL_SAFE_NO_PAD.encode(b"kms-ok")), &MockRs256Verifier, NOW).is_err());
    }
}

#[cfg(test)]
#[path = "oidc_tests.rs"]
mod wire_tests;
