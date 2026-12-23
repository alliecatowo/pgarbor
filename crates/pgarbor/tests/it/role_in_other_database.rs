//! Roles are cluster-wide: a role made in one database is visible to a session of another one.
//! Before the fix, a database other than OID 5 read its catalog from its own tree alone, so it
//! saw no role made elsewhere, and `SET ROLE` of such a role failed with "does not exist".

use crate::support::{execute, rows, session};
use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;

#[test]
fn a_role_made_in_one_database_is_set_in_another() {
    let db = Database::in_memory().expect("create");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE r1");
    execute(&mut main, "CREATE DATABASE d");
    let options = SessionOptions { database: "d".into(), ..SessionOptions::default() };
    let mut other = db.session("main", options).expect("connect to d");

    execute(&mut other, "CREATE ROLE r2");
    let names = "SELECT rolname::text FROM pg_roles WHERE rolname IN ('r1', 'r2') ORDER BY 1";
    let both = [[Datum::Text("r1".into())], [Datum::Text("r2".into())]];
    assert_eq!(rows(&mut other, names), both);
    execute(&mut other, "SET ROLE r1");
    assert_eq!(rows(&mut other, "SELECT current_user::text"), [[Datum::Text("r1".into())]]);
    execute(&mut other, "RESET ROLE; SET ROLE r2");
    assert_eq!(rows(&mut other, "SELECT current_user::text"), [[Datum::Text("r2".into())]]);
}
