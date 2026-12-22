mod support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn stored_geometric_values_report_their_short_varlena_size() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a path, b polygon)");
    execute(&mut s, "INSERT INTO t VALUES ('[(0,0),(1,1)]', '((0,0),(1,1))')");
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(a), pg_column_size(b) FROM t"),
        vec![vec![Datum::Int4(45), Datum::Int4(69)]]
    );
}
