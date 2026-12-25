//! Stored expressions containing PostgreSQL-specific syntax (`TRIM(BOTH FROM x)`, `AT LOCAL`,
//! `COLLATION FOR (x)`, `SUBSTRING(x SIMILAR p ESCAPE e)`, `BETWEEN SYMMETRIC`, typed literals,
//! and `FROM` expressions inside subqueries) must re-parse cleanly from catalog text in RLS
//! policies, CHECK constraints, column DEFAULTs, GENERATED columns, and expression indexes.

use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

fn first_text(s: &mut pgarbor::Session, sql: &str) -> String {
    match rows(s, sql).first().and_then(|r| r.first()) {
        Some(Datum::Text(t)) => t.to_string(),
        other => panic!("{sql}: expected text, got {other:?}"),
    }
}

fn first_int(s: &mut pgarbor::Session, sql: &str) -> i32 {
    match rows(s, sql).first().and_then(|r| r.first()) {
        Some(Datum::Int4(n)) => *n,
        other => panic!("{sql}: expected int4, got {other:?}"),
    }
}

#[test]
fn stored_trim_in_check_default_generated_index_and_policy() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE trim_t (
        id int PRIMARY KEY,
        raw text DEFAULT trim(both from '  hi  '),
        trimmed text GENERATED ALWAYS AS (trim(both from raw)) STORED,
        lead_trimmed text GENERATED ALWAYS AS (trim(leading from raw)) STORED,
        trail_trimmed text GENERATED ALWAYS AS (trim(trailing from raw)) STORED,
        CHECK (trim(both from raw) <> '')
    )");
    execute(&mut s, "CREATE INDEX trim_t_idx ON trim_t ((trim(both from raw)))");
    execute(&mut s, "CREATE POLICY trim_p ON trim_t USING (trim(both from raw) <> 'secret') WITH CHECK (trim(both from raw) <> 'blocked')");

    execute(&mut s, "INSERT INTO trim_t (id) VALUES (1)");
    execute(&mut s, "INSERT INTO trim_t (id, raw) VALUES (2, '  abc  ')");
    assert_eq!(first_text(&mut s, "SELECT trimmed FROM trim_t WHERE id = 1"), "hi");
    assert_eq!(first_text(&mut s, "SELECT trimmed FROM trim_t WHERE id = 2"), "abc");
    assert_eq!(first_text(&mut s, "SELECT lead_trimmed FROM trim_t WHERE id = 2"), "abc  ");
    assert_eq!(first_text(&mut s, "SELECT trail_trimmed FROM trim_t WHERE id = 2"), "  abc");

    // Stored CHECK rejects blank-after-trim row.
    assert!(s.query("INSERT INTO trim_t (id, raw) VALUES (3, '   ')", &[]).is_err());

    // Round-trip catalog definitions through pg_get_* (which re-parses stored expression text).
    assert!(first_text(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'trim_t'::regclass AND contype = 'c'").contains("TRIM(BOTH"));
    assert!(first_text(&mut s, "SELECT pg_get_indexdef('trim_t_idx'::regclass)").contains("TRIM(BOTH"));
    assert!(first_text(&mut s, "SELECT qual FROM pg_policies WHERE tablename = 'trim_t' AND policyname = 'trim_p'").contains("TRIM(BOTH"));
    assert!(first_text(&mut s, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'trim_t'::regclass AND adnum = 2").contains("TRIM(BOTH"));
}

#[test]
fn stored_at_local_in_default_check_and_policy() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "SET TimeZone = 'UTC'");
    // `AT LOCAL` is STABLE (depends on TimeZone), so PG allows it in DEFAULT, CHECK, and POLICY
    // (not in GENERATED columns or expression indexes).
    execute(&mut s, "CREATE TABLE tz_t (
        id int PRIMARY KEY,
        ts timestamptz NOT NULL,
        local_ts timestamp DEFAULT (timestamptz '2025-01-02 03:04:05+00' AT LOCAL),
        CHECK ((ts AT LOCAL) >= timestamp '2020-01-01 00:00:00')
    )");
    execute(&mut s, "CREATE POLICY tz_p ON tz_t USING ((ts AT LOCAL) > timestamp '2020-01-01 00:00:00')");

    execute(&mut s, "INSERT INTO tz_t (id, ts) VALUES (1, timestamptz '2025-06-01 12:00:00+00')");
    assert_eq!(first_text(&mut s, "SELECT local_ts::text FROM tz_t WHERE id = 1"), "2025-01-02 03:04:05");
    assert!(s.query("INSERT INTO tz_t (id, ts) VALUES (2, timestamptz '2019-01-01 00:00:00+00')", &[]).is_err());

    assert!(first_text(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'tz_t'::regclass AND contype = 'c'").contains("AT LOCAL"));
    assert!(first_text(&mut s, "SELECT qual FROM pg_policies WHERE tablename = 'tz_t' AND policyname = 'tz_p'").contains("AT LOCAL"));
}

#[test]
fn stored_collation_for_in_default_check_and_policy() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    // `COLLATION FOR (...)` is not IMMUTABLE in PG 18.7, so test it in DEFAULT, CHECK, and POLICY.
    execute(&mut s, "CREATE TABLE coll_t (
        id int PRIMARY KEY,
        val text NOT NULL,
        def_coll text DEFAULT (COLLATION FOR ('a'::text)),
        CHECK (COLLATION FOR (val) <> '')
    )");
    execute(&mut s, "CREATE POLICY coll_p ON coll_t USING (COLLATION FOR (val) <> '')");

    execute(&mut s, "INSERT INTO coll_t (id, val) VALUES (1, 'hello')");
    assert!(!first_text(&mut s, "SELECT def_coll FROM coll_t WHERE id = 1").is_empty());

    assert!(first_text(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'coll_t'::regclass AND contype = 'c'").contains("COLLATION FOR"));
    assert!(first_text(&mut s, "SELECT qual FROM pg_policies WHERE tablename = 'coll_t' AND policyname = 'coll_p'").contains("COLLATION FOR"));
    assert!(first_text(&mut s, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'coll_t'::regclass AND adnum = 3").contains("COLLATION FOR"));
}

#[test]
fn stored_substring_similar_in_default_check_generated_index_and_policy() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sub_t (
        id int PRIMARY KEY,
        s text NOT NULL,
        def_sub text DEFAULT (SUBSTRING('foobar' SIMILAR '%#\"o_b#\"%' ESCAPE '#')),
        gen_sub text GENERATED ALWAYS AS (SUBSTRING(s SIMILAR '%#\"[a-z]+#\"%' ESCAPE '#')) STORED,
        CHECK (SUBSTRING(s SIMILAR '%#\"[a-z]+#\"%' ESCAPE '#') IS NOT NULL)
    )");
    execute(&mut s, "CREATE INDEX sub_t_idx ON sub_t ((SUBSTRING(s SIMILAR '%#\"[a-z]+#\"%' ESCAPE '#')))");
    execute(&mut s, "CREATE POLICY sub_p ON sub_t USING (SUBSTRING(s SIMILAR '%#\"[a-z]+#\"%' ESCAPE '#') <> 'nope')");

    execute(&mut s, "INSERT INTO sub_t (id, s) VALUES (1, '123abc456')");
    assert_eq!(first_text(&mut s, "SELECT def_sub FROM sub_t WHERE id = 1"), "oob");
    assert_eq!(first_text(&mut s, "SELECT gen_sub FROM sub_t WHERE id = 1"), "abc");
    assert!(s.query("INSERT INTO sub_t (id, s) VALUES (2, '12345')", &[]).is_err());

    assert!(first_text(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'sub_t'::regclass AND contype = 'c'").contains("SUBSTRING"));
    assert!(first_text(&mut s, "SELECT pg_get_indexdef('sub_t_idx'::regclass)").contains("SUBSTRING"));
    assert!(first_text(&mut s, "SELECT qual FROM pg_policies WHERE tablename = 'sub_t' AND policyname = 'sub_p'").contains("SUBSTRING"));
}

#[test]
fn stored_between_symmetric_and_from_expr_in_policy_and_constraints() {
    let db = Database::in_memory().expect("db");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE sym_t (
        id int PRIMARY KEY,
        v int NOT NULL,
        in_range bool DEFAULT (5 BETWEEN SYMMETRIC 10 AND 1),
        gen_in_range bool GENERATED ALWAYS AS (v BETWEEN SYMMETRIC 10 AND 1) STORED,
        CHECK (v BETWEEN SYMMETRIC 10 AND 1)
    )");
    execute(&mut s, "CREATE INDEX sym_t_idx ON sym_t ((v BETWEEN SYMMETRIC 10 AND 1))");
    execute(&mut s, "CREATE POLICY sym_p ON sym_t USING (v BETWEEN SYMMETRIC 10 AND 1 AND EXISTS (SELECT 1 FROM CAST(v AS text)))");

    execute(&mut s, "INSERT INTO sym_t (id, v) VALUES (1, 5)");
    assert_eq!(first_int(&mut s, "SELECT v FROM sym_t WHERE id = 1 AND in_range AND gen_in_range"), 5);
    assert!(s.query("INSERT INTO sym_t (id, v) VALUES (2, 20)", &[]).is_err());

    assert!(!first_text(&mut s, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'sym_t'::regclass AND contype = 'c'").is_empty());
    assert!(!first_text(&mut s, "SELECT pg_get_indexdef('sym_t_idx'::regclass)").is_empty());
    assert!(!first_text(&mut s, "SELECT qual FROM pg_policies WHERE tablename = 'sym_t' AND policyname = 'sym_p'").is_empty());
}
