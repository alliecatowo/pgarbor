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
fn uri_validation_https_endpoint_and_debug_redaction() {
    assert_eq!(parse_s3_uri("s3://my-bucket/a/b/").expect("ok"), S3Uri { bucket: "my-bucket".into(), prefix: "a/b".into() });
    assert!(parse_s3_uri("https://bad").is_err() && parse_s3_uri("s3://bucket/../escape").is_err());
    let mut cfg = S3Config::from_uri_and_env("s3://b/p", Some("https://s3.example.com"), Some("us-west-2")).expect("cfg");
    cfg.access_key_id = Some("AKIA".into());
    cfg.secret_access_key = Some("SUPERSECRET".into());
    cfg.session_token = Some("TOK123".into());
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("SUPERSECRET") && !dbg.contains("TOK123") && dbg.contains("[REDACTED]"));
    let https_store = S3ObjectStore::new(cfg).expect("https accepted");
    assert!(https_store.ep.is_tls);
    assert_eq!(https_store.ep.port, 443);
    assert_eq!(https_store.ep.host_header, "s3.example.com");
    let upper = S3Config::from_uri_and_env("s3://b/p", Some("HTTPS://[::1]:8443/prefix"), Some("us-west-2")).expect("cfg");
    let upper_store = S3ObjectStore::new(upper).expect("HTTPS accepted");
    assert!(upper_store.ep.is_tls);
    assert_eq!(upper_store.ep.port, 8443);
    assert_eq!(upper_store.ep.host_header, "[::1]:8443");
    assert_eq!(upper_store.ep.base_path, "/prefix");
    assert_eq!(parse_endpoint("ftp://s3.example.com").unwrap_err().sqlstate, SqlState::INVALID_PARAMETER_VALUE);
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
        session_token: Some("SESSIONTOK".into()), sslrootcert: None, timeout: Duration::from_secs(5),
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

struct ChildGuard(std::process::Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn run_openssl(args: &[&str]) {
    let out = std::process::Command::new("openssl").args(args).output().expect("run openssl");
    assert!(out.status.success(), "openssl {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
}

fn generate_s3_test_pki(dir: &std::path::Path) -> (PathBuf, PathBuf, PathBuf, PathBuf, PathBuf, PathBuf) {
    let ca_key = dir.join("ca.key");
    let ca_cert = dir.join("ca.pem");
    let wrong_ca_key = dir.join("wrong-ca.key");
    let wrong_ca_cert = dir.join("wrong-ca.pem");
    let leaf_key = dir.join("leaf.key");
    let leaf_csr = dir.join("leaf.csr");
    let leaf_cert = dir.join("leaf.crt");
    let leaf_ext = dir.join("leaf.ext");
    let bad_host_key = dir.join("bad-host.key");
    let bad_host_csr = dir.join("bad-host.csr");
    let bad_host_cert = dir.join("bad-host.crt");
    let bad_host_ext = dir.join("bad-host.ext");

    fn p(x: &std::path::Path) -> &str { x.to_str().expect("utf8 path") }
    run_openssl(&["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", p(&ca_key)]);
    run_openssl(&[
        "req", "-x509", "-new", "-key", p(&ca_key), "-sha256", "-days", "2",
        "-subj", "/CN=pgarbor-s3-test-ca",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        "-out", p(&ca_cert),
    ]);
    run_openssl(&["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", p(&wrong_ca_key)]);
    run_openssl(&[
        "req", "-x509", "-new", "-key", p(&wrong_ca_key), "-sha256", "-days", "2",
        "-subj", "/CN=pgarbor-s3-wrong-ca",
        "-addext", "basicConstraints=critical,CA:TRUE",
        "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        "-out", p(&wrong_ca_cert),
    ]);
    for (key, csr, cert, ext, san) in [
        (&leaf_key, &leaf_csr, &leaf_cert, &leaf_ext, "subjectAltName=IP:127.0.0.1\nbasicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n"),
        (&bad_host_key, &bad_host_csr, &bad_host_cert, &bad_host_ext, "subjectAltName=DNS:wrong.example.invalid\nbasicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage=serverAuth\n"),
    ] {
        std::fs::write(ext, san).expect("write ext");
        run_openssl(&["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", p(key)]);
        run_openssl(&["req", "-new", "-key", p(key), "-subj", "/CN=s3-test", "-out", p(csr)]);
        run_openssl(&[
            "x509", "-req", "-in", p(csr), "-CA", p(&ca_cert), "-CAkey", p(&ca_key),
            "-CAcreateserial", "-days", "2", "-sha256", "-extfile", p(ext), "-out", p(cert),
        ]);
    }
    (ca_cert, wrong_ca_cert, leaf_cert, leaf_key, bad_host_cert, bad_host_key)
}

fn spawn_https_mock_s3(cert: &std::path::Path, key: &std::path::Path, count_file: &std::path::Path) -> (String, ChildGuard) {
    let script = r#"
import socket, ssl, sys, threading
cert, key, count_file = sys.argv[1], sys.argv[2], sys.argv[3]
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(cert, key)
srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
srv.bind(("127.0.0.1", 0))
srv.listen(16)
port = srv.getsockname()[1]
print(port, flush=True)
objs = {}
lock = threading.Lock()
conns = 0

def handle(raw):
    global conns
    with lock:
        conns += 1
        with open(count_file, "w") as f:
            f.write(str(conns))
    try:
        conn = ctx.wrap_socket(raw, server_side=True)
    except Exception:
        raw.close()
        return
    try:
        data = b""
        while b"\r\n\r\n" not in data:
            chunk = conn.recv(4096)
            if not chunk:
                return
            data += chunk
        hdr, body = data.split(b"\r\n\r\n", 1)
        lines = hdr.decode("latin1").split("\r\n")
        method, target, _ = lines[0].split(" ", 2)
        cl = 0
        for line in lines[1:]:
            if ":" in line:
                k, v = line.split(":", 1)
                if k.strip().lower() == "content-length":
                    cl = int(v.strip())
        while len(body) < cl:
            chunk = conn.recv(4096)
            if not chunk:
                break
            body += chunk
        body = body[:cl]
        path = target.split("?", 1)[0]
        if method == "PUT":
            with lock:
                objs[path] = body
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        elif method in ("GET", "HEAD"):
            with lock:
                val = objs.get(path)
            if val is None:
                conn.sendall(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            else:
                conn.sendall(f"HTTP/1.1 200 OK\r\nContent-Length: {len(val)}\r\nConnection: close\r\n\r\n".encode())
                if method == "GET":
                    conn.sendall(val)
    finally:
        conn.close()

while True:
    raw, _ = srv.accept()
    threading.Thread(target=handle, args=(raw,), daemon=True).start()
"#;
    let mut child = std::process::Command::new("python3")
        .args(["-c", script, cert.to_str().expect("u"), key.to_str().expect("u"), count_file.to_str().expect("u")])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn python3 https mock");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout"));
    let mut port_line = String::new();
    stdout.read_line(&mut port_line).expect("read port");
    let port: u16 = port_line.trim().parse().expect("parse port");
    (format!("https://127.0.0.1:{port}"), ChildGuard(child))
}

#[test]
fn s3_https_loopback_tls_verification_and_non_retryable_errors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let (ca, wrong_ca, leaf_cert, leaf_key, bad_host_cert, bad_host_key) = generate_s3_test_pki(dir.path());
    let ok_counts = dir.path().join("ok.counts");
    let (ok_ep, _ok_srv) = spawn_https_mock_s3(&leaf_cert, &leaf_key, &ok_counts);

    let make_store = |ep: &str, root_cert: PathBuf| -> S3ObjectStore {
        S3ObjectStore::new(S3Config {
            bucket: "tls-test".into(), prefix: "p".into(), endpoint: ep.into(), region: "us-east-1".into(),
            access_key_id: Some("AKID".into()), secret_access_key: Some("SECRET".into()),
            session_token: None, sslrootcert: Some(root_cert),
            timeout: Duration::from_secs(5), max_retries: 2, max_response_bytes: 16 * 1024 * 1024,
        }).expect("store")
    };

    // 1. Valid CA + matching IP SAN succeeds end-to-end over real HTTPS.
    let valid = make_store(&ok_ep, ca.clone());
    valid.put("k1", b"hello-tls").expect("https put");
    assert!(valid.exists("k1").expect("https head"));
    assert_eq!(valid.get("k1").expect("https get"), Some(b"hello-tls".to_vec()));
    assert_eq!(valid.get("missing").expect("https 404"), None);

    // 2. Wrong CA fails closed and is NOT retried (exactly 1 new TLS attempt).
    let before: usize = std::fs::read_to_string(&ok_counts).unwrap_or_else(|_| "0".into()).trim().parse().unwrap_or(0);
    let wrong_ca_store = make_store(&ok_ep, wrong_ca);
    assert!(wrong_ca_store.exists("k1").is_err());
    let after: usize = std::fs::read_to_string(&ok_counts).unwrap_or_else(|_| "0".into()).trim().parse().unwrap_or(0);
    assert_eq!(after - before, 1, "wrong CA must not be retried");

    // 3. Wrong hostname (valid CA, SAN=wrong.example.invalid) fails closed and is NOT retried.
    let bad_host_counts = dir.path().join("bad-host.counts");
    let (bad_host_ep, _bad_host_srv) = spawn_https_mock_s3(&bad_host_cert, &bad_host_key, &bad_host_counts);
    let bad_host_store = make_store(&bad_host_ep, ca);
    assert!(bad_host_store.exists("k1").is_err());
    let host_attempts: usize = std::fs::read_to_string(&bad_host_counts).unwrap_or_else(|_| "0".into()).trim().parse().unwrap_or(0);
    assert_eq!(host_attempts, 1, "hostname mismatch must not be retried");

    // 4. Missing CA file fails closed non-retryably with INVALID_PARAMETER_VALUE.
    let missing_ca_store = make_store(&ok_ep, PathBuf::from("/nonexistent/pgarbor-s3-missing-ca.pem"));
    let err = missing_ca_store.exists("k1").unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}
