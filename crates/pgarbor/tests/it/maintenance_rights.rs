//! MAINTAIN permits the maintenance commands, and a rewrite gives a new `relfilenode`, as in
//! PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn maintain_and_file_nodes() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE m");
    execute(&mut s, "CREATE TABLE t (a int PRIMARY KEY)");
    execute(&mut s, "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS a");
    execute(&mut s, "SET ROLE m");
    for sql in ["REINDEX TABLE t", "REINDEX INDEX t_pkey", "REFRESH MATERIALIZED VIEW mv", "REINDEX DATABASE postgres"] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.0, *b"42501", "{sql}");
    }
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "GRANT MAINTAIN ON t, mv TO m");
    execute(&mut s, "SET ROLE m");
    execute(&mut s, "REFRESH MATERIALIZED VIEW mv");
    execute(&mut s, "REINDEX TABLE t");
    let changed = rows(&mut s, "SELECT 1 FROM pg_class WHERE relname = 't_pkey' AND relfilenode <> oid");
    assert_eq!(changed.len(), 1);
    let found = rows(&mut s, "SELECT 1 FROM pg_class WHERE relname = 't_pkey' AND pg_filenode_relation(0, relfilenode) = oid");
    assert_eq!(found.len(), 1);
}
