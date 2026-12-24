//! `ALTER [FOREIGN] TABLE .. ADD COLUMN .. OPTIONS` (expected values from PostgreSQL 18.6).
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn added_column_keeps_its_options() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE FOREIGN DATA WRAPPER w");
    execute(s, "CREATE SERVER sv FOREIGN DATA WRAPPER w");
    execute(s, "CREATE FOREIGN TABLE ft(a int) SERVER sv");
    execute(s, "ALTER FOREIGN TABLE ft ADD COLUMN d text OPTIONS (z '3') NOT NULL");
    let options = rows(s, "SELECT attfdwoptions::text FROM pg_attribute WHERE attrelid = 'ft'::regclass AND attname = 'd'");
    assert_eq!(options, [[Datum::text("{z=3}")]]);
    execute(s, "CREATE TABLE p(a int)");
    let error = s.simple_query("ALTER TABLE p ADD COLUMN b int OPTIONS (x '1')").unwrap_err();
    assert_eq!(error.message, "\"p\" is not a foreign table");
}
