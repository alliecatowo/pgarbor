//! The whole row of a function in FROM has the function's row type (expected values from PostgreSQL 18.6).
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn view_over_the_whole_row_of_a_composite_function() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TYPE ct AS (a int, b text)");
    execute(s, "CREATE FUNCTION g() RETURNS ct LANGUAGE sql AS 'select 1, ''x'''");
    execute(s, "CREATE VIEW v AS SELECT q FROM g() q");
    let def = rows(s, "SELECT pg_get_viewdef('v')");
    assert_eq!(def, [[Datum::text(" SELECT q.*::ct AS q\n   FROM g() q(a, b);")]]);
    let ty = rows(s, "SELECT atttypid::regtype::text FROM pg_attribute WHERE attrelid = 'v'::regclass");
    assert_eq!(ty, [[Datum::text("ct")]]);
}
