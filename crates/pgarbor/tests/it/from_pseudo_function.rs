//! A function in FROM whose result type is a pseudo-type or a scalar, with and without a column
//! definition list. Messages and SQLSTATEs are PostgreSQL 18.6's (oracle).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_common::PgError;
use pgarbor_types::Datum;

fn run(sql: &str) -> Result<Vec<Vec<Datum>>, PgError> {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s.simple_query(sql)?;
    match &out[0].result {
        StatementResult::Rows { rows, .. } => Ok(rows.clone()),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn cstring_result_is_a_scalar_in_from() {
    // PG: a cstring result is a scalar (get_type_func_class), so the call gives one row.
    let r = run("SELECT * FROM cstring_in('x') AS t").expect("rows");
    assert_eq!(r, vec![vec![Datum::Text("x".into())]]);
}

#[test]
fn column_list_on_a_scalar_result_is_only_allowed_for_record() {
    let e = run("SELECT * FROM cstring_in('x') AS t(a int)").expect_err("refused");
    assert_eq!(e.sqlstate.to_string(), "42601");
    assert_eq!(e.message, "a column definition list is only allowed for functions returning \"record\"");
}

#[test]
fn pseudo_type_result_is_unsupported_in_from_with_datatype_mismatch() {
    let e = run("SELECT * FROM any_in('x') AS t").expect_err("refused");
    assert_eq!(e.sqlstate.to_string(), "42804");
    assert_eq!(e.message, "function \"any_in\" in FROM has unsupported return type \"any\"");
}

#[test]
fn column_list_on_a_pseudo_type_result_is_refused_first() {
    let e = run("SELECT * FROM any_in('x') AS t(a int)").expect_err("refused");
    assert_eq!(e.sqlstate.to_string(), "42601");
    assert_eq!(e.message, "a column definition list is only allowed for functions returning \"record\"");
}
