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
                    let _ = w.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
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
                st.manifests.insert(path.to_string(), (ct, body));
                let _ = w.write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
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
fn tls_fails_closed_auth_validated_and_redacted() {
    let err = OciObjectStore::new(OciConfig::new("https://registry.example.com", "pgarbor/db", "latest")).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED);
    assert!(err.detail.as_deref().unwrap_or("").contains("OCI-TLS"));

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

    for bad_repo in ["", "/a", "a/", "a/../b", "Upper/case", "a?b"] {
        assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000", bad_repo, "latest")).is_err());
    }
    for bad_tag in ["", ".bad", "-bad", "a/b", "a b"] {
        assert!(OciObjectStore::new(OciConfig::new("http://127.0.0.1:5000", "pgarbor/db", bad_tag)).is_err());
    }

    let ep = parse_http_endpoint("http://127.0.0.1:5000", "OCI", "OCI-TLS").expect("ep");
    assert!(resolve_upload_location("https://127.0.0.1:5000/v2/x", &ep, &"a".repeat(64)).unwrap_err().detail.as_deref().unwrap_or_default().contains("OCI-TLS"));
    assert!(resolve_upload_location("http://evil.example.com:5000/v2/x", &ep, &"a".repeat(64)).is_err());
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
