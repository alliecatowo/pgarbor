//! A temp table's row type is found by its name, as PG searches the temp schema first for type names.
use crate::support::{execute, rows, session};
use pgarbor::Database;

#[test]
fn temp_table_rowtype_resolves_by_table_name() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE fullname (first text, last text)");
    assert_eq!(rows(&mut s, "SELECT row('Joe', 'Blow')::fullname").len(), 1);
}
