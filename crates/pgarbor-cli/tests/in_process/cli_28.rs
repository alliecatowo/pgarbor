//! Import command integration coverage (in-process via `pgarbor_cli::run_with`).

use std::ffi::OsString;
use std::io::Write;
use std::sync::{Arc, Mutex};

use pgarbor_cli::ctx::Ctx;
use pgarbor_cli::exit::Exit;
use pgarbor_cli::run_with;
use serde_json::{Value, json};

#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|_| std::io::Error::other("output lock poisoned"))?
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn run(args: &[&str]) -> (Exit, String, String) {
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let stderr = Arc::new(Mutex::new(Vec::new()));
    let out = stdout.clone();
    let err = stderr.clone();
    let exit = run_with(args.iter().map(OsString::from), move |cli| {
        Ctx::with_sinks(cli.json, Box::new(SharedBuf(out)), Box::new(SharedBuf(err)))
    });
    let out = String::from_utf8_lossy(&stdout.lock().expect("stdout lock")).into_owned();
    let err = String::from_utf8_lossy(&stderr.lock().expect("stderr lock")).into_owned();
    (exit, out, err)
}

fn query_rows(db: &str, sql: &str) -> Value {
    let (exit, out, err) = run(&["pgarbor", "--json", "exec", db, "-c", sql]);
    assert_eq!(exit, Exit::OK, "stdout={out}\nstderr={err}");
    let report: Value = serde_json::from_str(&out).expect("exec JSON");
    assert_eq!(report["ok"], true, "{report}");
    report["statements"]
        .as_array()
        .expect("statements array")
        .last()
        .expect("last statement")["rows"]
        .clone()
}

#[test]
fn import_stops_at_first_error_by_default() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("stop.pga");
    let dbs = db.to_string_lossy().into_owned();
    let (init_exit, out, err) = run(&["pgarbor", "init", &dbs]);
    assert_eq!(init_exit, Exit::OK, "stdout={out}\nstderr={err}");

    let script = dir.path().join("script.sql");
    std::fs::write(
        &script,
        "CREATE TABLE items(id int);\nINSERT INTO items VALUES (1);\nSELECT FROM;\nINSERT INTO items VALUES (2);\n",
    )
    .expect("write script");
    let script_s = script.to_string_lossy().into_owned();

    let (exit, out, err) = run(&["pgarbor", "--json", "import", &script_s, "--db", &dbs]);
    assert_eq!(exit, Exit::FAILURE, "stdout={out}\nstderr={err}");
    let report: Value = serde_json::from_str(&out).expect("import JSON");
    assert_eq!(report["statements_run"], 2, "{report}");
    assert_eq!(report["committed"], false, "a failed import never reports committed: {report}");
    let errors = report["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(errors[0]["statement"], 3, "{report}");
    assert_eq!(errors[0]["sqlstate"], "42601", "{report}");
    assert_eq!(query_rows(&dbs, "SELECT id FROM items ORDER BY id"), json!([[1]]));

    // When the very first statement fails, nothing ran or committed.
    let first_fail = dir.path().join("first-fail.sql");
    std::fs::write(&first_fail, "SELECT FROM;\nINSERT INTO items VALUES (99);\n").expect("write first-fail script");
    let first_fail_s = first_fail.to_string_lossy().into_owned();
    let (exit2, out2, err2) = run(&["pgarbor", "--json", "import", &first_fail_s, "--db", &dbs]);
    assert_eq!(exit2, Exit::FAILURE, "stdout={out2}\nstderr={err2}");
    let report2: Value = serde_json::from_str(&out2).expect("import JSON");
    assert_eq!(report2["statements_run"], 0, "{report2}");
    assert_eq!(report2["committed"], false, "no statement committed when first statement fails: {report2}");
    assert_eq!(report2["errors"].as_array().expect("errors").len(), 1, "{report2}");
}

#[test]
fn import_continue_on_error_runs_later_statements() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("continue.pga");
    let dbs = db.to_string_lossy().into_owned();
    let (init_exit, out, err) = run(&["pgarbor", "init", &dbs]);
    assert_eq!(init_exit, Exit::OK, "stdout={out}\nstderr={err}");

    let script = dir.path().join("script.sql");
    std::fs::write(
        &script,
        "CREATE TABLE items(id int);\nINSERT INTO items VALUES (1);\nSELECT FROM;\nINSERT INTO items VALUES (2);\n",
    )
    .expect("write script");
    let script_s = script.to_string_lossy().into_owned();

    let (exit, out, err) = run(&[
        "pgarbor",
        "--json",
        "import",
        &script_s,
        "--continue-on-error",
        "--db",
        &dbs,
    ]);
    assert_eq!(exit, Exit::FAILURE, "stdout={out}\nstderr={err}");
    let report: Value = serde_json::from_str(&out).expect("import JSON");
    assert_eq!(report["statements_run"], 3, "{report}");
    assert_eq!(report["committed"], false, "{report}");
    let errors = report["errors"].as_array().expect("errors array");
    assert_eq!(errors.len(), 1, "{report}");
    assert_eq!(errors[0]["statement"], 3, "{report}");
    assert_eq!(query_rows(&dbs, "SELECT id FROM items ORDER BY id"), json!([[1], [2]]));
}

#[test]
fn import_single_transaction_rolls_back_after_error() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("tx.pga");
    let dbs = db.to_string_lossy().into_owned();
    let (init_exit, out, err) = run(&["pgarbor", "init", &dbs]);
    assert_eq!(init_exit, Exit::OK, "stdout={out}\nstderr={err}");

    let script = dir.path().join("script.sql");
    std::fs::write(
        &script,
        "CREATE TABLE rolled_back(id int);\nINSERT INTO rolled_back VALUES (1);\nSELECT FROM;\nINSERT INTO rolled_back VALUES (2);\n",
    )
    .expect("write script");
    let script_s = script.to_string_lossy().into_owned();

    let (exit, out, err) = run(&[
        "pgarbor",
        "--json",
        "import",
        &script_s,
        "--single-transaction",
        "--db",
        &dbs,
    ]);
    assert_eq!(exit, Exit::FAILURE, "stdout={out}\nstderr={err}");
    let report: Value = serde_json::from_str(&out).expect("import JSON");
    assert_eq!(report["statements_run"], 2, "{report}");
    assert_eq!(report["committed"], false, "single-transaction rollback must report committed=false: {report}");
    assert_eq!(report["errors"].as_array().expect("errors").len(), 1, "{report}");

    let (check_exit, check_out, check_err) = run(&["pgarbor", "--json", "exec", &dbs, "-c", "SELECT id FROM rolled_back"]);
    assert_eq!(check_exit, Exit::FAILURE, "stdout={check_out}\nstderr={check_err}");
    let check_report: Value = serde_json::from_str(&check_out).expect("exec JSON");
    assert_eq!(check_report["statements"][0]["error"]["sqlstate"], "42P01", "{check_report}");
}

#[test]
fn import_missing_file_returns_not_found() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("missing.pga");
    let dbs = db.to_string_lossy().into_owned();
    let (init_exit, out, err) = run(&["pgarbor", "init", &dbs]);
    assert_eq!(init_exit, Exit::OK, "stdout={out}\nstderr={err}");

    let missing = dir.path().join("does-not-exist.sql");
    let missing_s = missing.to_string_lossy().into_owned();
    let (exit, out, err) = run(&["pgarbor", "--json", "import", &missing_s, "--db", &dbs]);
    assert_eq!(exit, Exit::NOT_FOUND, "stdout={out}\nstderr={err}");
    assert!(out.is_empty(), "expected clean stdout on error, got: {out}");
    let err_json: Value = serde_json::from_str(&err).expect("JSON error on stderr");
    assert_eq!(err_json["error"]["exit_code"], 5, "{err_json}");
}

#[test]
fn prefix_operator_applies_over_signs_and_parentheses() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = dir.path().join("prefix.pga");
    let dbs = db.to_string_lossy().into_owned();
    let (exit, out, err) = run(&["pgarbor", "init", &dbs]);
    assert_eq!(exit, Exit::OK, "stdout={out}\nstderr={err}");
    query_rows(&dbs, "CREATE FUNCTION dbl(int8) RETURNS int8 LANGUAGE sql AS 'SELECT $1 * 2'");
    query_rows(&dbs, "CREATE OPERATOR @# (rightarg = int8, procedure = dbl)");
    assert_eq!(query_rows(&dbs, "SELECT @# -5, @# (24), @# (- -3), - @# 2"), json!([[-10, 48, 6, -4]]));
}
