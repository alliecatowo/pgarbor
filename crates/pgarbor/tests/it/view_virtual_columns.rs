//! A view over VIRTUAL generated columns names the columns (expected values from PostgreSQL 18.6).
use pgarbor::Database;
use pgarbor_types::Datum;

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

#[test]
fn printed_and_rewritten_definitions_name_virtual_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int, g int GENERATED ALWAYS AS (a * 2) VIRTUAL)");
    execute(s, "CREATE VIEW v AS SELECT g FROM t WHERE g > 1");
    let pretty = rows(s, "SELECT pg_get_viewdef('v', true)");
    assert_eq!(pretty, [[Datum::text(" SELECT g\n   FROM t\n  WHERE g > 1;")]]);
    execute(s, "ALTER TABLE t RENAME g TO gg");
    let renamed = rows(s, "SELECT pg_get_viewdef('v')");
    assert_eq!(renamed, [[Datum::text(" SELECT gg AS g\n   FROM t\n  WHERE (gg > 1);")]]);
    execute(s, "INSERT INTO t(a) VALUES (2)");
    assert_eq!(rows(s, "SELECT g FROM v"), [[Datum::Int4(4)]]);
}
