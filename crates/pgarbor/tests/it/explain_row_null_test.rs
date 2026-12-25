//! A test of `ROW(..)` for NULL is one test of each field (PostgreSQL 18.7 `eval_const_expressions`, `rowtypes.out`).

use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn a_row_test_is_split_by_field() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int, b int)");
    execute(&mut s, "INSERT INTO t VALUES (1, NULL), (NULL, NULL), (2, 3)");
    let plan = rows(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE ROW(a, b) IS NULL");
    assert_eq!(plan[1][0], Datum::text("  Filter: ((a IS NULL) AND (b IS NULL))".to_string()));
    let counted = "SELECT count(*) FILTER (WHERE ROW(a, b) IS NULL), count(*) FILTER (WHERE ROW(a, b) IS NOT NULL),
        count(*) FILTER (WHERE ROW(a, 1) IS NOT NULL), count(*) FILTER (WHERE ROW(a, 1) IS NULL) FROM t";
    let expected = [1, 1, 2, 0].map(Datum::Int8).to_vec();
    assert_eq!(rows(&mut s, counted), vec![expected]);
}
