//! Pure-Rust OCI Distribution v1.1 [`ObjectStore`] with zero extra dependencies.
//!
//! Maps PGArbor's content-addressed object-store layout onto an OCI registry:
//! - `objects/sha256/<2-hex>/<64-hex>` and `segments/<seq>-<64-hex>.seg` map to OCI blobs
//!   (`HEAD /v2/<repo>/blobs/sha256:<hex>` for dedup, `POST`+`PUT` upload, `GET` with SHA-256 check).
//! - `manifest.json` maps to an OCI Image Manifest v1 (`artifactType: application/vnd.pgarbor.db.v1`)
//!   referencing the manifest JSON as a layer blob (`PUT`/`GET`/`HEAD /v2/<repo>/manifests/<tag>`).
//! - `https://` uses `pgarbor_wire::tls_client::connect_tls_tcp` with mandatory CA + hostname
//!   verification (`verify_ca=true, verify_hostname=true`).
//! - HTTP `3xx` redirects are NOT followed automatically (fail closed as unexpected HTTP status).
//!   Only same-origin (matching scheme, host, and port) upload `Location` headers returned on
//!   `POST` `202` are accepted, and only when their path stays under `/v2/<repo>/blobs/uploads/`
//!   without traversal or `digest=`.
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use pgarbor_common::{PgError, Result};

use crate::object_store::ObjectStore;
use crate::object_store_codec::{hex32, sha256_bytes, MAX_MANIFEST_BYTES};
use crate::s3_store::{
    compute_deadline, reject_ctrl_or_space, send_http_once_deadline_for, sleep_backoff,
    HttpRequest, HttpResponse, ParsedEndpoint,
};

#[path = "oci_store_helpers.rs"]
mod oci_store_helpers;
use self::oci_store_helpers::{
    bad_param, build_auth_header, encode_oci_manifest, has_encoded_traversal_or_sep,
    has_malformed_percent, io_status, parse_key_target, parse_manifest_layer_descriptor,
    parse_oci_endpoint, resolve_upload_location, validate_repository, validate_tag,
    verify_response_digest, KeyTarget, EMPTY_CONFIG_BYTES,
};
#[cfg(test)]
use self::oci_store_helpers::OCI_TITLE_ANNOTATION;
#[cfg(test)]
use crate::object_store::MANIFEST_KEY;
#[cfg(test)]
use pgarbor_common::SqlState;

/// OCI image manifest media type.
pub const OCI_MANIFEST_MEDIA_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
/// OCI artifact type identifying a PGArbor database snapshot manifest.
pub const OCI_ARTIFACT_TYPE: &str = "application/vnd.pgarbor.db.v1";
/// OCI v1.1 empty config descriptor media type.
pub const OCI_EMPTY_CONFIG_MEDIA_TYPE: &str = "application/vnd.oci.empty.v1+json";
/// Media type of the PGArbor `manifest.json` layer blob.
pub const OCI_MANIFEST_LAYER_MEDIA_TYPE: &str = "application/vnd.pgarbor.manifest.v1+json";

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RETRIES: usize = 3;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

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
    /// Registry HTTP or HTTPS endpoint (e.g. `http://127.0.0.1:5000` or `https://ghcr.io`).
    pub endpoint: String,
    /// Repository path under `/v2/` (e.g. `pgarbor/mydb`).
    pub repository: String,
    /// Manifest tag (e.g. `latest`).
    pub tag: String,
    /// Optional Basic or Bearer credentials.
    pub auth: Option<OciAuth>,
    /// Optional PEM CA certificate bundle for `https://` registries.
    pub sslrootcert: Option<PathBuf>,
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
            sslrootcert: None,
            timeout: DEFAULT_TIMEOUT,
            max_retries: DEFAULT_MAX_RETRIES,
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }
}

/// Pure-Rust HTTP/HTTPS OCI Distribution v1.1 client implementing [`ObjectStore`].
#[derive(Debug)]
pub struct OciObjectStore {
    cfg: OciConfig,
    ep: ParsedEndpoint,
    auth_header: Option<String>,
}

impl OciObjectStore {
    /// Validate configuration and construct a new OCI registry-backed [`ObjectStore`].
    pub fn new(cfg: OciConfig) -> Result<Self> {
        let ep = parse_oci_endpoint(&cfg.endpoint)?;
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
            match send_http_once_deadline_for(&self.ep, "OCI", self.cfg.sslrootcert.as_deref(), &req, deadline, self.cfg.max_response_bytes) {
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
            let post_resp = match send_http_once_deadline_for(&self.ep, "OCI", self.cfg.sslrootcert.as_deref(), &post_req, deadline, self.cfg.max_response_bytes) {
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
            match send_http_once_deadline_for(&self.ep, "OCI", self.cfg.sslrootcert.as_deref(), &put_req, deadline, self.cfg.max_response_bytes) {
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

#[cfg(test)]
#[path = "oci_store_tests.rs"]
mod tests;
