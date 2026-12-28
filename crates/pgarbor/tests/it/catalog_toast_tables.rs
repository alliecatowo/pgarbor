//! The TOAST tables of the system catalogs, and what REINDEX does with TOAST tables. Recorded from
//! PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use support::*;

fn refused(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

#[test]
fn catalogs_have_toast_tables() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let toast = "SELECT t.oid::text || ' ' || t.relname || ' ' || t.relisshared || ' ' || t.reltablespace || ' ' || i.indexrelid
         || ' ' || i.indexrelid::regclass FROM pg_class c JOIN pg_class t ON t.oid = c.reltoastrelid
         JOIN pg_index i ON i.indrelid = t.oid WHERE c.oid IN (1255, 1262) ORDER BY 1";
    assert_eq!(
        seen(&mut s, toast),
        "2836 pg_toast_1255 false 0 2837 pg_toast.pg_toast_1255_index; \
         4177 pg_toast_1262 true 1664 4178 pg_toast.pg_toast_1262_index"
    );
    assert_eq!(seen(&mut s, "SELECT count(*)::text FROM pg_toast.pg_toast_1262"), "0");
    assert_eq!(seen(&mut s, "SELECT count(*)::text FROM pg_class WHERE relkind = 't'"), "39");
}

#[test]
fn reindex_refuses_system_relations() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("SET allow_in_place_tablespaces = on").expect("setting");
    s.simple_query("CREATE TABLESPACE ts LOCATION ''").expect("tablespace");
    execute(&mut s, "CREATE TABLE long_values(id int PRIMARY KEY, t text)");
    let concurrent = ("0A000".to_string(), "cannot reindex system catalogs concurrently".to_string());
    for name in ["TABLE CONCURRENTLY pg_am", "INDEX CONCURRENTLY pg_am_name_index", "TABLE CONCURRENTLY pg_toast.pg_toast_1262"] {
        assert_eq!(refused(&mut s, &format!("REINDEX {name}")), concurrent, "{name}");
        assert_eq!(refused(&mut s, &format!("REINDEX (TABLESPACE ts) {name}")), concurrent, "{name}");
    }
    for name in ["INDEX pg_toast.pg_toast_1262_index", "TABLE pg_toast.pg_toast_1262"] {
        let moved = ("0A000".to_string(), "cannot move system relation \"pg_toast_1262_index\"".to_string());
        assert_eq!(refused(&mut s, &format!("REINDEX (TABLESPACE ts) {name}")), moved, "{name}");
    }
    let shared = ("0A000".to_string(), "cannot move non-shared relation to tablespace \"pg_global\"".to_string());
    assert_eq!(refused(&mut s, "REINDEX (TABLESPACE pg_global) TABLE CONCURRENTLY long_values"), shared);
    assert_eq!(
        refused(&mut s, "CREATE TABLESPACE gone LOCATION '/no/such/location'"),
        ("58P01".to_string(), "directory \"/no/such/location\" does not exist".to_string())
    );
    // The right to use the tablespace comes before the name of the table.
    execute(&mut s, "CREATE ROLE no_space; SET ROLE no_space");
    let denied = ("42501".to_string(), "permission denied for tablespace ts".to_string());
    assert_eq!(refused(&mut s, "REINDEX (TABLESPACE ts) TABLE no_such_table"), denied);
}

#[test]
fn reindex_table_replaces_the_toast_index() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE long_values(id int PRIMARY KEY, t text)");
    let index = "SELECT i.oid::text || ' ' || i.relfilenode FROM pg_class c JOIN pg_index x ON x.indrelid = c.reltoastrelid
         JOIN pg_class i ON i.oid = x.indexrelid WHERE c.relname = 'long_values'";
    let split = |text: String| text.split_once(' ').map(|(a, b)| (a.to_string(), b.to_string())).expect("two numbers");
    let first = split(seen(&mut s, index));
    execute(&mut s, "REINDEX INDEX long_values_pkey");
    assert_eq!(split(seen(&mut s, index)), first);
    execute(&mut s, "REINDEX TABLE long_values");
    let second = split(seen(&mut s, index));
    assert!(second.0 == first.0 && second.1 != first.1, "{first:?} {second:?}");
    execute(&mut s, "REINDEX TABLE CONCURRENTLY long_values");
    let third = split(seen(&mut s, index));
    assert!(third.0 != second.0 && third.1 != second.1, "{second:?} {third:?}");
}
