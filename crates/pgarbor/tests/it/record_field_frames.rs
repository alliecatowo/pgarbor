//! Field selection from a record that a CTE reference produces, read from a deeper query level whose
//! own WITH clause is open. The row shape comes from the WITH frame the reference was bound under, not
//! from the innermost frame at the point of use. Values are PostgreSQL 18.6's (oracle).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(sql: &str) -> Vec<Vec<Datum>> {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    match &out[0].result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn field_of_outer_cte_under_an_inner_with_of_the_same_shape_is_read() {
    // PG: 7
    let r = rows(
        "WITH c AS (SELECT ROW(1, '7'::text) AS r) \
         SELECT (WITH d AS (SELECT ROW('x'::text, 2) AS r) SELECT (c.r).f2 FROM d) FROM c",
    );
    assert_eq!(r, vec![vec![Datum::Text("7".into())]]);
}

#[test]
fn field_of_outer_cte_under_an_inner_with_of_another_shape_is_read() {
    // PG: outer
    let r = rows(
        "WITH c AS (SELECT ROW(1, 'outer'::text) AS r) \
         SELECT (WITH d AS (SELECT 5 AS q) SELECT (c.r).f2 FROM d) FROM c",
    );
    assert_eq!(r, vec![vec![Datum::Text("outer".into())]]);
}

#[test]
fn first_field_of_outer_cte_under_an_inner_with_is_read() {
    // PG: 1 (the first field of the outer row)
    let r = rows(
        "WITH c AS (SELECT ROW(1, 'outer'::text) AS r) \
         SELECT (WITH d AS (SELECT 5 AS q) SELECT (c.r).f1 FROM d) FROM c",
    );
    assert_eq!(r, vec![vec![Datum::Int4(1)]]);
}
