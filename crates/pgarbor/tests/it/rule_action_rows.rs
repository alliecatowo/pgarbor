//! Whole-row OLD and NEW, and a multi-row INSERT, in rule actions (PostgreSQL 18.6).
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn whole_rows_and_several_values_rows() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "create table r (a int, b text); create table l (t text); \
         create rule u as on update to r do also insert into l values (old::text), (new::text); \
         insert into r values (1, 'x'), (2, 'y'); update r set b = 'z'",
    )
    .expect("setup");
    let out = s.simple_query("select string_agg(t, ' ' order by t) from l").expect("select");
    match &out.last().expect("statement").result {
        StatementResult::Rows { rows, .. } => {
            assert_eq!(rows[0][0], Datum::Text("(1,x) (1,z) (2,y) (2,z)".into()));
        }
        other => panic!("expected rows: {other:?}"),
    }
}
