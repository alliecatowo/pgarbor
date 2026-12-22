//! A view over VIRTUAL generated columns names the columns (expected values from PostgreSQL 18.6).
use pgarbor::Database;

use crate::support::{execute, rows, session};

#[test]
fn view_definition_keeps_virtual_column_names() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int, b int GENERATED ALWAYS AS (a * 2) VIRTUAL)");
    execute(s, "CREATE VIEW v AS SELECT b FROM t");
    execute(s, "INSERT INTO t(a) VALUES (2)");
    let def = rows(s, "SELECT pg_get_viewdef('v') LIKE '%a * 2%'");
    assert_eq!(format!("{def:?}"), format!("{:?}", rows(s, "SELECT false")));
    let value = rows(s, "SELECT b FROM v");
    assert_eq!(format!("{value:?}"), format!("{:?}", rows(s, "SELECT 4")));
}
