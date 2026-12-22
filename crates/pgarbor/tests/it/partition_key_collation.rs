//! A collated partition key column stays a column key (expected values from PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, rows, session};

#[test]
fn collated_key_column_deparses_once() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(a text) PARTITION BY RANGE (a COLLATE \"C\")");
    let actual = rows(s, "SELECT pg_get_partkeydef('p'::regclass)");
    let expected = rows(s, "SELECT 'RANGE (a COLLATE \"C\")'::text");
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
}

#[test]
fn collate_inside_the_parentheses_settles_an_expression_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(
        s,
        "CREATE TABLE p(x text COLLATE \"C\", y text COLLATE \"POSIX\") \
         PARTITION BY RANGE (((x || y) COLLATE \"C\"))",
    );
    let actual = rows(s, "SELECT pg_get_partkeydef('p'::regclass)");
    let expected = rows(s, "SELECT 'RANGE (((x || y)) COLLATE \"C\")'::text");
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM ('a') TO ('m')");
    execute(s, "INSERT INTO p VALUES ('b', 'c')");
    assert_eq!(rows(s, "SELECT * FROM p1").len(), 1);
    // After the parentheses, the expression has to derive a collation of its own.
    for key in ["((x || y) COLLATE \"C\")", "(((x || y)) COLLATE \"C\")"] {
        let sql = format!(
            "CREATE TABLE q(x text COLLATE \"C\", y text COLLATE \"POSIX\") PARTITION BY RANGE {key}"
        );
        let error = s.simple_query(&sql).expect_err("conflicting collations");
        assert_eq!(error.sqlstate.code(), "42P16", "{sql}");
    }
}
