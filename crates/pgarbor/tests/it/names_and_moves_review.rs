//! Partition moves, qualified names and ownership checks (expected values from PostgreSQL 18.6).
use crate::support;
use pgarbor::{Database, Session};
use support::{execute, session};

fn fails(s: &mut Session, sql: &str, code: &str, message: &str) {
    let err = s.simple_query(sql).expect_err(sql);
    assert_eq!((err.sqlstate.code(), err.message.as_str()), (code, message), "{sql}");
}

#[test]
fn on_conflict_move_names_and_schema_checks() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE p(a int PRIMARY KEY) PARTITION BY LIST (a)");
    execute(s, "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)");
    execute(s, "CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2)");
    execute(s, "INSERT INTO p VALUES (1)");
    for target in ["p", "p1"] {
        let sql = format!("INSERT INTO {target} VALUES (1) ON CONFLICT (a) DO UPDATE SET a = 2");
        fails(s, &sql, "0A000", "invalid ON UPDATE specification");
    }
    execute(s, "CREATE SCHEMA sc");
    execute(s, "CREATE FUNCTION sc.f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'select $1'");
    execute(s, "CREATE INDEX ON p (sc.f(a))");
    fails(s, "SELECT a FROM p ORDER BY a USING OPERATOR(sc.<)", "42883", "operator does not exist: integer sc.< integer");
    fails(s, "CREATE TABLE r(a int REFERENCES nosuch.t)", "3F000", "schema \"nosuch\" does not exist");
    execute(s, "CREATE ROLE names_role");
    execute(s, "GRANT SELECT ON p TO PUBLIC, names_role");
    execute(s, "REVOKE SELECT ON p FROM PUBLIC, names_role");
    execute(s, "SET ROLE names_role");
    fails(s, "REINDEX SCHEMA sc", "42501", "must be owner of schema sc");
}
