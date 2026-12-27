//! A NULL field of a row keeps its type when records are compared; values from PostgreSQL 18.7.

use crate::support::{seen, session};
use pgarbor::Database;

#[test]
fn null_fields_of_a_row_keep_their_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (sql, expected) in [
        ("SELECT r = r FROM (VALUES (row(1,2)), (row(null::text))) v(r)", "t; t"),
        ("SELECT r < r, r <> r FROM (VALUES (row(1,2)), (row(null::text))) v(r)", "f|f; f|f"),
        ("SELECT r = r FROM (SELECT row(null::text) union all select row(1,2)) v(r)", "t; t"),
        ("SELECT r >= r, r IS NULL, r::text FROM (VALUES (row(null::int, 1)), (row('a'::text))) v(r)", "t|f|(,1); t|f|(a)"),
        (
            "SELECT r = r FROM (VALUES (row(1,2)), (row(null))) v(r)",
            "42883 could not identify an equality operator for type unknown",
        ),
        (
            "SELECT r = s FROM (VALUES (row(null::int), row(null::text)), (row(1,2), row(1,2))) v(r,s)",
            "42804 cannot compare dissimilar column types integer and text at record column 1",
        ),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}
