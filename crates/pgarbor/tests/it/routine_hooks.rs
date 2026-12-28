//! Functions PostgreSQL calls on behalf of another function: language validators, and the planner
//! support function named by SUPPORT.
use pgarbor::{Database, Session, SessionOptions, StatementResult};

fn session(db: &Database) -> Session {
    db.session("main", SessionOptions::default()).expect("session")
}

fn run(s: &mut Session, sql: &str) {
    s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
}

fn failure(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).err().unwrap_or_else(|| panic!("{sql}: no error"));
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn text(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows[0][0].as_str().unwrap_or("NULL").to_string(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn a_user_validator_sees_the_new_function_and_can_refuse_it() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE TABLE seen (name text);
         CREATE FUNCTION val(oid) RETURNS int LANGUAGE plpgsql AS $$
         BEGIN
           INSERT INTO seen SELECT proname FROM pg_proc WHERE oid = $1;
           IF (SELECT prosrc FROM pg_proc WHERE oid = $1) = 'bad' THEN RAISE EXCEPTION 'bad body'; END IF;
           RETURN 1;
         END $$;
         CREATE LANGUAGE lv HANDLER plpgsql_call_handler VALIDATOR val;
         CREATE FUNCTION g1() RETURNS int LANGUAGE lv AS 'not checked here'",
    );
    assert_eq!(text(&mut s, "SELECT string_agg(name, ',') FROM seen"), "g1");
    let (code, message) = failure(&mut s, "CREATE FUNCTION g2() RETURNS int LANGUAGE lv AS 'bad'");
    assert_eq!((code.as_str(), message.as_str()), ("P0001", "bad body"));
    assert_eq!(text(&mut s, "SELECT count(*)::text FROM pg_proc WHERE proname = 'g2'"), "0");
    // The validator decides what is checked, not the handler.
    run(&mut s, "CREATE LANGUAGE lsqlv HANDLER plpgsql_call_handler VALIDATOR fmgr_sql_validator");
    assert_eq!(failure(&mut s, "CREATE FUNCTION h() RETURNS int LANGUAGE lsqlv AS 'nonsense'").0, "42601");
    run(&mut s, "CREATE FUNCTION h() RETURNS int LANGUAGE lsqlv AS 'select 1'");
    assert_eq!(failure(&mut s, "SELECT h()").0, "42601");
}

#[test]
fn a_support_function_is_recorded_and_estimates_rows() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db);
    run(
        &mut s,
        "CREATE FUNCTION span(int4, int4) RETURNS SETOF int4 LANGUAGE sql STABLE STRICT ROWS 50
         AS 'SELECT generate_series($1, $2)'",
    );
    assert!(text(&mut s, "EXPLAIN SELECT * FROM span(1, 7)").contains(" rows=50 "));
    run(
        &mut s,
        "CREATE FUNCTION my_sup(internal) RETURNS internal LANGUAGE internal STRICT AS 'generate_series_int4_support';
         ALTER FUNCTION span(int4, int4) SUPPORT my_sup",
    );
    assert!(text(&mut s, "EXPLAIN SELECT * FROM span(1, 7)").contains(" rows=7 "));
    assert!(text(&mut s, "SELECT pg_get_functiondef('span(int4,int4)'::regprocedure)").contains(" ROWS 50 SUPPORT my_sup\n"));
    assert_eq!(failure(&mut s, "DROP FUNCTION my_sup(internal)").0, "2BP01");
    let (code, message) = failure(&mut s, "ALTER FUNCTION span(int4, int4) SUPPORT int4in");
    assert_eq!((code.as_str(), message.as_str()), ("42883", "function int4in(internal) does not exist"));
    assert_eq!(
        text(&mut s, "SELECT prosupport::regproc::text FROM pg_proc WHERE oid = 'generate_series(int4,int4)'::regprocedure"),
        "generate_series_int4_support"
    );
}
