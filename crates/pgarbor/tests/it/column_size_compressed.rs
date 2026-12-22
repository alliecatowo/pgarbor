//! `pg_column_size` of a stored value reports what TOAST left of it (PostgreSQL 18.6).
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn compressible_long_value_reports_its_compressed_size() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("create table t (x text, e text); alter table t alter e set storage external").expect("ddl");
    s.simple_query("insert into t values (repeat('a', 10000), repeat('a', 10000))").expect("insert");
    let out = s.simple_query("select pg_column_size(x), pg_column_size(e) from t").expect("select");
    match &out.last().expect("statement").result {
        // The external value moves out of line whole.
        StatementResult::Rows { rows, .. } => assert_eq!(rows[0], vec![Datum::Int4(125), Datum::Int4(10000)]),
        other => panic!("expected rows: {other:?}"),
    }
}
