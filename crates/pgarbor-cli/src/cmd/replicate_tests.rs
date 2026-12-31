use super::*;
use pgarbor::{Database, OpenOptions, SessionOptions, StatementResult};
use std::io::Write;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct TestBuf(Arc<Mutex<Vec<u8>>>);

impl TestBuf {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("lock")).into_owned()
    }
}

impl Write for TestBuf {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("lock").extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run_cli(args: &[&str]) -> (Exit, String, String) {
    let out = TestBuf::default();
    let err = TestBuf::default();
    let out_c = out.clone();
    let err_c = err.clone();
    let exit = crate::run_with(args.iter().copied(), |cli| {
        Ctx::with_sinks(cli.json, Box::new(out_c), Box::new(err_c))
    });
    (exit, out.text(), err.text())
}

fn dump_rows(db: &Database, sql: &str) -> Vec<Vec<String>> {
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(sql)
        .expect("query")
        .into_iter()
        .filter_map(|o| match o.result {
            StatementResult::Rows { rows, .. } => Some(rows),
            _ => None,
        })
        .flatten()
        .map(|r| r.into_iter().map(|d| format!("{d:?}")).collect())
        .collect()
}

#[test]
fn replicate_once_status_verify_and_pitr_restore_json() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("live.pga");
    let store_dir = dir.path().join("store");
    let pitr_path = dir.path().join("pitr.pga");
    let full_path = dir.path().join("full.pga");

    let db_s = db_path.to_str().expect("utf8");
    let store_s = store_dir.to_str().expect("utf8");
    let pitr_s = pitr_path.to_str().expect("utf8");
    let full_s = full_path.to_str().expect("utf8");

    // Status on an empty store succeeds with initialized=false.
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "status", "--target", store_s]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["initialized"], false);
    assert_eq!(v["segment_count"], 0);

    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    {
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE items (id int primary key, body text)").expect("ddl");
        s.simple_query("INSERT INTO items VALUES (1, 'one'), (2, 'two')").expect("ins1");
    }
    let seq1 = db.engine().container().commit_seq().0;
    let rows1 = dump_rows(&db, "SELECT id, body FROM items ORDER BY id");
    db.close().expect("close");
    drop(db);

    // Base snapshot sync.
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["committed"], true);
    assert_eq!(v["kind"], "base");
    assert_eq!(v["commit_seq"], seq1);

    // Second sync at same commit_seq is a no-op.
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["committed"], false);

    // Append more writes and sync incremental segment.
    let db = Database::open(&db_path, OpenOptions::default()).expect("reopen");
    {
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("INSERT INTO items VALUES (3, 'three')").expect("ins2");
        s.simple_query("UPDATE items SET body = 'one-v2' WHERE id = 1").expect("upd");
    }
    let seq2 = db.engine().container().commit_seq().0;
    let rows2 = dump_rows(&db, "SELECT id, body FROM items ORDER BY id");
    db.close().expect("close");
    drop(db);
    assert!(seq2 > seq1);

    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["committed"], true);
    assert_eq!(v["kind"], "incremental");
    assert_eq!(v["commit_seq"], seq2);

    // Status reports 2 segments (1 base, 1 incremental).
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "status", "--target", store_s]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["initialized"], true);
    assert_eq!(v["segment_count"], 2);
    assert_eq!(v["base_segments"], 1);
    assert_eq!(v["incremental_segments"], 1);
    assert_eq!(v["latest_commit_seq"], seq2);

    // Human status works too.
    let (e, out, err) = run_cli(&["pgarbor", "replicate", "status", "--target", store_s]);
    assert_eq!(e, Exit::OK, "err={err}");
    assert!(out.contains("segments: 2 (1 base, 1 incremental)"), "out={out}");

    // Verify passes.
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "verify", "--target", store_s]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["ok"], true);
    assert_eq!(v["segments_verified"], 2);

    // PITR restore to seq1.
    let seq1_s = seq1.to_string();
    let (e, out, err) = run_cli(&[
        "pgarbor", "--json", "replicate", "restore", "--target", store_s, "--to", pitr_s, "--commit-seq", &seq1_s,
    ]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["commit_seq"], seq1);
    assert_eq!(v["segments_applied"], 1);
    let pitr_db = Database::open(&pitr_path, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open pitr");
    assert_eq!(dump_rows(&pitr_db, "SELECT id, body FROM items ORDER BY id"), rows1);
    pitr_db.close().expect("close pitr");

    // Full restore to latest (seq2).
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "restore", "--target", store_s, "--to", full_s]);
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(&out).expect("json");
    assert_eq!(v["commit_seq"], seq2);
    assert_eq!(v["segments_applied"], 2);
    let full_db = Database::open(&full_path, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open full");
    assert_eq!(dump_rows(&full_db, "SELECT id, body FROM items ORDER BY id"), rows2);
    full_db.close().expect("close full");
}

#[test]
fn replicate_rejects_missing_target_and_zero_interval() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("app.pga");
    let store_dir = dir.path().join("store");
    let db_s = db_path.to_str().expect("utf8");
    let store_s = store_dir.to_str().expect("utf8");

    let (e, _, err) = run_cli(&["pgarbor", "replicate", db_s, "--once"]);
    assert_eq!(e, Exit::USAGE, "err={err}");

    let (e, _, err) = run_cli(&["pgarbor", "replicate", db_s, "--target", store_s, "--interval", "0"]);
    assert_eq!(e, Exit::USAGE, "err={err}");
}

#[test]
fn replicate_interval_exits_cleanly_on_shutdown_signal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("loop.pga");
    let store_dir = dir.path().join("store");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    db.close().expect("close");
    drop(db);

    let db_s = db_path.to_str().expect("utf8");
    let store_s = store_dir.to_str().expect("utf8");
    let handle = std::thread::spawn(|| {
        std::thread::sleep(Duration::from_millis(40));
        crate::signals::request_shutdown();
    });
    let (e, out, err) = run_cli(&[
        "pgarbor", "--json", "replicate", db_s, "--target", store_s, "--interval", "500",
    ]);
    handle.join().expect("join");
    crate::signals::reset();
    assert_eq!(e, Exit::OK, "err={err}");
    let v: serde_json::Value = serde_json::from_str(out.trim()).expect("json line");
    assert_eq!(v["committed"], true);
    assert_eq!(v["kind"], "base");
}

#[test]
fn replicate_encrypted_container_fails_closed_with_0a000() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("enc.pga");
    let key_path = dir.path().join("enc.key");
    let store_dir = dir.path().join("store");
    std::fs::write(&key_path, format!("{}\n", "ab".repeat(32))).expect("write key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600)).expect("chmod 600");
    }
    let db_s = db_path.to_str().expect("utf8");
    let key_s = key_path.to_str().expect("utf8");
    let store_s = store_dir.to_str().expect("utf8");

    let (e, _, err) = run_cli(&["pgarbor", "init", "--encrypt", "--key-file", key_s, db_s]);
    assert_eq!(e, Exit::OK, "err={err}");

    // Without --key-file: still fails closed with 0A000 REPL-OBJSTORE-ENC (exit 8).
    let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", store_s, "--once"]);
    assert_eq!(e, Exit::UNSUPPORTED, "err={err}");
    assert!(err.contains("0A000"), "err={err}");
    assert!(err.contains("REPL-OBJSTORE-ENC"), "err={err}");

    // With --key-file: also fails closed with 0A000 REPL-OBJSTORE-ENC (exit 8).
    let (e, _, err) = run_cli(&[
        "pgarbor", "--json", "replicate", "--key-file", key_s, db_s, "--target", store_s, "--once",
    ]);
    assert_eq!(e, Exit::UNSUPPORTED, "err={err}");
    assert!(err.contains("0A000"), "err={err}");
    assert!(err.contains("REPL-OBJSTORE-ENC"), "err={err}");
}

#[test]
fn replicate_verify_fails_on_tampered_object() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("live.pga");
    let store_dir = dir.path().join("store");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    {
        let mut s = db.session("main", SessionOptions::default()).expect("session");
        s.simple_query("CREATE TABLE t (id int primary key, v text)").expect("ddl");
        s.simple_query("INSERT INTO t VALUES (1, 'hello')").expect("ins");
    }
    db.close().expect("close");
    drop(db);

    let db_s = db_path.to_str().expect("utf8");
    let store_s = store_dir.to_str().expect("utf8");
    let (e, _, err) = run_cli(&["pgarbor", "replicate", db_s, "--target", store_s, "--once"]);
    assert_eq!(e, Exit::OK, "err={err}");

    // Corrupt the first segment file found.
    let seg_dir = store_dir.join("segments");
    let seg_path = std::fs::read_dir(&seg_dir)
        .expect("read segments dir")
        .next()
        .expect("segment")
        .expect("entry")
        .path();
    let mut bytes = std::fs::read(&seg_path).expect("read seg");
    bytes[0] ^= 0xFF;
    std::fs::write(&seg_path, &bytes).expect("corrupt seg");

    let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", "verify", "--target", store_s]);
    assert_eq!(e, Exit::CORRUPT, "err={err}");
}

#[test]
fn replicate_s3_uri_wiring_and_https_fail_closed() {
    use std::collections::BTreeMap;
    use std::io::{BufRead, BufReader, Read};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let ep = format!("http://{}", listener.local_addr().expect("addr"));
    let objs: Arc<Mutex<BTreeMap<String, Vec<u8>>>> = Arc::new(Mutex::new(BTreeMap::new()));
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let mut r = BufReader::new(conn.try_clone().expect("clone"));
            let mut line = String::new();
            if r.read_line(&mut line).unwrap_or(0) == 0 { continue; }
            let mut parts = line.split_whitespace();
            let (m, path) = (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string());
            let mut cl = 0usize;
            loop {
                let mut h = String::new();
                if r.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" { break; }
                if let Some((k, v)) = h.trim_end().split_once(':') && k.eq_ignore_ascii_case("content-length") {
                    cl = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; cl];
            if cl > 0 { let _ = r.read_exact(&mut body); }
            let mut w = conn;
            match m.as_str() {
                "PUT" => {
                    objs.lock().expect("lock").insert(path, body);
                    let _ = w.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
                "HEAD" => match objs.lock().expect("lock").get(&path) {
                    Some(b) => { let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes()); }
                    None => { let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); }
                },
                "GET" => match objs.lock().expect("lock").get(&path) {
                    Some(b) => {
                        let _ = w.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", b.len()).as_bytes());
                        let _ = w.write_all(b);
                    }
                    None => { let _ = w.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"); }
                },
                _ => {}
            }
        }
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("src.pga");
    let restored = dir.path().join("out.pga");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    db.session("main", SessionOptions::default()).expect("s").simple_query("CREATE TABLE t(id int); INSERT INTO t VALUES (7)").expect("q");
    db.close().expect("close");
    drop(db);
    let (db_s, out_s) = (db_path.to_str().expect("u"), restored.to_str().expect("u"));
    let target = "s3://cli-test/pfx";
    let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", db_s, "--target", target, "--endpoint", &ep, "--region", "us-west-2", "--once"]);
    assert_eq!(e, Exit::OK, "err={err}");
    let (e, out, err) = run_cli(&["pgarbor", "--json", "replicate", "verify", "--target", target, "--endpoint", &ep]);
    assert_eq!(e, Exit::OK, "err={err} out={out}");
    let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", "restore", "--target", target, "--endpoint", &ep, "--to", out_s]);
    assert_eq!(e, Exit::OK, "err={err}");
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0").expect("bind").local_addr().expect("addr").port();
    let closed_https = format!("https://127.0.0.1:{closed_port}");
    let (e, _, err) = run_cli(&["pgarbor", "--json", "replicate", "status", "--target", target, "--endpoint", &closed_https]);
    assert_ne!(e, Exit::UNSUPPORTED, "err={err}");
    assert!(!err.contains("0A000"), "err={err}");
    let (e, _, err) = run_cli(&["pgarbor", "replicate", "status", "--target", out_s, "--endpoint", &ep]);
    assert_eq!(e, Exit::USAGE, "err={err}");
}
