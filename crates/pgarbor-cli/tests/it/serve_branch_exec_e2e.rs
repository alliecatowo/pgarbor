#![cfg(unix)]

use crate::support;

use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use pgarbor_cli::exit::Exit;
use pgarbor_cli::paths::HandleOrigin;
use pgarbor_cli::{control_client::request_listener, serve_registry, signals};
use pgarbor_common::BranchId;
use pgarbor_wire::client::WireClient;
use support::*;

struct ServeGuard(Option<Child>);

impl ServeGuard {
    fn take(&mut self) -> Option<Child> {
        self.0.take()
    }
}

impl Drop for ServeGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            signals::send_signal(child.id(), signals::SIGTERM);
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                if child.try_wait().ok().flatten().is_some() {
                    return;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

fn parse_url_addr(url: &str) -> SocketAddr {
    assert!(url.starts_with("postgres://postgres@"), "unexpected DATABASE_URL: {url}");
    assert!(url.ends_with("/postgres?sslmode=disable"), "unexpected DATABASE_URL: {url}");
    let after_at = url.split_once('@').expect("URL contains @").1;
    let host_port = after_at.split_once('/').expect("URL contains /").0;
    host_port.parse().expect("valid host:port in DATABASE_URL")
}

fn query_single_text(addr: SocketAddr, sql: &str) -> String {
    let mut client = WireClient::connect_tcp(addr, "postgres", "postgres", None)
        .unwrap_or_else(|e| panic!("connect_tcp({addr}) failed: {e}"));
    let resp = client
        .simple_query(sql)
        .unwrap_or_else(|e| panic!("simple_query({sql}) failed: {e}"));
    assert!(resp.error.is_none(), "unexpected SQL error: {:?}", resp.error);
    let bytes = resp.results[0].rows[0][0]
        .as_ref()
        .expect("expected non-null value")
        .clone();
    let _ = client.terminate();
    String::from_utf8(bytes).expect("UTF-8 result")
}

#[test]
fn helper_verify_database_url_probe() {
    let Ok(expected_val) = std::env::var("PGARBOR_E2E_EXPECT_VAL") else {
        return;
    };
    let expected_branch = std::env::var("PGARBOR_E2E_EXPECT_BRANCH").expect("PGARBOR_E2E_EXPECT_BRANCH");
    let url_out = std::env::var("PGARBOR_E2E_URL_OUT").expect("PGARBOR_E2E_URL_OUT");
    let db_path = PathBuf::from(std::env::var("PGARBOR_E2E_DB_PATH").expect("PGARBOR_E2E_DB_PATH"));

    let url = std::env::var("DATABASE_URL").expect("DATABASE_URL must be injected");
    let branch = std::env::var("PGARBOR_BRANCH").expect("PGARBOR_BRANCH must be injected");
    let pgarbor_url = std::env::var("PGARBOR_URL").expect("PGARBOR_URL must be injected");
    assert_eq!(branch, expected_branch);
    assert_eq!(pgarbor_url, url);
    std::fs::write(&url_out, &url).expect("write DATABASE_URL to file");

    let addr = parse_url_addr(&url);
    let info = serve_registry::read_info(&db_path)
        .expect("read serve info inside child")
        .expect("serve info must exist while serve is running");
    assert!(info.control.is_some(), "serve.json control endpoint must stay populated: {info:?}");
    if expected_branch != "main" {
        assert!(
            info.listeners
                .iter()
                .any(|l| l.branch == expected_branch && l.on_demand && l.port == addr.port()),
            "expected active on-demand listener for {expected_branch} on port {} in {info:?}",
            addr.port()
        );
    }

    let actual = query_single_text(addr, "SELECT val FROM marker");
    assert_eq!(actual, expected_val, "branch {expected_branch} served unexpected value");
}

#[test]
fn serve_and_branch_exec_reuse_primary_and_on_demand_branches() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE marker(val text); INSERT INTO marker VALUES ('from_main')"));
    ok(c.run(&["branch", "create", "feature", "--from", "main", "--db", path(&c.db)]));
    json_ok(c.sql("feature", "UPDATE marker SET val = 'from_feature'"));

    let mut serve_child = c
        .command()
        .args(["serve", path(&c.db), "--host", "127.0.0.1", "--port", "0", "--auth", "trust"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn pgarbor serve");
    let stdout = serve_child.stdout.take().expect("serve stdout");
    let stderr = serve_child.stderr.take().expect("serve stderr");
    let stderr_handle = std::thread::spawn(move || {
        let mut buf = String::new();
        let mut reader = BufReader::new(stderr);
        let _ = std::io::Read::read_to_string(&mut reader, &mut buf);
        buf
    });
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let stdout_handle = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => {
                    let _ = tx.send(None);
                    break;
                }
                Ok(_) => {
                    let trimmed = line.trim().to_owned();
                    if trimmed.starts_with("pgarbor: listening on ") {
                        let _ = tx.send(Some(trimmed));
                        let mut sink = String::new();
                        let _ = std::io::Read::read_to_string(&mut reader, &mut sink);
                        break;
                    }
                }
            }
        }
    });

    let mut guard = ServeGuard(Some(serve_child));
    let Some(ready_line) = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("timed out waiting for pgarbor serve readiness line")
    else {
        let serve_stderr = stderr_handle.join().unwrap_or_default();
        panic!("pgarbor serve exited before printing readiness line; stderr={serve_stderr}");
    };
    let port_str = ready_line
        .strip_prefix("pgarbor: listening on 127.0.0.1:")
        .unwrap_or_else(|| panic!("unexpected readiness line: {ready_line}"));
    let primary_port: u16 = port_str.parse().expect("valid primary port");
    assert_ne!(primary_port, 0);

    // Discovery file and Unix control socket must already be live when readiness is announced.
    let info = serve_registry::read_info(&c.db)
        .expect("read serve info")
        .expect("serve info must exist");
    let control = info.control.as_ref().expect("ServeInfo.control must be non-null");
    assert!(!control.unix_path.is_empty(), "control.unix_path must not be empty");
    let control_sock = PathBuf::from(&control.unix_path);
    assert!(Path::new(&control_sock).exists(), "control socket must exist at {}", control_sock.display());
    assert_eq!(info.listeners.len(), 1);
    assert_eq!(info.listeners[0].branch, "main");
    assert_eq!(info.listeners[0].port, primary_port);
    assert!(!info.listeners[0].on_demand);

    let exe = std::env::current_exe().expect("current test executable");
    let exe_str = path(&exe);
    // The libtest filter is the helper's path inside the binary (module_path without the crate).
    let module = module_path!().split_once("::").expect("test module").1;
    let probe = format!("{module}::helper_verify_database_url_probe");

    // Primary branch: reuses primary serve listener while serve holds the container lock.
    let main_url_file = c.dir.path().join("main-url.txt");
    let main_out = c
        .command()
        .env("PGARBOR_E2E_EXPECT_BRANCH", "main")
        .env("PGARBOR_E2E_EXPECT_VAL", "from_main")
        .env("PGARBOR_E2E_URL_OUT", &main_url_file)
        .env("PGARBOR_E2E_DB_PATH", &c.db)
        .args([
            "branch",
            "exec",
            "main",
            "--db",
            path(&c.db),
            "--",
            exe_str,
            "--exact",
            &probe,
            "--nocapture",
        ])
        .output()
        .expect("run branch exec main");
    ok(main_out);
    let main_port = parse_url_addr(&std::fs::read_to_string(&main_url_file).expect("main URL")).port();
    assert_eq!(main_port, primary_port, "branch exec main must reuse primary serve port");

    // Secondary branch: spawns an on-demand loopback listener on a distinct port and cleans it up.
    let feature_url_file = c.dir.path().join("feature-url.txt");
    let feature_out = c
        .command()
        .env("PGARBOR_E2E_EXPECT_BRANCH", "feature")
        .env("PGARBOR_E2E_EXPECT_VAL", "from_feature")
        .env("PGARBOR_E2E_URL_OUT", &feature_url_file)
        .env("PGARBOR_E2E_DB_PATH", &c.db)
        .args([
            "branch",
            "exec",
            "feature",
            "--db",
            path(&c.db),
            "--",
            exe_str,
            "--exact",
            &probe,
            "--nocapture",
        ])
        .output()
        .expect("run branch exec feature");
    ok(feature_out);
    let feature_port = parse_url_addr(&std::fs::read_to_string(&feature_url_file).expect("feature URL")).port();
    assert_ne!(feature_port, primary_port, "branch exec feature must use an on-demand port");

    let cleanup_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let latest = serve_registry::read_info(&c.db)
            .expect("read serve info after feature exit")
            .expect("serve info must still exist");
        let on_demand_gone = latest.listeners.len() == 1
            && latest.listeners[0].branch == "main"
            && !latest.listeners[0].on_demand
            && latest.control.is_some();
        let port_closed = TcpStream::connect(("127.0.0.1", feature_port)).is_err();
        if on_demand_gone && port_closed {
            break;
        }
        assert!(
            Instant::now() < cleanup_deadline,
            "on-demand listener did not shut down: latest={latest:?}, port_closed={port_closed}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    // Failure/recovery path: nonexistent branch exits 5 while serve remains healthy.
    let missing = c.run(&["branch", "exec", "nonexistent", "--db", path(&c.db), "--", "true"]);
    code(&missing, 5);
    let primary_addr: SocketAddr = ([127, 0, 0, 1], primary_port).into();
    assert_eq!(query_single_text(primary_addr, "SELECT val FROM marker"), "from_main");

    // Graceful SIGTERM shutdown exits 0 and removes both serve.json and the control socket.
    let mut child = guard.take().expect("serve child");
    assert!(signals::send_signal(child.id(), signals::SIGTERM), "send SIGTERM to serve");
    let stop_deadline = Instant::now() + Duration::from_secs(10);
    let status = loop {
        if let Some(st) = child.try_wait().expect("poll serve exit") {
            break st;
        }
        assert!(Instant::now() < stop_deadline, "pgarbor serve did not exit within 10s of SIGTERM");
        std::thread::sleep(Duration::from_millis(25));
    };
    let _ = stdout_handle.join();
    let serve_stderr = stderr_handle.join().unwrap_or_default();
    assert_eq!(status.code(), Some(0), "serve did not exit 0 on SIGTERM; stderr={serve_stderr}");
    assert!(!serve_registry::info_path(&c.db).exists(), "serve.json must be removed on shutdown");
    assert!(!control_sock.exists(), "control socket must be removed on shutdown");
    ok(c.run(&["verify", path(&c.db)]));
}

/// Start `pgarbor serve` and wait until it announces its listener.
fn start_serve(c: &Cli) -> ServeGuard {
    let mut child = c
        .command()
        .args(["serve", path(&c.db), "--host", "127.0.0.1", "--port", "0", "--auth", "trust"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pgarbor serve");
    let stdout = child.stdout.take().expect("serve stdout");
    let guard = ServeGuard(Some(child));
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let ready = lines.any(|l| l.is_ok_and(|l| l.starts_with("pgarbor: listening on ")));
        let _ = tx.send(ready);
        lines.for_each(drop);
    });
    assert!(rx.recv_timeout(Duration::from_secs(10)).expect("serve readiness"), "serve exited early");
    guard
}

#[test]
fn served_branch_exec_follows_the_handle_identity_not_its_name() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE marker(val text); INSERT INTO marker VALUES ('from_main')"));
    ok(c.run(&["branch", "create", "feature", "--from", "main", "--db", path(&c.db)]));
    json_ok(c.sql("feature", "UPDATE marker SET val = 'original'"));
    let handle = c.dir.path().join("h.pgabranch");
    ok(c.run(&["branch", "link", "feature", path(&handle), "--db", path(&c.db)]));
    ok(c.run(&["branch", "rename", "feature", "old", "--db", path(&c.db)]));
    ok(c.run(&["branch", "create", "feature", "--from", "main", "--db", path(&c.db)]));
    json_ok(c.sql("feature", "UPDATE marker SET val = 'impostor'"));

    let other = Cli::new();
    other.init();
    let foreign = other.dir.path().join("foreign.pgabranch");
    ok(other.run(&["branch", "link", "main", path(&foreign), "--db", path(&other.db)]));

    let _serve = start_serve(&c);
    let exe = std::env::current_exe().expect("current test executable");
    let exec = |selector: &[&str], env_branch: Option<&str>, branch: &str, val: &str| {
        let mut command = c.command();
        command
            .env("PGARBOR_E2E_EXPECT_BRANCH", branch)
            .env("PGARBOR_E2E_EXPECT_VAL", val)
            .env("PGARBOR_E2E_URL_OUT", c.dir.path().join("url.txt"))
            .env("PGARBOR_E2E_DB_PATH", &c.db);
        if let Some(name) = env_branch {
            command.env("PGARBOR_BRANCH", name);
        }
        command
            .args(["branch", "exec"])
            .args(selector)
            .args(["--db", path(&c.db), "--", path(&exe), "--exact", "serve_branch_exec_e2e::helper_verify_database_url_probe", "--nocapture"])
            .output()
            .expect("run branch exec")
    };
    let by_handle = ["--handle", path(&handle)];
    ok(exec(&by_handle, None, "old", "original"));
    // $PGARBOR_BRANCH does not override the handle, but does apply without one.
    ok(exec(&by_handle, Some("feature"), "old", "original"));
    ok(exec(&[], Some("feature"), "feature", "impostor"));
    // No selector at all means the default branch.
    ok(exec(&[], None, "main", "from_main"));

    let refused = exec(&["--handle", path(&foreign)], None, "main", "from_main");
    assert_eq!(refused.status.code(), Some(65), "{}", String::from_utf8_lossy(&refused.stderr));
    let missing = exec(&["nope"], None, "nope", "");
    assert_eq!(missing.status.code(), Some(5), "{}", String::from_utf8_lossy(&missing.stderr));
}

/// SQL can rename a branch under a running listener. The listener stays on its branch, even when
/// another branch takes over the name.
#[test]
fn listeners_stay_on_their_branch_when_sql_reuses_its_name() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE marker(val text); INSERT INTO marker VALUES ('from_main')"));
    ok(c.run(&["branch", "create", "feature", "--from", "main", "--db", path(&c.db)]));
    json_ok(c.sql("feature", "UPDATE marker SET val = 'original'"));

    let _serve = start_serve(&c);
    let deadline = Instant::now() + Duration::from_secs(10);
    let info = loop {
        match serve_registry::read_info(&c.db).expect("read serve info") {
            Some(info) if info.control.is_some() => break info,
            _ => assert!(Instant::now() < deadline, "serve did not publish its control socket"),
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let local = |port: u16| SocketAddr::from(([127, 0, 0, 1], port));
    let marker = |port: u16| query_single_text(local(port), "SELECT val FROM marker");
    let primary = info.listeners[0].port;
    let first = request_listener(&info, Some("feature"), None).expect("listener on feature");
    assert_eq!(marker(first.port), "original");

    let run = |sql: &str| query_single_text(local(primary), sql);
    // `feature` becomes `old`, `main` becomes `trunk`, and both names go to new branches.
    run("SELECT pgarbor_rename_branch('feature', 'old')");
    run("SELECT pgarbor_create_branch('feature', 'main')");
    run("SELECT pgarbor_rename_branch('main', 'trunk')");
    run("SELECT pgarbor_create_branch('main', 'old')");

    assert_eq!(marker(first.port), "original", "the lease moved to the new feature");
    assert_eq!(marker(primary), "from_main", "the primary listener moved to the new main");

    let old = request_listener(&info, Some("old"), None).expect("listener on old");
    assert_eq!((old.port, old.branch.as_str()), (first.port, "old"));
    let feature = request_listener(&info, Some("feature"), None).expect("listener on the new feature");
    assert_ne!(feature.port, first.port);
    assert_eq!(marker(feature.port), "from_main");
    let default = request_listener(&info, None, None).expect("listener on the default branch");
    assert_eq!((default.port, default.branch.as_str()), (primary, "trunk"));
    let main = request_listener(&info, Some("main"), None).expect("listener on the new main");
    assert_ne!(main.port, primary);
    assert_eq!(marker(main.port), "original");

    // The registry shows current names; the serving process itself checks a handle's database.
    let info = serve_registry::read_info(&c.db).expect("read serve info").expect("serve info");
    let name_at = |port: u16| info.listeners.iter().find(|l| l.port == port).map(|l| l.branch.as_str());
    assert_eq!((name_at(primary), name_at(first.port)), (Some("trunk"), Some("old")), "{info:?}");
    let id = info.listeners.iter().find(|l| l.port == first.port).and_then(|l| l.branch_id.as_deref());
    let mut handle = HandleOrigin {
        handle_path: "h.pgabranch".into(),
        db_uuid: info.db_uuid.clone(),
        branch_id: id.and_then(BranchId::parse).expect("branch id of the lease"),
        branch_name_hint: "feature".into(),
    };
    assert_eq!(request_listener(&info, None, Some(&handle)).expect("listener by handle").port, first.port);
    handle.db_uuid = BranchId::default().to_hyphenated();
    assert_eq!(request_listener(&info, None, Some(&handle)).err().map(|e| e.exit), Some(Exit::DATA_ERR));
    handle.db_uuid = info.db_uuid.clone();
    handle.branch_id = BranchId::default();
    let gone = request_listener(&info, None, Some(&handle)).err().expect("no such branch id");
    assert_eq!((gone.exit, gone.message.as_str()), (Exit::NOT_FOUND, "branch \"feature\" no longer exists"));
}

#[test]
fn a_listener_on_a_missing_branch_is_refused_without_a_server_too() {
    let c = Cli::new();
    c.init();
    let exec = c.run(&["branch", "exec", "nope", "--db", path(&c.db), "--", "true"]);
    code(&exec, 5);
    code(&c.run(&["serve", path(&c.db), "--branch", "nope", "--port", "0"]), 5);
}
