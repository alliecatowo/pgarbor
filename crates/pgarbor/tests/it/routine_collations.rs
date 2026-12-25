//! Which collation a function compares under, as in PostgreSQL.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session};

const CI: &str = "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)";

#[test]
fn a_sql_standard_body_does_not_take_the_callers_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, CI);
    execute(s, "CREATE FUNCTION s1(a text, b text) RETURNS bool LANGUAGE sql RETURN a = b");
    execute(s, "CREATE FUNCTION s2(a text, b text) RETURNS bool LANGUAGE sql BEGIN ATOMIC SELECT a = b; END");
    assert_eq!(seen(s, "SELECT s1('a' COLLATE ci, 'A'), s2('a' COLLATE ci, 'A')"), "f|f");
    execute(s, "CREATE TABLE t(a text COLLATE ci)");
    execute(s, "INSERT INTO t VALUES ('a')");
    assert_eq!(seen(s, "SELECT s1(a, 'A'), s2(a, 'A') FROM t"), "f|f");
}

#[test]
fn fields_of_rowtypes_and_trigger_rows_have_their_columns_collation() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, CI);
    execute(s, "CREATE TABLE t(a text COLLATE ci, b text)");
    execute(s, "INSERT INTO t VALUES ('X', 'X')");
    execute(
        s,
        "CREATE FUNCTION f() RETURNS bool LANGUAGE plpgsql AS \
         'DECLARE r t%rowtype; BEGIN SELECT * INTO r FROM t; RETURN r.a = ''x''; END'",
    );
    assert_eq!(seen(s, "SELECT f()"), "t");
    execute(s, "CREATE TABLE seen(same bool)");
    execute(
        s,
        "CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS \
         'BEGIN INSERT INTO seen VALUES (new.a = old.a); RETURN new; END'",
    );
    execute(s, "CREATE TRIGGER g BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION g()");
    execute(s, "UPDATE t SET a = 'x'");
    assert_eq!(seen(s, "SELECT same FROM seen"), "t");
}
