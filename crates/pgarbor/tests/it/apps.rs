//! What applications and their tools send. Expected values are from PostgreSQL 18.7.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// The primary key lookup of JDBC's `DatabaseMetaData.getPrimaryKeys`.
#[test]
fn polymorphic_output_columns_of_a_builtin_have_the_argument_types() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE b (id int PRIMARY KEY, a text)");
    let found = rows(&mut s, "SELECT r.a_attnum, (r.keys).n FROM (SELECT information_schema._pg_expandarray(i.indkey) AS keys, a.attnum AS a_attnum \
        FROM pg_attribute a JOIN pg_index i ON a.attrelid = i.indrelid WHERE i.indrelid = 'b'::regclass) r WHERE r.a_attnum = (r.keys).x");
    assert_eq!(found, [[Datum::Int2(1), Datum::Int4(1)]]);
    let types = rows(&mut s, "SELECT pg_typeof(x)::text FROM information_schema._pg_expandarray(ARRAY['a'])");
    assert_eq!(types, [[Datum::Text("text".into())]]);
}

#[test]
fn a_loop_over_no_statements_can_be_stopped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SET statement_timeout = '100ms'");
    for sql in ["DO $$ BEGIN LOOP END LOOP; END $$", "DO $$ BEGIN WHILE true LOOP END LOOP; END $$"] {
        assert_eq!(s.simple_query(sql).unwrap_err().message, "canceling statement due to statement timeout", "{sql}");
    }
}

/// psycopg's server-side cursors: DECLARE, then the protocol's Describe of the portal by name.
#[test]
fn a_declared_cursor_is_a_portal_of_the_protocol() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "BEGIN");
    execute(&mut s, "DECLARE c CURSOR FOR SELECT 1 AS a, 'x'::text AS b");
    let described = s.describe_portal("c").unwrap().unwrap();
    assert_eq!(described.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    s.close_portal("c").unwrap();
    assert_eq!(s.describe_portal("c").unwrap_err().message, "portal \"c\" does not exist");
}
