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

    execute(&mut s, "SET ROLE r");
    let denied = ("42501".to_string(), "permission denied for table pg_collation".to_string());
    assert_eq!(error(&mut s, "UPDATE pg_collation SET collversion = '2' WHERE collname = 'c'"), denied);
    assert_eq!(rows(&mut s, version), updated);
}

/// Writes to the other catalogs and to TOAST tables: who may do them, and `pg_database.datacl`.
#[test]
fn a_superuser_writes_catalogs_and_nobody_writes_toast_tables() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    // CREATE DATABASE cannot share a query string: that string is one transaction block.
    for sql in ["CREATE ROLE r", "CREATE DATABASE d", "GRANT ALL ON pg_class TO r"] {
        execute(&mut s, sql);
    }

    let toast = "SELECT oid, relname::text, relkind::text, relisshared FROM pg_class WHERE oid = \
        (SELECT reltoastrelid FROM pg_class WHERE relname = 'pg_tablespace')";
    let (oid, name) = (Datum::Oid(4185), Datum::Text("pg_toast_1213".into()));
    assert_eq!(rows(&mut s, toast), [[oid, name, Datum::Text("t".into()), Datum::Bool(true)]]);
    let e = error(&mut s, "UPDATE pg_toast.pg_toast_1213 SET chunk_id = 1");
    assert_eq!(e, ("42809".to_string(), "cannot change TOAST relation \"pg_toast_1213\"".to_string()));

    let acl = "SELECT datacl::text FROM pg_database WHERE datname = 'd'";
    execute(&mut s, "UPDATE pg_database SET datacl = array_fill(makeaclitem(10, 10, 'TEMP', false), ARRAY[2]) WHERE datname = 'd'");
    assert_eq!(rows(&mut s, acl), [[Datum::Text("{postgres=T/postgres,postgres=T/postgres}".into())]]);
    execute(&mut s, "UPDATE pg_database SET datacl = NULL WHERE datname = 'd'");
    assert_eq!(rows(&mut s, acl), [[Datum::Null]]);
    assert_eq!(error(&mut s, "UPDATE pg_class SET relname = 'x'").0, "0A000");

    execute(&mut s, "SET ROLE r");
    let denied = ("42501".to_string(), "permission denied for schema pg_toast".to_string());
    assert_eq!(error(&mut s, "UPDATE pg_toast.pg_toast_1213 SET chunk_id = 1"), denied);
    for (sql, name) in [
        ("UPDATE pg_catalog.pg_class SET relname = '123'", "pg_class"),
        ("DELETE FROM pg_catalog.pg_class", "pg_class"),
    ] {
        assert_eq!(error(&mut s, sql), ("42501".to_string(), format!("permission denied for table {name}")), "{sql}");
    }
}
