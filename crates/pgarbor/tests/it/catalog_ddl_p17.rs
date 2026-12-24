//! Catalog rows and DDL effects that PostgreSQL 18.6 shows: the missing value of an array column, the
//! dependencies of a view, and the relfilenode a rewrite gives. Expectations recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::Database;
use support::*;

#[test]
fn array_column_missing_value_is_a_one_element_array_of_the_column_type() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t(i int); INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN a int[] DEFAULT '{1,2}'")
        .expect("ddl");
    let missing = "SELECT attmissingval::text FROM pg_attribute WHERE attrelid = 't'::regclass AND attname = 'a'";
    assert_eq!(seen(&mut s, missing), r#"{"{1,2}"}"#);
}

#[test]
fn view_dependencies_are_pg_rewrite_rows_and_the_rule_depends_on_the_view() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t(i int); CREATE VIEW v AS SELECT * FROM t").expect("ddl");
    let from_table = "SELECT count(*)::text FROM pg_depend WHERE classid = 'pg_rewrite'::regclass AND refobjid = 't'::regclass";
    assert_eq!(seen(&mut s, from_table), "1");
    let own = "SELECT deptype::text FROM pg_depend WHERE classid = 'pg_rewrite'::regclass AND refobjid = 'v'::regclass";
    assert_eq!(seen(&mut s, own), "i");
}

#[test]
fn truncate_gives_the_table_a_new_relfilenode() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE t(i int); INSERT INTO t VALUES (1)").expect("ddl");
    let before = seen(&mut s, "SELECT relfilenode::text FROM pg_class WHERE relname = 't'");
    s.simple_query("TRUNCATE t").expect("truncate");
    let after = seen(&mut s, "SELECT relfilenode::text FROM pg_class WHERE relname = 't'");
    assert_ne!(before, after);
}
