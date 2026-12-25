//! Small differences from PostgreSQL 18.7's regression tests (expected values from its expected files).
use pgarbor::Database;
use pgarbor_types::Datum;

use crate::support::{execute, rows, session};

#[test]
fn a_renamed_foreign_data_wrapper_is_listed_after_the_others() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE FOREIGN DATA WRAPPER alt_fdw1");
    execute(s, "CREATE FOREIGN DATA WRAPPER alt_fdw2");
    execute(s, "CREATE SERVER alt_fserv1 FOREIGN DATA WRAPPER alt_fdw1");
    execute(s, "CREATE SERVER alt_fserv2 FOREIGN DATA WRAPPER alt_fdw2");
    execute(s, "ALTER FOREIGN DATA WRAPPER alt_fdw1 RENAME TO alt_fdw3");
    execute(s, "ALTER SERVER alt_fserv1 RENAME TO alt_fserv3");
    let wrappers = rows(s, "SELECT fdwname::text FROM pg_foreign_data_wrapper WHERE fdwname LIKE 'alt_fdw%'");
    assert_eq!(wrappers, [[Datum::text("alt_fdw2")], [Datum::text("alt_fdw3")]]);
    let servers = rows(s, "SELECT srvname::text FROM pg_foreign_server WHERE srvname LIKE 'alt_fserv%'");
    assert_eq!(servers, [[Datum::text("alt_fserv2")], [Datum::text("alt_fserv3")]]);
}

/// The plan of `query`, one line for each row.
fn plan(s: &mut pgarbor::Session, query: &str) -> String {
    format!("{:?}", rows(s, &format!("EXPLAIN (COSTS OFF) {query}")))
}

#[test]
fn a_security_barrier_view_takes_only_conditions_that_read_none_of_its_columns() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE customer (name text, passwd text)");
    execute(s, "CREATE FUNCTION f_leak (text) RETURNS bool LANGUAGE plpgsql COST 0.0000001 \
                AS 'BEGIN RAISE NOTICE ''f_leak => %'', $1; RETURN true; END'");
    execute(s, "CREATE VIEW v WITH (security_barrier) AS SELECT * FROM customer WHERE name = current_user");
    let constant = plan(s, "SELECT * FROM v WHERE f_leak('passwd') AND f_leak(passwd)");
    assert!(constant.contains("Filter: f_leak(v.passwd)"), "{constant}");
    assert!(constant.contains("f_leak('passwd'::text) AND (name = CURRENT_USER)"), "{constant}");
    // Anything that reads a column, also inside an expression or as the whole row, stays above.
    for qual in ["f_leak(passwd)", "f_leak('a' || passwd)", "f_leak(v::text)", "f_leak(coalesce(passwd, 'x'))",
                 "f_leak(CASE passwd WHEN 'a' THEN 'b' ELSE 'c' END)"] {
        let above = plan(s, &format!("SELECT * FROM v WHERE {qual}"));
        assert!(above.contains("Subquery Scan on v"), "{qual}: {above}");
        let below = above.split("Seq Scan on customer").nth(1).unwrap_or_default();
        assert!(!below.contains("f_leak"), "{qual}: {above}");
    }
}

#[test]
fn an_index_of_equal_keys_is_as_small_as_with_posting_lists() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE parallel_vacuum_table (a int)");
    execute(s, "INSERT INTO parallel_vacuum_table SELECT i from generate_series(1, 10000) i");
    execute(s, "CREATE INDEX regular_sized_index ON parallel_vacuum_table(a)");
    execute(s, "CREATE INDEX vacuum_in_leader_small_index ON parallel_vacuum_table((1))");
    let small = rows(s, "SELECT pg_relation_size('vacuum_in_leader_small_index')");
    assert_eq!(small, [[Datum::Int8(90112)]]);
    let regular = rows(s, "SELECT pg_relation_size('regular_sized_index') >= pg_size_bytes('128kB')");
    assert_eq!(regular, [[Datum::Bool(true)]]);
}

#[test]
fn a_pattern_whose_automaton_grows_with_its_square_is_too_complex() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let e = s.simple_query("select 'x' ~ repeat('x*y*z*', 1000)").unwrap_err();
    assert_eq!(e.message, "invalid regular expression: regular expression is too complex");
    assert_eq!(rows(&mut s, "select 'xyz' ~ repeat('x*y*z*', 100)"), [[Datum::Bool(true)]]);
}

