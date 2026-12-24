//! A stored view prints a call with `name => value` the way it was written.

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn view_definition_keeps_named_arguments() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE FUNCTION dfunc(a int, b int, c int DEFAULT 0, flag bool DEFAULT true) RETURNS int LANGUAGE sql AS 'select 1'");
    execute(&mut s, "CREATE VIEW v AS SELECT dfunc(1, flag => false, b => 2) AS x");
    let def = rows(&mut s, "SELECT pg_get_viewdef('v')");
    assert_eq!(def[0][0], Datum::text(" SELECT dfunc(1, flag => false, b => 2) AS x;".to_string()));
}
