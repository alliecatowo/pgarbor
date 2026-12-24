//! A `ROW` of constants of a named composite type is a constant in plans (PostgreSQL 18.6).

use pgarbor_types::Datum;

#[test]
fn a_constant_row_of_a_composite_type_is_folded() {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in ["CREATE TYPE t_rec AS (v numeric)", "CREATE TABLE u(a t_rec)"] {
        s.simple_query(sql).unwrap();
    }
    let plan = crate::support::rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM u WHERE a = ROW(1.0)::t_rec");
    assert_eq!(plan[1][0], Datum::Text("  Filter: (a = '(1.0)'::t_rec)".into()));
}
