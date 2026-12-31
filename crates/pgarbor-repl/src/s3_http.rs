//! HTTP/HTTPS 1.1 deadline stream, response parser, and chunked decoder shared by `s3_store` and `oci_store`.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::time::{Duration, Instant};

use pgarbor_common::{PgError, SqlState};
use pgarbor_wire::tls_client::{connect_tls_tcp, TlsStream};

use super::{is_retryable_io, resolve_with_deadline, HttpResponse, ParsedEndpoint};

const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_INTERIM_RESPONSES: usize = 8;
const READ_CHUNK_BYTES: usize = 64 * 1024;

fn io_err(ctx: &str, e: &std::io::Error) -> (PgError, bool) {
    (PgError::io(ctx, e), is_retryable_io(e))
}

enum DeadlineStreamKind {
    Plain(TcpStream),
    Tls(Box<TlsStream>),
}

struct DeadlineStream {
    inner: DeadlineStreamKind,
    deadline: Instant,
    service: &'static str,
}

impl DeadlineStream {
    fn remaining(&self) -> std::io::Result<Duration> {
        let now = Instant::now();
        if now >= self.deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("{} request deadline exceeded", self.service),
            ));
        }
        Ok(self.deadline - now)
    }

    fn apply_timeout(&mut self) -> std::io::Result<()> {
        let rem = self.remaining()?;
        match &self.inner {
            DeadlineStreamKind::Plain(s) => {
                s.set_read_timeout(Some(rem))?;
                s.set_write_timeout(Some(rem))
            }
            DeadlineStreamKind::Tls(s) => {
                s.set_read_timeout(Some(rem))?;
                s.set_write_timeout(Some(rem))
            }
        }
    }
}

impl Read for DeadlineStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            self.apply_timeout()?;
            let res = match &mut self.inner {
                DeadlineStreamKind::Plain(s) => s.read(buf),
                DeadlineStreamKind::Tls(s) => s.read(buf),
            };
            match res {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

impl Write for DeadlineStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        loop {
            self.apply_timeout()?;
            let res = match &mut self.inner {
                DeadlineStreamKind::Plain(s) => s.write(buf),
                DeadlineStreamKind::Tls(s) => s.write(buf),
            };
            match res {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        loop {
            self.apply_timeout()?;
            let res = match &mut self.inner {
                DeadlineStreamKind::Plain(s) => s.flush(),
                DeadlineStreamKind::Tls(s) => s.flush(),
            };
            match res {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                other => return other,
            }
        }
    }
}

pub(crate) struct HttpRequest<'a> {
    pub(crate) method: &'a str,
    pub(crate) target: &'a str,
    pub(crate) headers: &'a [(String, String)],
    pub(crate) body: &'a [u8],
}

/// Send one HTTP/1.1 or HTTPS/1.1 request to `ep` under a single shared `deadline`.
/// HTTPS always enforces full CA and hostname verification (`verify_hostname=true, verify_ca=true`)
/// and treats TLS/certificate/config errors as non-retryable.
pub(crate) fn send_http_once_deadline_for(
    ep: &ParsedEndpoint,
    service: &'static str,
    root_cert: Option<&Path>,
    req: &HttpRequest<'_>,
    deadline: Instant,
    max_body: usize,
) -> std::result::Result<HttpResponse, (PgError, bool)> {
    let HttpRequest { method, target, headers, body } = *req;
    let stream_kind = if ep.is_tls {
        let addrs_res = resolve_with_deadline(&ep.host, ep.port, deadline);
        if let Err(e) = addrs_res {
            return Err(io_err(&format!("resolve {service} {}", ep.host), &e));
        }
        let rem = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())
            .ok_or_else(|| {
                let err = std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{service} request deadline exceeded"));
                (PgError::io(&format!("connect {service}"), &err), true)
            })?;
        let tls = connect_tls_tcp(&ep.host, ep.port, rem, root_cert, true, true)
            .map_err(|e| (e, false))?;
        DeadlineStreamKind::Tls(Box::new(tls))
    } else {
        let addrs = resolve_with_deadline(&ep.host, ep.port, deadline)
            .map_err(|e| io_err(&format!("resolve {service} {}", ep.host), &e))?;
        let (mut stream, mut last_err, mut saw_non_retryable) = (None, None, false);
        for addr in addrs {
            let now = Instant::now();
            if now >= deadline {
                return Err((PgError::io(&format!("connect {service}"), &std::io::Error::new(std::io::ErrorKind::TimedOut, format!("{service} deadline exceeded"))), !saw_non_retryable));
            }
            match TcpStream::connect_timeout(&addr, deadline - now) {
                Ok(s) => { stream = Some(s); break; }
                Err(e) => {
                    if !is_retryable_io(&e) { saw_non_retryable = true; }
                    last_err = Some(e);
                }
            }
        }
        let tcp = stream.ok_or_else(|| {
            let err = last_err.unwrap_or_else(|| std::io::Error::other("no addr"));
            let retryable = !saw_non_retryable && is_retryable_io(&err);
            (PgError::io(&format!("connect {service}"), &err), retryable)
        })?;
        DeadlineStreamKind::Plain(tcp)
    };
    let mut stream = DeadlineStream { inner: stream_kind, deadline, service };
    let mut req = format!("{method} {target} HTTP/1.1\r\n");
    for (k, v) in headers { req.push_str(&format!("{k}: {v}\r\n")); }
    if !body.is_empty() || matches!(method, "PUT" | "POST") { req.push_str(&format!("content-length: {}\r\n", body.len())); }
    req.push_str("connection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).map_err(|e| io_err(&format!("write {service} headers"), &e))?;
    if !body.is_empty() { stream.write_all(body).map_err(|e| io_err(&format!("write {service} body"), &e))?; }
    stream.flush().map_err(|e| io_err(&format!("flush {service}"), &e))?;
    let mut reader = BufReader::new(stream);
    read_http_response_from_for(&mut reader, service, method == "HEAD", max_body)
}

#[cfg(test)]
pub(super) fn read_http_response_from(reader: &mut impl BufRead, is_head: bool, max_body: usize) -> std::result::Result<HttpResponse, (PgError, bool)> {
    read_http_response_from_for(reader, "S3", is_head, max_body)
}

fn is_http_tchar(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#' | b'$' | b'%' | b'&' | b'\'' | b'*' | b'+' | b'-' | b'.' | b'^' | b'_' | b'`' | b'|' | b'~'
        )
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(is_http_tchar)
}

fn trim_ows(s: &str) -> &str {
    s.trim_matches(|c| matches!(c, ' ' | '\t'))
}

fn has_invalid_http_ctl(s: &str) -> bool {
    s.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f)
}

fn read_http_response_from_for(reader: &mut impl BufRead, service: &str, is_head: bool, max_body: usize) -> std::result::Result<HttpResponse, (PgError, bool)> {
    let (status, chunked, content_len, headers) = {
        let mut interim = 0usize;
        loop {
            let mut line = String::new();
            let mut used = read_bounded_for(reader, service, &mut line, MAX_HEADER_BYTES)?;
            if used == 0 { return Err((PgError::new(SqlState::IO_ERROR, format!("empty {service} HTTP response")), true)); }
            let Some(st_line) = line.strip_suffix("\r\n") else {
                return Err((PgError::new(SqlState::IO_ERROR, format!("missing CRLF in {service} status line")), false));
            };
            if st_line.contains('\r') {
                return Err((PgError::new(SqlState::IO_ERROR, format!("bare CR in {service} status line")), false));
            }
            if has_invalid_http_ctl(st_line) {
                return Err((PgError::new(SqlState::IO_ERROR, format!("invalid control character in {service} status line")), false));
            }
            let (ver, rest) = st_line.split_once(' ').unwrap_or((st_line, ""));
            let code_s = rest.split_once(' ').map_or(rest, |(c, _)| c);
            let status = (matches!(ver, "HTTP/1.0" | "HTTP/1.1") && code_s.len() == 3 && code_s.bytes().all(|b| b.is_ascii_digit()))
                .then(|| code_s.parse::<u16>().ok()).flatten()
                .ok_or_else(|| (PgError::new(SqlState::IO_ERROR, format!("bad {service} status line: {line:?}")), false))?;
            let (mut chunked, mut content_len, mut headers) = (false, None::<usize>, Vec::new());
            loop {
                let mut h = String::new();
                let hlen = read_bounded_for(reader, service, &mut h, MAX_HEADER_BYTES - used)?;
                if hlen == 0 { return Err((PgError::new(SqlState::IO_ERROR, format!("truncated {service} headers")), true)); }
                used += hlen;
                let Some(t) = h.strip_suffix("\r\n") else {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("missing CRLF in {service} header")), false));
                };
                if t.contains('\r') {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("bare CR in {service} header")), false));
                }
                if t.is_empty() { break; }
                let (k, v) = t.split_once(':').ok_or_else(|| (PgError::new(SqlState::IO_ERROR, format!("malformed {service} header")), false))?;
                if !is_valid_header_name(k) {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("invalid {service} header name")), false));
                }
                if has_invalid_http_ctl(v) {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("invalid control character in {service} header value")), false));
                }
                let kn = k;
                let val = trim_ows(v);
                if kn.eq_ignore_ascii_case("transfer-encoding") {
                    if chunked || !val.eq_ignore_ascii_case("chunked") {
                        return Err((PgError::new(SqlState::IO_ERROR, "unsupported or duplicate Transfer-Encoding"), false));
                    }
                    chunked = true;
                } else if kn.eq_ignore_ascii_case("content-length") {
                    if content_len.is_some() || val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                        return Err((PgError::new(SqlState::IO_ERROR, "duplicate or bad Content-Length"), false));
                    }
                    content_len = Some(val.parse::<usize>().map_err(|_| (PgError::new(SqlState::IO_ERROR, "bad Content-Length"), false))?);
                }
                headers.push((kn.to_ascii_lowercase(), val.to_string()));
            }
            if chunked && content_len.is_some() {
                return Err((PgError::new(SqlState::IO_ERROR, "conflicting Transfer-Encoding and Content-Length"), false));
            }
            if (100..200).contains(&status) && status != 101 {
                interim += 1;
                if interim > MAX_INTERIM_RESPONSES {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("too many 1xx interim {service} responses")), false));
                }
                continue;
            }
            if status == 101 {
                return Err((PgError::new(SqlState::IO_ERROR, "unexpected HTTP 101 Switching Protocols"), false));
            }
            break (status, chunked, content_len, headers);
        }
    };
    let body = if is_head || matches!(status, 204 | 304) { Vec::new() }
    else if chunked { read_chunked_for(reader, service, max_body)? }
    else if let Some(cl) = content_len {
        if cl > max_body { return Err((PgError::new(SqlState::IO_ERROR, format!("{service} body {cl} exceeds cap {max_body}")), false)); }
        let mut buf = Vec::with_capacity(cl.min(READ_CHUNK_BYTES));
        let (mut scratch, mut rem) = (vec![0u8; READ_CHUNK_BYTES], cl);
        while rem > 0 {
            let want = rem.min(READ_CHUNK_BYTES);
            let n = reader.read(&mut scratch[..want]).map_err(|e| io_err(&format!("read {service} body"), &e))?;
            if n == 0 { return Err((PgError::io(&format!("read {service} body"), &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("truncated {service} body"))), true)); }
            buf.extend_from_slice(&scratch[..n]);
            rem -= n;
        }
        buf
    } else {
        let mut buf = Vec::new();
        reader.take((max_body as u64).saturating_add(1)).read_to_end(&mut buf).map_err(|e| io_err(&format!("read {service} body"), &e))?;
        if buf.len() > max_body { return Err((PgError::new(SqlState::IO_ERROR, format!("{service} body exceeds cap")), false)); }
        buf
    };
    Ok(HttpResponse { status, headers, body })
}

fn read_bounded_for(r: &mut impl BufRead, service: &str, out: &mut String, cap: usize) -> std::result::Result<usize, (PgError, bool)> {
    let mut raw = Vec::new();
    let n = r.by_ref().take((cap as u64).saturating_add(1)).read_until(b'\n', &mut raw).map_err(|e| io_err(&format!("read {service} line"), &e))?;
    if n > cap { return Err((PgError::new(SqlState::IO_ERROR, format!("{service} headers exceed cap")), false)); }
    out.push_str(std::str::from_utf8(&raw).map_err(|_| (PgError::new(SqlState::IO_ERROR, format!("bad {service} header UTF-8")), false))?);
    Ok(n)
}

#[cfg(test)]
pub(super) fn read_chunked(r: &mut impl BufRead, max_body: usize) -> std::result::Result<Vec<u8>, (PgError, bool)> {
    read_chunked_for(r, "S3", max_body)
}

fn read_chunked_for(r: &mut impl BufRead, service: &str, max_body: usize) -> std::result::Result<Vec<u8>, (PgError, bool)> {
    let mut out = Vec::new();
    let mut scratch = vec![0u8; READ_CHUNK_BYTES];
    loop {
        let mut sz_line = String::new();
        if read_bounded_for(r, service, &mut sz_line, 4096)? == 0 { return Err((PgError::new(SqlState::IO_ERROR, format!("truncated {service} chunk")), true)); }
        let Some(sz_body) = sz_line.strip_suffix("\r\n").filter(|s| !s.contains('\r')) else {
            return Err((PgError::new(SqlState::IO_ERROR, format!("missing CRLF in {service} chunk size line")), false));
        };
        if has_invalid_http_ctl(sz_body) {
            return Err((PgError::new(SqlState::IO_ERROR, format!("invalid control character in {service} chunk size line")), false));
        }
        let hex = match sz_body.split_once(';') {
            Some((raw, _)) => raw.trim_end_matches([' ', '\t']),
            None => sz_body,
        };
        if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err((PgError::new(SqlState::IO_ERROR, format!("bad {service} chunk size")), false));
        }
        let sz = usize::from_str_radix(hex, 16)
            .map_err(|_| (PgError::new(SqlState::IO_ERROR, format!("bad {service} chunk size")), false))?;
        if sz == 0 {
            let mut trailer_used = 0usize;
            loop {
                let mut trailer = String::new();
                let n = read_bounded_for(r, service, &mut trailer, MAX_HEADER_BYTES - trailer_used)?;
                if n == 0 {
                    return Err((PgError::io(&format!("read {service} trailer"), &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("truncated {service} chunk trailer"))), true));
                }
                let Some(t) = trailer.strip_suffix("\r\n").filter(|s| !s.contains('\r')) else {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("missing CRLF in {service} chunk trailer")), false));
                };
                trailer_used += n;
                if t.is_empty() { break; }
                let (k, v) = t.split_once(':').ok_or_else(|| {
                    (PgError::new(SqlState::IO_ERROR, format!("malformed {service} chunk trailer")), false)
                })?;
                if !is_valid_header_name(k) {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("invalid {service} chunk trailer name")), false));
                }
                if has_invalid_http_ctl(v) {
                    return Err((PgError::new(SqlState::IO_ERROR, format!("invalid control character in {service} chunk trailer value")), false));
                }
            }
            break;
        }
        if out.len().checked_add(sz).is_none_or(|t| t > max_body) {
            return Err((PgError::new(SqlState::IO_ERROR, format!("{service} chunked body exceeds cap")), false));
        }
        let mut rem = sz;
        while rem > 0 {
            let want = rem.min(READ_CHUNK_BYTES);
            let n = r.read(&mut scratch[..want]).map_err(|e| io_err(&format!("read {service} chunk"), &e))?;
            if n == 0 {
                return Err((PgError::io(&format!("read {service} chunk"), &std::io::Error::new(std::io::ErrorKind::UnexpectedEof, format!("truncated {service} chunk data"))), true));
            }
            out.extend_from_slice(&scratch[..n]);
            rem -= n;
        }
        let mut crlf = [0u8; 2];
        r.read_exact(&mut crlf).map_err(|e| io_err(&format!("read {service} CRLF"), &e))?;
        if crlf != *b"\r\n" {
            return Err((PgError::new(SqlState::IO_ERROR, format!("missing CRLF after {service} chunk")), false));
        }
    }
    Ok(out)
}
