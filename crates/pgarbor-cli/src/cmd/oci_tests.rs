use super::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

#[derive(Default)]
struct MockState { blobs: HashMap<String, Vec<u8>>, manifests: HashMap<String, Vec<u8>>, next_upload: u64 }

struct MockOci { endpoint: String, state: Arc<Mutex<MockState>>, stop: Arc<AtomicBool>, handle: Option<thread::JoinHandle<()>> }
impl MockOci {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let (state, stop) = (Arc::new(Mutex::new(MockState::default())), Arc::new(AtomicBool::new(false)));
        let (st, sd) = (state.clone(), stop.clone());
        let handle = thread::spawn(move || {
            while !sd.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                        handle_conn(&mut s, &st);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                    Err(_) => break,
                }
            }
        });
        Self { endpoint: format!("http://{addr}"), state, stop, handle: Some(handle) }
    }
}
impl Drop for MockOci {
    fn drop(&mut self) { self.stop.store(true, Ordering::Relaxed); if let Some(h) = self.handle.take() { let _ = h.join(); } }
}

fn resp(s: &mut TcpStream, status: &str, hdrs: &[(&str, &str)], body: &[u8]) {
    let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    if !hdrs.iter().any(|(k, _)| k.eq_ignore_ascii_case("content-length")) {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (k, v) in hdrs { head.push_str(&format!("{k}: {v}\r\n")); }
    head.push_str("\r\n");
    let _ = s.write_all(head.as_bytes());
    if !body.is_empty() { let _ = s.write_all(body); }
    let _ = s.flush();
}

fn handle_conn(s: &mut TcpStream, state: &Arc<Mutex<MockState>>) {
    let (mut buf, mut tmp) = (Vec::new(), [0u8; 4096]);
    let hdr_end = loop {
        match s.read(&mut tmp) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") { break p + 4; }
            }
        }
    };
    let hdr = String::from_utf8_lossy(&buf[..hdr_end]).into_owned();
    let mut lines = hdr.split("\r\n");
    let parts: Vec<&str> = lines.next().unwrap_or("").split_whitespace().collect();
    if parts.len() < 2 { return; }
    let (method, target) = (parts[0], parts[1]);
    let content_len: usize = lines.find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length").then(|| v.trim().parse().ok()).flatten()
    }).unwrap_or(0);
    while buf.len() < hdr_end + content_len {
        match s.read(&mut tmp) { Ok(0) | Err(_) => break, Ok(n) => buf.extend_from_slice(&tmp[..n]) }
    }
    let body = &buf[hdr_end..hdr_end + content_len.min(buf.len() - hdr_end)];
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut st = state.lock().expect("lock");
    if let Some(rest) = path.strip_prefix("/v2/") {
        if let Some((repo, _)) = rest.split_once("/blobs/uploads/") && method == "POST" {
            st.next_upload += 1;
            let loc = format!("/v2/{repo}/blobs/uploads/{}", st.next_upload);
            return resp(s, "202 Accepted", &[("Location", &loc)], b"");
        }
        if rest.contains("/blobs/uploads/") && method == "PUT" {
            let d = query.split('&').find_map(|p| p.strip_prefix("digest=")).unwrap_or("");
            st.blobs.insert(d.to_string(), body.to_vec());
            return resp(s, "201 Created", &[("Docker-Content-Digest", d)], b"");
        }
        if let Some((_, digest)) = rest.split_once("/blobs/") {
            return match st.blobs.get(digest) {
                Some(b) if method == "HEAD" => resp(s, "200 OK", &[("Content-Length", &b.len().to_string())], b""),
                Some(b) => resp(s, "200 OK", &[], b),
                None => resp(s, "404 Not Found", &[], b""),
            };
        }
        if let Some((_, tag)) = rest.split_once("/manifests/") {
            if method == "PUT" {
                let digest = format!("sha256:{}", pgarbor_repl::capsule::sha256_hex(body));
                st.manifests.insert(tag.to_string(), body.to_vec());
                return resp(s, "201 Created", &[("Docker-Content-Digest", &digest)], b"");
            }
            return match st.manifests.get(tag) {
                Some(m) => resp(s, "200 OK", &[], if method == "HEAD" { &[] } else { m }),
                None => resp(s, "404 Not Found", &[], b""),
            };
        }
    }
    resp(s, "404 Not Found", &[], b"");
}

fn seed_db(path: &Path, email: &str) {
    let db = Database::create(path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    exec_sql(&mut s, &format!("CREATE TABLE users (id integer primary key, email text not null); INSERT INTO users VALUES (1, '{email}'), (2, 'bob@secret.corp');")).expect("seed");
    s.close(); db.close().expect("close");
}

fn read_emails(path: &Path) -> Vec<String> {
    let db = Database::open(path, OpenOptions { read_only: true, ..OpenOptions::default() }).expect("open");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let rows = text_rows(&mut s, "SELECT email FROM users ORDER BY id").expect("select");
    s.close(); db.close().expect("close");
    rows.into_iter().map(|r| r[0].clone().unwrap_or_default()).collect()
}

#[test]
fn uri_parser_accepts_valid_and_rejects_bad_refs() {
    let r = OciRef::parse("oci://127.0.0.1:5000/pgarbor/app:v1").expect("parse");
    assert_eq!((r.endpoint.as_str(), r.repository.as_str(), r.tag.as_str()), ("http://127.0.0.1:5000", "pgarbor/app", "v1"));
    let r2 = OciRef::parse("oci+http://[::1]:5050/org/db").expect("ipv6 default tag");
    assert_eq!((r2.endpoint.as_str(), r2.tag.as_str()), ("http://[::1]:5050", "latest"));
    let r3 = OciRef::parse("oci+https://ghcr.io/org/db:latest").expect("https");
    assert_eq!((r3.endpoint.as_str(), r3.repository.as_str(), r3.tag.as_str()), ("https://ghcr.io", "org/db", "latest"));
    let r4 = OciRef::parse("oci+https://[::1]:8443/org/db").expect("https ipv6");
    assert_eq!((r4.endpoint.as_str(), r4.repository.as_str(), r4.tag.as_str()), ("https://[::1]:8443", "org/db", "latest"));
    for bad in ["http://127.0.0.1:5000/org/db", "oci://u:p@127.0.0.1:5000/org/db:v1", "oci://127.0.0.1:5000/org/db@sha256:0000", "oci://127.0.0.1:5000/org/db:", "oci://127.0.0.1:5000", "oci://127.0.0.1:5000/org/db?x=1"] {
        assert!(OciRef::parse(bad).is_err(), "expected error for {bad}");
    }
}

#[test]
fn auth_env_resolution_rules() {
    let lk = |p: &'static [(&'static str, &'static str)]| move |k: &str| Ok(p.iter().find(|(pk, _)| *pk == k).map(|(_, v)| (*v).to_string()));
    assert!(resolve_oci_auth_from(lk(&[])).expect("none").is_none());
    assert!(matches!(resolve_oci_auth_from(lk(&[("PGARBOR_OCI_TOKEN", "tok")])).expect("bearer"), Some(OciAuth::Bearer { token }) if token == "tok"));
    assert!(matches!(resolve_oci_auth_from(lk(&[("PGARBOR_OCI_USERNAME", "u"), ("PGARBOR_OCI_PASSWORD", "p")])).expect("basic"), Some(OciAuth::Basic { username, password }) if username == "u" && password == "p"));
    assert!(resolve_oci_auth_from(lk(&[("PGARBOR_OCI_USERNAME", "u")])).is_err());
    assert!(resolve_oci_auth_from(lk(&[("PGARBOR_OCI_PASSWORD", "p")])).is_err());
    assert!(resolve_oci_auth_from(lk(&[("PGARBOR_OCI_TOKEN", "t"), ("PGARBOR_OCI_USERNAME", "u"), ("PGARBOR_OCI_PASSWORD", "p")])).is_err());
    assert!(resolve_oci_auth_from(|_| Err(CliError::refused("non-utf8"))).is_err());
}

#[cfg(unix)]
#[test]
fn set_private_mode_sets_0600_and_refuses_symlink() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().expect("td");
    let file = dir.path().join("tmp.pga");
    fs::write(&file, b"data").expect("write");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).expect("chmod 0644");
    set_private_mode(&file).expect("set_private_mode");
    let mode = fs::symlink_metadata(&file).expect("meta").permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let link = dir.path().join("link.pga");
    std::os::unix::fs::symlink(&file, &link).expect("symlink");
    assert!(set_private_mode(&link).is_err(), "symlink must be refused via O_NOFOLLOW");
    assert!(set_private_mode(dir.path()).is_err(), "directory must be refused");
}

#[test]
fn finalize_output_force_preserves_wal_sidecar_on_rename_failure() {
    let dir = tempfile::tempdir().expect("td");
    let src = dir.path().join("src.pga");
    fs::write(&src, b"new-db").expect("write src");
    let dst = dir.path().join("dst.pga");
    fs::create_dir(&dst).expect("mkdir dst so rename fails");
    let wal = pgarbor_storage::wal::wal_path_for(&dst);
    fs::write(&wal, b"keep-wal").expect("write wal");
    assert!(finalize_output(&src, &dst, true).is_err());
    assert_eq!(fs::read(&wal).expect("wal intact"), b"keep-wal");
}

#[test]
fn mask_rejects_non_public_and_non_table_and_reports_branches_omitted() {
    let dir = tempfile::tempdir().expect("td");
    let db_path = dir.path().join("multi.pga");
    let db = Database::create(&db_path, OpenOptions::default()).expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("sess");
    exec_sql(&mut s, "CREATE TABLE users (id int primary key, email text); INSERT INTO users VALUES (1, 'a@secret.corp');").expect("seed");
    s.close();
    db.create_branch("feat", "main").expect("branch");
    db.close().expect("close");
    drop(db);

    let rules = MaskRules::parse("[mask]\n\"users.email\" = \"email\"\n").expect("mask");
    let salt = b"test-salt";
    let masked_out = dir.path().join("masked.pga");
    let omitted = mask_database_to_temp(&db_path, &masked_out, &rules, salt).expect("mask ok");
    assert_eq!(omitted, 1);

    // Push masked DB with extra branch emits branches_omitted in JSON report.
    let srv = MockOci::start();
    let uri = format!("oci://{}/pgarbor/omitted:v1", srv.endpoint.trim_start_matches("http://"));
    let mask_file = dir.path().join("mask.toml");
    fs::write(&mask_file, "[mask]\n\"users.email\" = \"email\"\n").expect("write mask");
    let out_buf = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
    let err_buf = std::sync::Arc::new(Mutex::new(Vec::<u8>::new()));
    struct SharedBuf(std::sync::Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> { self.0.lock().expect("lock").extend_from_slice(b); Ok(b.len()) }
        fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
    }
    let mut ctx = Ctx::with_sinks(true, Box::new(SharedBuf(out_buf.clone())), Box::new(SharedBuf(err_buf)));
    let push_args = PushArgs { file: Some(db_path.clone()), db: crate::cli::DbFlag::default(), to: uri.clone(), endpoint: None, mask: Some(mask_file.clone()), verify: false, timeout_secs: Some(5), max_retries: Some(1) };
    assert_eq!(run_push(&mut ctx, &push_args).expect("push"), Exit::OK);
    let json: serde_json::Value = serde_json::from_slice(&out_buf.lock().expect("lock")).expect("json");
    assert_eq!(json["branches_omitted"], 1);

    // Reject --branch on oci:// pull and load mask file before connecting.
    let bad_pull = PullArgs { from: uri.clone(), out: dir.path().join("b.pga"), mask: None, sample_rows: None, tables: Vec::new(), branch: "feat".into(), endpoint: None, verify: false, timeout_secs: Some(5), max_retries: Some(1), force: false };
    assert_eq!(run_pull_oci(&mut ctx, &bad_pull).expect_err("branch unsupported").exit, Exit::USAGE);
    let early_mask = PullArgs { from: "oci://127.0.0.1:1/org/db:v1".into(), out: dir.path().join("m.pga"), mask: Some(dir.path().join("missing-mask.toml")), sample_rows: None, tables: Vec::new(), branch: "main".into(), endpoint: None, verify: false, timeout_secs: Some(1), max_retries: Some(0), force: false };
    let mask_err = run_pull_oci(&mut ctx, &early_mask).expect_err("missing mask before download");
    assert!(mask_err.message.contains("mask file"), "got: {}", mask_err.message);

    // Dangling symlink at --out is rejected without --force (B-10).
    #[cfg(unix)]
    {
        let link = dir.path().join("dangling.pga");
        std::os::unix::fs::symlink(dir.path().join("nonexistent.pga"), &link).expect("symlink");
        let sym_pull = PullArgs { from: uri, out: link, mask: None, sample_rows: None, tables: Vec::new(), branch: "main".into(), endpoint: None, verify: false, timeout_secs: Some(5), max_retries: Some(1), force: false };
        assert_eq!(run_pull_oci(&mut ctx, &sym_pull).expect_err("dangling symlink").exit, Exit::EXISTS);
    }

    // Non-public schema table fails closed.
    let ns_path = dir.path().join("ns.pga");
    let ns_db = Database::create(&ns_path, OpenOptions::default()).expect("create ns");
    let mut s = ns_db.session("main", SessionOptions::default()).expect("sess");
    exec_sql(&mut s, "CREATE SCHEMA billing; CREATE TABLE billing.cards (id int);").expect("billing");
    s.close(); ns_db.close().expect("close ns"); drop(ns_db);
    let ns_err = mask_database_to_temp(&ns_path, &dir.path().join("ns_masked.pga"), &MaskRules::default(), salt).expect_err("non-public rejected");
    assert!(ns_err.message.contains("billing.cards"), "got: {}", ns_err.message);

    // Non-'r' relkind (view) in public fails closed.
    let vw_path = dir.path().join("vw.pga");
    let vw_db = Database::create(&vw_path, OpenOptions::default()).expect("create vw");
    let mut s = vw_db.session("main", SessionOptions::default()).expect("sess");
    exec_sql(&mut s, "CREATE TABLE t (id int); CREATE VIEW v AS SELECT id FROM t;").expect("view");
    s.close(); vw_db.close().expect("close vw"); drop(vw_db);
    let vw_err = mask_database_to_temp(&vw_path, &dir.path().join("vw_masked.pga"), &MaskRules::default(), salt).expect_err("view rejected");
    assert!(vw_err.message.contains("public.v"), "got: {}", vw_err.message);
}

#[test]
fn push_delta_repush_verify_pull_and_mask_roundtrip() {
    let srv = MockOci::start();
    let dir = tempfile::tempdir().expect("td");
    let (db_path, raw_email) = (dir.path().join("src.pga"), "alice-pii@secret.corp");
    seed_db(&db_path, raw_email);
    let oci_uri = format!("oci://{}/pgarbor/app:dev", srv.endpoint.trim_start_matches("http://"));
    let mut ctx = Ctx::stdio(true, true, 0, crate::style::ColorWhen::Never);
    let push_args = PushArgs { file: Some(db_path.clone()), db: crate::cli::DbFlag::default(), to: oci_uri.clone(), endpoint: None, mask: None, verify: true, timeout_secs: Some(5), max_retries: Some(1) };
    assert_eq!(run_push(&mut ctx, &push_args).expect("push"), Exit::OK);
    let first_blobs = srv.state.lock().expect("lock").blobs.len();
    assert!(first_blobs >= 3);
    // No-op re-push deduplicates all blobs; incremental update uploads a delta.
    assert_eq!(run_push(&mut ctx, &push_args).expect("noop push"), Exit::OK);
    assert_eq!(srv.state.lock().expect("lock").blobs.len(), first_blobs);
    {
        let db = Database::open(&db_path, OpenOptions::default()).expect("open rw");
        let mut s = db.session("main", SessionOptions::default()).expect("sess");
        exec_sql(&mut s, "INSERT INTO users VALUES (3, 'carol@secret.corp');").expect("insert");
        s.close(); db.close().expect("close");
    }
    assert_eq!(run_push(&mut ctx, &push_args).expect("delta push"), Exit::OK);
    assert!(srv.state.lock().expect("lock").blobs.len() > first_blobs);
    // Pull raw and refuse overwrite without --force.
    let out_raw = dir.path().join("pulled.pga");
    let pull_args = PullArgs { from: oci_uri, out: out_raw.clone(), mask: None, sample_rows: None, tables: Vec::new(), branch: "main".into(), endpoint: None, verify: true, timeout_secs: Some(5), max_retries: Some(1), force: false };
    assert_eq!(run_pull_oci(&mut ctx, &pull_args).expect("pull"), Exit::OK);
    assert_eq!(read_emails(&out_raw), vec![raw_email, "bob@secret.corp", "carol@secret.corp"]);
    assert_eq!(run_pull_oci(&mut ctx, &pull_args).expect_err("exists").exit, Exit::EXISTS);
    // Pull with --mask scrubs output and leaves no temp dirs.
    let mask_file = dir.path().join("mask.toml");
    fs::write(&mask_file, "[mask]\n\"users.email\" = \"email\"\n").expect("mask");
    let out_masked = dir.path().join("pulled_masked.pga");
    assert_eq!(run_pull_oci(&mut ctx, &PullArgs { out: out_masked.clone(), mask: Some(mask_file.clone()), ..pull_args }).expect("pull masked"), Exit::OK);
    let masked_emails = read_emails(&out_masked);
    assert!(masked_emails.iter().all(|e| e.ends_with("@example.invalid")) && !masked_emails.iter().any(|e| e.contains("secret.corp")));
    // Push with --mask never uploads raw PII and does not mutate source DB.
    let srv_masked = MockOci::start();
    let masked_uri = format!("oci://{}/pgarbor/safe:dev", srv_masked.endpoint.trim_start_matches("http://"));
    assert_eq!(run_push(&mut ctx, &PushArgs { to: masked_uri, mask: Some(mask_file), ..push_args }).expect("push masked"), Exit::OK);
    assert!(srv_masked.state.lock().expect("lock").blobs.values().all(|b| !b.windows(raw_email.len()).any(|w| w == raw_email.as_bytes())));
    assert_eq!(read_emails(&db_path), vec![raw_email, "bob@secret.corp", "carol@secret.corp"]);
    assert!(fs::read_dir(dir.path()).expect("ls").filter_map(Result::ok).all(|e| !e.file_name().to_string_lossy().starts_with(".pgarbor-oci-")));
}
