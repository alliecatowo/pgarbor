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

#[test]
fn set_transaction_runs_after_commit_until_the_first_query() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("DO $$ BEGIN COMMIT; SET TRANSACTION ISOLATION LEVEL serializable; END $$")
        .expect("no query has run");
    let late = "DO $$ DECLARE n int; BEGIN COMMIT; SELECT count(*) INTO n FROM pg_class; \
                SET TRANSACTION ISOLATION LEVEL serializable; END $$";
    let err = s.simple_query(late).expect_err("a query has run");
    assert_eq!(err.sqlstate.code(), "25001");
}

#[test]
fn commit_is_refused_in_a_loop_over_a_data_changing_with_query() {
    let db = Database::in_memory().expect("database");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE t (a int)").expect("table");
    let block = "DO $$ DECLARE r record; BEGIN FOR r IN WITH d AS (INSERT INTO t VALUES (1) RETURNING a) \
                 SELECT * FROM d LOOP COMMIT; END LOOP; END $$";
    let err = s.simple_query(block).expect_err("loop portal writes");
    assert_eq!(err.message, "cannot perform transaction commands inside a cursor loop that is not read-only");
}
