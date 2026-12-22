//! Branch commands run while `pgarbor serve` holds the database file.
#![cfg(unix)]

use crate::support;

use std::io::{BufRead, BufReader};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use pgarbor_cli::signals;
use support::*;

struct Serve(Child);

impl Serve {
    fn start(c: &Cli) -> Serve {
        let mut child = c
            .command()
            .args(["serve", path(&c.db), "--host", "127.0.0.1", "--port", "0", "--auth", "trust"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn pgarbor serve");
        let mut stdout = BufReader::new(child.stdout.take().expect("serve stdout"));
        let mut line = String::new();
        stdout.read_line(&mut line).expect("readiness line");
        assert!(line.starts_with("pgarbor: listening on "), "{line}");
        std::thread::spawn(move || std::io::copy(&mut stdout, &mut std::io::sink()));
        Serve(child)
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        signals::send_signal(self.0.id(), signals::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.0.try_wait().ok().flatten().is_none() {
            if Instant::now() >= deadline {
                let _ = self.0.kill();
                let _ = self.0.wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn branch_commands_run_inside_the_serving_process() {
    let c = Cli::new();
    c.init();
    let db = path(&c.db).to_owned();
    let branch = |args: &[&str]| {
        let mut all = vec!["branch"];
        all.extend_from_slice(args);
        all.extend_from_slice(&["--db", &db]);
        c.run(&all)
    };
    let server = Serve::start(&c);

    ok(branch(&["create", "one"]));
    ok(branch(&["snapshot", "create", "one", "s1"]));
    let listed = ok(branch(&["snapshot", "list", "one"]));
    assert!(String::from_utf8_lossy(&listed.stdout).contains("s1 | user"), "{listed:?}");
    ok(branch(&["rename", "one", "two"]));
    ok(branch(&["set-default", "two"]));
    ok(branch(&["set-default", "main"]));
    ok(branch(&["snapshot", "drop", "two", "s1"]));
    ok(branch(&["create", "gone"]));
    ok(branch(&["delete", "gone", "--yes"]));
    ok(branch(&["restore", "gone", "--as-name", "back"]));
    ok(branch(&["delete", "back", "--yes"]));
    ok(branch(&["purge", "--yes"]));

    let listed = ok(branch(&["list", "--json"]));
    let text = String::from_utf8_lossy(&listed.stdout).into_owned();
    assert!(text.contains("\"two\"") && !text.contains("\"one\"") && !text.contains("\"back\""), "{text}");

    // Errors keep their exit status and SQLSTATE across the socket.
    let failed = branch(&["create", "two", "--json"]);
    assert_eq!(failed.status.code(), Some(6), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("42710"), "{failed:?}");
    assert!(String::from_utf8_lossy(&failed.stderr).contains("choose another name"), "{failed:?}");

    // Confirmation is still required by the caller.
    assert_eq!(branch(&["delete", "two"]).status.code(), Some(7));

    // A branch in use by a listener keeps the name its clients were given.
    for args in [&["rename", "main", "old"][..], &["delete", "main", "--force", "--yes"][..]] {
        let refused = branch(args);
        assert_eq!(refused.status.code(), Some(7), "{refused:?}");
        assert!(String::from_utf8_lossy(&refused.stderr).contains("has a listener"), "{refused:?}");
    }

    drop(server);
    let listed = ok(branch(&["list"]));
    let text = String::from_utf8_lossy(&listed.stdout);
    assert!(text.contains("two") && text.contains("main") && !text.contains("gone"), "{text}");
}

#[test]
fn apply_runs_inside_the_serving_process() {
    let c = Cli::new();
    c.init();
    let db = path(&c.db).to_owned();
    json_ok(c.sql("main", "CREATE TABLE t(id int PRIMARY KEY)"));
    ok(c.run(&["branch", "create", "feature", "--db", &db]));
    json_ok(c.sql("feature", "INSERT INTO t VALUES (1)"));
    let _server = Serve::start(&c);

    let dry = ok(c.run(&["branch", "apply", "feature", "--dry-run", "--db", &db]));
    let text = String::from_utf8_lossy(&dry.stdout).into_owned();
    assert!(text.contains("would apply") && text.contains(r#"INSERT INTO "public"."t" ("id") VALUES ('1');"#), "{text}");
    let applied = ok(c.run(&["branch", "apply", "feature", "--db", &db]));
    assert!(String::from_utf8_lossy(&applied.stdout).starts_with("applied "), "{applied:?}");
    // The rows are on the parent now, so they count as changed on both sides.
    code(&c.run(&["branch", "apply", "feature", "--db", &db]), 7);
}

#[test]
fn a_served_file_reports_the_same_next_steps() {
    let c = Cli::new();
    c.init();
    let db = path(&c.db).to_owned();
    let _server = Serve::start(&c);
    let failed = |args: &[&str]| {
        let out = c.run(args);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        let value: serde_json::Value = serde_json::from_str(stderr.trim()).expect("JSON error");
        (out.status.code(), value["error"].clone())
    };

    let (exit, error) = failed(&["--json", "branch", "exec", "mian", "--db", &db, "--", "true"]);
    assert_eq!((exit, &error["hint"]), (Some(5), &serde_json::json!("did you mean \"main\"?")), "{error}");
    assert_eq!(error["sqlstate"], "42704");

    // The serving process answers `branch diff` itself.
    let (exit, error) = failed(&["--json", "branch", "diff", "main", "--db", &db]);
    assert_eq!((exit, &error["sqlstate"]), (Some(1), &serde_json::json!("55000")), "{error}");

    let (exit, error) = failed(&["--json", "branch", "compare", "main", "main", "--db", &db]);
    assert_eq!(exit, Some(4), "{error}");
    assert_eq!(error["hint"], "stop the process that has the file open, then run this command again");
}
