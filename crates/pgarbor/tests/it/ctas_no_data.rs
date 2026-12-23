//! `CREATE TABLE AS ... WITH NO DATA`: a plain query never starts, the query of a prepared statement does.
//! Every expectation was observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::{Database, Session, SessionOptions, StatementResult};
use support::{execute, rows};

fn session(db: &Database, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session("main", options).expect("session")
}

fn code(s: &mut Session, sql: &str) -> String {
    s.simple_query(sql).expect_err(sql).sqlstate.code().to_string()
}

fn tag(result: &StatementResult) -> &str {
    match result {
        StatementResult::Command { tag } => tag,
        other => panic!("expected a command, got {other:?}"),
    }
}

fn run_tag(s: &mut Session, sql: &str) -> String {
    let out = s.simple_query(sql).expect(sql);
    tag(&out.last().expect("a result").result).to_string()
}

#[test]
fn only_a_prepared_query_is_planned_without_data() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    assert_eq!(run_tag(&mut s, "CREATE TABLE plain AS SELECT 1/0 AS x WITH NO DATA"), "CREATE TABLE AS");
    execute(&mut s, "PREPARE broken AS SELECT 1/0 AS x");
    assert_eq!(code(&mut s, "CREATE TABLE t AS EXECUTE broken WITH NO DATA"), "22012");
    execute(&mut s, "PREPARE q AS SELECT 1 AS x");
    assert_eq!(run_tag(&mut s, "CREATE TABLE t AS EXECUTE q WITH NO DATA"), "SELECT 0");
    assert_eq!(run_tag(&mut s, "CREATE TABLE IF NOT EXISTS t AS EXECUTE q WITH NO DATA"), "CREATE TABLE AS");
    assert!(rows(&mut s, "SELECT x FROM t").is_empty());
}

#[test]
fn only_a_prepared_query_needs_its_privileges_without_data() {
    let db = Database::in_memory().expect("create");
    let mut admin = session(&db, "postgres");
    for sql in ["CREATE ROLE low LOGIN", "GRANT CREATE ON SCHEMA public TO low", "CREATE TABLE priv(a int)"] {
        execute(&mut admin, sql);
    }
    let mut s = session(&db, "low");
    assert_eq!(run_tag(&mut s, "CREATE TABLE plain AS SELECT * FROM priv WITH NO DATA"), "CREATE TABLE AS");
    execute(&mut s, "PREPARE q AS SELECT * FROM priv");
    assert_eq!(code(&mut s, "CREATE TABLE t AS EXECUTE q WITH NO DATA"), "42501");
}

#[test]
fn a_prepared_create_table_as_execute_uses_the_inner_query() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "PREPARE q(int) AS SELECT g FROM generate_series(1, $1) g");
    s.prepare("outer", "CREATE TABLE t AS EXECUTE q(3)", &[]).expect("prepare");
    let result = s.execute_prepared("outer", &[]).expect("execute");
    assert_eq!(tag(&result), "SELECT 3");
    assert_eq!(rows(&mut s, "SELECT g FROM t").len(), 3);
}

#[test]
fn explain_analyze_creates_the_table_and_starts_nothing() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "postgres");
    execute(&mut s, "CREATE TABLE src(a int)");
    let explain = "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) \
                   CREATE TABLE t AS SELECT * FROM src WITH NO DATA";
    let plan = format!("{:?}", rows(&mut s, explain));
    assert!(plan.contains("Seq Scan on src (never executed)"), "{plan}");
    assert!(rows(&mut s, "SELECT a FROM t").is_empty());
}

#[test]
fn ctas_checks_the_schema_after_the_name_and_the_query_analysis() {
    // PG `ExecCreateTableAs` and the query come first: analysis errors and a name that is taken are reported
    // before the CREATE check on the schema (42501, no position), and that check comes before the rows run.
    let db = Database::in_memory().unwrap();
    let mut owner = session(&db, "postgres");
    execute(&mut owner, "CREATE SCHEMA sx");
    execute(&mut owner, "CREATE TABLE sx.taken(a int)");
    execute(&mut owner, "CREATE ROLE ctas_low LOGIN");
    let mut low = session(&db, "ctas_low");
    assert_eq!(code(&mut low, "CREATE TABLE sx.n AS SELECT * FROM missing_rel"), "42P01");
    assert_eq!(code(&mut low, "CREATE TABLE sx.taken AS SELECT 1/0"), "42P07");
    assert_eq!(code(&mut low, "CREATE TABLE sx.n AS SELECT 1/0"), "22012");
    assert_eq!(code(&mut low, "CREATE TABLE sx.n AS SELECT 1"), "42501");
}
