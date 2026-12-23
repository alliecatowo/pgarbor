//! Which collation a function compares under, as in PostgreSQL.
mod support;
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
