//! A utility statement in a routine is transformed when it runs, where the variables and parameters of
//! the routine are unknown. Expected results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use support::{execute, seen, session};

fn error(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

#[test]
fn a_variable_named_like_a_column_does_not_disturb_a_table_expression() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t(c int CHECK (c > 0), g int GENERATED ALWAYS AS (c + 1) STORED)",
        "CREATE VIEW v AS SELECT c FROM t WHERE c > 5 WITH CHECK OPTION",
        "DO $$ DECLARE c int := 9; BEGIN
           INSERT INTO t VALUES (1);
           INSERT INTO v VALUES (7);
           ALTER TABLE t ADD CHECK (c < 100);
           CREATE INDEX ON t ((c + 1)) WHERE c > 1;
           CREATE TABLE e(c int CHECK (c > 0));
           CREATE DOMAIN d AS int CHECK (value > 0);
         END $$",
        "CREATE FUNCTION f(c int) RETURNS void LANGUAGE sql AS 'INSERT INTO t VALUES (c); ALTER TABLE t ADD CHECK (c < 50)'",
        "SELECT f(3)",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT c, g FROM t ORDER BY c"), "1|2; 3|4; 7|8");
    assert!(error(&mut s, "DO $$ DECLARE c int := 9; BEGIN INSERT INTO t VALUES (70); END $$").starts_with("23514 "));
}

#[test]
fn a_utility_statement_does_not_see_the_routine() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(c int)");
    execute(&mut s, "PREPARE p(int) AS SELECT $1 + 1");
    let q = "42703 column \"q\" does not exist";
    for (body, expected) in [
        ("CREATE VIEW v AS SELECT q", q),
        ("CREATE TABLE e(b int CHECK (q > 0))", q),
        ("CREATE TABLE e AS EXECUTE p(q)", q),
        ("CREATE FUNCTION g(a int DEFAULT q) RETURNS int LANGUAGE sql RETURN a", q),
        ("PREPARE x AS SELECT q", q),
        ("ALTER TABLE t ADD CHECK (c < $1)", "42P02 there is no parameter $1"),
        ("CREATE MATERIALIZED VIEW m AS SELECT q AS x", "0A000 materialized views may not be defined using bound parameters"),
    ] {
        assert_eq!(error(&mut s, &format!("DO $$ DECLARE q int := 4; BEGIN {body}; END $$")), expected, "{body}");
    }
    execute(&mut s, "DO $$ DECLARE q int := 4; BEGIN CREATE TABLE e AS SELECT q AS x; PREPARE x AS SELECT $1::int + 1; END $$");
    assert_eq!(seen(&mut s, "SELECT x FROM e"), "4");
    assert_eq!(seen(&mut s, "EXECUTE x(3)"), "4");
}

#[test]
fn create_function_does_not_analyze_the_utility_statements_of_its_body() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f(q int) RETURNS void LANGUAGE sql AS 'ALTER TABLE nosuch ALTER c SET DEFAULT q'");
    assert_eq!(error(&mut s, "SELECT f(1)"), "42P01 relation \"nosuch\" does not exist");
    execute(&mut s, "CREATE TABLE nosuch(c int)");
    assert_eq!(error(&mut s, "SELECT f(1)"), "0A000 cannot use column reference in DEFAULT expression");
}

#[test]
fn a_utility_statement_fails_when_it_runs_not_during_inlining() {
    let db = pgarbor::Database::in_memory().expect("create");
    let mut s = db.session("main", Default::default()).expect("session");
    s.simple_query("CREATE FUNCTION g(q int) RETURNS void LANGUAGE sql AS 'create view m as select $1'").expect("not analyzed");
    let e = s.simple_query("SELECT g(1)").expect_err("the view has no parameter");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42P02", "there is no parameter $1"));
    assert_eq!(e.context.as_deref(), Some("SQL function \"g\" statement 1"));
}
