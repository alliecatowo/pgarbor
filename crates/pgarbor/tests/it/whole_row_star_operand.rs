//! A qualified star followed by an operator is the whole-row value (PostgreSQL 18.6).
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn star_operand_is_the_whole_row() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("create table t (a int, b text); insert into t values (1, 'x')").expect("setup");
    for (sql, want) in [
        ("select t.* is distinct from t.* from t", Datum::Bool(false)),
        ("select public.t.* is not distinct from t.* from t", Datum::Bool(true)),
        ("select t.* = t.* from t", Datum::Bool(true)),
        ("select t.*::text from t", Datum::Text("(1,x)".into())),
    ] {
        let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        match &out.last().expect("statement").result {
            StatementResult::Rows { rows, .. } => assert_eq!(rows[0][0], want, "{sql}"),
            other => panic!("expected rows for {sql}: {other:?}"),
        }
    }
}
