//! A derived VALUES query that reads an outer column keeps its levels when a view stores it
//! (PostgreSQL 18.6: the view reads back 1 and 2).

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn a_view_over_a_correlated_derived_values_query_reads_back() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (x int4)");
    execute(&mut s, "INSERT INTO t VALUES (1), (2)");
    execute(
        &mut s,
        "CREATE VIEW vv AS SELECT (SELECT * FROM (VALUES (t.x) ORDER BY 1 LIMIT 1) AS unnamed_subquery) AS c FROM t",
    );
    assert_eq!(rows(&mut s, "SELECT * FROM vv ORDER BY 1"), vec![vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
}
