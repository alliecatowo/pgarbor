use crate::support;
use pgarbor::{PgError, StatementResult};
use pgarbor_types::Datum;
use support::{execute, rows};

#[test]
fn rejected_streaming_output_rolls_back_statement() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(id int)");
    let out = s.simple_query_streaming("INSERT INTO t VALUES(1) RETURNING id", |_,_| Err(PgError::internal("reject output")));
    assert!(out.error.is_some());
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn failed_commit_does_not_publish_statement_completion() {
    let (_db, mut s) = crate::support::open_main();
    execute(&mut s, "CREATE TABLE t(id int UNIQUE DEFERRABLE INITIALLY DEFERRED); INSERT INTO t VALUES(1)");
    let mut checked = false;
    let mut emitted = false;
    let out = s.simple_query_streaming_checked("INSERT INTO t VALUES(1) RETURNING id", |_,_| { checked = true; Ok(()) }, |_,_| { emitted = true; Ok(()) });
    assert!(checked);
    assert!(!emitted);
    assert_eq!(out.error.unwrap().sqlstate.code(), "23505");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM t"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn the_commit_check_receives_the_statement_result() {
    let (_db, mut s) = crate::support::open_main();
    let mut returned_rows = false;
    let out = s.simple_query_streaming_checked("SELECT 1", |_, result| {
        returned_rows = matches!(result, StatementResult::Rows { .. });
        Ok(())
    }, |_, _| Ok(()));
    assert!(out.error.is_none());
    assert!(returned_rows);
}
