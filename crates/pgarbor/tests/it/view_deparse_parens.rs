//! Stored definitions that have to read back: postfix tests, operands of `IN (sub-select)`, SQL-syntax
//! calls in FROM, and the row a SQL function with OUT parameters gives a scan. Values are PostgreSQL 18.7's.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn views_over_postfix_tests_and_tested_sublinks_keep_their_parentheses() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE nums (n int4, f boolean, x xml)");
    execute(
        &mut s,
        "CREATE VIEW d AS SELECT x IS DOCUMENT AS a, f = (x IS DOCUMENT) AS b, NOT (x IS DOCUMENT) AS c, \
         (n > 0 OR n < 5) IN (SELECT true) AS e, (n + 1) IN (SELECT 1) AS g FROM nums",
    );
    for (argument, want) in [
        (
            "true",
            " SELECT x IS DOCUMENT AS a,\n    f = (x IS DOCUMENT) AS b,\n    NOT x IS DOCUMENT AS c,\n    \
             ((n > 0 OR n < 5) IN ( SELECT true)) AS e,\n    ((n + 1) IN ( SELECT 1)) AS g\n   FROM nums;",
        ),
        (
            "false",
            " SELECT (x IS DOCUMENT) AS a,\n    (f = (x IS DOCUMENT)) AS b,\n    (NOT (x IS DOCUMENT)) AS c,\n    \
             (((n > 0) OR (n < 5)) IN ( SELECT true)) AS e,\n    ((n + 1) IN ( SELECT 1)) AS g\n   FROM nums;",
        ),
    ] {
        let out = rows(&mut s, &format!("SELECT pg_get_viewdef('d'::regclass, {argument})"));
        assert_eq!(out, vec![vec![Datum::Text(want.into())]]);
    }
    execute(&mut s, "CREATE VIEW i AS SELECT * FROM cast('foo' IS NORMALIZED AS boolean) AS isn");
    let out = rows(&mut s, "SELECT pg_get_viewdef('i'::regclass, true)");
    let want = " SELECT isn\n   FROM CAST(('foo'::text IS NORMALIZED) AS boolean) isn(isn);";
    assert_eq!(out, vec![vec![Datum::Text(want.into())]]);
    assert_eq!(rows(&mut s, "SELECT * FROM i"), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn a_scan_of_a_function_with_out_parameters_checks_the_row_it_returns() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION bar(OUT int, OUT numeric) LANGUAGE sql AS 'SELECT (1, 2)'");
    let error = s.simple_query("SELECT * FROM bar()").expect_err("mismatch");
    assert_eq!(error.message, "function return row and query-specified return row do not match");
    assert_eq!(error.detail.as_deref(), Some("Returned type integer at ordinal position 2, but query expects numeric."));
    // Outside FROM the record is a value like any other.
    assert_eq!(rows(&mut s, "SELECT bar()::text"), vec![vec![Datum::Text("(1,2)".into())]]);
}
