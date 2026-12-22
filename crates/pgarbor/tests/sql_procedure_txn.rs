//! Transaction control inside procedures and DO blocks.
use pgarbor::{Database, SessionOptions};

#[test]
fn commit_is_refused_inside_exception_blocks_and_transaction_blocks() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let in_handler = "DO $$ BEGIN BEGIN COMMIT; EXCEPTION WHEN division_by_zero THEN NULL; END; END $$";
    let err = s.simple_query(in_handler).expect_err("subtransaction is active");
    assert_eq!(err.sqlstate.code(), "2D000");
    assert_eq!(err.message, "cannot commit while a subtransaction is active");
    s.simple_query("BEGIN").expect("begin");
    let err = s.simple_query("DO $$ BEGIN COMMIT; END $$").expect_err("atomic context");
    assert_eq!(err.message, "invalid transaction termination");
}
