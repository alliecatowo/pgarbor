//! The SQL/XML mapping functions. Expected errors are those of PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use support::{execute, session};

#[test]
fn mapped_queries_may_not_lock_rows() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE TABLE u(b int)");
    execute(&mut s, "CREATE VIEW v AS SELECT * FROM t FOR UPDATE");
    execute(&mut s, "CREATE VIEW plain AS SELECT * FROM t");
    execute(&mut s, "INSERT INTO t VALUES (1)");
    for (query, clause) in [
        ("SELECT * FROM t FOR UPDATE", "FOR UPDATE"),
        ("SELECT * FROM t FOR KEY SHARE", "FOR KEY SHARE"),
        ("SELECT 1; SELECT * FROM t FOR UPDATE", "FOR UPDATE"),
        ("SELECT * FROM (SELECT * FROM t FOR SHARE) x", "FOR SHARE"),
        ("SELECT * FROM v", "FOR UPDATE"),
        ("SELECT * FROM plain FOR UPDATE", "FOR UPDATE"),
        ("SELECT * FROM (SELECT * FROM t) x FOR NO KEY UPDATE", "FOR NO KEY UPDATE"),
        ("WITH w AS (SELECT * FROM t FOR NO KEY UPDATE) SELECT * FROM w", "FOR NO KEY UPDATE"),
        ("SELECT * FROM t WHERE a IN (SELECT a FROM t FOR UPDATE)", "FOR UPDATE"),
        ("SELECT (SELECT a FROM t FOR UPDATE)", "FOR UPDATE"),
        ("SELECT * FROM t, u FOR SHARE OF t FOR UPDATE OF u", "FOR SHARE"),
    ] {
        for function in ["query_to_xml", "query_to_xmlschema", "query_to_xml_and_xmlschema"] {
            let sql = format!("SELECT {function}('{query}', true, false, '')");
            let error = s.simple_query(&sql).expect_err(&sql);
            assert_eq!(
                (error.sqlstate.code(), error.message.as_str()),
                ("0A000", format!("SELECT {clause} is not allowed in a non-volatile function").as_str()),
                "{sql}"
            );
        }
    }
    // Nothing to lock, or a CTE that is never read.
    for query in ["SELECT * FROM generate_series(1, 2) g FOR UPDATE", "WITH w AS (SELECT a FROM t FOR UPDATE) SELECT 1"] {
        execute(&mut s, &format!("SELECT query_to_xml('{query}', true, false, '')"));
    }
}
