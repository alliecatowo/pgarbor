//! Writes need USAGE on a named schema, and SELECT for what they read back.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn schema_usage_and_returning_select() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE a",
        "CREATE SCHEMA s",
        "CREATE TABLE s.t(x int PRIMARY KEY, y int)",
        "GRANT INSERT ON s.t TO a",
        "SET ROLE a",
    ] {
        execute(&mut s, sql);
    }
    assert!(s.simple_query("INSERT INTO s.t VALUES (1)").is_err(), "no USAGE on the schema");
    for sql in ["RESET ROLE", "GRANT USAGE ON SCHEMA s TO a", "SET ROLE a", "INSERT INTO s.t VALUES (1)"] {
        execute(&mut s, sql);
    }
    assert!(s.simple_query("INSERT INTO s.t VALUES (2) RETURNING x").is_err());
    assert!(s.simple_query("INSERT INTO s.t VALUES (2) ON CONFLICT (x) DO NOTHING").is_err());
    for sql in ["RESET ROLE", "GRANT SELECT (x) ON s.t TO a", "SET ROLE a"] {
        execute(&mut s, sql);
    }
    execute(&mut s, "INSERT INTO s.t VALUES (2) ON CONFLICT (x) DO NOTHING RETURNING x");
    assert!(s.simple_query("INSERT INTO s.t VALUES (3) RETURNING y").is_err());
}

#[test]
fn predefined_data_roles_show_in_privilege_functions() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE ROLE a", "CREATE SCHEMA s", "CREATE TABLE s.t(x int)", "GRANT pg_read_all_data TO a"] {
        execute(&mut s, sql);
    }
    let out = support::rows(
        &mut s,
        "SELECT has_table_privilege('a','s.t','SELECT'), has_schema_privilege('a','s','USAGE'), \
         has_column_privilege('a','s.t','x','SELECT'), has_table_privilege('a','s.t','INSERT')",
    );
    use pgarbor_types::Datum::Bool;
    assert_eq!(out, vec![vec![Bool(true), Bool(true), Bool(true), Bool(false)]]);
}

#[test]
fn pg_write_all_data_does_not_write_system_catalogs() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE ROLE w", "GRANT pg_write_all_data TO w"] {
        execute(&mut s, sql);
    }
    let out = support::rows(
        &mut s,
        "SELECT has_table_privilege('w','pg_catalog.pg_class','UPDATE'), \
         has_table_privilege('w','pg_catalog.pg_class','INSERT, DELETE'), \
         has_any_column_privilege('w','pg_catalog.pg_class','UPDATE'), \
         has_column_privilege('w','pg_catalog.pg_class','relname','INSERT'), \
         has_table_privilege('w','pg_catalog.pg_views','UPDATE')",
    );
    use pgarbor_types::Datum::Bool;
    assert_eq!(out, vec![vec![Bool(false), Bool(false), Bool(false), Bool(false), Bool(true)]]);
}
