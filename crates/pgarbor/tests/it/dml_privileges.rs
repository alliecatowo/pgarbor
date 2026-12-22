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
