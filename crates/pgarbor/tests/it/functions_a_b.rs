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

#[test]
fn to_reg_functions_read_numbers_and_report_only_hard_errors() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    let sql = "SELECT to_regclass('123')::oid, to_regclass('-')::oid, to_regtype('23')::oid";
    assert_eq!(row(&mut s, sql), [123, 0, 23].map(Datum::Oid));
    let sql = "SELECT to_regtype(''), to_regtypemod(' '), to_regtype('setof int4'), to_regprocedure(''),
                      to_regproc('abs'), to_regclass('99999999999'), to_regoper('-')";
    assert!(row(&mut s, sql).iter().all(|d| *d == Datum::Null));
    for (sql, state) in [
        ("SELECT to_regclass('a.b.c.d')", "42601"),
        ("SELECT to_regclass('x.y.z')", "0A000"),
        ("SELECT to_regtype('int4(')", "42601"),
        ("SELECT to_regtypemod('23')", "42601"),
    ] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), state, "{sql}");
    }
}

#[test]
fn a_posix_zone_in_date_time_input_is_not_an_unknown_zone() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    let sql = "SELECT ('2024-01-01 10:00 e3'::timestamptz = '2024-01-01 13:00+00'), '10:00 e3'::timetz::text";
    assert_eq!(row(&mut s, sql), [Datum::Bool(true), Datum::Text("10:00:00-03".into())]);
    for sql in ["SELECT 'e3'::time", "SELECT 'a1'::timetz", "SELECT '10:00 a1b'::timetz"] {
        let error = s.simple_query(sql).expect_err(sql);
        assert_eq!(error.sqlstate.code(), "22007", "{sql}");
    }
}

#[test]
fn format_width_stops_at_the_string_buffer_limit() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    let error = s.simple_query("SELECT format('abc%2000000000s', 'x')").expect_err("too long");
    assert_eq!(error.sqlstate.code(), "54000");
    assert_eq!(
        error.detail.as_deref(),
        Some("Cannot enlarge string buffer containing 3 bytes by 1999999999 more bytes.")
    );
}

#[test]
fn length_coercion_functions_check_a_directly_passed_typmod() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db);
    let error = s.simple_query("SELECT pg_catalog.\"timestamp\"('2024-01-01'::timestamp, 7)").expect_err("precision");
    assert_eq!(error.sqlstate.code(), "22023");
    assert_eq!(error.message, "timestamp(7) precision must be between 0 and 6");
    let sql = "SELECT \"bit\"(B'0101', 0, false)::text, varbit(B'0101', 0, false)::text, \"bit\"(B'0101', -1, true)::text";
    assert_eq!(row(&mut s, sql), ["0101"; 3].map(|v| Datum::Text(v.into())));
}
