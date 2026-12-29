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

    /// Validate verifier configuration before use (for example, expected `kid` syntax).
    fn validate_config(&self) -> Result<()> {
        Ok(())
    }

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
    ///
    /// Invalid `kid` values are rejected by [`OidcAuth::new`] and [`SignatureVerifier::verify`];
    /// prefer [`Self::try_with_kid`] to validate eagerly.
    pub fn with_kid(mut self, kid: impl Into<String>) -> Self {
        self.kid = Some(kid.into());
        self
    }

    /// Require tokens to carry a validated matching JOSE `kid` header.
    pub fn try_with_kid(mut self, kid: impl Into<String>) -> Result<Self> {
        let kid = kid.into();
        validate_kid_str(&kid, "OIDC expected kid")?;
        self.kid = Some(kid);
        Ok(self)
    }
}

impl SignatureVerifier for Hs256Verifier {
    fn supports_alg(&self, alg: &str) -> bool {
        alg == "HS256"
    }

    fn validate_config(&self) -> Result<()> {
        if let Some(expected_kid) = self.kid.as_deref() {
            validate_kid_str(expected_kid, "OIDC expected kid")?;
        }
        Ok(())
    }

    fn verify(&self, alg: &str, kid: Option<&str>, signing_input: &[u8], signature: &[u8]) -> Result<()> {
        if alg != "HS256" {
            return Err(auth_error("unsupported JWT algorithm"));
        }
        if let Some(expected_kid) = self.kid.as_deref() {
            validate_kid_str(expected_kid, "OIDC expected kid")?;
            if kid != Some(expected_kid) {
                return Err(auth_error("JWT key identifier (kid) mismatch"));
            }
        }
        let expected = pgarbor_common::crypto::hmac_sha256(&self.secret, signing_input);
        if !pgarbor_common::crypto::ct_eq(&expected, signature) {
            return Err(auth_error("JWT signature verification failed"));
        }
        Ok(())
    }
}

#[path = "oidc_jwk.rs"]
mod oidc_jwk;
pub use oidc_jwk::AsymmetricVerifier;
#[cfg(test)]
use oidc_jwk::{p1363_to_der_es256, strip_leading_zeros};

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
        verifier.validate_config()?;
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

pub fn is_forbidden_kid_char(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00A0}'
                | '\u{00AD}'
                | '\u{034F}'
                | '\u{061C}'
                | '\u{115F}'..='\u{1160}'
                | '\u{1680}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{2000}'..='\u{200F}'
                | '\u{2028}'..='\u{202F}'
                | '\u{205F}'..='\u{206F}'
                | '\u{2800}'
                | '\u{3000}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF9}'..='\u{FFFB}'
                | '\u{E0000}'..='\u{E007F}'
                | '\u{E0100}'..='\u{E01EF}'
        )
}

const MAX_KID_BYTES: usize = 256;

pub(super) fn validate_kid_str(kid: &str, label: &str) -> Result<()> {
    if kid.len() > MAX_KID_BYTES {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{label} must not exceed {MAX_KID_BYTES} bytes"),
        ));
    }
    let trimmed = kid.trim();
    if trimmed.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{label} must not be empty or whitespace-only"),
        ));
    }
    if kid != trimmed {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{label} must not have leading or trailing whitespace"),
        ));
    }
    if kid.chars().any(is_forbidden_kid_char) {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("{label} must not contain control, bidirectional, line-separator, or invisible characters"),
        ));
    }
    Ok(())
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
#[path = "oidc_tests.rs"]
mod tests;
