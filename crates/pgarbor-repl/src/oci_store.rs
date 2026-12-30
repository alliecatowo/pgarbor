//! Pure-Rust OCI Distribution v1.1 [`ObjectStore`] with zero extra dependencies.
//!
//! Maps PGArbor's content-addressed object-store layout onto an OCI registry:
//! - `objects/sha256/<2-hex>/<64-hex>` and `segments/<seq>-<64-hex>.seg` map to OCI blobs
//!   (`HEAD /v2/<repo>/blobs/sha256:<hex>` for dedup, `POST`+`PUT` upload, `GET` with SHA-256 check).
//! - `manifest.json` maps to an OCI Image Manifest v1 (`artifactType: application/vnd.pgarbor.db.v1`)
//!   referencing the manifest JSON as a layer blob (`PUT`/`GET`/`HEAD /v2/<repo>/manifests/<tag>`).
//! - `https://` fails closed with SQLSTATE `0A000` (`OCI-TLS`) because no TLS client is linked.
//! - HTTP `3xx` redirects are NOT followed automatically (fail closed as unexpected HTTP status).
//!   Only same-origin `http://` upload `Location` headers returned on `POST` `202` are accepted, and
//!   only when their path stays under `/v2/<repo>/blobs/uploads/` without traversal or `digest=`.
use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use pgarbor_common::{PgError, Result, SqlState};

use crate::object_store::{ObjectStore, MANIFEST_KEY};
use crate::object_store_codec::{hex32, sha256_bytes, validate_key, MAX_MANIFEST_BYTES};
use crate::s3_store::{
    compute_deadline, parse_http_endpoint, reject_ctrl, reject_ctrl_or_space,
    send_http_once_deadline_for, sleep_backoff, HttpRequest, HttpResponse, ParsedEndpoint,
};

/// OCI image manifest media type.
pub const OCI_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
/// OCI artifact type identifying a PGArbor database snapshot manifest.
pub const OCI_ARTIFACT_TYPE: &str = "application/vnd.pgarbor.db.v1";
/// OCI v1.1 empty config descriptor media type.
pub const OCI_EMPTY_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.empty.v1+json";
/// Media type of the PGArbor `manifest.json` layer blob.
pub const OCI_MANIFEST_LAYER_MEDIA_TYPE: &str = "application/vnd.pgarbor.manifest.v1+json";

const EMPTY_CONFIG_BYTES: &[u8] = b"{}";
const OCI_TITLE_ANNOTATION: &str = "org.opencontainers.image.title";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RETRIES: usize = 3;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_JSON_DEPTH: usize = 32;

/// Optional authentication credentials for an OCI registry. Secrets are redacted in `Debug`.
#[derive(Clone)]
pub enum OciAuth {
    /// HTTP Basic authentication (`Authorization: Basic <base64(user:pass)>`).
    Basic { username: String, password: String },
    /// HTTP Bearer token authentication (`Authorization: Bearer <token>`).
    Bearer { token: String },
}

impl fmt::Debug for OciAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Basic { username, .. } => {
                f.debug_struct("Basic").field("username", username).field("password", &"[REDACTED]").finish()
            }
            Self::Bearer { .. } => f.debug_struct("Bearer").field("token", &"[REDACTED]").finish(),
        }
    }
}

/// Configuration for [`OciObjectStore`].
#[derive(Clone, Debug)]
pub struct OciConfig {
    /// Registry HTTP endpoint (e.g. `http://127.0.0.1:5000`). `https://` fails closed (`OCI-TLS`).
    pub endpoint: String,
    /// Repository path under `/v2/` (e.g. `pgarbor/mydb`).
    pub repository: String,
    /// Manifest tag (e.g. `latest`).
    pub tag: String,
    /// Optional Basic or Bearer credentials.
    pub auth: Option<OciAuth>,
    /// Per-operation total deadline.
    pub timeout: Duration,
    /// Maximum retries for HTTP 5xx and retryable transport errors.
    pub max_retries: usize,
    /// Upper bound on HTTP response body bytes.
    pub max_response_bytes: usize,
}

impl OciConfig {
    /// Create a default configuration targeting `endpoint`, `repository`, and `tag`.
    pub fn new(endpoint: impl Into<String>, repository: impl Into<String>, tag: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            repository: repository.into(),
            tag: tag.into(),
            auth: None,
            timeout: DEFAULT_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

/// Pure-Rust HTTP/1.1 OCI Distribution v1.1 client implementing [`ObjectStore`].
#[derive(Debug)]
pub struct OciObjectStore {
    cfg: OciConfig,
    ep: ParsedEndpoint,
    auth_header: Option<String>,
}

enum KeyTarget<'a> { Manifest, Blob(&'a str) }

fn bad_param(msg: impl Into<String>) -> PgError { PgError::new(SqlState::INVALID_PARAMETER_VALUE, msg) }
fn io_status(msg: impl Into<String>) -> PgError { PgError::new(SqlState::IO_ERROR, msg) }

impl OciObjectStore {
    /// Validate configuration and construct a new OCI registry-backed [`ObjectStore`].
    pub fn new(cfg: OciConfig) -> Result<Self> {
        let ep = parse_http_endpoint(&cfg.endpoint, "OCI", "OCI-TLS")?;
        reject_ctrl_or_space(&ep.host, "OCI host")?;
        if !ep.base_path.is_empty()
            && (ep.base_path.contains('\\')
                || ep.base_path.contains(';')
                || ep.base_path.contains("//")
                || has_malformed_percent(&ep.base_path)
                || has_encoded_traversal_or_sep(&ep.base_path)
                || ep.base_path.split('/').skip(1).any(|seg| seg.is_empty() || seg == "." || seg == ".."))
        {
            return Err(bad_param(format!("invalid OCI endpoint path {:?}", ep.base_path)));
        }
        validate_repository(&cfg.repository)?;
        validate_tag(&cfg.tag)?;
        let auth_header = cfg.auth.as_ref().map(build_auth_header).transpose()?;
        if cfg.timeout.is_zero() { return Err(bad_param("OCI timeout must be > 0")); }
        if cfg.max_response_bytes == 0 { return Err(bad_param("OCI max_response_bytes must be > 0")); }
        Ok(Self { cfg, ep, auth_header })
    }

    pub fn endpoint(&self) -> &str { &self.cfg.endpoint }
    pub fn repository(&self) -> &str { &self.cfg.repository }
    pub fn tag(&self) -> &str { &self.cfg.tag }

    fn v2_repo_path(&self) -> String { format!("{}/v2/{}", self.ep.base_path.trim_end_matches('/'), self.cfg.repository) }
    fn blob_path(&self, hex: &str) -> String { format!("{}/blobs/sha256:{hex}", self.v2_repo_path()) }
    fn uploads_path(&self) -> String { format!("{}/blobs/uploads/", self.v2_repo_path()) }
    fn manifest_path(&self) -> String { format!("{}/manifests/{}", self.v2_repo_path(), self.cfg.tag) }

    fn base_headers(&self, content_type: Option<&str>, accept: Option<&str>) -> Vec<(String, String)> {
        let mut hdrs = vec![("host".into(), self.ep.host_header.clone())];
        if let Some(auth) = self.auth_header.as_deref() { hdrs.push(("authorization".into(), auth.to_string())); }
        if let Some(ct) = content_type { hdrs.push(("content-type".into(), ct.to_string())); }
        if let Some(ac) = accept { hdrs.push(("accept".into(), ac.to_string())); }
        hdrs
    }

    fn send_with_retry(
        &self, method: &str, target: &str, content_type: Option<&str>, accept: Option<&str>, body: &[u8],
    ) -> Result<HttpResponse> {
        let deadline = compute_deadline(self.cfg.timeout)?;
        let hdrs = self.base_headers(content_type, accept);
        let mut last_err = None;
        for attempt in 0..=self.cfg.max_retries {
            let req = HttpRequest { method, target, headers: &hdrs, body };
            match send_http_once_deadline_for(&self.ep, "OCI", &req, deadline, self.cfg.max_response_bytes) {
                Ok(resp) if (500..=599).contains(&resp.status) && attempt < self.cfg.max_retries => {
                    let err = io_status(format!("OCI HTTP {} on {method} {target}", resp.status));
                    if !sleep_backoff(deadline, attempt) { return Err(err); }
                    last_err = Some(err);
                }
                Ok(resp) => return Ok(resp),
                Err((e, retryable)) if retryable && attempt < self.cfg.max_retries => {
                    if !sleep_backoff(deadline, attempt) { return Err(e); }
                    last_err = Some(e);
                }
                Err((e, _)) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io_status("OCI request exhausted retries")))
    }

    fn head_blob(&self, hex: &str) -> Result<bool> {
        let resp = self.send_with_retry("HEAD", &self.blob_path(hex), None, None, &[])?;
        match resp.status {
            404 => Ok(false),
            200 => {
                verify_response_digest(&resp.headers, hex, "HEAD blob", false)?;
                Ok(true)
            }
            code => Err(io_status(format!("OCI HEAD blob sha256:{hex} HTTP {code}"))),
        }
    }

    fn upload_blob(&self, hex: &str, data: &[u8]) -> Result<()> {
        let actual = hex32(&sha256_bytes(data));
        if actual != hex {
            return Err(bad_param(format!("OCI blob digest mismatch before upload: expected sha256:{hex}, got sha256:{actual}")));
        }
        let deadline = compute_deadline(self.cfg.timeout)?;
        let uploads = self.uploads_path();
        let (post_hdrs, put_hdrs) = (self.base_headers(None, None), self.base_headers(Some("application/octet-stream"), None));
        let mut last_err = None;
        for attempt in 0..=self.cfg.max_retries {
            let can_retry = attempt < self.cfg.max_retries;
            let post_req = HttpRequest { method: "POST", target: &uploads, headers: &post_hdrs, body: &[] };
            let post_resp = match send_http_once_deadline_for(&self.ep, "OCI", &post_req, deadline, self.cfg.max_response_bytes) {
                Ok(r) if (500..=599).contains(&r.status) && can_retry => {
                    let err = io_status(format!("OCI POST upload HTTP {}", r.status));
                    if !sleep_backoff(deadline, attempt) { return Err(err); }
                    last_err = Some(err);
                    continue;
                }
                Ok(r) => r,
                Err((e, true)) if can_retry => {
                    if !sleep_backoff(deadline, attempt) { return Err(e); }
                    last_err = Some(e);
                    continue;
                }
                Err((e, _)) => return Err(e),
            };
            if post_resp.status != 202 {
                return Err(io_status(format!("OCI POST {uploads} expected 202 Accepted, got HTTP {}", post_resp.status)));
            }
            let loc = post_resp.header("location")
                .ok_or_else(|| io_status("OCI POST upload 202 response missing Location header"))?;
            let put_target = resolve_upload_location(loc, &self.ep, &uploads, hex)?;
            let put_req = HttpRequest { method: "PUT", target: &put_target, headers: &put_hdrs, body: data };
            match send_http_once_deadline_for(&self.ep, "OCI", &put_req, deadline, self.cfg.max_response_bytes) {
                Ok(r) if matches!(r.status, 200 | 201) => {
                    return verify_response_digest(&r.headers, hex, "PUT blob", true);
                }
                Ok(r) if (500..=599).contains(&r.status) && can_retry => {
                    let err = io_status(format!("OCI PUT blob sha256:{hex} HTTP {}", r.status));
                    if !sleep_backoff(deadline, attempt) { return Err(err); }
                    last_err = Some(err);
                }
                Ok(r) => return Err(io_status(format!("OCI PUT blob sha256:{hex} HTTP {}", r.status))),
                Err((e, true)) if can_retry => {
                    if !sleep_backoff(deadline, attempt) { return Err(e); }
                    last_err = Some(e);
                }
                Err((e, _)) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io_status("OCI blob upload exhausted retries")))
    }

    fn get_blob(&self, hex: &str) -> Result<Option<Vec<u8>>> {
        let resp = self.send_with_retry("GET", &self.blob_path(hex), None, None, &[])?;
        match resp.status {
            404 => Ok(None),
            200 => {
                let actual = hex32(&sha256_bytes(&resp.body));
                if actual != hex {
                    return Err(PgError::corruption(format!("OCI blob sha256:{hex} SHA-256 mismatch (got sha256:{actual})")));
                }
                Ok(Some(resp.body))
            }
            code => Err(io_status(format!("OCI GET blob sha256:{hex} HTTP {code}"))),
        }
    }

    fn ensure_blob(&self, hex: &str, data: &[u8]) -> Result<()> {
        if self.head_blob(hex)? { Ok(()) } else { self.upload_blob(hex, data) }
    }

    fn put_manifest(&self, data: &[u8]) -> Result<()> {
        let empty_hex = hex32(&sha256_bytes(EMPTY_CONFIG_BYTES));
        self.ensure_blob(&empty_hex, EMPTY_CONFIG_BYTES)?;
        let manifest_hex = hex32(&sha256_bytes(data));
        self.ensure_blob(&manifest_hex, data)?;
        let body = encode_oci_manifest(&empty_hex, &manifest_hex, data.len());
        let body_hex = hex32(&sha256_bytes(body.as_bytes()));
        let resp = self.send_with_retry("PUT", &self.manifest_path(), Some(OCI_MANIFEST_MEDIA_TYPE), None, body.as_bytes())?;
        if matches!(resp.status, 200 | 201) {
            verify_response_digest(&resp.headers, &body_hex, "PUT manifest", true)
        } else {
            Err(io_status(format!("OCI PUT manifest {} HTTP {}", self.cfg.tag, resp.status)))
        }
    }

    fn get_manifest(&self) -> Result<Option<Vec<u8>>> {
        let resp = self.send_with_retry("GET", &self.manifest_path(), None, Some(OCI_MANIFEST_MEDIA_TYPE), &[])?;
        match resp.status {
            404 => Ok(None),
            200 => {
                let max_manifest_bytes = self.cfg.max_response_bytes.min(MAX_MANIFEST_BYTES);
                if resp.body.len() > max_manifest_bytes {
                    return Err(PgError::corruption(format!(
                        "OCI manifest size {} exceeds cap {max_manifest_bytes}",
                        resp.body.len()
                    )));
                }
                let text = std::str::from_utf8(&resp.body)
                    .map_err(|e| PgError::corruption(format!("OCI manifest invalid UTF-8: {e}")))?;
                let (hex, size) = parse_manifest_layer_descriptor(text, max_manifest_bytes)?;
                let blob = self.get_blob(&hex)?
                    .ok_or_else(|| PgError::corruption(format!("OCI manifest references missing blob sha256:{hex}")))?;
                if blob.len() as u64 != size {
                    return Err(PgError::corruption(format!("OCI manifest blob sha256:{hex} size mismatch: expected {size}, got {}", blob.len())));
                }
                Ok(Some(blob))
            }
            code => Err(io_status(format!("OCI GET manifest {} HTTP {code}", self.cfg.tag))),
        }
    }

    fn exists_manifest(&self) -> Result<bool> {
        let resp = self.send_with_retry("HEAD", &self.manifest_path(), None, Some(OCI_MANIFEST_MEDIA_TYPE), &[])?;
        match resp.status {
            404 => Ok(false),
            200 => Ok(true),
            code => Err(io_status(format!("OCI HEAD manifest {} HTTP {code}", self.cfg.tag))),
        }
    }
}

impl ObjectStore for OciObjectStore {
    fn put(&self, key: &str, data: &[u8]) -> Result<()> {
        match parse_key_target(key)? {
            KeyTarget::Manifest => self.put_manifest(data),
            KeyTarget::Blob(hex) => self.upload_blob(hex, data),
        }
    }

    fn put_atomic(&self, key: &str, data: &[u8]) -> Result<()> { self.put(key, data) }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        match parse_key_target(key)? {
            KeyTarget::Manifest => self.get_manifest(),
            KeyTarget::Blob(hex) => self.get_blob(hex),
        }
    }

    fn exists(&self, key: &str) -> Result<bool> {
        match parse_key_target(key)? {
            KeyTarget::Manifest => self.exists_manifest(),
            KeyTarget::Blob(hex) => self.head_blob(hex),
        }
    }
}

fn parse_key_target(key: &str) -> Result<KeyTarget<'_>> {
    validate_key(key)?;
    if key == MANIFEST_KEY { return Ok(KeyTarget::Manifest); }
    if let Some(rest) = key.strip_prefix("objects/sha256/") {
        if let Some((pfx, hex)) = rest.split_once('/')
            && pfx.len() == 2 && is_lower_sha256_hex(hex) && &hex[..2] == pfx
        { return Ok(KeyTarget::Blob(hex)); }
        return Err(bad_param(format!("invalid OCI object digest key \"{key}\"")));
    }
    if let Some(rest) = key.strip_prefix("segments/")
        && let Some(stem) = rest.strip_suffix(".seg")
        && let Some((seq, hex)) = stem.split_once('-')
        && !seq.is_empty() && seq.bytes().all(|b| b.is_ascii_digit()) && is_lower_sha256_hex(hex)
    { return Ok(KeyTarget::Blob(hex)); }
    if let Some(hex) = key.strip_prefix("sha256:") && is_lower_sha256_hex(hex) {
        return Ok(KeyTarget::Blob(hex));
    }
    Err(bad_param(format!("unsupported OCI object store key \"{key}\"")))
}

fn is_lower_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_valid_repo_segment(seg: &str) -> bool {
    // OCI Distribution spec: [a-z0-9]+((\.|_|__|-+)[a-z0-9]+)*
    let b = seg.as_bytes();
    let is_alnum = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut i = 0usize;
    if b.is_empty() || !is_alnum(b[0]) {
        return false;
    }
    while i < b.len() {
        while i < b.len() && is_alnum(b[i]) {
            i += 1;
        }
        if i == b.len() {
            return true;
        }
        match b[i] {
            b'.' => i += 1,
            b'_' => {
                i += 1;
                if i < b.len() && b[i] == b'_' {
                    i += 1;
                }
            }
            b'-' => {
                while i < b.len() && b[i] == b'-' {
                    i += 1;
                }
            }
            _ => return false,
        }
        if i == b.len() || !is_alnum(b[i]) {
            return false;
        }
    }
    true
}

fn validate_repository(repo: &str) -> Result<()> {
    let ok = !repo.is_empty() && repo.len() <= 255 && !repo.starts_with('/') && !repo.ends_with('/')
        && repo.split('/').all(is_valid_repo_segment);
    if !ok { return Err(bad_param(format!("invalid OCI repository \"{repo}\""))); }
    Ok(())
}

fn validate_tag(tag: &str) -> Result<()> {
    let mut bytes = tag.bytes();
    let ok = tag.len() <= 128
        && bytes.next().is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !ok { return Err(bad_param(format!("invalid OCI tag \"{tag}\""))); }
    Ok(())
}

fn build_auth_header(auth: &OciAuth) -> Result<String> {
    match auth {
        OciAuth::Basic { username, password } => {
            reject_ctrl(username, "OCI username")?;
            reject_ctrl(password, "OCI password")?;
            if username.contains(':') { return Err(bad_param("OCI Basic auth username must not contain ':'")); }
            Ok(format!("Basic {}", base64_encode(format!("{username}:{password}").as_bytes())))
        }
        OciAuth::Bearer { token } => {
            if token.is_empty() { return Err(bad_param("OCI Bearer token must not be empty")); }
            reject_ctrl_or_space(token, "OCI Bearer token")?;
            Ok(format!("Bearer {token}"))
        }
    }
}

fn has_encoded_traversal_or_sep(s: &str) -> bool {
    s.as_bytes().windows(3).any(|w| {
        w[0] == b'%'
            && matches!(
                (w[1].to_ascii_lowercase(), w[2].to_ascii_lowercase()),
                (b'2', b'e')
                    | (b'2', b'f')
                    | (b'5', b'c')
                    | (b'3', b'b')
                    | (b'2', b'5')
                    | (b'3', b'f')
                    | (b'2', b'3')
                    | (b'0', b'0')
                    | (b'0', b'a')
                    | (b'0', b'd')
            )
    })
}

fn has_malformed_percent(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let valid = bytes.get(i + 1).copied().and_then(hex_nibble).is_some()
                && bytes.get(i + 2).copied().and_then(hex_nibble).is_some();
            if !valid {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_query_key(raw: &str) -> Result<Vec<u8>> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let (Some(hi), Some(lo)) = (
                bytes.get(i + 1).copied().and_then(hex_nibble),
                bytes.get(i + 2).copied().and_then(hex_nibble),
            ) else {
                return Err(io_status("invalid percent-encoding in OCI upload Location query key"));
            };
            let decoded = (hi << 4) | lo;
            if decoded == b'=' {
                return Err(io_status("OCI upload Location query key must not contain encoded '='"));
            }
            if decoded.is_ascii_control()
                || matches!(decoded, b'%' | b'&' | b';' | b'#' | b'+' | b' ')
            {
                return Err(io_status("OCI upload Location query key must not contain forbidden encoded character"));
            }
            out.push(decoded);
            i += 3;
        } else {
            if bytes[i] == b'+' {
                return Err(io_status("OCI upload Location query key must not contain '+'"));
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    Ok(out)
}

fn verify_response_digest(
    headers: &[(String, String)],
    expected_hex: &str,
    op: &str,
    require_present: bool,
) -> Result<()> {
    let expected = format!("sha256:{expected_hex}");
    let mut seen = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("docker-content-digest") {
            if v != &expected {
                return Err(PgError::corruption(format!(
                    "OCI {op} digest mismatch: expected {expected}, got {v}"
                )));
            }
            seen = true;
        }
    }
    if require_present && !seen {
        return Err(PgError::corruption(format!(
            "OCI {op} response missing Docker-Content-Digest header"
        )));
    }
    Ok(())
}

/// Validate and resolve an OCI `POST 202` upload `Location` header.
/// Fails closed on `https://` (`OCI-TLS`), cross-origin redirects, scheme-relative `//` URLs,
/// backslashes, `;` separators, percent-encoded traversal/separators, fragments, path traversal,
/// paths outside `uploads_prefix`, and existing `digest=` params.
fn resolve_upload_location(location: &str, ep: &ParsedEndpoint, uploads_prefix: &str, hex: &str) -> Result<String> {
    reject_ctrl_or_space(location, "OCI upload Location")?;
    if location.contains('#') { return Err(io_status("OCI upload Location must not contain fragment")); }
    if location.contains('\\') { return Err(io_status("OCI upload Location must not contain backslash")); }
    if location.contains(';') { return Err(io_status("OCI upload Location must not contain semicolon")); }
    if location.starts_with("//") { return Err(io_status("OCI upload Location must not be scheme-relative")); }
    let pq = if location.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        return Err(PgError::unimplemented("OCI-TLS", "OCI upload Location redirected to https://, which requires a TLS client stream"));
    } else if location.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        let rest = &location[7..];
        let (authority, pq) = rest.find(['/', '?']).map_or((rest, "/"), |i| (&rest[..i], &rest[i..]));
        if authority.is_empty() { return Err(io_status("invalid OCI upload Location authority")); }
        let loc_ep = parse_http_endpoint(&format!("http://{authority}"), "OCI", "OCI-TLS")?;
        if !loc_ep.host.eq_ignore_ascii_case(&ep.host) || loc_ep.port != ep.port {
            return Err(io_status("OCI upload Location redirected to a different origin"));
        }
        pq
    } else if location.starts_with('/') { location }
    else { return Err(io_status("invalid OCI upload Location header")); };
    let (path, query) = pq.split_once('?').unwrap_or((pq, ""));
    if !path.starts_with(uploads_prefix)
        || path.contains("//")
        || has_encoded_traversal_or_sep(path)
        || has_malformed_percent(path)
        || path.split('/').any(|seg| seg == "." || seg == "..")
    {
        return Err(io_status("OCI upload Location path escapes repository uploads prefix"));
    }
    if !query.is_empty() {
        for kv in query.split('&') {
            let raw_key = kv.split_once('=').map_or(kv, |(k, _)| k);
            let key = decode_query_key(raw_key)?;
            if key.eq_ignore_ascii_case(b"digest") {
                return Err(io_status("OCI upload Location must not contain digest query parameter"));
            }
        }
    }
    let sep = if pq.contains('?') { '&' } else { '?' };
    Ok(format!("{pq}{sep}digest=sha256:{hex}"))
}

fn encode_oci_manifest(empty_config_hex: &str, manifest_hex: &str, manifest_size: usize) -> String {
    format!(
        "{{\"schemaVersion\":2,\"mediaType\":\"{OCI_MANIFEST_MEDIA_TYPE}\",\
\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"config\":{{\"mediaType\":\"{OCI_EMPTY_CONFIG_MEDIA_TYPE}\",\"digest\":\"sha256:{empty_config_hex}\",\"size\":{}}},\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{manifest_hex}\",\"size\":{manifest_size},\
\"annotations\":{{\"{OCI_TITLE_ANNOTATION}\":\"{MANIFEST_KEY}\"}}}}]}}",
        EMPTY_CONFIG_BYTES.len()
    )
}

fn parse_manifest_layer_descriptor(json: &str, max_bytes: usize) -> Result<(String, u64)> {
    let root = JsonParser::new(json).parse()?;
    let obj = root.as_object().ok_or_else(|| PgError::corruption("OCI manifest must be a JSON object"))?;
    let schema = obj.get("schemaVersion").and_then(JsonVal::as_u64);
    if schema != Some(2) { return Err(PgError::corruption(format!("unsupported OCI schemaVersion: {schema:?}"))); }
    let artifact_type = obj.get("artifactType").and_then(JsonVal::as_str);
    if artifact_type != Some(OCI_ARTIFACT_TYPE) {
        return Err(PgError::corruption(format!("unexpected OCI artifactType: {artifact_type:?}")));
    }
    let layers = obj.get("layers").and_then(JsonVal::as_array)
        .ok_or_else(|| PgError::corruption("OCI manifest missing layers array"))?;
    let mut matched: Option<(String, u64)> = None;
    for layer in layers {
        let Some(lo) = layer.as_object() else { continue };
        let title_ok = lo.get("annotations").and_then(JsonVal::as_object)
            .and_then(|a| a.get(OCI_TITLE_ANNOTATION)).and_then(JsonVal::as_str) == Some(MANIFEST_KEY);
        let mt_entry = lo.get("mediaType");
        let mt_ok = mt_entry.and_then(JsonVal::as_str) == Some(OCI_MANIFEST_LAYER_MEDIA_TYPE);
        if !(title_ok || mt_ok) { continue; }
        if !mt_ok {
            return Err(PgError::corruption("OCI manifest layer missing or unexpected mediaType"));
        }
        let digest = lo.get("digest").and_then(JsonVal::as_str)
            .ok_or_else(|| PgError::corruption("OCI manifest layer missing digest"))?;
        let hex = digest.strip_prefix("sha256:").filter(|h| is_lower_sha256_hex(h))
            .ok_or_else(|| PgError::corruption(format!("invalid OCI layer digest \"{digest}\"")))?;
        let size = lo.get("size").and_then(JsonVal::as_u64)
            .ok_or_else(|| PgError::corruption("OCI manifest layer missing size"))?;
        if size > max_bytes as u64 {
            return Err(PgError::corruption(format!("OCI manifest blob size {size} exceeds cap {max_bytes}")));
        }
        if matched.is_some() {
            return Err(PgError::corruption("OCI manifest contains multiple matching manifest.json layers"));
        }
        matched = Some((hex.to_string(), size));
    }
    matched.ok_or_else(|| PgError::corruption("OCI manifest missing PGArbor manifest.json layer"))
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let (b0, b1, b2) = (chunk[0] as u32, chunk.get(1).copied().unwrap_or(0) as u32, chunk.get(2).copied().unwrap_or(0) as u32);
        let t = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((t >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((t >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((t >> 6) & 0x3f) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(t & 0x3f) as usize] as char } else { '=' });
    }
    out
}

enum JsonVal { Null, Bool, Num(u64), Str(String), Arr(Vec<JsonVal>), Obj(BTreeMap<String, JsonVal>) }
impl JsonVal {
    fn as_u64(&self) -> Option<u64> { if let Self::Num(n) = self { Some(*n) } else { None } }
    fn as_str(&self) -> Option<&str> { if let Self::Str(s) = self { Some(s.as_str()) } else { None } }
    fn as_array(&self) -> Option<&[JsonVal]> { if let Self::Arr(a) = self { Some(a.as_slice()) } else { None } }
    fn as_object(&self) -> Option<&BTreeMap<String, JsonVal>> { if let Self::Obj(o) = self { Some(o) } else { None } }
}

struct JsonParser<'a> { src: &'a [u8], pos: usize }
impl<'a> JsonParser<'a> {
    fn new(s: &'a str) -> Self { Self { src: s.as_bytes(), pos: 0 } }
    fn peek(&self) -> Option<u8> { self.src.get(self.pos).copied() }
    fn skip_ws(&mut self) { while self.pos < self.src.len() && matches!(self.src[self.pos], b' ' | b'\t' | b'\r' | b'\n') { self.pos += 1; } }
    fn expect(&mut self, b: u8) -> Result<()> {
        if self.peek() == Some(b) { self.pos += 1; Ok(()) } else { Err(PgError::corruption("unexpected token in OCI manifest JSON")) }
    }
    fn parse(mut self) -> Result<JsonVal> {
        let val = self.parse_value(0)?;
        self.skip_ws();
        if self.pos != self.src.len() { return Err(PgError::corruption("trailing characters in OCI manifest JSON")); }
        Ok(val)
    }
    fn parse_value(&mut self, depth: usize) -> Result<JsonVal> {
        if depth > MAX_JSON_DEPTH { return Err(PgError::corruption("OCI manifest JSON nesting exceeds limit")); }
        self.skip_ws();
        match self.peek() {
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'"') => self.parse_string().map(JsonVal::Str),
            Some(b't') => self.parse_lit(b"true", JsonVal::Bool),
            Some(b'f') => self.parse_lit(b"false", JsonVal::Bool),
            Some(b'n') => self.parse_lit(b"null", JsonVal::Null),
            Some(b'0'..=b'9') => self.parse_u64().map(JsonVal::Num),
            _ => Err(PgError::corruption("invalid value in OCI manifest JSON")),
        }
    }
    fn parse_lit(&mut self, lit: &[u8], out: JsonVal) -> Result<JsonVal> {
        if self.src.get(self.pos..self.pos + lit.len()) == Some(lit) { self.pos += lit.len(); Ok(out) }
        else { Err(PgError::corruption("invalid literal in OCI manifest JSON")) }
    }
    fn parse_u64(&mut self) -> Result<u64> {
        let start = self.pos;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) { self.pos += 1; }
        let s = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| PgError::corruption("invalid number in OCI JSON"))?;
        if s.len() > 1 && s.starts_with('0') {
            return Err(PgError::corruption("leading zero in OCI manifest JSON number"));
        }
        s.parse::<u64>().map_err(|_| PgError::corruption("number overflow in OCI JSON"))
    }
    fn parse_object(&mut self, depth: usize) -> Result<JsonVal> {
        self.expect(b'{')?;
        let mut map = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') { self.pos += 1; return Ok(JsonVal::Obj(map)); }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            self.expect(b':')?;
            if map.insert(key, self.parse_value(depth)?).is_some() {
                return Err(PgError::corruption("duplicate key in OCI manifest JSON"));
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => { self.pos += 1; return Ok(JsonVal::Obj(map)); }
                _ => return Err(PgError::corruption("expected ',' or '}' in OCI manifest JSON")),
            }
        }
    }
    fn parse_array(&mut self, depth: usize) -> Result<JsonVal> {
        self.expect(b'[')?;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') { self.pos += 1; return Ok(JsonVal::Arr(items)); }
        loop {
            items.push(self.parse_value(depth)?);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => { self.pos += 1; return Ok(JsonVal::Arr(items)); }
                _ => return Err(PgError::corruption("expected ',' or ']' in OCI manifest JSON")),
            }
        }
    }
    fn parse_hex4(&mut self) -> Result<u16> {
        let slice = self.src.get(self.pos..self.pos + 4).ok_or_else(|| PgError::corruption("truncated \\u escape in OCI JSON"))?;
        self.pos += 4;
        let s = std::str::from_utf8(slice).map_err(|_| PgError::corruption("bad \\u escape in OCI JSON"))?;
        u16::from_str_radix(s, 16).map_err(|_| PgError::corruption("bad \\u escape in OCI JSON"))
    }
    fn parse_string(&mut self) -> Result<String> {
        self.expect(b'"')?;
        let mut out = String::new();
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            self.pos += 1;
            match b {
                b'"' => return Ok(out),
                b'\\' => {
                    let esc = self.peek().ok_or_else(|| PgError::corruption("truncated escape in OCI JSON"))?;
                    self.pos += 1;
                    match esc {
                        b'"' => out.push('"'), b'\\' => out.push('\\'), b'/' => out.push('/'),
                        b'b' => out.push('\u{0008}'), b'f' => out.push('\u{000C}'),
                        b'n' => out.push('\n'), b'r' => out.push('\r'), b't' => out.push('\t'),
                        b'u' => {
                            let hi = self.parse_hex4()?;
                            let ch = if (0xD800..=0xDBFF).contains(&hi) {
                                self.expect(b'\\')?; self.expect(b'u')?;
                                let lo = self.parse_hex4()?;
                                if !(0xDC00..=0xDFFF).contains(&lo) { return Err(PgError::corruption("invalid surrogate pair in OCI JSON")); }
                                char::from_u32(0x10000 + (((hi - 0xD800) as u32) << 10) + ((lo - 0xDC00) as u32))
                                    .ok_or_else(|| PgError::corruption("invalid code point"))?
                            } else {
                                char::from_u32(hi as u32).ok_or_else(|| PgError::corruption("lone surrogate in OCI JSON"))?
                            };
                            out.push(ch);
                        }
                        _ => return Err(PgError::corruption("invalid escape in OCI manifest JSON")),
                    }
                }
                0x00..=0x1f => return Err(PgError::corruption("unescaped control char in OCI JSON string")),
                0x20..=0x7f => out.push(b as char),
                _ => {
                    let start = self.pos - 1;
                    while self.pos < self.src.len() && self.src[self.pos] >= 0x80 { self.pos += 1; }
                    let s = std::str::from_utf8(&self.src[start..self.pos])
                        .map_err(|_| PgError::corruption("invalid UTF-8 in OCI manifest JSON string"))?;
                    out.push_str(s);
                }
            }
        }
        Err(PgError::corruption("unterminated string in OCI manifest JSON"))
    }
}

#[cfg(test)]
#[path = "oci_store_tests.rs"]
mod tests;
