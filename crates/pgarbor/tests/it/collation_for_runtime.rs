//! `COLLATION FOR (expr)` stays a call to `pg_collation_for` that reads its collation when it runs, so a view
//! deparses it as `COLLATION FOR (...)` (PG ruleutils `F_PG_COLLATION_FOR`), not as the folded constant.
//! Values from PostgreSQL 18.7.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn text_rows(s: &mut pgarbor::Session, sql: &str) -> Vec<Vec<String>> {
    rows(s, sql)
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|d| match d {
                    Datum::Text(t) => t,
                    Datum::Null => "NULL".to_string(),
                    other => panic!("{sql}: {other:?}"),
                })
                .collect()
        })
        .collect()
}

#[test]
fn collation_for_is_deparsed_and_evaluated_at_run_time() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE cf (t text COLLATE \"C\")");
    execute(&mut s, "INSERT INTO cf VALUES ('a')");
    execute(&mut s, "CREATE VIEW vc AS SELECT COLLATION FOR (t) AS c, COLLATION FOR ('x'::text) AS k FROM cf");
    let def = text_rows(&mut s, "SELECT pg_get_viewdef('vc'::regclass, true)");
    let def = &def[0][0];
    assert!(def.contains("COLLATION FOR (t) AS c"), "{def}");
    assert!(def.contains("COLLATION FOR ('x'::text) AS k"), "{def}");
    assert_eq!(text_rows(&mut s, "SELECT c, k FROM vc"), [vec!["\"C\"".to_string(), "\"default\"".to_string()]]);
    assert_eq!(text_rows(&mut s, "SELECT COLLATION FOR (NULL::text)"), [vec!["\"default\"".to_string()]]);
}

#[test]
fn a_non_collatable_argument_is_refused_when_the_call_runs() {
    // PostgreSQL 18.6: CREATE VIEW binds the call; the error comes when a row reaches it, and an empty scan never calls it.
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE src (a int, s int[])");
    execute(&mut s, "CREATE VIEW vc AS SELECT COLLATION FOR (1) AS c");
    assert!(rows(&mut s, "SELECT COLLATION FOR (1) FROM src WHERE false").is_empty());
    let err = s.simple_query("SELECT * FROM vc").expect_err("view");
    assert_eq!(err.message, "collations are not supported by type integer");
    execute(&mut s, "INSERT INTO src VALUES (1, '{1}')");
    let err = s.simple_query("SELECT COLLATION FOR (s) FROM src").expect_err("array");
    assert_eq!(err.message, "collations are not supported by type integer[]");
    let err = s.simple_query("SELECT COLLATION FOR (ROW(1))").expect_err("row");
    assert_eq!(err.message, "collations are not supported by type record");
}
