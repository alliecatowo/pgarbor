#[path="process_support/mod.rs"] mod support;
use support::*;
use serde_json::json;

#[test]
fn import_missing_input_with_create_creates_no_database() {
    let c=Cli::new();
    let fresh=c.dir.path().join("fresh.pga");
    let missing=c.dir.path().join("nosuchfile.sql");
    let output=c.run(&["import",path(&missing),"--db",path(&fresh),"--create"]);
    code(&output,5);
    assert!(!fresh.exists(),"missing import input left a database file behind");
}

#[test]
fn import_success_text_closes_database_and_uses_singular() {
    let c=Cli::new();
    let script=c.dir.path().join("one.sql");
    std::fs::write(&script,"CREATE TABLE one_stmt(id int);\n").unwrap();
    let fresh=c.dir.path().join("fresh.pga");
    let output=ok(c.run(&["import",path(&script),"--db",path(&fresh),"--create"]));
    let stdout=String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("imported 1 statement, 0 rows copied into branch \"main\""),"stdout={stdout}");
    ok(c.run(&["verify",path(&fresh)]));
    let report=json_ok(c.run(&["--json","exec",path(&fresh),"-c","SELECT id FROM one_stmt"]));
    assert_eq!(report["statements"][0]["rows"],json!([]));
}

#[test]
fn malformed_import_script_exits_65_and_database_reopens_cleanly() {
    let c=Cli::new(); c.init();
    let output=c.input(&["import","-","--db",path(&c.db)],"CREATE TABLE kept(id int);\nSELECT 'open\n");
    code(&output,65);
    ok(c.run(&["verify",path(&c.db)]));
    assert_eq!(c.rows("main","SELECT id FROM kept"),json!([]));
}

#[test]
fn failed_import_text_reports_applied_count_and_suggests_single_transaction() {
    let c=Cli::new(); c.init();
    let output=c.input(&["import","-","--db",path(&c.db)],"CREATE TABLE t(a int);\nSELECT FROM;\nCREATE TABLE u(a int);\n");
    code(&output,1);
    let stdout=String::from_utf8_lossy(&output.stdout);
    let stderr=String::from_utf8_lossy(&output.stderr);
    assert!(!stdout.contains("imported"),"failed import claimed success: stdout={stdout}");
    assert!(stderr.contains("import failed: 1 statement applied to branch \"main\", 1 failed"),"stderr={stderr}");
    assert!(stderr.contains("--single-transaction"),"stderr={stderr}");
    assert_eq!(c.rows("main","SELECT a FROM t"),json!([]));
    sqlstate(c.sql("main","SELECT * FROM u"),"42P01");
}

#[test]
fn failed_import_json_report_is_unchanged() {
    let c=Cli::new(); c.init();
    let output=c.input(&["--json","import","-","--db",path(&c.db)],"CREATE TABLE t(a int);\nSELECT FROM;\n");
    code(&output,1);
    let report: serde_json::Value=serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["statements_run"],1);
    assert_eq!(report["committed"],false);
    assert_eq!(report["errors"].as_array().map(Vec::len),Some(1));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("import failed"));
}

#[test]
fn import_does_not_claim_an_explicit_rollback_persisted_rows() {
    let c=Cli::new(); c.init();
    let output=c.input(&["import","-","--db",path(&c.db)],"BEGIN; CREATE TABLE t(a int); ROLLBACK; SELECT FROM;");
    code(&output,1);
    let stderr=String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("transaction boundaries"),"stderr={stderr}");
    assert!(!stderr.contains("applied"),"stderr={stderr}");
    sqlstate(c.sql("main","SELECT * FROM t"),"42P01");
}

#[test]
fn import_rejects_conflicting_flags_before_creating_a_database() {
    let c=Cli::new();
    let output=c.input(&["import","-","--db",path(&c.db),"--create","--single-transaction","--continue-on-error"],"");
    code(&output,64);
    assert!(!c.db.exists());
}
