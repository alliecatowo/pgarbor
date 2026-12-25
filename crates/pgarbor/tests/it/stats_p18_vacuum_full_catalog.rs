//! PostgreSQL 18.6: VACUUM FULL on a system catalog succeeds and leaves the catalog readable.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn vacuum_full_on_system_catalogs_succeeds() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in ["VACUUM FULL pg_am", "VACUUM FULL pg_class", "VACUUM FULL pg_database"] {
        execute(&mut s, sql);
    }
    assert_eq!(
        rows(&mut s, "SELECT amname FROM pg_am WHERE amname = 'btree'"),
        vec![vec![Datum::Text("btree".into())]]
    );
}
