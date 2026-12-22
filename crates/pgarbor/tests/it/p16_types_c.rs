//! Type casts, input errors and column names found by comparing with PostgreSQL 18.6.
use crate::support::{seen, session};
use pgarbor::Database;

fn check(cases: &[(&str, &str)]) {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for (sql, expected) in cases {
        assert_eq!(&seen(&mut s, sql), expected, "{sql}");
    }
}

#[test]
fn text_casts_to_xml_and_record_out() {
    check(&[
        ("SELECT ('1'::text::xml)::text", "1"),
        ("SELECT ('<a> </a>'::varchar::xml)::text", "<a> </a>"),
        ("SELECT ('<a'::text::xml)::text", "2200N invalid XML content"),
        ("SELECT record_out(row(1,'a b',null))::text", "(1,\"a b\",)"),
    ]);
}

#[test]
fn minmax_needs_a_comparison_function() {
    check(&[
        ("SELECT greatest('(1,2)'::point,'(1,2)'::point)", "42883 could not identify a comparison function for type point"),
        ("SELECT least('<a/>'::xml)", "42883 could not identify a comparison function for type xml"),
        ("SELECT greatest(1,2)", "2"),
    ]);
}
