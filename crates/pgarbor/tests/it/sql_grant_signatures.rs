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
        "GRANT EXECUTE ON FUNCTION f(integer, integer) TO public",
        "REVOKE ALL ON FUNCTION g(x double precision, OUT y integer, VARIADIC z integer[]) FROM public",
        "REVOKE ALL ON ROUTINE p(a IN numeric(10,2), character varying) FROM public",
    ] {
        execute(&mut s, sql);
    }
    let acls = rows(&mut s, "SELECT proname::text || pronargs::text || ' ' || proacl::text FROM pg_proc WHERE proname IN ('f', 'g', 'p') ORDER BY proname, pronargs");
    let want: Vec<Vec<Datum>> = ["f0 {postgres=X/postgres}", "f2 {postgres=X/postgres,=X/postgres}", "g2 {postgres=X/postgres}", "p2 {postgres=X/postgres}"]
        .iter()
        .map(|t| vec![Datum::Text((*t).into())])
        .collect();
    assert_eq!(acls, want);
}
