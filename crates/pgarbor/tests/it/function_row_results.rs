//! The row a SQL function returns, as a named composite or as OUT parameters; values from PostgreSQL 18.7.

use crate::support::{seen, session};
use pgarbor::Database;

#[test]
fn a_row_is_converted_to_a_composite_result_and_kept_as_a_record_result() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query(
        "create type ct as (a int, b numeric);
         create function fc() returns ct language sql as 'select (1,2)';
         create function fs() returns setof ct language sql as 'select (1,2)';
         create function g(out a int, out b int) language sql as 'select row(1, 2.5)';
         create function h(out a int, out b int) language sql as $$select row(1, 'x'::text)$$;
         create function l(out a int, out b text) language sql as $$select (1, 'x')$$",
    )
    .expect("setup");
    for (sql, expected) in [
        ("select r::text from fc() r", "(1,2)"),
        ("select a, b::text from fc()", "1|2"),
        ("select a, b::text from fs()", "1|2"),
        ("select fs()::text", "(1,2)"),
        ("select g()::text", "(1,2.5)"),
        ("select (g()).*", "42804 attribute 2 has wrong type"),
        ("select (g()).b", "42804 attribute 2 has wrong type"),
        ("select (h()).*", "42804 attribute 2 has wrong type"),
        ("select * from g()", "42804 function return row and query-specified return row do not match"),
        ("select (l()).*", "1|x"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}
