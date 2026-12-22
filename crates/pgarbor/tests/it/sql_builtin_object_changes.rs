//! GRANT and REVOKE on built-in routines, and ALTER on built-in collations and conversions, change the
//! catalog and are honored afterwards.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows};

fn session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

fn message(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.into_iter().next() {
            Some(Datum::Text(t)) => t,
            other => panic!("expected text, got {other:?}"),
        })
        .collect()
}

#[test]
fn revoked_execute_on_builtin_routines_is_enforced() {
    let db = Database::in_memory().expect("create");
    let mut admin = session(&db, "postgres");
    execute(&mut admin, "CREATE ROLE low LOGIN");
    for routine in ["int8inc(bigint)", "sum(int4)", "row_number()", "int4pl(int4, int4)"] {
        execute(&mut admin, &format!("REVOKE EXECUTE ON FUNCTION {routine} FROM PUBLIC"));
    }
    execute(&mut admin, "SELECT int8inc(5), 1 + 1");

    let mut low = session(&db, "low");
    assert_eq!(message(&mut low, "SELECT int8inc(5)"), "42501 permission denied for function int8inc");
    assert_eq!(message(&mut low, "SELECT sum(x) FROM (VALUES (1)) v(x)"), "42501 permission denied for aggregate sum");
    assert_eq!(message(&mut low, "SELECT row_number() OVER ()"), "42501 permission denied for function row_number");
    assert_eq!(message(&mut low, "SELECT 1 + 1"), "42501 permission denied for function int4pl");
    assert_eq!(
        text(&mut low, "SELECT has_function_privilege('int8inc(bigint)', 'EXECUTE')::text"),
        ["false"]
    );

    execute(&mut admin, "GRANT EXECUTE ON FUNCTION int8inc(bigint) TO low");
    assert_eq!(text(&mut low, "SELECT int8inc(5)::text"), ["6"]);
    assert_eq!(
        text(&mut admin, "SELECT proacl::text FROM pg_proc WHERE proname = 'int8inc'"),
        ["{postgres=X/postgres,low=X/postgres}"]
    );
    assert!(message(&mut admin, "DROP ROLE low").starts_with("2BP01 "));
    execute(&mut admin, "DROP OWNED BY low");
    assert_eq!(message(&mut low, "SELECT int8inc(5)"), "42501 permission denied for function int8inc");
}

#[test]
fn altered_builtin_collation_keeps_its_oid_and_loses_its_old_name() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE ROLE joe");
    let count = text(&mut s, "SELECT count(*)::text FROM pg_collation");
    execute(&mut s, "ALTER COLLATION pg_catalog.\"POSIX\" OWNER TO joe");
    execute(&mut s, "ALTER COLLATION pg_catalog.\"POSIX\" RENAME TO posix_order");
    assert_eq!(
        text(&mut s, "SELECT oid::text || ' ' || pg_get_userbyid(collowner) FROM pg_collation WHERE collname = 'posix_order'"),
        ["951 joe"]
    );
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_collation"), count);
    assert_eq!(text(&mut s, "SELECT ('a' < 'B' COLLATE posix_order)::text"), ["false"]);
    assert!(message(&mut s, "SELECT 'a' COLLATE \"POSIX\"").starts_with("42704 "));
    assert!(message(&mut s, "DROP COLLATION posix_order").starts_with("2BP01 "));
    assert!(message(&mut s, "DROP ROLE joe").starts_with("2BP01 "));
}

#[test]
fn altered_builtin_conversion_is_listed_once() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "ALTER CONVERSION pg_catalog.utf8_to_iso_8859_1 RENAME TO utf8_to_latin1_renamed");
    assert_eq!(
        text(&mut s, "SELECT conname::text FROM pg_conversion WHERE conproc = 'utf8_to_iso8859_1'::regproc"),
        ["utf8_to_latin1_renamed"]
    );
}

#[test]
fn reindex_checks_execute_again_for_each_table_owner() {
    let db = Database::in_memory().expect("create");
    let mut admin = session(&db, "postgres");
    for sql in [
        "CREATE ROLE a",
        "CREATE ROLE b",
        "CREATE SCHEMA s",
        "GRANT USAGE, CREATE ON SCHEMA s TO a, b",
        "CREATE TABLE s.t1(x text)",
        "CREATE TABLE s.t2(x text)",
        "INSERT INTO s.t1 VALUES ('A')",
        "INSERT INTO s.t2 VALUES ('B')",
        "ALTER TABLE s.t1 OWNER TO a",
        "ALTER TABLE s.t2 OWNER TO b",
        "CREATE INDEX i1 ON s.t1 (lower(x))",
        "CREATE INDEX i2 ON s.t2 (lower(x))",
        "REVOKE EXECUTE ON FUNCTION lower(text) FROM PUBLIC",
        "GRANT EXECUTE ON FUNCTION lower(text) TO a",
    ] {
        execute(&mut admin, sql);
    }
    execute(&mut admin, "REINDEX TABLE s.t1");
    assert_eq!(message(&mut admin, "REINDEX SCHEMA s"), "42501 permission denied for function lower");
}
