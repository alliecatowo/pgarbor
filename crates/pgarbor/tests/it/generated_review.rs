use crate::support;
use pgarbor::Database;
use support::{execute, session};

fn fails(s: &mut pgarbor::Session, sql: &str, code: &str, message: &str) {
    let e = s.simple_query(sql).unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), (code, message), "{sql}");
}

#[test]
fn generated_columns_refuse_what_postgresql_refuses() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");

    execute(&mut s, "CREATE DOMAIN d AS int");
    fails(&mut s, "CREATE TABLE t (a int, b d GENERATED ALWAYS AS (a) VIRTUAL)", "0A000", "virtual generated column \"b\" cannot have a domain type");

    execute(&mut s, "CREATE TABLE p1 (a int, b int GENERATED ALWAYS AS (a) STORED)");
    execute(&mut s, "CREATE TABLE p2 (a int, b int GENERATED ALWAYS AS (a * 2) STORED)");
    fails(&mut s, "CREATE TABLE c () INHERITS (p1, p2)", "42611", "column \"b\" inherits conflicting generation expressions");
    execute(&mut s, "CREATE TABLE c (b int GENERATED ALWAYS AS (a * 3) STORED) INHERITS (p1, p2)");

    execute(&mut s, "CREATE VIEW v AS SELECT * FROM p1");
    execute(&mut s, "INSERT INTO v VALUES (1, DEFAULT)");
    execute(&mut s, "ALTER VIEW v ALTER COLUMN b SET DEFAULT 100");
    fails(&mut s, "INSERT INTO v VALUES (2, DEFAULT)", "428C9", "cannot insert a non-DEFAULT value into column \"b\"");

    execute(&mut s, "CREATE TABLE k (x int PRIMARY KEY)");
    execute(&mut s, "INSERT INTO k VALUES (2)");
    execute(&mut s, "CREATE TABLE r (a int, b int GENERATED ALWAYS AS (a * 2) STORED REFERENCES k)");
    execute(&mut s, "INSERT INTO r VALUES (1)");
    fails(&mut s, "ALTER TABLE r ALTER COLUMN b SET EXPRESSION AS (a * 5)", "23503", "insert or update on table \"r\" violates foreign key constraint \"r_b_fkey\"");
}
