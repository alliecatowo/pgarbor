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
    assert!(!dbg.contains("SUPERSECRET") && !dbg.contains("TOK123") && dbg.contains("[REDACTED]"));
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

#[test]
fn http_hardening_chunked_interim_deadline_and_headers() {
    // Huge timeout returns error instead of panicking.
    assert!(compute_deadline(Duration::MAX).is_err());
    // Interrupted is handled inside DeadlineStream, not retried as a whole HTTP request.
    assert!(!is_retryable_io(&std::io::Error::new(std::io::ErrorKind::Interrupted, "eintr")));
    // Signed chunk sizes rejected.
    let mut signed = std::io::Cursor::new(b"+5\r\nhello\r\n0\r\n\r\n".as_slice());
    assert!(read_chunked(&mut signed, 64).is_err());
    // Truncated final chunk rejected.
    let mut trunc = std::io::Cursor::new(b"5\r\nhello\r\n0\r\n".as_slice());
    assert!(read_chunked(&mut trunc, 64).is_err());
    // Multiple trailers consumed cleanly.
    let mut tr = std::io::Cursor::new(b"5\r\nhello\r\n0\r\nX-A: 1\r\nX-B: 2\r\n\r\n".as_slice());
    assert_eq!(read_chunked(&mut tr, 64).unwrap(), b"hello");
    // Incremental decode does not pre-allocate beyond actual bytes received.
    let mut short = std::io::Cursor::new(b"1000\r\nabc".as_slice());
    assert!(read_chunked(&mut short, 16 * 1024 * 1024).is_err());
    // 100 Continue skipped transparently before 200 OK.
    let raw_100 = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
    let resp = read_http_response_from(&mut std::io::Cursor::new(raw_100.as_slice()), false, 64).unwrap();
    assert_eq!((resp.status, resp.body.as_slice()), (200, b"ok".as_slice()));
    // 101 Switching Protocols rejected.
    let raw_101 = b"HTTP/1.1 101 Switching Protocols\r\n\r\n";
    assert!(read_http_response_from(&mut std::io::Cursor::new(raw_101.as_slice()), false, 64).is_err());
    // Duplicate / conflicting Content-Length and Transfer-Encoding rejected.
    for bad in [
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nContent-Length: 3\r\n\r\nok".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: +2\r\n\r\nok".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nok\r\n0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\n".as_slice(),
    ] {
        assert!(read_http_response_from(&mut std::io::Cursor::new(bad), false, 64).is_err(), "accepted {bad:?}");
    }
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

#[test]
fn wave46_s3_dns_limit_xml_refs_bucket_and_strict_http() {
    // Bounded DNS slot limiter (local counter avoids parallel test races).
    let ctr = AtomicUsize::new(0);
    let mut guards = (0..MAX_INFLIGHT_DNS).map(|_| DnsSlotGuard::try_acquire(&ctr).unwrap()).collect::<Vec<_>>();
    assert!(DnsSlotGuard::try_acquire(&ctr).is_none());
    guards.pop();
    assert!(DnsSlotGuard::try_acquire(&ctr).is_some());
    drop(guards);
    assert_eq!(ctr.load(Ordering::Acquire), 0);
    // Literal IP bypasses DNS thread spawn even past expired deadline.
    assert_eq!(resolve_with_deadline("127.0.0.1", 9000, Instant::now()).unwrap().len(), 1);

    // Bucket validation reused in S3ObjectStore::new.
    for bad_bucket in ["", "a/b", "a b", "a\nb", "a?b", "a#b", "a\\b"] {
        let mut cfg = S3Config::from_uri_and_env("s3://ok/p", Some("http://127.0.0.1:9000"), Some("us-east-1")).unwrap();
        cfg.bucket = bad_bucket.into();
        assert!(S3ObjectStore::new(cfg).is_err(), "accepted bucket {bad_bucket:?}");
    }

    // XML numeric char refs: valid dec/hex succeed, NUL/surrogates/overflow/bad fail.
    assert_eq!(unescape_xml("a&#65;b&#x42;c&#x1F600;").unwrap(), "aAbBc\u{1F600}");
    for bad in ["&#0;", "&#x0;", "&#55296;", "&#xD800;", "&#xDFFF;", "&#x110000;", "&#99999999999;", "&#+65;", "&#x;", "&#;"] {
        assert!(unescape_xml(bad).is_err(), "accepted XML entity {bad:?}");
    }

    // Strict ASCII status code (reject +200, 20) and chunk-size CRLF (reject bare \n).
    assert!(read_http_response_from(&mut std::io::Cursor::new(b"HTTP/1.1 +200 OK\r\nContent-Length: 0\r\n\r\n".as_slice()), false, 64).is_err());
    assert!(read_http_response_from(&mut std::io::Cursor::new(b"HTTP/1.1 20 OK\r\nContent-Length: 0\r\n\r\n".as_slice()), false, 64).is_err());
    assert!(read_chunked(&mut std::io::Cursor::new(b"5\nhello\r\n0\r\n\r\n".as_slice()), 64).is_err());

    // Reject ASCII space and control chars in host/region.
    for bad_region in ["us-east 1", "us-east\t1", "us-east\r\n1", "us-east\x7f1"] {
        let cfg = S3Config::from_uri_and_env("s3://ok/p", Some("http://127.0.0.1:9000"), Some(bad_region)).unwrap();
        assert!(S3ObjectStore::new(cfg).is_err(), "accepted region {bad_region:?}");
    }
    for bad_ep in ["http://bad host:9000", "http://bad\thost:9000", "http://bad\nhost:9000"] {
        let cfg = S3Config::from_uri_and_env("s3://ok/p", Some(bad_ep), Some("us-east-1")).unwrap();
        assert!(S3ObjectStore::new(cfg).is_err(), "accepted endpoint {bad_ep:?}");
    }
}

#[test]
fn strict_crlf_header_names_ows_and_ctl_checks() {
    for bad in [
        b"HTTP/1.1 200 OK\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\n".as_slice(),
        b"HTTP/1.1 200 O\rK\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 O\x00K\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 O\x0bK\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 O\x7fK\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1  200 OK\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1\t200 OK\r\nContent-Length: 0\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\n: val\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\n X-Foo: 1\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX-Foo : 1\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX(Foo): 1\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX-Foo: a\rb\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX-Foo: a\x00b\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX-Foo: a\x0cb\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX-Foo: a\x1fb\r\n\r\n".as_slice(),
        b"HTTP/1.1 200 OK\r\nX-Foo: a\x7fb\r\n\r\n".as_slice(),
        "HTTP/1.1 200 OK\r\nContent-Length: \u{00a0}0\r\n\r\n".as_bytes(),
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: \u{00a0}chunked\r\n\r\n0\r\n\r\n".as_bytes(),
        "HTTP/1.1\u{00a0}200 OK\r\nContent-Length: 0\r\n\r\n".as_bytes(),
    ] {
        assert!(
            read_http_response_from(&mut std::io::Cursor::new(bad), false, 64).is_err(),
            "accepted invalid HTTP response: {bad:?}"
        );
    }

    // Valid token header name and ASCII SP/HTAB OWS trimming succeed.
    let ok = b"HTTP/1.1 200 OK\r\nX-Custom_1!#$%&'*+-.^`|~: \t val\t \r\nContent-Length:\t 2 \r\n\r\nok";
    let resp = read_http_response_from(&mut std::io::Cursor::new(ok.as_slice()), false, 64).unwrap();
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("x-custom_1!#$%&'*+-.^`|~"), Some("val"));
    assert_eq!(resp.body, b"ok");
}

#[test]
fn chunked_strict_rfc9112_size_and_trailers() {
    for bad in [
        b" 5\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"\t5\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"5 \r\nhello\r\n0\r\n\r\n".as_slice(),
        b"5\t\r\nhello\r\n0\r\n\r\n".as_slice(),
        b" 5;ext=1\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"\t5;ext=1\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"5;ext=\x001\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"5;ext=\x7f1\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"5\x0b;ext=1\r\nhello\r\n0\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nno-colon\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\n: val\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\n X-A: 1\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nX-A : 1\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nX(A): 1\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nX-A: a\x00b\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nX-A: a\x7fb\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nX-A: a\x0bb\r\n\r\n".as_slice(),
        b"5\r\nhello\r\n0\r\nX-A: a\rb\r\n\r\n".as_slice(),
    ] {
        assert!(
            read_chunked(&mut std::io::Cursor::new(bad), 64).is_err(),
            "accepted invalid chunked body: {bad:?}"
        );
    }

    // Valid trailing BWS before ';' chunk-ext and valid trailer headers succeed.
    assert_eq!(
        read_chunked(&mut std::io::Cursor::new(b"5 \t;ext=val\r\nhello\r\n0;x=1\r\nX-Digest: abc\r\n\r\n".as_slice()), 64).unwrap(),
        b"hello"
    );
}
