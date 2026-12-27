//! PostgreSQL 18.6: the statistics import functions write what `pg_class` and `pg_statistic` show, and a
//! statement without a snapshot sees the shared roles in a database other than `postgres`.
use crate::support;
use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

#[test]
fn restored_statistics_are_read_back_and_cleared() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (i int)");
    let restore = "SELECT pg_restore_relation_stats('schemaname', 'public', 'relname', 't', \
                   'relpages', 18, 'reltuples', 21::real, 'relallvisible', 24, 'relallfrozen', 27)";
    assert_eq!(rows(&mut s, restore), vec![vec![Datum::Bool(true)]]);
    let sql = "SELECT relpages, relallvisible, relallfrozen FROM pg_class WHERE oid = 't'::regclass";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(18), Datum::Int4(24), Datum::Int4(27)]]);
    let column = "SELECT pg_restore_attribute_stats('schemaname', 'public', 'relname', 't', 'attname', 'i', \
                  'inherited', false, 'avg_width', 4, 'most_common_vals', '{1,2}', \
                  'most_common_freqs', '{0.5}'::real[])";
    // One value and two frequencies do not pair up: the slot is refused, the width is stored.
    assert_eq!(rows(&mut s, column), vec![vec![Datum::Bool(false)]]);
    let width = "SELECT avg_width FROM pg_stats WHERE tablename = 't'";
    assert_eq!(rows(&mut s, width), vec![vec![Datum::Int4(4)]]);
    execute(&mut s, "SELECT pg_clear_attribute_stats('public', 't', 'i', false)");
    execute(&mut s, "SELECT pg_clear_relation_stats('public', 't')");
    assert!(rows(&mut s, width).is_empty());
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Int4(0), Datum::Int4(0), Datum::Int4(0)]]);
}

#[test]
fn session_authorization_in_another_database() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE DATABASE other");
    let opts = SessionOptions { database: "other".to_string(), ..SessionOptions::default() };
    let mut other = db.connect(Some("main"), opts).unwrap();
    execute(&mut other, "CREATE ROLE r1");
    execute(&mut other, "SET SESSION AUTHORIZATION r1");
    execute(&mut other, "RESET SESSION AUTHORIZATION");
}
