//! Column privileges on system columns, and `ALL (columns)`.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

const ACLS: &str = "SELECT string_agg(attname || ' ' || attacl::text, ', ' ORDER BY attnum) FROM pg_attribute WHERE attrelid = 't'::regclass";

#[test]
fn system_columns_have_privileges_of_their_own() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE ROLE n",
        "CREATE TABLE t(a int, b int)",
        "INSERT INTO t VALUES (1, 2)",
        "CREATE TABLE p(a int, b int) PARTITION BY RANGE (a)",
        "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
        "INSERT INTO p VALUES (1, 1)",
        "CREATE VIEW v AS SELECT a FROM t",
        "GRANT SELECT (tableoid) ON t, p TO u",
        "GRANT SELECT (a) ON p1 TO u",
        "GRANT ALL (xmin, b) ON t TO n",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, ACLS), "tableoid {u=r/postgres}, xmin {n=arwx/postgres}, b {n=arwx/postgres}");
    assert_eq!(seen(&mut s, "GRANT SELECT (ctid) ON v TO u"), "42703 column \"ctid\" of relation \"v\" does not exist");
    execute(&mut s, "SET ROLE u");
    for (sql, expected) in [
        ("SELECT tableoid::regclass::text FROM t", "t"),
        ("SELECT tableoid::regclass::text, a FROM t", "42501 permission denied for table t"),
        ("SELECT ctid FROM t", "42501 permission denied for table t"),
        ("SELECT count(tableoid) FROM t", "1"),
        ("SELECT tableoid::regclass::text FROM p", "p1"),
        ("SELECT tableoid::regclass::text FROM p1", "42501 permission denied for table p1"),
        ("SELECT xmin FROM p", "42501 permission denied for table p"),
        ("SELECT has_column_privilege('t', 'tableoid', 'SELECT') AND NOT has_column_privilege('t', 'xmin', 'SELECT')", "t"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
    execute(&mut s, "RESET ROLE");
    // A REVOKE from the table reaches its system columns, and so does DROP OWNED.
    execute(&mut s, "REVOKE SELECT ON t FROM u");
    assert_eq!(seen(&mut s, ACLS), "xmin {n=arwx/postgres}, b {n=arwx/postgres}");
    execute(&mut s, "DROP OWNED BY n");
    assert_eq!(seen(&mut s, ACLS), "NULL");
}
