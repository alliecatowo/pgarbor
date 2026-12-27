//! Deparsed functions, comments and object addresses, with PostgreSQL's values.
use crate::support;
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

#[test]
fn a_rewriting_type_change_gives_the_toast_table_its_own_name_back() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE v4(id int PRIMARY KEY, d text)");
    execute(s, "SET allow_system_table_mods = on");
    let toast = "SELECT c.relname FROM pg_class c JOIN pg_class p ON p.reltoastrelid = c.oid WHERE p.relname = 'v4'";
    let own = seen(s, toast);
    let own = own.trim_start_matches("Name(\"").trim_end_matches("\")").to_string();
    let own = own.split('"').next().unwrap_or_default().to_string();
    execute(s, &format!("ALTER TABLE pg_toast.{own} RENAME TO v4_toast"));
    assert!(seen(s, toast).contains("v4_toast"));
    execute(s, "ALTER TABLE v4 ALTER COLUMN id TYPE bigint");
    assert!(seen(s, toast).contains(&own), "{}", seen(s, toast));
}
