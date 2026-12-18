#[path="process_support/mod.rs"] mod support;
use support::*;
use serde_json::json;

#[test]
fn exec_rejects_single_transaction_with_continue_on_error_and_each_flag_works_alone() {
    let c=Cli::new();c.init();
    json_ok(c.sql("main","CREATE TABLE flags(id int)"));
    let conflict=c.run(&["exec",path(&c.db),"--single-transaction","--continue-on-error","-c","INSERT INTO flags VALUES (1); SELECT 1/0; INSERT INTO flags VALUES (2)"]);
    code(&conflict,64);
    let stderr=String::from_utf8_lossy(&conflict.stderr);
    assert!(stderr.contains("--single-transaction")&&stderr.contains("--continue-on-error"),"stderr={stderr}");
    assert_eq!(c.rows("main","SELECT id FROM flags ORDER BY id"),json!([]));
    code(&c.run(&["exec",path(&c.db),"--single-transaction","-c","INSERT INTO flags VALUES (1); SELECT 1/0; INSERT INTO flags VALUES (2)"]),1);
    assert_eq!(c.rows("main","SELECT id FROM flags ORDER BY id"),json!([]));
    code(&c.run(&["exec",path(&c.db),"--continue-on-error","-c","INSERT INTO flags VALUES (1); SELECT 1/0; INSERT INTO flags VALUES (2)"]),1);
    assert_eq!(c.rows("main","SELECT id FROM flags ORDER BY id"),json!([[1],[2]]));
}
