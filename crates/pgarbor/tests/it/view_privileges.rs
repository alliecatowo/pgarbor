//! A view reads its relations as its owner and is itself checked against the caller.

use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn view_reads_as_owner_unless_security_invoker() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE a",
        "CREATE TABLE t(x int)",
        "INSERT INTO t VALUES (1)",
        "CREATE VIEW v AS SELECT x FROM t",
        "CREATE VIEW i WITH (security_invoker) AS SELECT x FROM t",
        "GRANT SELECT ON i TO a",
        "SET ROLE a",
    ] {
        execute(&mut s, sql);
    }
    assert!(s.simple_query("SELECT * FROM v").is_err(), "no SELECT on the view");
    assert!(s.simple_query("SELECT * FROM i").is_err(), "no SELECT on the table");
    for sql in ["RESET ROLE", "GRANT SELECT ON v TO a", "SET ROLE a"] {
        execute(&mut s, sql);
    }
    assert_eq!(rows(&mut s, "SELECT * FROM v").len(), 1);
}
