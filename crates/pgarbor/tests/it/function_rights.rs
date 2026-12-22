//! Rights to execute functions, checked where PostgreSQL checks them: when a statement starts, not when the first
//! row reaches the call.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn functions_sequences_and_large_objects_ask_for_their_rights() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE SCHEMA c",
        "CREATE TABLE t(a int)",
        "GRANT SELECT ON t TO u",
        "GRANT CREATE ON SCHEMA public TO u",
        "CREATE FUNCTION c.f(int) RETURNS int LANGUAGE sql AS 'SELECT $1'",
        "CREATE FUNCTION c.g(int, int) RETURNS int LANGUAGE sql AS 'SELECT $1 + $2'",
        "REVOKE EXECUTE ON FUNCTION c.f(int), c.g(int, int) FROM PUBLIC",
        "CREATE SEQUENCE s",
        "SELECT nextval('s')",
        "SELECT lo_create(4711)",
        "GRANT UPDATE ON LARGE OBJECT 4711 TO u",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    for (sql, expected) in [
        ("SELECT schema_to_xml('c', true, true, '')", "42501 permission denied for schema c"),
        ("RESET ROLE", ""),
        ("GRANT USAGE ON SCHEMA c TO u", ""),
        ("SET ROLE u", ""),
        ("SELECT c.f(a) FROM t", "42501 permission denied for function f"),
        ("DECLARE k CURSOR WITH HOLD FOR SELECT c.f(1)", "42501 permission denied for function f"),
        ("CREATE AGGREGATE x(int) (SFUNC = c.g, STYPE = int)", "42501 permission denied for function g"),
        ("CREATE AGGREGATE x(int) (SFUNC = int4pl, STYPE = int, FINALFUNC = c.f)", "42501 permission denied for function f"),
        ("SELECT lastval()", "42501 permission denied for sequence s"),
        ("SELECT lo_put(4711, 0, 'x')", "42501 permission denied for large object 4711"),
        ("SELECT c.nosuch(1)", "42883 function c.nosuch(integer) does not exist"),
        ("SELECT c.f(1, 2)", "42883 function c.f(integer, integer) does not exist"),
        ("RESET ROLE", ""),
        ("GRANT EXECUTE ON FUNCTION c.f(int), c.g(int, int) TO u", ""),
        ("GRANT USAGE ON SEQUENCE s TO u", ""),
        ("SET ROLE u", ""),
        ("SELECT c.f(1) + c.g(1, 2)", "4"),
        ("CREATE AGGREGATE x(int) (SFUNC = c.g, STYPE = int, INITCOND = '0')", ""),
        ("SELECT x(c.f(7))", "7"),
        ("SELECT lastval()", "1"),
        ("RESET ROLE", ""),
        ("DROP SEQUENCE s", ""),
        ("SELECT lastval()", "55000 lastval is not yet defined in this session"),
        ("GRANT EXECUTE ON FUNCTION c.f(int), c.nosuch(int) TO u", "42883 function c.nosuch(integer) does not exist"),
    ] {
        assert_eq!(seen(&mut s, sql), expected, "{sql}");
    }
}
