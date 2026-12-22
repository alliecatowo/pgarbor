//! Binder paths of the SQL surface that the recorded cases do not reach. Expected results are
//! PostgreSQL 18.6's.
use pgarbor::Database;
use crate::support::session;

#[test]
fn an_untyped_empty_array_is_located_when_a_cast_encloses_its_call() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    for (sql, position) in [
        ("SELECT cardinality(ARRAY[])::int", 20),
        ("SELECT cardinality((ARRAY[]))::int", 21),
        ("SELECT (cardinality(ARRAY[]))::int", 21),
        ("SELECT CAST(cardinality(ARRAY[]) AS int)", 25),
        ("SELECT (ARRAY[])::int[], cardinality(ARRAY[])::int", 38),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!((error.sqlstate.code(), error.position), ("42P18", Some(position)), "{sql}");
    }
}
