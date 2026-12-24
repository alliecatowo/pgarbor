//! A session on a database other than `postgres` reads the cluster-wide roles (PostgreSQL keeps them
//! in `pg_authid`, which every database sees), and routine usage views list the dependencies of a
//! function body and of its parameter defaults.
use crate::support::{execute, rows, session};
use pgarbor::SessionOptions;
use pgarbor::Database;

#[test]
fn bootstrap_superuser_is_visible_in_another_database() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE other");
    let mut other = db
        .session("main", SessionOptions { database: "other".into(), ..SessionOptions::default() })
        .expect("connect to other");
    // Before the fix the connection role `postgres` was missing from this database's catalog view.
    execute(&mut other, "SET SESSION AUTHORIZATION postgres");
    execute(&mut other, "RESET SESSION AUTHORIZATION");
    execute(&mut other, "CREATE ROLE other_db_role");
    execute(&mut other, "SET SESSION AUTHORIZATION other_db_role");
    execute(&mut other, "RESET SESSION AUTHORIZATION");
}

#[test]
fn routine_usage_lists_body_and_default_dependencies() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE SEQUENCE usage_seq");
    execute(&mut s, "CREATE FUNCTION usage_body() RETURNS int LANGUAGE sql RETURN nextval('usage_seq')");
    execute(&mut s, "CREATE FUNCTION usage_default(x int DEFAULT nextval('usage_seq')) RETURNS int LANGUAGE sql AS 'SELECT x'");
    // Quoted bodies record no dependencies; the default does.
    let got = rows(
        &mut s,
        "SELECT routine_name, sequence_name FROM information_schema.routine_sequence_usage \
         WHERE routine_schema = 'public' ORDER BY 1, 2",
    );
    assert_eq!(got.len(), 2);
}
