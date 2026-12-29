//! Pure-Rust S3-compatible [`ObjectStore`] with zero-dependency AWS SigV4 signing (`#190`).
//!
//! Speaks HTTP/1.1 path-style S3 (`PUT`, `GET`, `HEAD`, `ListObjectsV2`) for MinIO, R2,
//! LocalStack, and HTTP proxies. Reads `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`,
//! `AWS_SESSION_TOKEN`, `AWS_REGION`, `AWS_DEFAULT_REGION`, and `AWS_ENDPOINT_URL`.
//! `https://` fails closed with SQLSTATE `0A000` (`REPL-S3-TLS`) because no TLS client is linked.
use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use pgarbor_common::{PgError, Result, SqlState};
use sha2::{Digest, Sha256};

use crate::object_store::ObjectStore;
use crate::object_store_codec::{hex32, sha256_bytes, validate_key};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_LIST_PAGES: usize = 1000;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_RETRIES: usize = 3;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 64 * 1024 * 1024;

/// Parsed `s3://bucket[/prefix]` location.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3Uri {
    pub bucket: String,
    pub prefix: String,
}

/// Returns `true` if `raw` starts with `s3://`.
pub fn is_s3_uri(raw: &str) -> bool { raw.starts_with("s3://") }

/// Parse and validate an `s3://bucket[/prefix]` URI.
pub fn parse_s3_uri(raw: &str) -> Result<S3Uri> {
    let rest = raw.strip_prefix("s3://")
        .ok_or_else(|| PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("expected s3:// URI, got {raw:?}")))?;
    let (bucket, raw_prefix) = rest.find('/').map_or((rest, ""), |i| (&rest[..i], rest[i + 1..].trim_matches('/')));
    if bucket.is_empty() || bucket.len() > 255 || bucket.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '\\')) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid S3 bucket in {raw:?}")));
    }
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
            timeout: DEFAULT_TIMEOUT, max_retries: DEFAULT_MAX_RETRIES, max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        })
    }
}

fn non_empty_env(name: &str) -> Option<String> { std::env::var(name).ok().filter(|v| !v.is_empty()) }

#[derive(Clone, Debug)]
struct ParsedEndpoint { host: String, port: u16, host_header: String, base_path: String }
struct HttpResponse { status: u16, body: Vec<u8> }

/// Pure-Rust HTTP/1.1 path-style S3 client implementing [`ObjectStore`].
#[derive(Debug)]
pub struct S3ObjectStore { cfg: S3Config, ep: ParsedEndpoint }

fn reject_ctrl(val: &str, field: &str) -> Result<()> {
    if val.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid control character in S3 {field}")));
    }
    Ok(())
}

impl S3ObjectStore {
    pub fn new(cfg: S3Config) -> Result<Self> {
        let ep = parse_endpoint(&cfg.endpoint)?;
        if cfg.bucket.is_empty() {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, "S3 bucket must not be empty"));
        }
        if !cfg.prefix.is_empty() { validate_key(&cfg.prefix)?; }
        reject_ctrl(&ep.host, "host")?;
        reject_ctrl(&cfg.region, "region")?;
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
            match send_http_once(&self.ep, method, &target, &hdrs, body, self.cfg.timeout, self.cfg.max_response_bytes) {
                Ok(resp) if (500..=599).contains(&resp.status) && attempt < self.cfg.max_retries => {
                    std::thread::sleep(Duration::from_millis(20u64 << attempt.min(6)));
                    last_err = Some(PgError::new(SqlState::IO_ERROR, format!("S3 HTTP {} on {method} {target}", resp.status)));
                }
                Ok(resp) => return Ok(resp),
                Err((e, retryable)) if retryable && attempt < self.cfg.max_retries => {
                    std::thread::sleep(Duration::from_millis(20u64 << attempt.min(6)));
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
        let ct = if key.ends_with(".json") { "application/json" } else { "application/octet-stream" };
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
    let canonical_headers: String = norm.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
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
        out.push(match &after[..semi] {
            "amp" => '&', "lt" => '<', "gt" => '>', "quot" => '"', "apos" => '\'',
            other => return Err(PgError::corruption(format!("S3 XML unknown entity &{other};"))),
        });
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_endpoint(raw: &str) -> Result<ParsedEndpoint> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        return Err(PgError::new(
            SqlState::FEATURE_NOT_SUPPORTED,
            "S3 HTTPS endpoints require a TLS client stream, which is not available in this build; use an http:// endpoint (e.g. MinIO/LocalStack) or a local TLS proxy",
        ).with_detail("pgarbor-unimplemented: REPL-S3-TLS"));
    }
    if !trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("expected http:// S3 endpoint, got {raw:?}")));
    }
    let rest = &trimmed[7..];
    let (authority, base_path) = rest.find('/').map_or((rest, String::new()), |i| (&rest[..i], rest[i..].to_string()));
    if authority.is_empty() || authority.contains(['@', '?', '#']) {
        return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid authority in {raw:?}")));
    }
    let (host, port, explicit_port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, after) = inner.split_once(']').ok_or_else(|| PgError::new(SqlState::INVALID_PARAMETER_VALUE, "unclosed IPv6"))?;
        if let Some(p_s) = after.strip_prefix(':') { (h.to_string(), parse_port(p_s, raw)?, true) } else if after.is_empty() { (h.to_string(), 80, false) } else {
            return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid IPv6 authority in {raw:?}")));
        }
    } else if let Some((h, p_s)) = authority.rsplit_once(':') {
        (h.to_string(), parse_port(p_s, raw)?, true)
    } else { (authority.to_string(), 80, false) };
    if host.is_empty() { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("missing host in {raw:?}"))); }
    reject_ctrl(&host, "host")?;
    let host_header = match (host.contains(':'), explicit_port) {
        (true, true) => format!("[{host}]:{port}"), (true, false) => format!("[{host}]"),
        (false, true) => format!("{host}:{port}"), (false, false) => host.clone(),
    };
    Ok(ParsedEndpoint { host, port, host_header, base_path })
}

fn parse_port(s: &str, raw: &str) -> Result<u16> {
    let p = s.parse::<u16>().map_err(|_| PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("invalid port in {raw:?}")))?;
    if p == 0 { return Err(PgError::new(SqlState::INVALID_PARAMETER_VALUE, format!("port must be nonzero in {raw:?}"))); }
    Ok(p)
}

fn is_retryable_io(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::UnexpectedEof
    )
}

fn io_err(ctx: &str, e: &std::io::Error) -> (PgError, bool) {
    (PgError::io(ctx, e), is_retryable_io(e))
}

struct DeadlineStream { inner: TcpStream, deadline: Instant }

impl DeadlineStream {
    fn remaining(&self) -> std::io::Result<Duration> {
        let now = Instant::now();
        if now >= self.deadline {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "S3 request deadline exceeded"));
        }
        Ok(self.deadline - now)
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.set_read_timeout(Some(self.remaining()?))?;
        self.inner.read(buf)
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.set_write_timeout(Some(self.remaining()?))?;
        self.inner.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.set_write_timeout(Some(self.remaining()?))?;
        self.inner.flush()
    }
}

fn send_http_once(
    ep: &ParsedEndpoint, method: &str, target: &str, headers: &[(String, String)], body: &[u8], timeout: Duration, max_body: usize,
) -> std::result::Result<HttpResponse, (PgError, bool)> {
    let deadline = Instant::now() + timeout;
    let addrs = (ep.host.as_str(), ep.port).to_socket_addrs().map_err(|e| io_err(&format!("resolve S3 {}", ep.host), &e))?;
    let (mut stream, mut last_err) = (None, None);
    for addr in addrs {
        let now = Instant::now();
        if now >= deadline {
            return Err((PgError::io("connect S3", &std::io::Error::new(std::io::ErrorKind::TimedOut, "S3 deadline exceeded")), true));
        }
        match TcpStream::connect_timeout(&addr, deadline - now) { Ok(s) => { stream = Some(s); break; } Err(e) => last_err = Some(e) }
    }
    let stream = stream.ok_or_else(|| io_err("connect S3", &last_err.unwrap_or_else(|| std::io::Error::other("no addr"))))?;
    let mut stream = DeadlineStream { inner: stream, deadline };
    let mut req = format!("{method} {target} HTTP/1.1\r\n");
    for (k, v) in headers { req.push_str(&format!("{k}: {v}\r\n")); }
    if !body.is_empty() || matches!(method, "PUT" | "POST") { req.push_str(&format!("content-length: {}\r\n", body.len())); }
    req.push_str("connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| io_err("write S3 headers", &e))?;
    if !body.is_empty() { stream.write_all(body).map_err(|e| io_err("write S3 body", &e))?; }
    stream.flush().map_err(|e| io_err("flush S3", &e))?;
    read_http_response(stream, method == "HEAD", max_body)
}

fn read_http_response(stream: DeadlineStream, is_head: bool, max_body: usize) -> std::result::Result<HttpResponse, (PgError, bool)> {
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let mut used = read_bounded(&mut reader, &mut line, MAX_HEADER_BYTES)?;
    if used == 0 { return Err((PgError::new(SqlState::IO_ERROR, "empty S3 HTTP response"), true)); }
    let mut parts = line.split_whitespace();
    let (ver, code_s) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let status = code_s.parse::<u16>().ok().filter(|_| matches!(ver, "HTTP/1.0" | "HTTP/1.1"))
        .ok_or_else(|| (PgError::new(SqlState::IO_ERROR, format!("bad S3 status line: {line:?}")), false))?;
    let (mut chunked, mut content_len) = (false, None);
    loop {
        let mut h = String::new();
        let hlen = read_bounded(&mut reader, &mut h, MAX_HEADER_BYTES - used)?;
        if hlen == 0 { return Err((PgError::new(SqlState::IO_ERROR, "truncated S3 headers"), true)); }
        used += hlen;
        let t = h.trim_end_matches(['\r', '\n']);
        if t.is_empty() { break; }
        let (k, v) = t.split_once(':').ok_or_else(|| (PgError::new(SqlState::IO_ERROR, "malformed S3 header"), false))?;
        if k.trim().eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked") { chunked = true; }
        else if k.trim().eq_ignore_ascii_case("content-length") {
            content_len = Some(v.trim().parse::<usize>().map_err(|_| (PgError::new(SqlState::IO_ERROR, "bad Content-Length"), false))?);
        }
    }
    let body = if is_head || matches!(status, 204 | 304) { Vec::new() }
    else if chunked { read_chunked(&mut reader, max_body)? }
    else if let Some(cl) = content_len {
        if cl > max_body { return Err((PgError::new(SqlState::IO_ERROR, format!("S3 body {cl} exceeds cap {max_body}")), false)); }
        let mut buf = Vec::with_capacity(cl.min(READ_CHUNK_BYTES));
        let (mut scratch, mut rem) = ([0u8; READ_CHUNK_BYTES], cl);
        while rem > 0 {
            let want = rem.min(READ_CHUNK_BYTES);
            let n = reader.read(&mut scratch[..want]).map_err(|e| io_err("read S3 body", &e))?;
            if n == 0 { return Err((PgError::io("read S3 body", &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated S3 body")), true)); }
            buf.extend_from_slice(&scratch[..n]);
            rem -= n;
        }
        buf
    } else {
        let mut buf = Vec::new();
        reader.take((max_body as u64).saturating_add(1)).read_to_end(&mut buf).map_err(|e| io_err("read S3 body", &e))?;
        if buf.len() > max_body { return Err((PgError::new(SqlState::IO_ERROR, "S3 body exceeds cap"), false)); }
        buf
    };
    Ok(HttpResponse { status, body })
}

fn read_bounded(r: &mut impl BufRead, out: &mut String, cap: usize) -> std::result::Result<usize, (PgError, bool)> {
    let mut raw = Vec::new();
    let n = r.by_ref().take((cap as u64).saturating_add(1)).read_until(b'\n', &mut raw).map_err(|e| io_err("read S3 line", &e))?;
    if n > cap { return Err((PgError::new(SqlState::IO_ERROR, "S3 headers exceed cap"), false)); }
    out.push_str(std::str::from_utf8(&raw).map_err(|_| (PgError::new(SqlState::IO_ERROR, "bad S3 header UTF-8"), false))?);
    Ok(n)
}

fn read_chunked(r: &mut impl BufRead, max_body: usize) -> std::result::Result<Vec<u8>, (PgError, bool)> {
    let mut out = Vec::new();
    loop {
        let mut sz_line = String::new();
        if read_bounded(r, &mut sz_line, 4096)? == 0 { return Err((PgError::new(SqlState::IO_ERROR, "truncated S3 chunk"), true)); }
        let sz = usize::from_str_radix(sz_line.trim().split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| (PgError::new(SqlState::IO_ERROR, "bad S3 chunk size"), false))?;
        if sz == 0 {
            let mut trailer = String::new();
            let n = read_bounded(r, &mut trailer, 4096)?;
            if n == 0 || !trailer.ends_with("\r\n") {
                return Err((PgError::new(SqlState::IO_ERROR, "missing CRLF after final S3 chunk"), false));
            }
            break;
        }
        if out.len().saturating_add(sz) > max_body { return Err((PgError::new(SqlState::IO_ERROR, "S3 chunked body exceeds cap"), false)); }
        let off = out.len();
        out.resize(off + sz, 0);
        r.read_exact(&mut out[off..]).map_err(|e| io_err("read S3 chunk", &e))?;
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf).map_err(|e| io_err("read S3 CRLF", &e))?;
        if crlf != *b"\r\n" {
            return Err((PgError::new(SqlState::IO_ERROR, "missing CRLF after S3 chunk"), false));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_store::{restore_to, sync_database, verify_store};
    use pgarbor::{Database, OpenOptions, SessionOptions};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    #[test]
    fn aws_sigv4_official_test_vectors() {
        let empty = hex32(&sha256_bytes(b""));
        let a1 = sign_v4_authorization(&SigV4Params {
            method: "GET", canonical_uri: "/", canonical_query: "",
            headers: &[("Host", "example.amazonaws.com"), ("X-Amz-Date", "20150830T123600Z")],
            payload_sha256: &empty, amz_date: "20150830T123600Z", region: "us-east-1", service: "service",
            access_key: "AKIDEXAMPLE", secret_key: "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        });
        assert!(a1.contains("Signature=5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"), "a1={a1}");
        let a2 = sign_v4_authorization(&SigV4Params {
            method: "GET", canonical_uri: "/test.txt", canonical_query: "",
            headers: &[("Host", "examplebucket.s3.amazonaws.com"), ("Range", "bytes=0-9"), ("x-amz-content-sha256", &empty), ("x-amz-date", "20130524T000000Z")],
            payload_sha256: &empty, amz_date: "20130524T000000Z", region: "us-east-1", service: "s3",
            access_key: "AKIAIOSFODNN7EXAMPLE", secret_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
        });
        assert!(a2.contains("Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"), "a2={a2}");
    }

    #[test]
    fn uri_validation_tls_fail_closed_and_debug_redaction() {
        assert_eq!(parse_s3_uri("s3://my-bucket/a/b/").expect("ok"), S3Uri { bucket: "my-bucket".into(), prefix: "a/b".into() });
        assert!(parse_s3_uri("https://bad").is_err() && parse_s3_uri("s3://bucket/../escape").is_err());
        let mut cfg = S3Config::from_uri_and_env("s3://b/p", Some("https://s3.example.com"), Some("us-west-2")).expect("cfg");
        cfg.access_key_id = Some("AKIA".into());
        cfg.secret_access_key = Some("SUPERSECRET".into());
        cfg.session_token = Some("TOK123".into());
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("SUPERSECRET") && !dbg.contains("TOK123"));
        assert!(dbg.contains("[REDACTED]"));
        let err = S3ObjectStore::new(cfg).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.detail.as_deref().unwrap_or("").contains("REPL-S3-TLS"));
        let upper = S3Config::from_uri_and_env("s3://b/p", Some("HTTPS://s3.example.com"), Some("us-west-2")).expect("cfg");
        let err = S3ObjectStore::new(upper).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
        assert!(err.detail.as_deref().unwrap_or("").contains("REPL-S3-TLS"));
        assert!(parse_endpoint("http://user:pw@127.0.0.1:9000").is_err());
        assert!(parse_endpoint("http://127.0.0.1:9000?x=1").is_err());
        assert!(parse_endpoint("http://127.0.0.1:9000#frag").is_err());
        let mut bad_tok = S3Config::from_uri_and_env("s3://b/p", Some("HTTP://127.0.0.1:9000"), Some("us-east-1")).unwrap();
        bad_tok.session_token = Some("tok\r\nX-Injected: 1".into());
        assert!(S3ObjectStore::new(bad_tok).is_err());
        let mut zero_to = S3Config::from_uri_and_env("s3://b/p", Some("http://127.0.0.1:9000"), Some("us-east-1")).unwrap();
        zero_to.timeout = Duration::ZERO;
        assert!(S3ObjectStore::new(zero_to).is_err());
        let mut bad_chunk = std::io::Cursor::new(b"5\r\nhelloXX0\r\n\r\n".as_slice());
        assert!(read_chunked(&mut bad_chunk, 64).is_err());
    }

    #[test]
    fn strict_xml_list_parsing() {
        let p = parse_list_xml("<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>pfx/a&amp;b</Key></Contents><Contents><Key>pfx/c</Key></Contents></ListBucketResult>").expect("ok");
        assert_eq!(p.keys, vec!["pfx/a&b", "pfx/c"]);
        assert!(parse_list_xml("<ListBucketResult><Contents><Key>oops</Contents></ListBucketResult>").is_err());
    }

    fn spawn_mock_s3(fail_503: Arc<AtomicUsize>) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let objs: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
        let auth_seen = Arc::new(Mutex::new(Vec::new()));
        let auth_bg = auth_seen.clone();
        std::thread::spawn(move || {
            for conn in listener.incoming().flatten() {
                let mut r = BufReader::new(conn.try_clone().expect("clone"));
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 { continue; }
                let mut parts = line.split_whitespace();
                let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
                let mut cl = 0usize;
                loop {
                    let mut h = String::new();
                    if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" { break; }
                    if let Some((k, v)) = h.trim_end().split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") { cl = v.trim().parse().unwrap_or(0); }
                        if k.eq_ignore_ascii_case("authorization") { auth_bg.lock().unwrap().push(v.trim().to_string()); }
                    }
                }
                let mut body = vec![0u8; cl];
                if cl > 0 { let _ = r.read_exact(&mut body); }
                let mut w = conn;
                if fail_503.load(Ordering::Relaxed) > 0 {
                    fail_503.fetch_sub(1, Ordering::Relaxed);
                    let _ = w.write_all(b"HTTP/1.1 503 SlowDown\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue;
                }
                let (path, query) = target.split_once('?').unwrap_or((&target, ""));
                if method == "GET" && query.contains("list-type=2") {
                    let pfx = query.split('&').find_map(|kv| kv.strip_prefix("prefix=")).unwrap_or("").replace("%2F", "/");
                    let bucket_pfx = format!("{path}/");
                    let mut xml = String::from("<ListBucketResult><IsTruncated>false</IsTruncated>");
                    for k in objs.lock().unwrap().keys() {
                        if let Some(rel) = k.strip_prefix(&bucket_pfx) && rel.starts_with(&pfx) {
                            xml.push_str(&format!("<Contents><Key>{rel}</Key></Contents>"));
                        }
                    }
                    xml.push_str("</ListBucketResult>");
                    let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}", xml.len()).as_bytes());
                } else if method == "PUT" {
                    objs.lock().unwrap().insert(path.to_string(), body);
                    let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                } else if method == "HEAD" || method == "GET" {
                    match objs.lock().unwrap().get(path) {
                        Some(b) => {
                            let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes());
                            if method == "GET" { let _ = w.write_all(b); }
                        }
                        None => { let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); }
                    }
                }
            }
        });
        (format!("http://{addr}"), auth_seen)
    }

    #[test]
    fn end_to_end_sync_verify_list_restore_over_mock_s3() {
        let (endpoint, auth_seen) = spawn_mock_s3(Arc::new(AtomicUsize::new(1)));
        let store = S3ObjectStore::new(S3Config {
            bucket: "pgarbor-test".into(), prefix: "db1".into(), endpoint, region: "us-east-1".into(),
            access_key_id: Some("AKIDTEST".into()), secret_access_key: Some("SECRETTEST".into()),
            session_token: Some("SESSIONTOK".into()), timeout: Duration::from_secs(5),
            max_retries: 2, max_response_bytes: 16 * 1024 * 1024,
        }).expect("store");
        let dir = tempfile::tempdir().expect("tempdir");
        let (db_path, restored) = (dir.path().join("src.pga"), dir.path().join("restored.pga"));
        let db = Database::create(&db_path, OpenOptions::default()).expect("create");
        db.session("main", SessionOptions::default()).expect("s")
            .simple_query("CREATE TABLE items (id int primary key, v text); INSERT INTO items VALUES (1, 'alpha'), (2, 'beta')").expect("q");
        let r1 = sync_database(&store, &db).expect("sync1");
        assert!(r1.committed && verify_store(&store).expect("verify").segments_verified == 1);
        assert!(store.list_prefix("").expect("list").iter().any(|k| k == "manifest.json"));
        assert_eq!(restore_to(&store, &restored, None).expect("restore").commit_seq, r1.commit_seq);
        assert!(auth_seen.lock().unwrap().iter().all(|a| a.starts_with("AWS4-HMAC-SHA256 ") && a.contains("x-amz-security-token")));
        drop(db);
        let rdb = Database::open(&restored, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open");
        let out = rdb.session("main", SessionOptions::default()).expect("s").simple_query("SELECT count(*) FROM items").expect("q");
        assert!(format!("{out:?}").contains("2"));
    }
}
