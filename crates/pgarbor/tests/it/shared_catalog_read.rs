//! Roles are cluster-wide: a catalog read for any database must see the shared rows (kept in database 5).
use crate::support::{execute, session};
use pgarbor::{Database, Session, SessionOptions};

fn connect(db: &Database, name: &str) -> Session {
    let opts = SessionOptions { database: name.to_string(), ..SessionOptions::default() };
    db.connect(Some("main"), opts).expect("connect")
}

#[test]
fn a_role_made_in_one_database_is_visible_from_another() {
    let db = Database::in_memory().unwrap();
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE DATABASE d_shared TEMPLATE template0");
    execute(&mut main, "CREATE ROLE r_shared");
    // Connecting to d_shared reads its catalog, which holds no role rows of its own.
    let mut other = connect(&db, "d_shared");
    execute(&mut other, "SET SESSION AUTHORIZATION r_shared");
    execute(&mut other, "RESET SESSION AUTHORIZATION");
    execute(&mut other, "SET SESSION AUTHORIZATION postgres");
}
