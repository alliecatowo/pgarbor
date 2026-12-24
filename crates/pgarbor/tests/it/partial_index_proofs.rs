//! A partial index is used only where the query's conditions imply its predicate, and a condition is dropped only
//! where the predicate implies it (PostgreSQL 18.6 `predtest.c`). The expected rows are PostgreSQL's.

use pgarbor::Session;

fn session_with(setup: &[&str]) -> (pgarbor::Database, Session) {
    let db = pgarbor::Database::in_memory().unwrap();
    let mut s = crate::support::session(&db, "main");
    for sql in setup {
        crate::support::execute(&mut s, sql);
    }
    crate::support::execute(&mut s, "SET enable_seqscan = off");
    (db, s)
}

fn shown(s: &mut Session, sql: &str) -> Vec<String> {
    crate::support::rows(s, sql).iter().map(|r| r.iter().map(|d| format!("{d:?}")).collect::<Vec<_>>().join(",")).collect()
}

#[test]
fn operators_of_different_families_prove_nothing_of_each_other() {
    let (_db, mut s) = session_with(&[
        "CREATE TABLE t (id int, x text COLLATE \"en-x-icu\")",
        "INSERT INTO t SELECT g, 'a' || g FROM generate_series(1, 2000) g",
        "INSERT INTO t VALUES (-1, 'á'), (-2, 'B'), (-3, '~'), (-4, 'é1')",
        "CREATE INDEX tp ON t (x text_pattern_ops)",
        "CREATE INDEX pi ON t (id) WHERE x ~<~ 'c'",
        "ANALYZE t",
    ]);
    assert_eq!(shown(&mut s, "SELECT id FROM t WHERE x ~>=~ 'b' AND x >= 'b'"), ["Int4(-4)"]);
    assert_eq!(shown(&mut s, "SELECT count(*), min(id) FROM t WHERE x < 'b' AND id < 0"), ["Int8(2),Int4(-3)"]);
}

#[test]
fn operands_relabeled_to_another_type_are_other_operands() {
    let (_db, mut s) = session_with(&[
        "CREATE TABLE u (id int, a varchar, b varchar)",
        "INSERT INTO u SELECT g, 'x' || g, 'x' || g FROM generate_series(1, 1000) g",
        "INSERT INTO u VALUES (-1, 'x ', 'x')",
        "CREATE INDEX pu ON u (id) WHERE a = b",
        "CREATE TABLE v (id int, i int, j int)",
        "INSERT INTO v SELECT g, g, g + 1 FROM generate_series(1, 1000) g",
        "INSERT INTO v VALUES (-1, -5, 3)",
        "CREATE INDEX pv ON v (id) WHERE i < j",
        "ANALYZE u",
        "ANALYZE v",
    ]);
    assert_eq!(shown(&mut s, "SELECT id FROM u WHERE a::bpchar = b::bpchar AND id < 0"), ["Int4(-1)"]);
    assert_eq!(shown(&mut s, "SELECT id FROM v WHERE i::oid < j::oid AND id < 0"), Vec::<String>::new());
}

#[test]
fn a_cast_through_a_function_that_is_not_strict_excludes_no_null() {
    let (_db, mut s) = session_with(&[
        "CREATE TYPE myt AS (n int)",
        "CREATE FUNCTION i2m(i int4) RETURNS myt LANGUAGE sql IMMUTABLE AS $$ SELECT row(coalesce(i, 7))::myt $$",
        "CREATE CAST (int4 AS myt) WITH FUNCTION i2m(int4)",
        "CREATE TABLE w (id int, x int)",
        "INSERT INTO w SELECT g, g FROM generate_series(1, 1000) g",
        "INSERT INTO w VALUES (-1, NULL)",
        "CREATE INDEX pw ON w (id) WHERE x IS NOT NULL",
        "ANALYZE w",
    ]);
    let passing = "SELECT id FROM w WHERE x::myt = row(7)::myt AND id < 8 ORDER BY id";
    assert_eq!(shown(&mut s, passing), ["Int4(-1)", "Int4(7)"]);
    // Nor does it turn an outer join into an inner one.
    let joined = "SELECT g FROM generate_series(1001, 1002) g LEFT JOIN w ON w.id = g WHERE w.x::myt = row(7)::myt ORDER BY g";
    assert_eq!(shown(&mut s, joined), ["Int4(1001)", "Int4(1002)"]);
}
