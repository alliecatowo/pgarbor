//! Routine signatures with argument modes and names in GRANT and REVOKE, as pg_dump writes them.
//! Expected ACLs were observed on PostgreSQL 18.6.

use crate::support;

use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn modes_and_names_do_not_change_which_routine_is_meant() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'",
        "CREATE FUNCTION f(a int, b int) RETURNS int LANGUAGE sql AS 'select 1'",
        "CREATE FUNCTION g(IN x double precision, OUT y int, VARIADIC z int[]) LANGUAGE sql AS 'select 1'",
        "CREATE PROCEDURE p(a numeric, INOUT \"b c\" varchar) LANGUAGE sql AS 'select 1'",
        "REVOKE ALL ON FUNCTION f(a integer, b integer) FROM public",
        "REVOKE ALL ON FUNCTION f() FROM public",
        "REVOKE ALL ON FUNCTION g(x double precision, OUT y integer, VARIADIC z integer[]) FROM public",
        "REVOKE ALL ON ROUTINE p(a IN numeric(10,2), character varying) FROM public",
    ] {
        execute(&mut s, sql);
    }
    let acls = rows(&mut s, "SELECT proname::text || pronargs::text || ' ' || proacl::text FROM pg_proc WHERE proname IN ('f', 'g', 'p') ORDER BY proname, pronargs");
    let want: Vec<Vec<Datum>> = ["f0 {postgres=X/postgres}", "f2 {postgres=X/postgres}", "g2 {postgres=X/postgres}", "p2 {postgres=X/postgres}"]
        .iter()
        .map(|t| vec![Datum::Text((*t).into())])
        .collect();
    assert_eq!(acls, want);
}

#[test]
fn malformed_arguments_are_syntax_errors_and_do_not_grant_the_empty_signature() {
    // PostgreSQL 18.6: `f(IN)` is a syntax error at ")"; the zero-argument `f()` keeps its ACL.
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'");
    execute(&mut s, "CREATE FUNCTION f(a int) RETURNS int LANGUAGE sql AS 'select 1'");
    let err = s.simple_query("GRANT EXECUTE ON FUNCTION f(IN) TO public").unwrap_err();
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("42601", "syntax error at or near \")\""));
    let acls = rows(&mut s, "SELECT proname::text || pronargs::text || ' ' || coalesce(proacl::text, '-') FROM pg_proc WHERE proname = 'f' ORDER BY pronargs");
    let want: Vec<Vec<Datum>> = ["f0 -", "f1 -"].iter().map(|t| vec![Datum::Text((*t).into())]).collect();
    assert_eq!(acls, want);
}
