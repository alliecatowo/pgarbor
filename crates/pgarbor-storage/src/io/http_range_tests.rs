use super::*;
use crate::container::{Container, CreateOptions, OpenOptions};
use crate::io::{MemVfs, RangeVfs};
use crate::container::options::VerifyLevel;
use pgarbor_common::{KvRead, KvWrite, PageId};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

fn build_sample_pga() -> Vec<u8> {
    let (mem, path) = (Arc::new(MemVfs::new()), Path::new("sample.pga"));
    let c = Container::create_with(mem.clone(), path, &CreateOptions { page_size: 8192, ..CreateOptions::default() }).expect("create");
    let mut wt = c.begin_write().expect("begin");
    let root = {
        let mut tree = wt.tree(PageId::NONE);
        for i in 0..40 { tree.put(format!("k{i:03}").as_bytes(), format!("v{i:03}").as_bytes()).expect("put"); }
        tree.root()
    };
    wt.set_directory_root(root);
    wt.commit().expect("commit");
    drop(c);
    mem.read_bytes(path).expect("bytes")
}

type SeenLog = Arc<Mutex<Vec<(String, String, Option<String>, Option<String>)>>>;

fn spawn_range_server(data: Arc<Vec<u8>>, etag: Arc<Mutex<String>>, fail_503: Arc<AtomicUsize>) -> (String, SeenLog) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let seen: SeenLog = Arc::new(Mutex::new(Vec::new()));
    let seen_bg = seen.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut r = BufReader::new(conn.try_clone().expect("clone"));
            let mut req_line = String::new();
            if r.read_line(&mut req_line).unwrap_or(0) == 0 { continue; }
            let mut parts = req_line.split_whitespace();
            let (method, target) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
            let (mut range_hdr, mut if_match) = (None, None);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" { break; }
                if let Some((k, v)) = h.trim_end().split_once(':') {
                    if k.eq_ignore_ascii_case("Range") { range_hdr = Some(v.trim().to_string()); }
                    if k.eq_ignore_ascii_case("If-Match") { if_match = Some(v.trim().to_string()); }
                }
            }
            seen_bg.lock().unwrap().push((method.clone(), target.clone(), range_hdr.clone(), if_match.clone()));
            let mut w = conn;
            if target.ends_with("/missing.pga") || target.ends_with(".wal") {
                let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            if fail_503.load(Ordering::Relaxed) > 0 {
                fail_503.fetch_sub(1, Ordering::Relaxed);
                let _ = w.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            let cur_etag = etag.lock().unwrap().clone();
            if let Some(im) = if_match.as_deref() && im != cur_etag {
                let _ = w.write_all(b"HTTP/1.1 412 Precondition Failed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                continue;
            }
            if method == "HEAD" {
                let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {cur_etag}\r\nConnection: close\r\n\r\n", data.len()).as_bytes());
            } else if let Some(rh) = range_hdr.as_deref().and_then(|s| s.strip_prefix("bytes=")) {
                let (a, b) = rh.split_once('-').expect("range");
                let (start, end): (usize, usize) = (a.parse().expect("s"), b.parse().expect("e"));
                let slice = &data[start..=end.min(data.len() - 1)];
                let _ = w.write_all(format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{}/{}\r\nETag: {cur_etag}\r\nConnection: close\r\n\r\n", slice.len(), start + slice.len() - 1, data.len()).as_bytes());
                let _ = w.write_all(slice);
            }
        }
    });
    (format!("http://{addr}/db"), seen)
}

#[test]
fn url_parsing_and_https_fail_closed() {
    let ep = parse_http_url("http://127.0.0.1:9000/bucket/pfx").expect("ok");
    assert_eq!((ep.host.as_str(), ep.port, ep.base_path.as_str()), ("127.0.0.1", 9000, "/bucket/pfx"));
    assert_eq!(parse_http_url("http://[::1]:8080/a").expect("v6").host_header, "[::1]:8080");
    assert_eq!(HttpRangeReader::new("https://example.com/db.pga").unwrap_err().kind(), io::ErrorKind::Unsupported);
    assert_eq!(HttpRangeReader::new("HTTPS://example.com/db.pga").unwrap_err().kind(), io::ErrorKind::Unsupported);
    let r = HttpRangeReader::new("HTTP://127.0.0.1:9000/db").expect("ci");
    assert!(r.request_target(Path::new("../secret")).is_err());
    assert!(r.request_target(Path::new("./x")).is_err());
    assert!(validate_content_range("bytes 10-5/100", 10, 100).is_err());
    assert!(validate_content_range("bytes 10-100/100", 10, 100).is_err());
    assert!(verify_etag(Some("\"v1\""), None, true, Path::new("a"), 200).is_err());
    assert!(verify_etag(Some("\"v1\""), Some("\"v2\""), false, Path::new("a"), 206).is_err());
}

#[test]
fn opens_real_pga_over_http_range_with_etag_and_retry() {
    let etag = Arc::new(Mutex::new("\"v1\"".to_string()));
    let (url, seen) = spawn_range_server(Arc::new(build_sample_pga()), etag.clone(), Arc::new(AtomicUsize::new(1)));
    let reader = Arc::new(HttpRangeReader::new(url).expect("reader"));
    let vfs = Arc::new(RangeVfs::new(reader.clone()));
    let path = Path::new("sample.pga");
    let c = Container::open_with(vfs, path, &OpenOptions { read_only: true, verify: VerifyLevel::Full, ..OpenOptions::default() }).expect("open");
    assert_eq!(c.snapshot().directory().get(b"k000").expect("get").as_deref(), Some(b"v000".as_slice()));
    assert_eq!(c.snapshot().directory().get(b"k039").expect("get").as_deref(), Some(b"v039".as_slice()));
    assert_eq!(reader.cached_etag(path).expect("etag").as_deref(), Some("\"v1\""));
    let reqs = seen.lock().unwrap();
    assert_eq!(reqs[0].0, "HEAD");
    assert!(reqs.iter().any(|(m, _, r, im)| m == "GET" && r.is_some() && im.as_deref() == Some("\"v1\"")));
    drop(reqs);
    assert_eq!(reader.content_length(Path::new("missing.pga")).unwrap_err().kind(), io::ErrorKind::NotFound);
    *etag.lock().unwrap() = "\"v2\"".to_string();
    let err = reader.read_range(path, 0, 16).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("412"), "err={err}");
}

#[test]
fn chunked_decoder_and_size_cap() {
    let mut c1 = io::Cursor::new(b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".as_slice());
    assert_eq!(read_chunked_body(&mut c1, 64).expect("ok"), b"hello world");
    let mut c2 = io::Cursor::new(b"5\r\nhello\r\n0\r\n\r\n".as_slice());
    assert_eq!(read_chunked_body(&mut c2, 4).unwrap_err().kind(), io::ErrorKind::InvalidData);
    let mut c3 = io::Cursor::new(b"+5\r\nhello\r\n0\r\n\r\n".as_slice());
    assert_eq!(read_chunked_body(&mut c3, 64).unwrap_err().kind(), io::ErrorKind::InvalidData);
    let mut c4 = io::Cursor::new(b"5\r\nhello\r\n0\r\n".as_slice());
    assert_eq!(read_chunked_body(&mut c4, 64).unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    let mut c5 = io::Cursor::new(b"5\r\nhello\r\n0\r\nX-A: 1\r\nX-B: 2\r\n\r\n".as_slice());
    assert_eq!(read_chunked_body(&mut c5, 64).expect("trailers"), b"hello");
}

#[test]
fn http_hardening_deadline_interim_headers_and_short_206() {
    assert_eq!(compute_deadline(Duration::MAX).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    assert!(!is_retryable_io(&io::Error::new(io::ErrorKind::Interrupted, "eintr")));
    let r100 = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let resp = read_http_response_from(&mut io::Cursor::new(r100.as_slice()), false, 64).unwrap();
    assert_eq!((resp.status, resp.body.as_slice()), (200, b"ok".as_slice()));
    for bad in [
        b"HTTP/1.1 101 Switching Protocols\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\nok".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: +2\r\n\r\nok".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n".as_slice(),
    ] {
        assert!(read_http_response_from(&mut io::Cursor::new(bad), false, 64).is_err(), "accepted {bad:?}");
    }
    // Short 206 body must be rejected rather than silently truncated.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for conn in listener.incoming().take(2).flatten() {
            let mut r = BufReader::new(conn.try_clone().expect("clone"));
            let mut line = String::new();
            let _ = r.read_line(&mut line);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" { break; }
            }
            let mut w = conn;
            if line.starts_with("HEAD") {
                let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n");
            } else {
                let _ = w.write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-9/100\r\nContent-Length: 4\r\nConnection: close\r\n\r\nabcd");
            }
        }
    });
    let reader = HttpRangeReader::new(format!("http://{addr}")).unwrap();
    assert_eq!(reader.read_range(Path::new("f.pga"), 0, 10).unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[test]
fn wave46_http_dns_limit_200_len_ctrl_and_strict_parsing() {
    // Bounded DNS slot limiter.
    #[cfg(not(target_arch = "wasm32"))] {
        let ctr = AtomicUsize::new(0);
        let mut guards = (0..MAX_INFLIGHT_DNS).map(|_| DnsSlotGuard::try_acquire(&ctr).unwrap()).collect::<Vec<_>>();
        assert!(DnsSlotGuard::try_acquire(&ctr).is_none());
        guards.pop();
        assert!(DnsSlotGuard::try_acquire(&ctr).is_some());
        drop(guards);
        assert_eq!(ctr.load(Ordering::Acquire), 0);
        assert_eq!(resolve_with_deadline("127.0.0.1", 80, Instant::now()).unwrap().len(), 1);
    }
    // Host CTL / whitespace and extra_headers CTL / name whitespace rejection.
    for bad_url in ["http://bad host:80/a", "http://bad\thost:80/a", "http://bad\x01host:80/a", "http://bad\x7fhost:80/a"] {
        assert!(parse_http_url(bad_url).is_err(), "accepted {bad_url:?}");
    }
    for (k, v) in [("X Bad", "v"), ("X\x01", "v"), ("X-Ok", "a\x00b"), ("X-Ok", "a\x7fb")] {
        let mut cfg = HttpRangeConfig::new("http://127.0.0.1:8080");
        cfg.extra_headers.push((k.into(), v.into()));
        assert!(HttpRangeReader::with_config(cfg).is_err(), "accepted header ({k:?}, {v:?})");
    }
    // Strict status code, Content-Range digits, and chunk-size CRLF.
    assert!(read_http_response_from(&mut io::Cursor::new(b"HTTP/1.1 +200 OK\r\nContent-Length: 0\r\n\r\n".as_slice()), false, 64).is_err());
    assert!(validate_content_range("bytes +0-+9/+100", 0, 100).is_err());
    assert!(validate_content_range("bytes 0-+9/100", 0, 100).is_err());
    assert!(validate_content_range("bytes 0-9/+100", 0, 100).is_err());
    assert!(read_chunked_body(&mut io::Cursor::new(b"5\nhello\r\n0\r\n\r\n".as_slice()), 64).is_err());
    // Short 200 OK body rejected when length != HEAD Content-Length.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        for conn in listener.incoming().take(2).flatten() {
            let mut r = BufReader::new(conn.try_clone().expect("clone"));
            let mut line = String::new(); let _ = r.read_line(&mut line);
            loop { let mut h = String::new(); if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" { break; } }
            let mut w = conn;
            if line.starts_with("HEAD") {
                let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\n");
            } else {
                let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789");
            }
        }
    });
    let reader = HttpRangeReader::new(format!("http://{addr}")).unwrap();
    assert_eq!(reader.read_range(Path::new("f.pga"), 0, 10).unwrap_err().kind(), io::ErrorKind::InvalidData);
}
