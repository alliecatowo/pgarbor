//! Publications, and the role lookups of a database other than `postgres`.

use crate::support;

use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn roles_are_found_from_another_database() {
    let db = Database::in_memory().expect("database");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE DATABASE other");
    let opts = SessionOptions { database: "other".into(), ..SessionOptions::default() };
    let mut s = db.connect(Some("main"), opts).expect("connect");
    execute(&mut s, "CREATE ROLE someone SUPERUSER");
    execute(&mut s, "SET SESSION AUTHORIZATION someone");
    execute(&mut s, "SET ROLE someone");
}

#[test]
fn membership_follows_drops_and_updates_need_an_identity() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    execute(&mut s, "CREATE PUBLICATION p FOR TABLE t (a)");
    let error = s.simple_query("UPDATE t SET b = 1").expect_err("no replica identity");
    assert_eq!(error.message, "cannot update table \"t\" because it does not have a replica identity and publishes updates");
    let error = s.simple_query("ALTER TABLE t DROP COLUMN a").expect_err("listed column");
    assert_eq!(error.sqlstate.code(), "2BP01");
    execute(&mut s, "DROP TABLE t");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM pg_publication_rel"), vec![vec![Datum::Int8(0)]]);
}
