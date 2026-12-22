//! Built-in function and operator edges. Expectations come from PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn row(s: &mut Session, sql: &str) -> Vec<Datum> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows[0].clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn a_prefixed_string_literal_is_a_left_operand() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    let sql = "SELECT E'x' ~<~ 'y'::text, E'x' ~>=~ 'y', N'x' ~<=~ 'y'::text, U&'x' ~>~ 'y'::text, $$x$$ ~<~ 'y'::text";
    assert_eq!(row(&mut s, sql), [true, false, true, false, true].map(Datum::Bool));
}
