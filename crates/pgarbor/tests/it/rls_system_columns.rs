//! Policies may read system columns, their roles are shared dependencies, and roles are found from every
//! database. Values are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, SessionOptions};
use support::{execute, seen, session};

#[test]
fn policies_read_ctid_and_record_their_roles() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE TABLE t(a int)",
        "INSERT INTO t VALUES (1)",
        "CREATE POLICY p ON t TO u USING (ctid IN ('(0,1)', '(0,2)', '(4294967295,0)'))",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "GRANT SELECT, INSERT, UPDATE ON t TO u",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    for (sql, expected) in [
        ("SELECT a FROM t", "1"),
        ("INSERT INTO t VALUES (2) RETURNING ctid::text, a", "(0,2)|2"),
        ("SELECT a FROM t ORDER BY a", "1; 2"),
        ("RESET ROLE", ""),
        ("SELECT refobjid::regrole::text, deptype::text FROM pg_shdepend WHERE classid = 'pg_policy'::regclass", "u|r"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn another_database_finds_the_roles_outside_a_snapshot() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u");
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".to_string(), ..SessionOptions::default() };
    let mut other = db.connect(None, options).expect("connect");
    for sql in ["SET SESSION AUTHORIZATION u", "RESET SESSION AUTHORIZATION", "SET ROLE u"] {
        execute(&mut other, sql);
    }
}
