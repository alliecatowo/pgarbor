//! Behavior of views, materialized views, rules and RETURNING from PostgreSQL's own test files.
mod support;
use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn refresh_reports_duplicates_from_the_index_build() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (a int)");
    execute(&mut s, "CREATE MATERIALIZED VIEW m AS SELECT a FROM t");
    execute(&mut s, "CREATE UNIQUE INDEX m_a ON m (a)");
    execute(&mut s, "INSERT INTO t VALUES (1), (1)");
    let e = s.simple_query("REFRESH MATERIALIZED VIEW m").unwrap_err();
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("23505", "could not create unique index \"m_a\""));
}

#[test]
fn a_rule_action_finds_temporary_tables() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE foo (a int)");
    execute(&mut s, "CREATE TEMP VIEW voo AS SELECT a FROM foo");
    execute(&mut s, "CREATE RULE voo_i AS ON INSERT TO voo DO INSTEAD INSERT INTO foo VALUES (new.a)");
    execute(&mut s, "INSERT INTO voo VALUES (1)");
    assert_eq!(rows(&mut s, "SELECT a FROM foo").len(), 1);
}

#[test]
fn a_temporary_table_names_its_row_type() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TEMP TABLE foo (a int)");
    execute(&mut s, "CREATE FUNCTION foo_f() RETURNS SETOF foo AS $$ SELECT * FROM foo $$ LANGUAGE sql STABLE");
    assert!(rows(&mut s, "SELECT * FROM foo_f()").is_empty());
}
