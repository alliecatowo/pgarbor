//! Pure-Rust HTTP/1.1 [`RangeReader`] implementation for [`super::RangeVfs`].
//!
//! Opens remote read-only `.pga` containers over HTTP `Range` requests with zero external HTTP
//! dependencies. Performs `HEAD` for `Content-Length` and `ETag`, then attaches `If-Match: <etag>`
//! to every `Range: bytes=start-end` fetch so a concurrently overwritten object fails cleanly with
//! `412 Precondition Failed` rather than mixing blocks from two versions.
//! `https://` URLs fail closed cleanly because no TLS client stream is linked in this crate.
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::range_vfs::RangeReader;

const HTTP_RANGE_DEVICE_ID: u64 = 0x4854_5450_524E_4745; // "HTTPRNGE"
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const READ_CHUNK_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_MAX_RETRIES: usize = 2;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const MAX_INFLIGHT_DNS: usize = 16;
#[cfg(not(target_arch = "wasm32"))]
static INFLIGHT_DNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(not(target_arch = "wasm32"))]
struct DnsSlotGuard<'a>(&'a std::sync::atomic::AtomicUsize);
#[cfg(not(target_arch = "wasm32"))]
impl<'a> DnsSlotGuard<'a> {
    fn try_acquire(counter: &'a std::sync::atomic::AtomicUsize) -> Option<Self> {
        use std::sync::atomic::Ordering;
        counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| (n < MAX_INFLIGHT_DNS).then_some(n + 1)).ok().map(|_| Self(counter))
    }
}
#[cfg(not(target_arch = "wasm32"))]
impl Drop for DnsSlotGuard<'_> {
    fn drop(&mut self) { self.0.fetch_sub(1, std::sync::atomic::Ordering::AcqRel); }
}

/// Configuration for [`HttpRangeReader`].
#[derive(Clone, Debug)]
pub struct HttpRangeConfig {
    pub base_url: String,
    pub timeout: Duration,
    pub max_retries: usize,
    pub max_response_bytes: usize,
    pub extra_headers: Vec<(String, String)>,
}

impl HttpRangeConfig {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into(), timeout: DEFAULT_TIMEOUT, max_retries: DEFAULT_MAX_RETRIES, max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES, extra_headers: Vec::new() }
    }
}

#[derive(Clone, Debug)]
struct ParsedEndpoint { host: String, port: u16, host_header: String, base_path: String }
#[derive(Clone, Debug)]
struct CachedMeta { len: u64, etag: Option<String>, resource_id: (u64, u64) }
struct HttpResponse { status: u16, headers: Vec<(String, String)>, body: Vec<u8> }
impl HttpResponse {
    fn header(&self, name: &str) -> Option<&str> { self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()) }
}

/// HTTP/1.1 byte-range reader backing [`super::RangeVfs`] for read-only remote `.pga` files.
#[derive(Debug)]
pub struct HttpRangeReader {
    endpoint: ParsedEndpoint,
    timeout: Duration,
    max_retries: usize,
    max_response_bytes: usize,
    extra_headers: Vec<(String, String)>,
    meta_cache: Mutex<HashMap<PathBuf, CachedMeta>>,
}

impl HttpRangeReader {
    pub fn new(base_url: impl Into<String>) -> io::Result<Self> {
        Self::with_config(HttpRangeConfig::new(base_url))
    }

    pub fn with_config(cfg: HttpRangeConfig) -> io::Result<Self> {
        let endpoint = parse_http_url(&cfg.base_url)?;
        if cfg.timeout.is_zero() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "timeout must be > 0"));
        }
        if cfg.max_response_bytes == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "max_response_bytes must be > 0"));
        }
        for (k, v) in &cfg.extra_headers {
            if k.is_empty() || k.contains(':')
                || k.chars().any(|c| c.is_control() || c.is_whitespace())
                || v.chars().any(char::is_control)
            {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid header {k:?}")));
            }
        }
        Ok(Self {
            endpoint,
            timeout: cfg.timeout,
            max_retries: cfg.max_retries,
            max_response_bytes: cfg.max_response_bytes,
            extra_headers: cfg.extra_headers,
            meta_cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn base_path(&self) -> &str { &self.endpoint.base_path }

    pub fn cached_etag(&self, path: &Path) -> io::Result<Option<String>> {
        let guard = self.meta_cache.lock().map_err(|_| io::Error::other("meta cache poisoned"))?;
        Ok(guard.get(path).and_then(|m| m.etag.clone()))
    }

    fn request_target(&self, path: &Path) -> io::Result<String> {
        let mut out = String::new();
        for seg in self.endpoint.base_path.trim_matches('/').split('/').filter(|s| !s.is_empty()) {
            if matches!(seg, "." | "..") {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid path segment {seg:?}")));
            }
            out.push('/');
            percent_encode_segment(seg, &mut out);
        }
        for seg in path.to_string_lossy().split('/').filter(|s| !s.is_empty()) {
            if matches!(seg, "." | "..") {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("invalid path segment {seg:?}")));
            }
            out.push('/');
            percent_encode_segment(seg, &mut out);
        }
        if out.is_empty() { out.push('/'); }
        Ok(out)
    }

    fn send_with_retries(&self, method: &str, target: &str, headers: &[(&str, &str)]) -> io::Result<HttpResponse> {
        let deadline = compute_deadline(self.timeout)?;
        let mut last_err = None;
        for attempt in 0..=self.max_retries {
            match self.send_once(method, target, headers, deadline) {
                Ok(resp) if (500..=599).contains(&resp.status) && attempt < self.max_retries => {
                    let err = io::Error::other(format!("HTTP {} from {method} {target}", resp.status));
                    if !sleep_backoff(deadline, attempt) { return Err(err); }
                    last_err = Some(err);
                }
                Ok(resp) => return Ok(resp),
                Err(e) if attempt < self.max_retries && is_retryable_io(&e) => {
                    if !sleep_backoff(deadline, attempt) { return Err(e); }
                    last_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::other("HTTP request exhausted retries")))
    }

    fn send_once(&self, method: &str, target: &str, headers: &[(&str, &str)], deadline: Instant) -> io::Result<HttpResponse> {
        let addrs = resolve_with_deadline(&self.endpoint.host, self.endpoint.port, deadline)?;
        let (mut stream, mut connect_err) = (None, None);
        for addr in addrs {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP request deadline exceeded"));
            }
            match TcpStream::connect_timeout(&addr, deadline - now) {
                Ok(s) => { stream = Some(s); break; }
                Err(e) => connect_err = Some(e),
            }
        }
        let stream = stream.ok_or_else(|| {
            connect_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotConnected, "no resolved address"))
        })?;
        let mut stream = DeadlineStream { inner: stream, deadline };
        let mut req = format!("{method} {target} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n", self.endpoint.host_header);
        for (k, v) in headers.iter().copied().chain(self.extra_headers.iter().map(|(k, v)| (k.as_str(), v.as_str()))) {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        stream.write_all(req.as_bytes())?;
        stream.flush()?;
        read_http_response(stream, method.eq_ignore_ascii_case("HEAD"), self.max_response_bytes)
    }

    fn fetch_or_cached_meta(&self, path: &Path) -> io::Result<CachedMeta> {
        if let Some(m) = self.meta_cache.lock().map_err(|_| io::Error::other("meta cache poisoned"))?.get(path) {
            return Ok(m.clone());
        }
        let target = self.request_target(path)?;
        let resp = self.send_with_retries("HEAD", &target, &[])?;
        match resp.status {
            404 => return Err(io::Error::new(io::ErrorKind::NotFound, format!("HTTP 404 for {target}"))),
            200..=299 => {}
            code => return Err(io::Error::other(format!("HTTP {code} from HEAD {target}"))),
        }
        let len_str = resp.header("Content-Length")
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("HEAD {target} missing Content-Length")))?;
        let len = len_str.trim().parse::<u64>()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("invalid Content-Length {len_str:?}")))?;
        let etag = resp.header("ETag").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let resource_id = (HTTP_RANGE_DEVICE_ID, fnv1a64_pair(etag.as_deref().unwrap_or(&target).as_bytes(), len));
        let meta = CachedMeta { len, etag, resource_id };
        self.meta_cache.lock().map_err(|_| io::Error::other("meta cache poisoned"))?.insert(path.to_path_buf(), meta.clone());
        Ok(meta)
    }
}

impl RangeReader for HttpRangeReader {
    fn content_length(&self, path: &Path) -> io::Result<u64> {
        Ok(self.fetch_or_cached_meta(path)?.len)
    }

    fn resource_id(&self, path: &Path) -> io::Result<(u64, u64)> {
        Ok(self.fetch_or_cached_meta(path)?.resource_id)
    }

    fn read_range(&self, path: &Path, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        if len == 0 { return Ok(Vec::new()); }
        let meta = self.fetch_or_cached_meta(path)?;
        if offset >= meta.len { return Ok(Vec::new()); }
        let end = offset.saturating_add(len as u64 - 1).min(meta.len - 1);
        let range_val = format!("bytes={offset}-{end}");
        let mut hdrs = vec![("Range", range_val.as_str())];
        if let Some(etag) = meta.etag.as_deref() {
            hdrs.push(("If-Match", etag));
        }
        let target = self.request_target(path)?;
        let resp = self.send_with_retries("GET", &target, &hdrs)?;
        match resp.status {
            412 => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("HTTP 412 Precondition Failed: object ETag changed for \"{}\" (refusing to mix versions)", path.display()),
            )),
            404 => Err(io::Error::new(io::ErrorKind::NotFound, format!("HTTP 404 for {target}"))),
            416 => Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("HTTP 416 for {target} ({range_val})"))),
            206 => {
                verify_etag(meta.etag.as_deref(), resp.header("ETag"), false, path, 206)?;
                let cr = resp.header("Content-Range")
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("HTTP 206 missing Content-Range for {target}")))?;
                let (cr_start, cr_end) = validate_content_range(cr, offset, meta.len)?;
                let max_expected = (end - offset + 1) as usize;
                let expected_len = usize::try_from(cr_end - cr_start + 1)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Content-Range span overflow"))?;
                if expected_len > max_expected || resp.body.len() != expected_len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("HTTP 206 body length {} != Content-Range length {expected_len}", resp.body.len()),
                    ));
                }
                Ok(resp.body)
            }
            200 => {
                verify_etag(meta.etag.as_deref(), resp.header("ETag"), true, path, 200)?;
                if resp.body.len() as u64 != meta.len {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("HTTP 200 body length {} != expected length {}", resp.body.len(), meta.len),
                    ));
                }
                let start = usize::try_from(offset).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "range offset overflow"))?;
                if start >= resp.body.len() { return Ok(Vec::new()); }
                Ok(resp.body[start..start.saturating_add(len).min(resp.body.len())].to_vec())
            }
            code => Err(io::Error::other(format!("HTTP {code} from GET {target} ({range_val})"))),
        }
    }
}

fn verify_etag(expected: Option<&str>, actual: Option<&str>, require_present: bool, path: &Path, status: u16) -> io::Result<()> {
    if let Some(exp) = expected {
        match actual.map(str::trim).filter(|s| !s.is_empty()) {
            Some(act) if act == exp => Ok(()),
            Some(_) => Err(io::Error::new(io::ErrorKind::InvalidData, format!("ETag changed on HTTP {status} for \"{}\"", path.display()))),
            None if require_present => Err(io::Error::new(io::ErrorKind::InvalidData, format!("HTTP {status} missing ETag for \"{}\"", path.display()))),
            None => Ok(()),
        }
    } else {
        Ok(())
    }
}

struct DeadlineStream { inner: TcpStream, deadline: Instant }

impl DeadlineStream {
    fn remaining(&self) -> io::Result<Duration> {
        let now = Instant::now();
        if now >= self.deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "HTTP request deadline exceeded"));
        }
        Ok(self.deadline - now)
    }
}

fn compute_deadline(timeout: Duration) -> io::Result<Instant> {
    Instant::now().checked_add(timeout)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout overflows Instant"))
}

fn sleep_backoff(deadline: Instant, attempt: usize) -> bool {
    let Some(rem) = deadline.checked_duration_since(Instant::now()) else { return false };
    if rem.is_zero() { return false; }
    std::thread::sleep(Duration::from_millis(20u64 << attempt.min(6)).min(rem));
    Instant::now() < deadline
}

fn resolve_with_deadline(host: &str, port: u16, deadline: Instant) -> io::Result<Vec<std::net::SocketAddr>> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        return Ok(vec![std::net::SocketAddr::new(ip, port)]);
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = deadline;
        (host, port).to_socket_addrs().map(Iterator::collect)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let rem = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
            .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "HTTP request deadline exceeded"))?;
        let guard = DnsSlotGuard::try_acquire(&INFLIGHT_DNS)
            .ok_or_else(|| io::Error::new(io::ErrorKind::WouldBlock, "too many in-flight DNS resolutions"))?;
        let host_owned = host.to_string();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new().name("pgarbor-http-dns".into()).spawn(move || {
            let _slot = guard;
            let _ = tx.send((host_owned.as_str(), port).to_socket_addrs().map(Iterator::collect::<Vec<_>>));
        })?;
        match rx.recv_timeout(rem) {
            Ok(res) => res,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "DNS resolution timed out")),
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop { self.inner.set_read_timeout(Some(self.remaining()?))?; match self.inner.read(buf) { Err(e) if e.kind() == io::ErrorKind::Interrupted => continue, other => return other } }
    }
}
impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop { self.inner.set_write_timeout(Some(self.remaining()?))?; match self.inner.write(buf) { Err(e) if e.kind() == io::ErrorKind::Interrupted => continue, other => return other } }
    }
    fn flush(&mut self) -> io::Result<()> {
        loop { self.inner.set_write_timeout(Some(self.remaining()?))?; match self.inner.flush() { Err(e) if e.kind() == io::ErrorKind::Interrupted => continue, other => return other } }
    }
}

fn inv_data(msg: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, msg.into()) }
fn inv_input(msg: impl Into<String>) -> io::Error { io::Error::new(io::ErrorKind::InvalidInput, msg.into()) }

fn parse_http_url(raw: &str) -> io::Result<ParsedEndpoint> {
    let trimmed = raw.trim();
    if trimmed.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("https://")) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "https:// endpoints require a TLS client stream; use http:// or a local TLS proxy"));
    }
    if !trimmed.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("http://")) {
        return Err(inv_input(format!("expected http:// URL, got {trimmed:?}")));
    }
    let rest = &trimmed[7..];
    let (authority, base_path) = rest.find('/').map_or((rest, "/".to_string()), |i| (&rest[..i], rest[i..].to_string()));
    if authority.is_empty() || authority.contains(['@', '?', '#']) {
        return Err(inv_input(format!("invalid authority in {trimmed:?}")));
    }
    let (host, port, explicit_port) = if let Some(inner) = authority.strip_prefix('[') {
        let (h, after) = inner.split_once(']').ok_or_else(|| inv_input(format!("unclosed IPv6 host in {trimmed:?}")))?;
        match after {
            "" => (h.to_string(), 80, false),
            s if s.starts_with(':') => (h.to_string(), parse_port(&s[1..], trimmed)?, true),
            _ => return Err(inv_input(format!("invalid IPv6 authority in {trimmed:?}"))),
        }
    } else if let Some((h, p_str)) = authority.rsplit_once(':') {
        (h.to_string(), parse_port(p_str, trimmed)?, true)
    } else { (authority.to_string(), 80, false) };
    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(inv_input(format!("invalid host in {trimmed:?}")));
    }
    let host_header = match (host.contains(':'), explicit_port) {
        (true, true) => format!("[{host}]:{port}"), (true, false) => format!("[{host}]"),
        (false, true) => format!("{host}:{port}"), (false, false) => host.clone(),
    };
    Ok(ParsedEndpoint { host, port, host_header, base_path })
}

fn parse_port(port_str: &str, url: &str) -> io::Result<u16> {
    let p = port_str.parse::<u16>().map_err(|_| inv_input(format!("invalid port in {url:?}")))?;
    if p == 0 { return Err(inv_input(format!("port must be nonzero in {url:?}"))); }
    Ok(p)
}

fn percent_encode_segment(seg: &str, out: &mut String) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for b in seg.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') { out.push(b as char); }
        else { out.extend(['%', HEX[(b >> 4) as usize] as char, HEX[(b & 0x0f) as usize] as char]); }
    }
}

fn validate_content_range(header: &str, expected_start: u64, expected_total: u64) -> io::Result<(u64, u64)> {
    let parse_strict = |s: &str, label: &str| -> io::Result<u64> {
        (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse::<u64>().ok()).flatten()
            .ok_or_else(|| inv_data(format!("bad Content-Range {label}: {header:?}")))
    };
    let (range_part, total_part) = header.trim().strip_prefix("bytes ").and_then(|s| s.split_once('/'))
        .ok_or_else(|| inv_data(format!("malformed Content-Range: {header:?}")))?;
    let (start_s, end_s) = range_part.split_once('-').ok_or_else(|| inv_data(format!("malformed Content-Range span: {header:?}")))?;
    let (start, end) = (parse_strict(start_s, "start")?, parse_strict(end_s, "end")?);
    if start != expected_start { return Err(inv_data(format!("Content-Range start {start} != {expected_start}"))); }
    let total = if total_part != "*" {
        let t = parse_strict(total_part, "total")?;
        if t != expected_total { return Err(inv_data(format!("Content-Range total {t} != {expected_total}"))); }
        t
    } else { expected_total };
    if end < start || end >= total { return Err(inv_data(format!("invalid Content-Range span {start}-{end}/{total}"))); }
    Ok((start, end))
}

fn read_http_response(stream: DeadlineStream, is_head: bool, max_body: usize) -> io::Result<HttpResponse> {
    let mut reader = BufReader::new(stream);
    read_http_response_from(&mut reader, is_head, max_body)
}

fn read_http_response_from(reader: &mut impl BufRead, is_head: bool, max_body: usize) -> io::Result<HttpResponse> {
    let (status, headers, chunked, content_len) = {
        let mut interim = 0usize;
        let mut headers = Vec::new();
        loop {
            let mut status_line = String::new();
            let mut used = read_bounded_line(reader, &mut status_line, MAX_HEADER_BYTES)?;
            if used == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty HTTP response")); }
            let mut parts = status_line.split_whitespace();
            let (ver, code_s) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            let status = (matches!(ver, "HTTP/1.0" | "HTTP/1.1") && code_s.len() == 3 && code_s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| code_s.parse::<u16>().ok()).flatten()
                .ok_or_else(|| inv_data(format!("bad HTTP status line: {status_line:?}")))?;
            headers.clear();
            let (mut chunked, mut content_len) = (false, None::<usize>);
            loop {
                let mut line = String::new();
                let len = read_bounded_line(reader, &mut line, MAX_HEADER_BYTES - used)?;
                if len == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated HTTP headers")); }
                used += len;
                let t = line.trim_end_matches(['\r', '\n']);
                if t.is_empty() { break; }
                let (k, v) = t.split_once(':').ok_or_else(|| inv_data("malformed HTTP header"))?;
                let (kn, vn) = (k.trim(), v.trim());
                if kn.eq_ignore_ascii_case("Transfer-Encoding") {
                    if chunked || !vn.eq_ignore_ascii_case("chunked") { return Err(inv_data("unsupported or duplicate Transfer-Encoding")); }
                    chunked = true;
                } else if kn.eq_ignore_ascii_case("Content-Length") {
                    if content_len.is_some() || vn.is_empty() || !vn.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(inv_data(format!("duplicate or invalid Content-Length: {vn:?}")));
                    }
                    content_len = Some(vn.parse::<usize>().map_err(|_| inv_data(format!("invalid Content-Length: {vn:?}")))?);
                }
                headers.push((kn.to_string(), vn.to_string()));
            }
            if chunked && content_len.is_some() { return Err(inv_data("conflicting Transfer-Encoding and Content-Length")); }
            if (100..200).contains(&status) && status != 101 {
                interim += 1;
                if interim > MAX_INTERIM_RESPONSES { return Err(inv_data("too many 1xx interim HTTP responses")); }
                continue;
            }
            if status == 101 { return Err(inv_data("unexpected HTTP 101 Switching Protocols")); }
            break (status, headers, chunked, content_len);
        }
    };
    let body = if is_head || matches!(status, 204 | 304) {
        Vec::new()
    } else if chunked {
        read_chunked_body(reader, max_body)?
    } else if let Some(cl) = content_len {
        if cl > max_body {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("Content-Length {cl} exceeds cap {max_body}")));
        }
        let mut buf = Vec::with_capacity(cl.min(READ_CHUNK_BYTES));
        let (mut scratch, mut rem) = (vec![0u8; READ_CHUNK_BYTES], cl);
        while rem > 0 {
            let want = rem.min(READ_CHUNK_BYTES);
            let n = reader.read(&mut scratch[..want])?;
            if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated HTTP body")); }
            buf.extend_from_slice(&scratch[..n]);
            rem -= n;
        }
        buf
    } else {
        let mut buf = Vec::new();
        reader.take((max_body as u64).saturating_add(1)).read_to_end(&mut buf)?;
        if buf.len() > max_body {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("response exceeds cap {max_body}")));
        }
        buf
    };
    Ok(HttpResponse { status, headers, body })
}

fn read_bounded_line(reader: &mut impl BufRead, out: &mut String, max_bytes: usize) -> io::Result<usize> {
    let mut raw = Vec::new();
    let n = reader.by_ref().take((max_bytes as u64).saturating_add(1)).read_until(b'\n', &mut raw)?;
    if n > max_bytes { return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP headers exceed size cap")); }
    out.push_str(std::str::from_utf8(&raw).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad header UTF-8"))?);
    Ok(n)
}

fn read_chunked_body(reader: &mut impl BufRead, max_body: usize) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut scratch = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let mut sz_line = String::new();
        if read_bounded_line(reader, &mut sz_line, 4096)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk size"));
        }
        if !sz_line.ends_with("\r\n") {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "missing CRLF in chunk size line"));
        }
        let hex = sz_line.trim_end_matches("\r\n").split(';').next().unwrap_or("").trim();
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("invalid chunk size {hex:?}")));
        }
        let size = usize::from_str_radix(hex, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, format!("invalid chunk size {hex:?}")))?;
        if size == 0 {
            let mut trailer_used = 0usize;
            loop {
                let mut trailer = String::new();
                let n = read_bounded_line(reader, &mut trailer, MAX_HEADER_BYTES - trailer_used)?;
                if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk trailer")); }
                if !trailer.ends_with("\r\n") { return Err(io::Error::new(io::ErrorKind::InvalidData, "missing CRLF in chunk trailer")); }
                trailer_used += n;
                if trailer == "\r\n" { break; }
            }
            break;
        }
        if out.len().checked_add(size).is_none_or(|t| t > max_body) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, format!("chunked body exceeds cap {max_body}")));
        }
        let mut rem = size;
        while rem > 0 {
            let want = rem.min(READ_CHUNK_BYTES);
            let n = reader.read(&mut scratch[..want])?;
            if n == 0 { return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk data")); }
            out.extend_from_slice(&scratch[..n]);
            rem -= n;
        }
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf)?;
        if crlf != *b"\r\n" { return Err(io::Error::new(io::ErrorKind::InvalidData, "missing CRLF after chunk")); }
    }
    Ok(out)
}

fn is_retryable_io(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::ConnectionReset | io::ErrorKind::UnexpectedEof)
}

fn fnv1a64_pair(bytes: &[u8], len: u64) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in bytes.iter().copied().chain(len.to_le_bytes()) {
        h = (h ^ b as u64).wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
#[path = "http_range_tests.rs"]
mod tests;
