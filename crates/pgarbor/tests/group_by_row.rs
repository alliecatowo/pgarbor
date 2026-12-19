//! Anonymous records (`row(...)`) as grouping, DISTINCT and set-operation keys. Expected values were
//! taken from PostgreSQL 18.
mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{rows, session};

#[test]
fn anonymous_records_group_and_deduplicate() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let text = |t: &str| Datum::Text(t.into());

    assert_eq!(
        rows(
            &mut s,
            "SELECT row(a,b)::text, count(*) FROM (VALUES (2,'x'),(1,'y'),(2,'x'),(NULL,NULL)) t(a,b) \
             GROUP BY row(a,b) ORDER BY row(a,b)"
        ),
        vec![
            vec![text("(1,y)"), Datum::Int8(1)],
            vec![text("(2,x)"), Datum::Int8(2)],
            vec![text("(,)"), Datum::Int8(1)],
        ]
    );
    // NULL fields group together; values that differ only in scale are equal.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM (VALUES (1.0,NULL::int[]),(1.00,NULL),(1.0,'{1}')) t(a,b) \
             GROUP BY row(a,b) ORDER BY 1"
        ),
        vec![vec![Datum::Int8(1)], vec![Datum::Int8(2)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT count(DISTINCT row(a, row(a))) FROM (VALUES (1),(1),(2)) t(a)"),
        vec![vec![Datum::Int8(2)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT row(1,'a')::text UNION SELECT row(1,'a')::text").len(),
        1
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (SELECT row(1,2) UNION SELECT row(1,2)) u"),
        vec![vec![Datum::Int8(1)]]
    );
    // Nesting is part of the key: (1,(2,3)) is not (1,(2),3).
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (SELECT row(1, row(2,3)) UNION SELECT row(1, row(2), 3)) u"),
        vec![vec![Datum::Int8(2)]]
    );
    // -0 equals 0 and NaN equals NaN.
    assert_eq!(
        rows(
            &mut s,
            "SELECT count(*) FROM (VALUES ('0'::float8), ('-0'), ('NaN'), ('NaN')) t(f) GROUP BY row(f) ORDER BY row(f)"
        ),
        vec![vec![Datum::Int8(2)], vec![Datum::Int8(2)]]
    );
}

/// `char(3)` and `char(5)` values are equal in PostgreSQL but padded differently here, and the key
/// cannot tell them from `text`: refuse rather than return two groups.
#[test]
fn padded_strings_in_anonymous_records_are_refused() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "SELECT count(*) FROM (VALUES ('a'::char(3)),('a'::char(5))) t(c) GROUP BY row(c)",
        "SELECT DISTINCT row('a '::text)",
    ] {
        let err = s.simple_query(sql).unwrap_err();
        assert_eq!(err.sqlstate.code(), "0A000", "{sql}");
    }
    // Array elements are not padded, so these are one group, as in PostgreSQL.
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (VALUES (ARRAY['a'::char(3)]),(ARRAY['a'::char(5)])) t(c) GROUP BY row(c)"),
        vec![vec![Datum::Int8(2)]]
    );
    // `text[]` keeps trailing spaces significant and needs no refusal.
    assert_eq!(
        rows(&mut s, "SELECT count(*) FROM (VALUES (ARRAY['a'::text]),(ARRAY['a '])) t(c) GROUP BY row(c)"),
        vec![vec![Datum::Int8(1)], vec![Datum::Int8(1)]]
    );
}
