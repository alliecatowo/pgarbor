//! Security fixes of PostgreSQL 18.7. Every expected message is what the 18.7 server says.
mod support;

use pgarbor::Database;
use support::{execute, seen, session};

/// Each statement and what it shows.
fn check(s: &mut pgarbor::Session, cases: &[(&str, &str)]) {
    for (sql, expected) in cases {
        assert_eq!(seen(s, sql), *expected, "{sql}");
    }
}

/// Release note item 1: a composite type is not altered under a stored expression built on it.
#[test]
fn composite_type_is_not_altered_under_a_stored_expression() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TYPE a AS (x int); CREATE TYPE b AS (x int); CREATE TYPE c AS (x int)");
    execute(&mut s, "CREATE FUNCTION d1(t text DEFAULT (row(1)::a)::text) RETURNS text LANGUAGE sql AS 'select t'");
    execute(&mut s, "CREATE VIEW v AS SELECT '(1)'::b AS c");
    execute(&mut s, "CREATE TABLE t7(d text, CHECK ((d::c) IS NOT NULL))");
    check(
        &mut s,
        &[
            ("ALTER TYPE a ALTER ATTRIBUTE x TYPE text", "0A000 cannot alter type \"a\" because function d1(text) uses it"),
            ("ALTER TYPE b ALTER ATTRIBUTE x TYPE text", "0A000 cannot alter type \"b\" because rule _RETURN on view v uses it"),
            (
                "ALTER TYPE c ALTER ATTRIBUTE x TYPE text",
                "0A000 cannot alter type \"c\" because constraint t7_d_check on table t7 uses it",
            ),
            ("ALTER TYPE b ADD ATTRIBUTE y int", ""),
        ],
    );
}
