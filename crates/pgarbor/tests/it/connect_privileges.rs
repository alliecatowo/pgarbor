//! Who may connect to a database: CONNECT privilege and ALLOW_CONNECTIONS, as PostgreSQL 18.6
//! `InitPostgres` checks them. Oracle: `FATAL: permission denied for database "d1"` with DETAIL
//! `User does not have CONNECT privilege.`, and `FATAL: database "d1" is not currently accepting
//! connections` for a superuser too.
use crate::support;

use pgarbor::{Database, SessionOptions};
use support::{execute, session};

/// `(sqlstate, message, detail)` of a refused connection, or `None` when it connects.
fn refusal(db: &Database, user: &str, database: &str) -> Option<(String, String, Option<String>)> {
    let opts = SessionOptions { user: user.into(), database: database.into(), ..SessionOptions::default() };
    match db.connect(Some("main"), opts) {
        Ok(_) => None,
        Err(e) => Some((e.sqlstate.code().to_string(), e.message.clone(), e.detail.clone())),
    }
}

#[test]
fn connect_needs_connect_privilege_and_an_open_database() {
    let db = Database::in_memory().expect("create");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE ROLE r1 LOGIN; CREATE ROLE su SUPERUSER LOGIN");
    execute(&mut main, "CREATE DATABASE d1");
    execute(&mut main, "REVOKE CONNECT ON DATABASE d1 FROM PUBLIC");
    let denied = Some((
        "42501".to_string(),
        "permission denied for database \"d1\"".to_string(),
        Some("User does not have CONNECT privilege.".to_string()),
    ));
    assert_eq!(refusal(&db, "r1", "d1"), denied);
    // A superuser needs no grant.
    assert_eq!(refusal(&db, "su", "d1"), None);
    execute(&mut main, "GRANT CONNECT ON DATABASE d1 TO r1");
    assert_eq!(refusal(&db, "r1", "d1"), None);

    // ALLOW_CONNECTIONS false refuses everyone, superusers too.
    execute(&mut main, "ALTER DATABASE d1 ALLOW_CONNECTIONS false");
    let closed = Some((
        "55000".to_string(),
        "database \"d1\" is not currently accepting connections".to_string(),
        None,
    ));
    assert_eq!(refusal(&db, "su", "d1"), closed);
    assert_eq!(refusal(&db, "r1", "d1"), closed);
    execute(&mut main, "ALTER DATABASE d1 ALLOW_CONNECTIONS true");
    assert_eq!(refusal(&db, "su", "d1"), None);
}
