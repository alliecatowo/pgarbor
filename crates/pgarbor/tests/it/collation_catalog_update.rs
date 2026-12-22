//! A superuser's `UPDATE pg_collation SET collversion`. Expected errors are PostgreSQL 18.6's.

use crate::support::{execute, rows, session};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

#[test]
fn only_a_superuser_changes_the_stored_version() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE COLLATION c (provider = icu, locale = 'und'); CREATE ROLE r");
    let version = "SELECT collversion FROM pg_collation WHERE collname = 'c'";
    let updated = rows(&mut s, "UPDATE pg_collation SET collversion = '1.2' WHERE collname = 'c' RETURNING collversion");
    assert_eq!(updated, vec![vec![Datum::Text("1.2".into())]]);
    assert_eq!(rows(&mut s, version), updated);

    let conflict = "INSERT INTO pg_collation (oid) VALUES (1) ON CONFLICT DO NOTHING";
    assert_eq!(error(&mut s, conflict).1, "ON CONFLICT is not supported with system catalog tables");
    assert_eq!(error(&mut s, "DELETE FROM pg_collation WHERE collname = 'c'").0, "0A000");
    assert_eq!(error(&mut s, "UPDATE pg_collation SET collname = 'd' WHERE collname = 'c'").0, "0A000");

    execute(&mut s, "GRANT UPDATE ON pg_collation TO r; SET ROLE r");
    let denied = ("42501".to_string(), "permission denied for table pg_collation".to_string());
    assert_eq!(error(&mut s, "UPDATE pg_collation SET collversion = '2' WHERE collname = 'c'"), denied);
    assert_eq!(rows(&mut s, version), updated);
}
