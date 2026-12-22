//! `branch list` while `pgarbor serve` holds the database: answered by the control socket, with the
//! SERVED column set from the serve listeners; back to the file-based listing after the server stops.
#![cfg(unix)]

#[path = "process_support/mod.rs"]
mod support;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};
use support::*;

struct Serving(Child);

impl Drop for Serving {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The registry is written before the control socket is up and rewritten with its endpoint after,
/// so wait for the endpoint (`unix_path`) itself.
fn wait_for_registry(db: &str) {
    let registry = format!("{db}.serve.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !std::fs::read_to_string(&registry).unwrap_or_default().contains("unix_path") {
        assert!(Instant::now() < deadline, "serve did not write {registry}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn served_by_name(list: &serde_json::Value) -> Vec<(String, serde_json::Value)> {
    list["branches"]
        .as_array()
        .map(|rows| rows.iter().map(|r| (r["name"].as_str().unwrap_or_default().to_owned(), r["served"].clone())).collect())
        .unwrap_or_default()
}

#[test]
fn branch_list_answers_while_served_and_marks_the_served_branch() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TABLE t(v int)"));
    ok(c.run(&["branch", "create", "feature", "--from", "main", "--db", path(&c.db)]));

    let child = c
        .command()
        .args(["serve", path(&c.db), "--branch", "main", "--host", "127.0.0.1", "--port", "0", "--auth", "trust"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn pgarbor serve");
    let serving = Serving(child);
    wait_for_registry(path(&c.db));

    let list = json_ok(c.run(&["--json", "branch", "list", "--db", path(&c.db)]));
    let rows = served_by_name(&list);
    assert!(rows.contains(&("main".to_owned(), serde_json::json!(true))), "{rows:?}");
    assert!(rows.contains(&("feature".to_owned(), serde_json::json!(false))), "{rows:?}");

    let table = c.run(&["branch", "list", "--db", path(&c.db)]);
    code(&table, 0);
    let text = String::from_utf8_lossy(&table.stdout).into_owned();
    assert!(text.lines().next().unwrap_or_default().contains("SERVED"), "{text}");
    assert!(text.lines().next().unwrap_or_default().contains("AGE"), "{text}");

    // Space accounting is computed by the serving process too, so it works while served.
    let space = c.run(&["branch", "list", "--space", "--db", path(&c.db)]);
    code(&space, 0);
    let space_text = String::from_utf8_lossy(&space.stdout).into_owned();
    assert!(space_text.lines().next().unwrap_or_default().contains("EXCLUSIVE"), "{space_text}");

    drop(serving);
    let after = json_ok(c.run(&["--json", "branch", "list", "--db", path(&c.db)]));
    assert!(served_by_name(&after).iter().all(|(_, served)| served == &serde_json::json!(false)), "{after}");
}

#[test]
fn branch_diff_uses_the_serving_process() {
    let c = Cli::new();
    c.init();
    ok(c.run(&["branch", "create", "feature", "--from", "main", "--db", path(&c.db)]));
    json_ok(c.sql("feature", "CREATE TABLE t(v int)"));
    let direct = json_ok(c.run(&["--json", "branch", "diff", "feature", "--db", path(&c.db)]));
    let child = c.command().args(["serve",path(&c.db),"--branch","main","--host","127.0.0.1","--port","0","--auth","trust"])
        .stdout(Stdio::null()).stderr(Stdio::null()).spawn().expect("serve");
    let _serving = Serving(child);
    wait_for_registry(path(&c.db));
    assert_eq!(json_ok(c.run(&["--json", "branch", "diff", "feature", "--db", path(&c.db)])), direct);
}

#[test]
fn branch_list_reports_metadata_when_registry_read_fails() {
    let c=Cli::new(); c.init();
    let registry=format!("{}.serve.json",path(&c.db));
    std::fs::create_dir(&registry).expect("make registry unreadable as a file");
    let output=c.run(&["--json","branch","list","--db",path(&c.db)]);
    let report=json_ok(output);
    assert!(report["branches"].as_array().expect("branches").iter().any(|r| r["name"] == "main" && r.get("served").is_none()));
    let output=c.run(&["branch","list","--db",path(&c.db)]);
    code(&output,0);
    assert!(String::from_utf8_lossy(&output.stdout).contains("unknown"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("served state is unknown"));
}
