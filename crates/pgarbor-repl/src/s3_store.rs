//! Pure-Rust S3-compatible [`ObjectStore`] with zero-dependency AWS SigV4 signing (`#190`).
//!
//! Speaks HTTP/1.1 and HTTPS/1.1 (via `pgarbor_wire::tls_client::connect_tls_tcp` with mandatory
//! CA + hostname verification) path-style S3 (`PUT`, `GET`, `HEAD`, `ListObjectsV2`) for AWS S3,
//! MinIO, R2, LocalStack, and proxies. Reads `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
//! `AWS_SESSION_TOKEN`, `AWS_REGION`, `AWS_DEFAULT_REGION`, and `AWS_ENDPOINT_URL`.
use std::collections::BTreeMap;
use std::fmt;
#[cfg(test)]
use std::io::{BufRead, BufReader, Read, Write};
use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

use crate::object_store::ObjectStore;
use crate::object_store_codec::{hex32, sha256_bytes, validate_key};

const MAX_LIST_PAGES: usize = 1000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RETRIES: usize = 3;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const MAX_INFLIGHT_DNS: usize = 16;
static INFLIGHT_DNS: AtomicUsize = AtomicUsize::new(0);

struct DnsSlotGuard<'a>(&'a AtomicUsize);
impl<'a> DnsSlotGuard<'a> {
    fn try_acquire(counter: &'a AtomicUsize) -> Option<Self> {
        counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_INFLIGHT_DNS).then_some(n + 1)).ok().map(|_| Self(counter))
    }
}
impl Drop for DnsSlotGuard<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); }
}

/// Parsed `s3://bucket[/prefix]` location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Uri {
    pub bucket: String,
    pub prefix: String,
}

/// Returns `true` if `raw` starts with `s3://`.
pub fn is_s3_uri(raw: &str) -> bool { raw.starts_with("s3://") }

fn validate_bucket(bucket: &str, ctx: &str) -> Result<()> {
    if bucket.is_empty() || bucket.len() > 255
        || bucket.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '?' | '#' | '\\'))
    {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid S3 bucket in {ctx}")));
    }
    Ok(())
}

/// Parse and validate an `s3://bucket[/prefix]` URI.
pub fn parse_s3_uri(raw: &str) -> Result<S3Uri> {
    let rest = raw.strip_prefix("s3://")
        .ok_or_else(|| PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("expected s3:// URI, got {raw:?}")))?;
    let (bucket, raw_prefix) = rest.find('/').map_or((rest, ""), |i| (&rest[..i], rest[i + 1..].trim_matches('/')));
    validate_bucket(bucket, &format!("{raw:?}"))?;
    if !raw_prefix.is_empty() { validate_key(raw_prefix)?; }
    Ok(S3Uri { bucket: bucket.to_string(), prefix: raw_prefix.to_string() })
}

/// Configuration for [`S3ObjectStore`]. Secrets are redacted by [`fmt::Debug`].
#[derive(Clone)]
pub struct S3Config {
    pub bucket: String,
    pub prefix: String,
    pub endpoint: String,
    pub region: String,
    pub access_key_id: Option<String>,
    pub secret_access_key: Option<String>,
    pub session_token: Option<String>,
    /// Optional PEM CA certificate bundle for `https://` endpoints.
    pub sslrootcert: Option<PathBuf>,
    pub timeout: Duration,
    pub max_retries: usize,
    pub max_response_bytes: usize,
}

impl fmt::Debug for S3Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Config")
            .field("bucket", &self.bucket).field("prefix", &self.prefix)
            .field("endpoint", &self.endpoint).field("region", &self.region)
            .field("access_key_id", &self.access_key_id)
            .field("secret_access_key", &self.secret_access_key.as_ref().map(|_| "[REDACTED]"))
            .field("session_token", &self.session_token.as_ref().map(|_| "[REDACTED]"))
            .field("sslrootcert", &self.sslrootcert)
            .field("timeout", &self.timeout).field("max_retries", &self.max_retries)
            .field("max_response_bytes", &self.max_response_bytes).finish()
    }
}

impl S3Config {
    pub fn from_uri_and_env(uri: &str, endpoint: Option<&str>, region: Option<&str>) -> Result<Self> {
        let parsed = parse_s3_uri(uri)?;
        let region = region.map(str::to_string)
            .or_else(|| non_empty_env("AWS_REGION"))
            .or_else(|| non_empty_env("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|| "us-east-1".to_string());
        let endpoint = endpoint.map(str::to_string)
            .or_else(|| non_empty_env("AWS_ENDPOINT_URL"))
            .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
        Ok(Self {
            bucket: parsed.bucket, prefix: parsed.prefix, endpoint, region,
            access_key_id: non_empty_env("AWS_ACCESS_KEY_ID"),
            secret_access_key: non_empty_env("AWS_SECRET_ACCESS_KEY"),
            session_token: non_empty_env("AWS_SESSION_TOKEN"),
            sslrootcert: None,
            timeout: DEFAULT_TIMEOUT, max_retries: DEFAULT_MAX_RETRIES, max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
    }
}

fn non_empty_env(name: &str) -> Option<String> { std::env::var(name).ok().filter(|v| !v.is_empty()) }

#[derive(Clone, Debug)]
pub(crate) struct ParsedEndpoint { pub(crate) host: String, pub(crate) port: u16, pub(crate) host_header: String, pub(crate) base_path: String, pub(crate) is_tls: bool }
pub(crate) struct HttpResponse { pub(crate) status: u16, pub(crate) headers: Vec<(String, String)>, pub(crate) body: Vec<u8> }

impl HttpResponse {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// Pure-Rust HTTP/1.1 path-style S3 client implementing [`ObjectStore`].
#[derive(Debug)]
pub struct S3ObjectStore { cfg: S3Config, ep: ParsedEndpoint }

pub(crate) fn reject_ctrl(val: &str, field: &str) -> Result<()> {
    if val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid control character in {field}")));
    }
    Ok(())
}

pub(crate) fn reject_ctrl_or_space(val: &str, field: &str) -> Result<()> {
    if val.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid whitespace or control character in {field}")));
    }
    Ok(())
}

impl S3ObjectStore {
    pub fn new(cfg: S3Config) -> Result<Self> {
        let ep = parse_endpoint(&cfg.endpoint)?;
        validate_bucket(&cfg.bucket, &format!("{:?}", cfg.bucket))?;
        if !cfg.prefix.is_empty() { validate_key(&cfg.prefix)?; }
        reject_ctrl_or_space(&ep.host, "host")?;
        reject_ctrl_or_space(&cfg.region, "region")?;
        if let Some(ak) = cfg.access_key_id.as_deref() { reject_ctrl(ak, "access_key_id")?; }
        if let Some(sk) = cfg.secret_access_key.as_deref() { reject_ctrl(sk, "secret_access_key")?; }
        if let Some(tok) = cfg.session_token.as_deref() { reject_ctrl(tok, "session_token")?; }
        if cfg.access_key_id.is_some() != cfg.secret_access_key.is_some() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY must be set together"));
        }
        if cfg.timeout.is_zero() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "S3 timeout must be > 0"));
        }
        if cfg.max_response_bytes == 0 {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "max_response_bytes must be > 0"));
        }
        Ok(Self { cfg, ep })
    }

    pub fn from_uri_and_env(uri: &str, endpoint: Option<&str>, region: Option<&str>) -> Result<Self> {
        Self::new(S3Config::from_uri_and_env(uri, endpoint, region)?)
    }

    pub fn bucket(&self) -> &str { &self.cfg.bucket }
    pub fn prefix(&self) -> &str { &self.cfg.prefix }
    pub fn endpoint(&self) -> &str { &self.cfg.endpoint }
    pub fn region(&self) -> &str { &self.cfg.region }

    fn full_key(&self, key: &str) -> Result<String> {
        validate_key(key)?;
        Ok(if self.cfg.prefix.is_empty() { key.to_string() } else { format!("{}/{key}", self.cfg.prefix) })
    }

    fn object_uri(&self, full_key: &str) -> String {
        let mut out = String::new();
        for seg in self.ep.base_path.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
            out.push('/');
            aws_uri_encode(seg, &mut out);
        }
        out.push('/');
        aws_uri_encode(&self.cfg.bucket, &mut out);
        if !full_key.is_empty() {
            for seg in full_key.split('/') {
                out.push('/');
                aws_uri_encode(seg, &mut out);
            }
        }
        out
    }

    fn send_s3(&self, method: &str, uri: &str, query: &[(&str, &str)], content_type: Option<&str>, body: &[u8]) -> Result<HttpResponse> {
        let mut qparams = query.to_vec();
        qparams.sort_unstable_by(|a, b| a.0.cmp(b.0).then_with(|| a.1.cmp(b.1)));
        let cq = qparams.iter().map(|(k, v)| {
            let mut s = String::new();
            aws_uri_encode(k, &mut s);
            s.push('=');
            aws_uri_encode(v, &mut s);
            s
        }).collect::<Vec<_>>().join("&");
        let target = if cq.is_empty() { uri.to_string() } else { format!("{uri}?{cq}") };
        let payload_hash = hex32(&sha256_bytes(body));
        let deadline = compute_deadline(self.cfg.timeout)?;
        let mut last_err = None;
        for attempt in 0..=self.cfg.max_retries {
            let mut hdrs: Vec<(String, String)> = vec![
                ("host".into(), self.ep.host_header.clone()),
                ("x-amz-content-sha256".into(), payload_hash.clone()),
            ];
            if let Some(ct) = content_type { hdrs.push(("content-type".into(), ct.to_string())); }
            if let (Some(ak), Some(sk)) = (self.cfg.access_key_id.as_deref(), self.cfg.secret_access_key.as_deref()) {
                let amz_date = format_amz_date(SystemTime::now());
                hdrs.push(("x-amz-date".into(), amz_date.clone()));
                if let Some(tok) = self.cfg.session_token.as_deref() {
                    hdrs.push(("x-amz-security-token".into(), tok.to_string()));
                }
                let refs: Vec<(&str, &str)> = hdrs.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
                let auth = sign_v4_authorization(&SigV4Params {
                    method, canonical_uri: uri, canonical_query: &cq, headers: &refs,
                    payload_sha256: &payload_hash, amz_date: &amz_date,
                    region: &self.cfg.region, service: "s3", access_key: ak, secret_key: sk,
                });
                hdrs.push(("authorization".into(), auth));
            }
            let req = HttpRequest { method, target: &target, headers: &hdrs, body };
            match send_http_once_deadline_for(&self.ep, "S3", self.cfg.sslrootcert.as_deref(), &req, deadline, self.cfg.max_response_bytes) {
                Ok(resp) if (500..=599).contains(&resp.status) && attempt < self.cfg.max_retries => {
                    let err = PgError::new(SqlState::IO_ERROR, format!("S3 HTTP {} on {method} {target}", resp.status));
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
        Err(last_err.unwrap_or_else(|| PgError::new(SqlState::IO_ERROR, "S3 request exhausted retries")))
    }

    /// List object keys under `prefix` (relative to the store's prefix) via `ListObjectsV2`.
    pub fn list_prefix(&self, prefix: &str) -> Result<Vec<String>> {
        let rel = prefix.trim_matches('/');
        if !rel.is_empty() { validate_key(rel)?; }
        let full_prefix = match (self.cfg.prefix.is_empty(), rel.is_empty()) {
            (true, true) => String::new(),
            (true, false) => rel.to_string(),
            (false, true) => format!("{}/", self.cfg.prefix),
            (false, false) => format!("{}/{rel}", self.cfg.prefix),
        };
        let (uri, mut keys, mut token) = (self.object_uri(""), Vec::new(), None::<String>);
        for _ in 0..MAX_LIST_PAGES {
            let mut query = vec![("list-type", "2")];
            if !full_prefix.is_empty() { query.push(("prefix", full_prefix.as_str())); }
            if let Some(t) = token.as_deref() { query.push(("continuation-token", t)); }
            let resp = self.send_s3("GET", &uri, &query, None, &[])?;
            if !(200..=299).contains(&resp.status) {
                return Err(PgError::new(SqlState::IO_ERROR, format!("S3 ListObjectsV2 HTTP {}", resp.status)));
            }
            let xml = std::str::from_utf8(&resp.body).map_err(|e| PgError::corruption(format!("bad list XML UTF-8: {e}")))?;
            let page = parse_list_xml(xml)?;
            let strip_pfx = format!("{}/", self.cfg.prefix);
            keys.extend(page.keys.into_iter().map(|k| {
                if self.cfg.prefix.is_empty() { k } else { k.strip_prefix(&strip_pfx).unwrap_or(&k).to_string() }
            }));
            if !page.is_truncated { return Ok(keys); }
            token = Some(page.next_token.ok_or_else(|| PgError::corruption("IsTruncated=true without NextContinuationToken"))?);
        }
        Err(PgError::new(SqlState::IO_ERROR, format!("S3 list exceeded {MAX_LIST_PAGES} pages")))
    }

    fn put_inner(&self, key: &str, data: &[u8]) -> Result<()> {
        let full = self.full_key(key)?;
        let ct = if std::path::Path::new(key).extension().is_some_and(|e| e == "json") { "application/json" } else { "application/octet-stream" };
        let resp = self.send_s3("PUT", &self.object_uri(&full), &[], Some(ct), data)?;
        if (200..=299).contains(&resp.status) { return Ok(()); }
        Err(PgError::new(SqlState::IO_ERROR, format!("S3 PUT {key} HTTP {}", resp.status)))
    }
}

impl ObjectStore for S3ObjectStore {
    fn put(&self, key: &str, data: &[u8]) -> Result<()> { self.put_inner(key, data) }
    fn put_atomic(&self, key: &str, data: &[u8]) -> Result<()> { self.put_inner(key, data) }

    fn get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let full = self.full_key(key)?;
        let resp = self.send_s3("GET", &self.object_uri(&full), &[], None, &[])?;
        match resp.status {
            404 => Ok(None),
            200..=299 => Ok(Some(resp.body)),
            code => Err(PgError::new(SqlState::IO_ERROR, format!("S3 GET {key} HTTP {code}"))),
        }
    }

    fn exists(&self, key: &str) -> Result<bool> {
        let full = self.full_key(key)?;
        let resp = self.send_s3("HEAD", &self.object_uri(&full), &[], None, &[])?;
        match resp.status {
            404 => Ok(false),
            200..=299 => Ok(true),
            code => Err(PgError::new(SqlState::IO_ERROR, format!("S3 HEAD {key} HTTP {code}"))),
        }
    }
}

/// RFC 2104 HMAC-SHA256 using `sha2::Sha256` (zero extra dependencies).
pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut k_block = [0u8; BLOCK];
    if key.len() > BLOCK { k_block[..32].copy_from_slice(&Sha256::digest(key)); } else { k_block[..key.len()].copy_from_slice(key); }
    let (mut ipad, mut opad) = ([0x36u8; BLOCK], [0x5cu8; BLOCK]);
    for i in 0..BLOCK { ipad[i] ^= k_block[i]; opad[i] ^= k_block[i]; }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_digest);
    outer.finalize().into()
}

pub(crate) struct SigV4Params<'a> {
    pub method: &'a str,
    pub canonical_uri: &'a str,
    pub canonical_query: &'a str,
    pub headers: &'a [(&'a str, &'a str)],
    pub payload_sha256: &'a str,
    pub amz_date: &'a str,
    pub region: &'a str,
    pub service: &'a str,
    pub access_key: &'a str,
    pub secret_key: &'a str,
}

/// Compute the AWS SigV4 `Authorization` header value.
pub(crate) fn sign_v4_authorization(p: &SigV4Params<'_>) -> String {
    let date = &p.amz_date[..8];
    let mut norm: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in p.headers {
        norm.insert(k.trim().to_ascii_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    let mut canonical_headers = String::new();
    for (k, v) in &norm {
        canonical_headers.push_str(k);
        canonical_headers.push(':');
        canonical_headers.push_str(v);
        canonical_headers.push('\n');
    }
    let signed_headers: String = norm.keys().map(String::as_str).collect::<Vec<_>>().join(";");
    let creq = format!("{}\n{}\n{}\n{canonical_headers}\n{signed_headers}\n{}", p.method, p.canonical_uri, p.canonical_query, p.payload_sha256);
    let scope = format!("{date}/{}/{}/aws4_request", p.region, p.service);
    let sts = format!("AWS4-HMAC-SHA256\n{}\n{scope}\n{}", p.amz_date, hex32(&sha256_bytes(creq.as_bytes())));
    let mut root_key = Vec::with_capacity(4 + p.secret_key.len());
    root_key.extend_from_slice(b"AWS4");
    root_key.extend_from_slice(p.secret_key.as_bytes());
    let k_signing = hmac_sha256(&hmac_sha256(&hmac_sha256(&hmac_sha256(&root_key, date.as_bytes()), p.region.as_bytes()), p.service.as_bytes()), b"aws4_request");
    let sig = hex32(&hmac_sha256(&k_signing, sts.as_bytes()));
    format!("AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={sig}", p.access_key)
}

fn aws_uri_encode(s: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.extend(['%', HEX[(b >> 4) as usize] as char, HEX[(b & 0x0f) as usize] as char]);
        }
    }
}

fn format_amz_date(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let (d, mo) = (doy - (153 * mp + 2) / 5 + 1, if mp < 10 { mp + 3 } else { mp - 9 });
    let yr = yoe as i64 + era * 400 + i64::from(mo <= 2);
    format!("{yr:04}{mo:02}{d:02}T{h:02}{m:02}{s:02}Z")
}

struct ListPage { keys: Vec<String>, is_truncated: bool, next_token: Option<String> }

fn parse_list_xml(xml: &str) -> Result<ListPage> {
    if !xml.contains("<ListBucketResult") || !xml.contains("</ListBucketResult>") {
        return Err(PgError::corruption("S3 ListObjectsV2 missing <ListBucketResult>"));
    }
    let (mut keys, mut pos) = (Vec::new(), 0usize);
    while let Some(rel) = xml[pos..].find("<Contents>") {
        let start = pos + rel + "<Contents>".len();
        let end = xml[start..].find("</Contents>").ok_or_else(|| PgError::corruption("unclosed <Contents>"))?;
        if let Some(raw_key) = extract_xml_tag(&xml[start..start + end], "Key")? { keys.push(unescape_xml(&raw_key)?); }
        pos = start + end + "</Contents>".len();
    }
    let is_truncated = matches!(extract_xml_tag(xml, "IsTruncated")?.as_deref(), Some("true"));
    let next_token = extract_xml_tag(xml, "NextContinuationToken")?.filter(|t| !t.is_empty()).map(|t| unescape_xml(&t)).transpose()?;
    Ok(ListPage { keys, is_truncated, next_token })
}

fn extract_xml_tag(xml: &str, tag: &str) -> Result<Option<String>> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    let Some(i) = xml.find(&open) else { return Ok(None) };
    let start = i + open.len();
    let end = xml[start..].find(&close).ok_or_else(|| PgError::corruption(format!("S3 XML unclosed <{tag}>")))?;
    Ok(Some(xml[start..start + end].to_string()))
}

fn unescape_xml(s: &str) -> Result<String> {
    let (mut out, mut rest) = (String::with_capacity(s.len()), s);
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let semi = after.find(';').ok_or_else(|| PgError::corruption("S3 XML unterminated entity"))?;
        let ent = &after[..semi];
        let ch = match ent {
            "amp" => '&', "lt" => '<', "gt" => '>', "quot" => '"', "apos" => '\'',
            num if num.starts_with('#') => {
                let (digits, radix) = num.strip_prefix("#x").map_or((&num[1..], 10), |h| (h, 16));
                let ok_digits = !digits.is_empty() && digits.bytes().all(|b| if radix == 16 { b.is_ascii_hexdigit() } else { b.is_ascii_digit() });
                let code = ok_digits.then(|| u32::from_str_radix(digits, radix).ok()).flatten();
                code.filter(|&c| c != 0).and_then(char::from_u32)
                    .ok_or_else(|| PgError::corruption(format!("S3 XML invalid numeric entity &{ent};")))?
            }
            other => return Err(PgError::corruption(format!("S3 XML unknown entity &{other};"))),
        };
        out.push(ch);
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_endpoint(raw: &str) -> Result<ParsedEndpoint> {
    parse_http_endpoint(raw, "S3")
}

/// Parse an `http://` (default port 80) or `https://` (default port 443) endpoint URL.
pub(crate) fn parse_http_endpoint(raw: &str, service: &str) -> Result<ParsedEndpoint> {
    let trimmed = raw.trim().trim_end_matches('/');
    let (is_tls, default_port, rest) = if trimmed.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        (true, 443u16, &trimmed[8..])
    } else if trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        (false, 80u16, &trimmed[7..])
    } else {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("expected http:// or https:// {service} endpoint, got {raw:?}")));
    };
    let (authority, base_path) = rest.find('/').map_or((rest, String::new()), |i| (&rest[..i], rest[i..].to_string()));
    if authority.is_empty() || authority.contains(['@', '?', '#']) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid authority in {raw:?}")));
    }
    if base_path.contains(['?', '#']) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid {service} endpoint path in {raw:?}")));
    }
    reject_ctrl_or_space(&base_path, &format!("{service} endpoint path"))?;
    let (host, port, explicit_port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, after) = inner.split_once(']').ok_or_else(|| PgError::new(SqlState::INVALID_PARAMETER_VALUE, "unclosed IPv6"))?;
        if let Some(p_s) = after.strip_prefix(':') { (h.to_string(), parse_port(p_s, raw)?, true) } else if after.is_empty() { (h.to_string(), default_port, false) } else {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid IPv6 authority in {raw:?}")));
        }
    } else if let Some((h, p_s)) = authority.rsplit_once(':') {
        (h.to_string(), parse_port(p_s, raw)?, true)
    } else { (authority.to_string(), default_port, false) };
    if host.is_empty() { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("missing host in {raw:?}"))); }
    reject_ctrl(&host, "host")?;
    let host_header = match (host.contains(':'), explicit_port) {
        (true, true) => format!("[{host}]:{port}"), (true, false) => format!("[{host}]"),
        (false, true) => format!("{host}:{port}"), (false, false) => host.clone(),
    };
    Ok(ParsedEndpoint { host, port, host_header, base_path, is_tls })
}

pub(crate) fn parse_port(s: &str, raw: &str) -> Result<u16> {
    let p = s.parse::<u16>().map_err(|_| PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid port in {raw:?}")))?;
    if p == 0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("port must be nonzero in {raw:?}"))); }
    Ok(p)
}

fn is_retryable_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::UnexpectedEof
    )
}

pub(crate) fn compute_deadline(timeout: Duration) -> Result<Instant> {
    Instant::now().checked_add(timeout)
        .ok_or_else(|| PgError::new(SqlState::INVALID_PARAMETER_VALUE, "HTTP timeout overflows Instant"))
}

pub(crate) fn sleep_backoff(deadline: Instant, attempt: usize) -> bool {
    let Some(rem) = deadline.checked_duration_since(Instant::now()) else { return false };
    if rem.is_zero() { return false; }
    std::thread::sleep(Duration::from_millis(20u64 << attempt.min(6)).min(rem));
    Instant::now() < deadline
}

pub(crate) fn resolve_with_deadline(host: &str, port: u16, deadline: Instant) -> std::io::Result<Vec<std::net::SocketAddr>> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    let rem = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::TimedOut, "S3 deadline exceeded"))?;
    let guard = DnsSlotGuard::try_acquire(&INFLIGHT_DNS)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::WouldBlock, "too many in-flight S3 DNS resolutions"))?;
    let host_owned = host.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("pgarbor-s3-dns".into()).spawn(move || {
        let _slot = guard;
        let _ = tx.send((host_owned.as_str(), port).to_socket_addrs().map(Iterator::collect::<Vec<_>>));
    })?;
    match rx.recv_timeout(rem) {
        Ok(res) => res,
        Err(_) => Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "S3 DNS resolution timed out")),
    }
}

#[path = "s3_http.rs"]
mod http;

pub(crate) use http::{send_http_once_deadline_for, HttpRequest};
#[cfg(test)]
use http::{read_chunked, read_http_response_from};

#[cfg(test)]
#[path = "s3_store_tests.rs"]
mod tests;
