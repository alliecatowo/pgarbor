//! `CREATE DOMAIN ... COLLATE` with a qualified name, as pg_dump writes it. Expected values were
//! observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_domain_collation_may_be_schema_qualified() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DOMAIN d AS text COLLATE PG_CATALOG.\"C\" DEFAULT 'a'");
    let sql = "SELECT typcollation::regcollation::text FROM pg_type WHERE typname = 'd'";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Text("\"C\"".into())]]);
    let err = s.simple_query("CREATE DOMAIN e AS text COLLATE nosuch.\"C\"").expect_err("schema");
    assert_eq!(err.message, "schema \"nosuch\" does not exist");
}
