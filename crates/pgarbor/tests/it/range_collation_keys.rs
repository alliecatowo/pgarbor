//! A range is keyed by the collation of its range type, as its operators compare it.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn an_index_scan_orders_ranges_as_a_seq_scan_does() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TYPE er AS RANGE (subtype = text, collation = \"en-x-icu\")");
    execute(s, "CREATE TABLE t(id int, r er)");
    execute(s, "INSERT INTO t VALUES (1, er('a','b')), (2, er('B','c')), (3, er('D','e')), (4, er('c','d'))");
    execute(s, "CREATE INDEX ON t(r)");
    execute(s, "SET enable_seqscan = off");
    assert_eq!(seen(s, "SELECT string_agg(id::text, ',' ORDER BY id) FROM t WHERE r < er('C','d')"), "1,2,4");
    assert_eq!(seen(s, "SELECT id FROM t ORDER BY r"), "1; 2; 4; 3");
}

#[test]
fn equal_ranges_over_a_nondeterministic_collation_are_one_key() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE COLLATION ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false)");
    execute(s, "CREATE TYPE cr AS RANGE (subtype = text, collation = ci)");
    execute(s, "CREATE TABLE rg(r cr UNIQUE)");
    execute(s, "INSERT INTO rg VALUES (cr('a','b'))");
    assert!(seen(s, "INSERT INTO rg VALUES (cr('A','B'))").starts_with("23505"));
    execute(s, "CREATE TABLE ref(r cr REFERENCES rg(r))");
    execute(s, "INSERT INTO ref VALUES (cr('A','B'))");
    let distinct = "SELECT count(DISTINCT m) FROM (VALUES (cr_multirange(cr('a','b'))), (cr_multirange(cr('A','B')))) v(m)";
    assert_eq!(seen(s, distinct), "1");
    let grouped = "SELECT count(*) FROM (SELECT r FROM (VALUES (cr('a','b')), (cr('A','B'))) v(r) GROUP BY r) g";
    assert_eq!(seen(s, grouped), "1");
    let arrays = "SELECT count(*) FROM (SELECT ARRAY[cr('a','b')] UNION SELECT ARRAY[cr('A','B')]) g";
    assert_eq!(seen(s, arrays), "1");
}
