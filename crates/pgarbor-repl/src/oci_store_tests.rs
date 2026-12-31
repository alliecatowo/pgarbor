use super::*;
use crate::object_store::{restore_to, sync_database, verify_store};
use pgarbor::{Database, OpenOptions, SessionOptions};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct MockOciState {
    blobs: BTreeMap<String, Vec<u8>>,
    uploads: BTreeMap<String, bool>,
    manifests: BTreeMap<String, (String, Vec<u8>)>,
    head_200_count: u64,
    blob_put_count: u64,
    manifest_put_count: u64,
    auth_headers: Vec<String>,
    manifest_content_types: Vec<String>,
}

fn spawn_mock_oci() -> (String, Arc<Mutex<MockOciState>>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let state = Arc::new(Mutex::new(MockOciState::default()));
    let state_bg = state.clone();
    let upload_seq = Arc::new(AtomicU64::new(1));
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut r = BufReader::new(conn.try_clone().expect("clone"));
            let mut req_line = String::new();
            if r.read_line(&mut req_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut parts = req_line.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let target = parts.next().unwrap_or("").to_string();
            let (mut cl, mut ct, mut auth) = (0usize, String::new(), None::<String>);
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                    break;
                }
                if let Some((k, v)) = h.trim_end().split_once(':') {
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("content-length") {
                        cl = v.parse().unwrap_or(0);
                    } else if k.eq_ignore_ascii_case("content-type") {
                        ct = v.to_string();
                    } else if k.eq_ignore_ascii_case("authorization") {
                        auth = Some(v.to_string());
                    }
                }
            }
            let mut body = vec![0u8; cl];
            if cl > 0 {
                let _ = r.read_exact(&mut body);
            }
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            let mut st = state_bg.lock().expect("lock");
            if let Some(a) = auth {
                st.auth_headers.push(a);
            }
            let mut w = conn;
            if method == "POST" && path.ends_with("/blobs/uploads/") {
                let id = upload_seq.fetch_add(1, Ordering::Relaxed);
                let loc = format!("{path}{id}");
                st.uploads.insert(loc.clone(), true);
                let _ = w.write_all(
                    format!("HTTP/1.1 202 Accepted\r\nLocation: {loc}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .as_bytes(),
                );
            } else if method == "PUT" && path.contains("/blobs/uploads/") {
                let digest = query.split('&').find_map(|kv| kv.strip_prefix("digest="));
                if st.uploads.remove(path).is_some()
                    && let Some(d) = digest
                {
                    st.blobs.insert(d.to_string(), body);
                    st.blob_put_count += 1;
                    let _ = w.write_all(
                        format!(
                            "HTTP/1.1 201 Created\r\nDocker-Content-Digest: {d}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        )
                        .as_bytes(),
                    );
                } else {
                    let _ = w.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
            } else if (method == "HEAD" || method == "GET") && let Some((_, digest)) = path.split_once("/blobs/") {
                match st.blobs.get(digest).cloned() {
                    Some(bytes) => {
                        if method == "HEAD" {
                            st.head_200_count += 1;
                        }
                        let _ = w.write_all(
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len())
                                .as_bytes(),
                        );
                        if method == "GET" {
                            let _ = w.write_all(&bytes);
                        }
                    }
                    None => {
                        let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            } else if method == "PUT" && path.contains("/manifests/") {
                st.manifest_content_types.push(ct.clone());
                st.manifest_put_count += 1;
                let manifest_digest = hex32(&sha256_bytes(&body));
                st.manifests.insert(path.to_string(), (ct, body));
                let _ = w.write_all(
                    format!(
                        "HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{manifest_digest}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    )
                    .as_bytes(),
                );
            } else if (method == "HEAD" || method == "GET") && path.contains("/manifests/") {
                match st.manifests.get(path) {
                    Some((mct, bytes)) => {
                        let _ = w.write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {mct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bytes.len()
                            )
                            .as_bytes(),
                        );
                        if method == "GET" {
                            let _ = w.write_all(bytes);
                        }
                    }
                    None => {
                        let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    }
                }
            } else {
                let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            }
        }
    });
    (format!("http://{addr}"), state)
}

#[test]
fn empty_config_digest_matches_oci_spec() {
    assert_eq!(
        hex32(&sha256_bytes(EMPTY_CONFIG_BYTES)),
        "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
    );
}

#[test]
fn https_endpoint_auth_validated_and_redacted() {
    let https_store = OciObjectStore::new(OciConfig::new("https://registry.example.com", "pgarbor/db", "latest")).expect("https accepted");
    assert!(https_store.ep.is_tls);
    assert_eq!(https_store.ep.inner.port, 443);
    assert_eq!(https_store.ep.inner.host_header, "registry.example.com");

    let https_v6 = parse_oci_endpoint("https://[::1]:8443/prefix").expect("https ipv6");
    assert!(https_v6.is_tls);
    assert_eq!(https_v6.inner.port, 8443);
    assert_eq!(https_v6.inner.host_header, "[::1]:8443");
    assert_eq!(https_v6.inner.base_path, "/prefix");

    let mut cfg = OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", "v1.0");
    cfg.auth = Some(OciAuth::Bearer { token: "SUPERSECRET_TOKEN".into() });
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("SUPERSECRET_TOKEN") && dbg.contains("[REDACTED]"));
    assert!(OciObjectStore::new(cfg).is_ok());

    let mut bad_bearer = OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", "latest");
    bad_bearer.auth = Some(OciAuth::Bearer { token: "tok\r\nX-Injected: 1".into() });
    assert!(OciObjectStore::new(bad_bearer).is_err());

    let mut bad_basic = OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", "latest");
    bad_basic.auth = Some(OciAuth::Basic { username: "user".into(), password: "pw\nInjected".into() });
    let err = OciObjectStore::new(bad_basic).unwrap_err();
    assert!(!err.message.contains("pw"));

    let mut basic_dbg = OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", "latest");
    basic_dbg.auth = Some(OciAuth::Basic { username: "alice".into(), password: "TOPSECRET_PASS".into() });
    let dbg = format!("{basic_dbg:?}");
    assert!(dbg.contains("alice") && !dbg.contains("TOPSECRET_PASS") && dbg.contains("[REDACTED]"));

    let mut colon_user = OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", "latest");
    colon_user.auth = Some(OciAuth::Basic { username: "bad:user".into(), password: "pw".into() });
    assert!(OciObjectStore::new(colon_user).is_err());

    for bad_repo in ["", "/a", "a/", "a/../b", "Upper/case", "a?b", "a.", "a-", "a_", "a..b", "a___b", "a.-b"] {
        assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000", bad_repo, "latest")).is_err(), "accepted repo {bad_repo:?}");
    }
    assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000", "pgarbor/my-db_v1.0", "latest")).is_ok());
    for bad_tag in ["", ".bad", "-bad", "a/b", "a b"] {
        assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", bad_tag)).is_err());
    }

    let ep = parse_oci_endpoint("http://127.0.0.1:5000").expect("ep");
    let ep_tls = parse_oci_endpoint("https://127.0.0.1:5000").expect("ep tls");
    let uploads = "/v2/pgarbor/db/blobs/uploads/";
    let hex = "a".repeat(64);
    assert!(resolve_upload_location("https://127.0.0.1:5000/v2/pgarbor/db/blobs/uploads/1", &ep, uploads, &hex).is_err());
    assert!(resolve_upload_location("http://127.0.0.1:5000/v2/pgarbor/db/blobs/uploads/1", &ep_tls, uploads, &hex).is_err());
    assert_eq!(
        resolve_upload_location("https://127.0.0.1:5000/v2/pgarbor/db/blobs/uploads/1", &ep_tls, uploads, &hex).unwrap(),
        format!("/v2/pgarbor/db/blobs/uploads/1?digest=sha256:{hex}")
    );
    assert!(resolve_upload_location("https://evil.example.com:5000/v2/pgarbor/db/blobs/uploads/1", &ep_tls, uploads, &hex).is_err());
    assert!(resolve_upload_location("http://evil.example.com:5000/v2/pgarbor/db/blobs/uploads/1", &ep, uploads, &hex).is_err());

    let mut bad_ca_cfg = OciConfig::new("https://127.0.0.1:443", "pgarbor/db", "latest");
    bad_ca_cfg.sslrootcert = Some(PathBuf::from("/nonexistent/pgarbor-missing-ca.pem"));
    bad_ca_cfg.max_retries = 0;
    let err = OciObjectStore::new(bad_ca_cfg).unwrap().head_blob(&hex).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn push_delta_dedup_restore_verify_and_corrupt_blob_fails_closed() {
    let (endpoint, state) = spawn_mock_oci();
    let mut cfg = OciConfig::new(&endpoint, "pgarbor/mydb", "latest");
    cfg.auth = Some(OciAuth::Bearer { token: "tok123".into() });
    let store = OciObjectStore::new(cfg).expect("store");

    let dir = tempfile::tempdir().expect("tempdir");
    let (db_path, restored) = (dir.path().join("src.pga"), dir.path().join("restored.pga"));
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    db.session("main", SessionOptions::default()).expect("s")
        .simple_query("CREATE TABLE items (id int primary key, v text); INSERT INTO items VALUES (1, 'alpha'), (2, 'beta')")
        .expect("q");

    // 1. Initial snapshot push.
    let r1 = sync_database(&store, &db).expect("sync1");
    assert!(r1.committed);
    assert_eq!(verify_store(&store).expect("verify").segments_verified, 1);

    let (first_manifest_puts, first_manifest_ct) = {
        let st = state.lock().expect("lock");
        assert!(st.auth_headers.iter().all(|h| h == "Bearer tok123"));
        let manifest_path = "/v2/pgarbor/mydb/manifests/latest";
        let (_, mbytes) = st.manifests.get(manifest_path).expect("manifest present");
        let mtext = std::str::from_utf8(mbytes).expect("utf8");
        assert!(mtext.contains(OCI_ARTIFACT_TYPE));
        (st.manifest_put_count, st.manifest_content_types.clone())
    };
    assert_eq!(first_manifest_puts, 1);
    assert_eq!(first_manifest_ct, vec![OCI_MANIFEST_MEDIA_TYPE.to_string()]);

    // 2. Push an identical blob manually via ObjectStore + delta sync with new commit.
    //    Verify HEAD 200 skips re-uploading already-present blobs (including empty config & unchanged pages).
    let (blobs_before_delta, head200_before_delta) = {
        let st = state.lock().expect("lock");
        (st.blob_put_count, st.head_200_count)
    };
    db.session("main", SessionOptions::default()).expect("s")
        .simple_query("INSERT INTO items VALUES (3, 'gamma')")
        .expect("q");
    let r2 = sync_database(&store, &db).expect("sync2");
    assert!(r2.committed);

    let (blobs_after_delta, head200_after_delta, any_digest) = {
        let st = state.lock().expect("lock");
        assert_eq!(st.manifest_put_count, 2);
        let d = st.blobs.keys().find(|k| !k.ends_with("caaff8a")).expect("blob").clone();
        (st.blob_put_count, st.head_200_count, d)
    };
    // Empty config blob was deduplicated by HEAD 200 on the second manifest push,
    // and any unchanged pages also hit HEAD 200 without re-uploading.
    assert!(head200_after_delta > head200_before_delta);
    assert!(blobs_after_delta > blobs_before_delta);

    // Direct duplicate exists check hits HEAD 200.
    let before_dup_put = state.lock().expect("lock").blob_put_count;
    assert!(store.exists(&any_digest).expect("exists"));
    assert_eq!(state.lock().expect("lock").blob_put_count, before_dup_put);

    // 3. Restore and verify SHA-256 integrity + SQL contents.
    let rr = restore_to(&store, &restored, None).expect("restore");
    assert_eq!(rr.commit_seq, r2.commit_seq);
    drop(db);
    let rdb = Database::open(&restored, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open");
    let out = rdb.session("main", SessionOptions::default()).expect("s")
        .simple_query("SELECT count(*) FROM items").expect("q");
    assert!(format!("{out:?}").contains("3"));

    // 4. Corrupt a blob in the mock registry and confirm get fails closed with corruption.
    {
        let mut st = state.lock().expect("lock");
        let bytes = st.blobs.get_mut(&any_digest).expect("blob");
        bytes[0] ^= 0xff;
    }
    let err = store.get(&any_digest).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert!(err.message.contains("SHA-256 mismatch"));
}

#[test]
fn basic_auth_header_encoding() {
    let hdr = build_auth_header(&OciAuth::Basic { username: "Aladdin".into(), password: "open sesame".into() }).unwrap();
    assert_eq!(hdr, "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==");
}

#[test]
fn endpoint_path_and_upload_location_hardening() {
    // B-P1-1: reject ?, #, ctrl/space in base_path, and ., .., //, \ segments for OCI.
    for bad_ep in [
        "http://127.0.0.1:5000/reg?foo=bar",
        "http://127.0.0.1:5000/reg#frag",
        "http://127.0.0.1:5000/reg path",
        "http://127.0.0.1:5000/reg\tpath",
        "http://127.0.0.1:5000/reg/../evil",
        "http://127.0.0.1:5000/reg/./x",
        "http://127.0.0.1:5000/reg//x",
        "http://127.0.0.1:5000/reg\\x",
        "http://127.0.0.1:5000/reg;v=1",
        "http://127.0.0.1:5000/reg/%2e%2e/evil",
        "http://127.0.0.1:5000/reg/%2E/x",
        "http://127.0.0.1:5000/reg%2fx",
        "http://127.0.0.1:5000/reg%2Fx",
        "http://127.0.0.1:5000/reg%5cx",
        "http://127.0.0.1:5000/reg%5Cx",
        "http://127.0.0.1:5000/reg%3bx",
        "http://127.0.0.1:5000/reg%252e%252e/x",
        "http://127.0.0.1:5000/reg%3fx=1",
        "http://127.0.0.1:5000/reg%3Fx=1",
        "http://127.0.0.1:5000/reg%23frag",
        "http://127.0.0.1:5000/reg%00x",
        "http://127.0.0.1:5000/reg%0ax",
        "http://127.0.0.1:5000/reg%0Dx",
        "http://127.0.0.1:5000/reg%",
        "http://127.0.0.1:5000/reg%/",
        "http://127.0.0.1:5000/reg%2",
        "http://127.0.0.1:5000/reg%ZZ/x",
        "http://127.0.0.1:5000/reg%2g/x",
        "http://127.0.0.1:5000/reg/%%20/x",
    ] {
        assert!(OciObjectStore::new(OciConfig::new(bad_ep, "pgarbor/db", "latest")).is_err(), "accepted {bad_ep:?}");
    }
    assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000/oci/proxy", "pgarbor/db", "latest")).is_ok());
    assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000/oci/a%2Db", "pgarbor/db", "latest")).is_ok());

    // B-P2-1: resolve_upload_location rejects //, \, existing digest=, wrong prefix, traversal, query authority trick.
    let ep = parse_oci_endpoint("http://127.0.0.1:5000").expect("ep");
    let uploads = "/v2/pgarbor/db/blobs/uploads/";
    let hex = "a".repeat(64);
    assert_eq!(
        resolve_upload_location("/v2/pgarbor/db/blobs/uploads/uuid-1", &ep, uploads, &hex).unwrap(),
        format!("/v2/pgarbor/db/blobs/uploads/uuid-1?digest=sha256:{hex}")
    );
    assert_eq!(
        resolve_upload_location("http://127.0.0.1:5000/v2/pgarbor/db/blobs/uploads/uuid-1?_state=xyz", &ep, uploads, &hex).unwrap(),
        format!("/v2/pgarbor/db/blobs/uploads/uuid-1?_state=xyz&digest=sha256:{hex}")
    );
    // Legitimate percent-encoded query values (including delimiters/whitespace) remain allowed.
    assert_eq!(
        resolve_upload_location(
            "/v2/pgarbor/db/blobs/uploads/uuid-1?_state=abc%2Bdef%3D%2F%20%26%3B%23%25xyz",
            &ep,
            uploads,
            &hex
        )
        .unwrap(),
        format!("/v2/pgarbor/db/blobs/uploads/uuid-1?_state=abc%2Bdef%3D%2F%20%26%3B%23%25xyz&digest=sha256:{hex}")
    );
    for bad_loc in [
        "//127.0.0.1:5000/v2/pgarbor/db/blobs/uploads/1",
        "/v2/pgarbor/db/blobs/uploads/..\\secret",
        "/v2/pgarbor/db/blobs/uploads/../other/1",
        "/v2/pgarbor/db/blobs/uploads/./1",
        "/v2/pgarbor/db/blobs/uploads//1",
        "/v2/other/repo/blobs/uploads/1",
        "/v2/pgarbor/db/blobs/uploads/1?digest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?foo=1&DIGEST=sha256:deadbeef",
        "http://127.0.0.1:5000?x=1",
        "http://127.0.0.1:5000@evil/v2/pgarbor/db/blobs/uploads/1",
        "/v2/pgarbor/db/blobs/uploads/..;/other/1",
        "/v2/pgarbor/db/blobs/uploads/1;digest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?foo=1;digest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/%2e%2e/other/1",
        "/v2/pgarbor/db/blobs/uploads/%2E/1",
        "/v2/pgarbor/db/blobs/uploads/a%2fb",
        "/v2/pgarbor/db/blobs/uploads/a%2Fb",
        "/v2/pgarbor/db/blobs/uploads/a%5cb",
        "/v2/pgarbor/db/blobs/uploads/a%5Cb",
        "/v2/pgarbor/db/blobs/uploads/a%3bb",
        "/v2/pgarbor/db/blobs/uploads/a%252eb",
        "/v2/pgarbor/db/blobs/uploads/%%2e/1",
        "/v2/pgarbor/db/blobs/uploads/1?%64igest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?d%69gest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?foo=1&D%49gest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?digest%3dsha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?digest%3Dsha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?foo%3d1=bar",
        "/v2/pgarbor/db/blobs/uploads/1?%ZZ=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%2=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%=1",
        "/v2/pgarbor/db/blobs/uploads/1%3fdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1%3Fdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1%23frag",
        "/v2/pgarbor/db/blobs/uploads/1%00x",
        "/v2/pgarbor/db/blobs/uploads/1%0dx",
        "/v2/pgarbor/db/blobs/uploads/1%0Dx",
        "/v2/pgarbor/db/blobs/uploads/1%0ax",
        "/v2/pgarbor/db/blobs/uploads/1%0Ax",
        "/v2/pgarbor/db/blobs/uploads/1?%2564igest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?a%26digest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?a%3bdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?a%3Bdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?a%20b=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%00b=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%0ab=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%0Ab=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%0db=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%0Db=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%23b=1",
        "/v2/pgarbor/db/blobs/uploads/1?a%09b=1",
        "/v2/pgarbor/db/blobs/uploads/1%",
        "/v2/pgarbor/db/blobs/uploads/1%2",
        "/v2/pgarbor/db/blobs/uploads/1%ZZ",
        "/v2/pgarbor/db/blobs/uploads/1%2g",
        "/v2/pgarbor/db/blobs/uploads/1%%20",
        "/v2/pgarbor/db/blobs/uploads/1?%0bdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?%0cdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?%7fdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?+digest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?%2bdigest=sha256:deadbeef",
        "/v2/pgarbor/db/blobs/uploads/1?%2Bdigest=sha256:deadbeef",
    ] {
        assert!(resolve_upload_location(bad_loc, &ep, uploads, &hex).is_err(), "accepted {bad_loc:?}");
    }
}

#[test]
fn strict_status_200_head_digest_and_bare_cr_rejected() {
    // Spawn a tiny one-shot HTTP server returning scripted raw responses.
    let spawn_once = |raw: &'static [u8]| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || serve_one(&listener, raw));
        format!("http://{addr}")
    };
    let hex = "b".repeat(64);
    let mut cfg = OciConfig::new(spawn_once(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n"), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().head_blob(&hex).is_err());

    let mut cfg = OciConfig::new(spawn_once(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\r\nhi"), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().get_blob(&hex).is_err());

    // B-P1-3: 302 redirect fails closed (never followed).
    let mut cfg = OciConfig::new(spawn_once(b"HTTP/1.1 302 Found\r\nLocation: http://evil.example/x\r\nContent-Length: 0\r\n\r\n"), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().get_manifest().is_err());

    // B-P1-3: HEAD 200 with mismatched docker-content-digest -> DATA_CORRUPTED.
    let mut cfg = OciConfig::new(
        spawn_once(b"HTTP/1.1 200 OK\r\nDocker-Content-Digest: sha256:0000000000000000000000000000000000000000000000000000000000000000\r\nContent-Length: 0\r\n\r\n"),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().head_blob(&hex).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);

    // B-P2-6: bare embedded CR in HTTP header rejected; OCI error message uses "OCI", not "S3".
    let mut cfg = OciConfig::new(
        spawn_once(b"HTTP/1.1 200 OK\r\nX-Evil: a\rb\r\nContent-Length: 0\r\n\r\n"),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().head_blob(&hex).unwrap_err();
    assert!(err.message.contains("OCI") && !err.message.contains("S3"), "unexpected msg: {}", err.message);
}

#[test]
fn manifest_json_parser_hardening() {
    let hex = "c".repeat(64);
    let hex2 = "d".repeat(64);
    // Duplicate key rejected.
    let dup = format!(
        "{{\"schemaVersion\":2,\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":10}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&dup, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Leading zero in number rejected.
    let lz = format!(
        "{{\"schemaVersion\":02,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":10}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&lz, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Multiple matching layers rejected as ambiguous.
    let multi = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":10}},\
{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex2}\",\"size\":12}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&multi, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Wrong mediaType on title-matched layer rejected.
    let bad_mt = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"application/octet-stream\",\"digest\":\"sha256:{hex}\",\"size\":10,\
\"annotations\":{{\"{OCI_TITLE_ANNOTATION}\":\"{MANIFEST_KEY}\"}}}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&bad_mt, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // B-9: Missing mediaType on title-matched layer rejected.
    let missing_mt = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"digest\":\"sha256:{hex}\",\"size\":10,\
\"annotations\":{{\"{OCI_TITLE_ANNOTATION}\":\"{MANIFEST_KEY}\"}}}}]}}"
    );
    assert_eq!(parse_manifest_layer_descriptor(&missing_mt, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // Layer size capped at MAX_MANIFEST_BYTES.
    let too_big = format!(
        "{{\"schemaVersion\":2,\"artifactType\":\"{OCI_ARTIFACT_TYPE}\",\
\"layers\":[{{\"mediaType\":\"{OCI_MANIFEST_LAYER_MEDIA_TYPE}\",\"digest\":\"sha256:{hex}\",\"size\":{}}}]}}",
        MAX_MANIFEST_BYTES + 1
    );
    assert_eq!(parse_manifest_layer_descriptor(&too_big, MAX_MANIFEST_BYTES).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);
}

fn parse_content_length_header(raw_headers: &[u8]) -> std::result::Result<Option<usize>, String> {
    let text = std::str::from_utf8(raw_headers).map_err(|_| "invalid UTF-8 in HTTP headers".to_string())?;
    let mut lines = text.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    if req_line.is_empty() || req_line.bytes().any(|b| b == b'\r' || b == b'\n') {
        return Err("malformed HTTP request line".to_string());
    }
    let mut content_length = None;
    for line in lines {
        if line.bytes().any(|b| b == b'\r' || b == b'\n') {
            return Err("bare CR/LF in HTTP header".to_string());
        }
        let (name, value) = line.split_once(':').ok_or_else(|| "malformed HTTP header line".to_string())?;
        let valid_name = !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b));
        if !valid_name {
            return Err("invalid HTTP header name".to_string());
        }
        if name.eq_ignore_ascii_case("content-length") {
            let trimmed = value.trim_matches(|c| c == ' ' || c == '\t');
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid Content-Length value".to_string());
            }
            let parsed = trimmed.parse::<usize>().map_err(|_| "Content-Length overflow".to_string())?;
            if content_length.replace(parsed).is_some() {
                return Err("duplicate Content-Length header".to_string());
            }
        }
    }
    Ok(content_length)
}

fn read_http_request(s: &mut std::net::TcpStream) -> std::result::Result<bool, String> {
    const MAX_HEADER_BYTES: usize = 64 * 1024;
    let mut req = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let hdr_end = loop {
        match s.read(&mut chunk) {
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Ok(0) if req.is_empty() => return Ok(false),
            Ok(0) => return Err("unexpected EOF before end of HTTP headers".to_string()),
            Err(e) => return Err(format!("read HTTP headers: {e}")),
            Ok(n) => {
                req.extend_from_slice(&chunk[..n]);
                if let Some(pos) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos;
                }
                if req.len() > MAX_HEADER_BYTES {
                    return Err("HTTP headers exceed maximum size".to_string());
                }
            }
        }
    };
    let content_length = parse_content_length_header(&req[..hdr_end])?;
    if let Some(cl) = content_length {
        let mut have = req.len().saturating_sub(hdr_end + 4);
        while have < cl {
            let need = (cl - have).min(chunk.len());
            match s.read(&mut chunk[..need]) {
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(0) => return Err("unexpected EOF in HTTP request body".to_string()),
                Err(e) => return Err(format!("read HTTP request body: {e}")),
                Ok(n) => have += n,
            }
        }
    } else {
        s.set_nonblocking(true).map_err(|e| format!("set_nonblocking(true): {e}"))?;
        let drain_res = loop {
            match s.read(&mut chunk) {
                Ok(0) => break Ok(()),
                Ok(_) => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break Ok(()),
                Err(e) => break Err(format!("drain HTTP request body: {e}")),
            }
        };
        let restore_res = s.set_nonblocking(false).map_err(|e| format!("set_nonblocking(false): {e}"));
        restore_res?;
        drain_res?;
    }
    Ok(true)
}

fn serve_one(listener: &TcpListener, raw: &[u8]) {
    if let Ok((mut s, _)) = listener.accept() {
        let resp = match read_http_request(&mut s) {
            Ok(true) => raw,
            Ok(false) => return,
            Err(_) => b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        };
        let _ = s.write_all(resp);
        let _ = s.flush();
        let _ = s.shutdown(std::net::Shutdown::Write);
    }
}

#[test]
fn mock_http_header_parser_rejects_malformed_lines() {
    assert_eq!(parse_content_length_header(b"PUT /x HTTP/1.1\r\ncOnTeNt-LeNgTh:\t 12 \r\nHost: h").unwrap(), Some(12));
    assert_eq!(parse_content_length_header(b"GET /x HTTP/1.1\r\nHost: h").unwrap(), None);
    for bad in [
        b"PUT /x HTTP/1.1\r\nContent-Length : 5".as_slice(),
        b"PUT /x HTTP/1.1\r\n Content-Length: 5",
        b"PUT /x HTTP/1.1\r\nNoColonHeader",
        b"PUT /x HTTP/1.1\r\nX-A: b\rX-C: d",
        b"PUT /x HTTP/1.1\r\nX-A: b\nX-C: d",
        b"PUT /x HTTP/1.1\r\nContent-Length: +5",
        b"PUT /x HTTP/1.1\r\nContent-Length: 5\r\nContent-Length: 5",
        b"PUT /x HTTP/1.1\r\nX-Bad: \xff",
    ] {
        assert!(parse_content_length_header(bad).is_err(), "accepted {bad:?}");
    }
}

#[test]
fn put_status_restricted_and_digest_verified() {
    let data = b"oci-put-test-payload";
    let hex = hex32(&sha256_bytes(data));
    let spawn_upload = |put_resp: String| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            serve_one(&listener, b"HTTP/1.1 202 Accepted\r\nLocation: /v2/pgarbor/db/blobs/uploads/1\r\nContent-Length: 0\r\n\r\n");
            serve_one(&listener, put_resp.as_bytes());
        });
        format!("http://{addr}")
    };

    // 204 on PUT blob rejected (must be 200 or 201).
    let mut cfg = OciConfig::new(spawn_upload("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".into()), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).is_err());

    // 202 on PUT blob rejected.
    let mut cfg = OciConfig::new(spawn_upload("HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n".into()), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).is_err());

    // 201 with missing docker-content-digest rejected as DATA_CORRUPTED.
    let mut cfg = OciConfig::new(
        spawn_upload("HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n".into()),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert!(err.message.contains("missing Docker-Content-Digest"), "unexpected msg: {}", err.message);

    // 201 with mismatched docker-content-digest rejected as DATA_CORRUPTED.
    let bad_digest = "0".repeat(64);
    let mut cfg = OciConfig::new(
        spawn_upload(format!("HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{bad_digest}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert_eq!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    // 200 with matching docker-content-digest succeeds.
    let mut cfg = OciConfig::new(
        spawn_upload(format!("HTTP/1.1 200 OK\r\nDocker-Content-Digest: sha256:{hex}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().upload_blob(&hex, data).is_ok());

    // PUT manifest: 204 rejected and mismatched docker-content-digest rejected.
    let spawn_manifest_put = |put_resp: String| -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        std::thread::spawn(move || {
            for _ in 0..2 {
                // HEAD empty config + HEAD manifest blob -> 200 present
                serve_one(&listener, b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            }
            // PUT manifest -> scripted response
            serve_one(&listener, put_resp.as_bytes());
        });
        format!("http://{addr}")
    };

    let mut cfg = OciConfig::new(spawn_manifest_put("HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n".into()), "pgarbor/db", "latest");
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().put_manifest(data).is_err());

    let mut cfg = OciConfig::new(
        spawn_manifest_put("HTTP/1.1 201 Created\r\nContent-Length: 0\r\n\r\n".into()),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    let err = OciObjectStore::new(cfg).unwrap().put_manifest(data).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::DATA_CORRUPTED);
    assert!(err.message.contains("missing Docker-Content-Digest"), "unexpected msg: {}", err.message);

    let mut cfg = OciConfig::new(
        spawn_manifest_put(format!("HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{bad_digest}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert_eq!(OciObjectStore::new(cfg).unwrap().put_manifest(data).unwrap_err().sqlstate, SqlState::DATA_CORRUPTED);

    let empty_hex = hex32(&sha256_bytes(EMPTY_CONFIG_BYTES));
    let manifest_json = encode_oci_manifest(&empty_hex, &hex, data.len());
    let manifest_body_hex = hex32(&sha256_bytes(manifest_json.as_bytes()));
    let mut cfg = OciConfig::new(
        spawn_manifest_put(format!("HTTP/1.1 201 Created\r\nDocker-Content-Digest: sha256:{manifest_body_hex}\r\nContent-Length: 0\r\n\r\n")),
        "pgarbor/db",
        "latest",
    );
    cfg.max_retries = 0;
    assert!(OciObjectStore::new(cfg).unwrap().put_manifest(data).is_ok());
}
