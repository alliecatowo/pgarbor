use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn explain_and_database_size_check_privileges() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(
        &mut s,
        "CREATE TABLE t (a int); CREATE VIEW v AS SELECT a FROM t; CREATE ROLE nobody; \
         REVOKE EXECUTE ON FUNCTION upper(text) FROM PUBLIC; REVOKE CONNECT ON DATABASE postgres FROM PUBLIC; \
         SET ROLE nobody",
    );
    for (sql, message) in [
        ("EXPLAIN SELECT * FROM v", "permission denied for view v"),
        ("EXPLAIN SELECT upper('a')", "permission denied for function upper"),
        ("SELECT pg_database_size('postgres')", "permission denied for database postgres"),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.message, message, "{sql}");
    }
    // Without the privilege the column list is never resolved.
    execute(&mut s, "ANALYZE t (nope)");
}
