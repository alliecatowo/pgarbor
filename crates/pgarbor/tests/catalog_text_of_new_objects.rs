//! Deparsed functions, comments and object addresses, with PostgreSQL's values.
mod support;
use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn transforms_parser_comments_and_system_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TRANSFORM FOR int LANGUAGE sql (FROM SQL WITH FUNCTION prsd_lextype(internal), TO SQL WITH FUNCTION int4recv(internal))");
    execute(s, "CREATE FUNCTION f(int) RETURNS int TRANSFORM FOR TYPE int LANGUAGE sql AS 'select $1'");
    let definition = seen(s, "SELECT pg_get_functiondef('f(int)'::regprocedure)");
    assert!(definition.contains(" LANGUAGE sql\n TRANSFORM FOR TYPE integer\n"), "{definition}");

    execute(s, "CREATE SCHEMA tsx");
    execute(s, "CREATE TEXT SEARCH PARSER tsx.p (start = prsd_start, gettoken = prsd_nexttoken, end = prsd_end, lextypes = prsd_lextype)");
    execute(s, "CREATE TEXT SEARCH TEMPLATE tsx.t (lexize = dsimple_lexize)");
    execute(s, "COMMENT ON TEXT SEARCH PARSER tsx.p IS 'x'");
    execute(s, "COMMENT ON TEXT SEARCH TEMPLATE tsx.t IS 'y'");
    let comment = "SELECT obj_description(oid, 'pg_ts_parser') FROM pg_ts_parser WHERE prsname = 'p'";
    assert_eq!(seen(s, comment), "x");
    let comment = "SELECT obj_description(oid, 'pg_ts_template') FROM pg_ts_template WHERE tmplname = 't'";
    assert_eq!(seen(s, comment), "y");

    execute(s, "CREATE TABLE t(a int)");
    assert_eq!(seen(s, "SELECT objsubid FROM pg_get_object_address('table column', '{t,xmin}', '{}')"), "-2");
}
