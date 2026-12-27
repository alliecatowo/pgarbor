//! Standalone integration tests for Wave 2H remaining small suites (unregistered).
use crate::support::{execute, rows, session};
use pgarbor::{Database, Datum};

#[test]
fn pg_column_size_of_records_matches_pg18() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(row(1, 'a')), pg_column_size(row()), pg_column_size(row(1)), pg_column_size(row(1, 2)), pg_column_size(row('a'::text))"),
        [[Datum::Int4(30), Datum::Int4(24), Datum::Int4(28), Datum::Int4(32), Datum::Int4(26)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(row(1, 'abcdefg'::text)), pg_column_size(row('a'::char(1), 1)), pg_column_size(row(true, 1::int2, 1::int4, 1::int8))"),
        [[Datum::Int4(36), Datum::Int4(32), Datum::Int4(40)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(row(NULL::int4)), pg_column_size(row(1, NULL::int4)), pg_column_size(row(1, repeat('x', 200)))"),
        [[Datum::Int4(24), Datum::Int4(28), Datum::Int4(232)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(row(row())), pg_column_size(row(row(1))), pg_column_size(row(row(1, 'a'))), pg_column_size(row(1, row(1, 'a')))"),
        [[Datum::Int4(45), Datum::Int4(49), Datum::Int4(51), Datum::Int4(55)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT pg_column_size(row('a'::char(1), repeat('x', 126))), pg_column_size(row('a'::char(1), repeat('x', 127)))"),
        [[Datum::Int4(153), Datum::Int4(159)]]
    );
}

#[test]
fn hash_record_rejects_unknown_and_unhashable_fields() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let err = s.simple_query("SELECT hash_record(row(1, 'a'))").expect_err("unknown field");
    assert_eq!(err.sqlstate.code(), "42883");
    assert_eq!(err.message, "could not identify a hash function for type unknown");

    let err = s.simple_query("SELECT hash_record_extended(row(1, 'a'), 0)").expect_err("unknown field extended");
    assert_eq!(err.sqlstate.code(), "42883");
    assert_eq!(err.message, "could not identify an extended hash function for type unknown");

    let err = s.simple_query("SELECT hash_record(row(1, NULL))").expect_err("unknown null field");
    assert_eq!(err.sqlstate.code(), "42883");
    assert_eq!(err.message, "could not identify a hash function for type unknown");

    let err = s.simple_query("SELECT hash_record(row(1, NULL::json))").expect_err("json null field");
    assert_eq!(err.sqlstate.code(), "42883");
    assert_eq!(err.message, "could not identify a hash function for type json");

    // Typed text and int NULL hash normally.
    assert_eq!(rows(&mut s, "SELECT hash_record(row(1, 'a'::text)) IS NOT NULL, hash_record(row(1, NULL::int)) IS NOT NULL"),
        [[Datum::Bool(true), Datum::Bool(true)]]);
}

#[test]
fn select_param_target_and_where_reports_inconsistent_types() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let err = s.simple_query("PREPARE p1 AS SELECT $1 WHERE $1 > 0").expect_err("param type mismatch");
    assert_eq!(err.sqlstate.code(), "42P08");
    assert_eq!(err.message, "inconsistent types deduced for parameter $1");
    assert_eq!(err.detail.as_deref(), Some("integer versus text"));

    let err = s.simple_query("PREPARE p2 AS SELECT $1, $1 + 1").expect_err("param type mismatch 2");
    assert_eq!(err.sqlstate.code(), "42P08");
    assert_eq!(err.message, "inconsistent types deduced for parameter $1");
    assert_eq!(err.detail.as_deref(), Some("integer versus text"));
}

#[test]
fn add_column_existing_name_checks_table_in_use_first() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE u (a int); INSERT INTO u VALUES (1)");
    // Normal duplicate column still reports 42701.
    let err = s.simple_query("ALTER TABLE u ADD COLUMN a int").expect_err("dup col");
    assert_eq!(err.sqlstate.code(), "42701");
    assert_eq!(err.message, "column \"a\" of relation \"u\" already exists");
    // Erroring default on existing column still reports 42701.
    let err = s.simple_query("ALTER TABLE u ADD COLUMN a int DEFAULT 1 / 0").expect_err("dup col with bad default");
    assert_eq!(err.sqlstate.code(), "42701");
    assert_eq!(err.message, "column \"a\" of relation \"u\" already exists");
    // When the table is in use in this session, 55006 wins over 42701.
    let err = s.simple_query(
        "DO $$ DECLARE r record; BEGIN FOR r IN SELECT a FROM u LOOP ALTER TABLE u ADD COLUMN a int; END LOOP; END $$"
    ).expect_err("in use");
    assert_eq!(err.sqlstate.code(), "55006");
}

#[test]
fn refresh_matview_concurrently_accepts_constant_true_predicate() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE mt (a int); INSERT INTO mt VALUES (1), (2)");
    execute(&mut s, "CREATE MATERIALIZED VIEW mv AS SELECT a FROM mt");
    execute(&mut s, "CREATE UNIQUE INDEX mv_u1 ON mv (a) WHERE true");
    execute(&mut s, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    execute(&mut s, "DROP INDEX mv_u1");
    execute(&mut s, "CREATE UNIQUE INDEX mv_u2 ON mv (a) WHERE (1 = 1)");
    execute(&mut s, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    execute(&mut s, "DROP INDEX mv_u2");
    execute(&mut s, "CREATE UNIQUE INDEX mv_u3 ON mv (a) WHERE (a > 0 OR true)");
    execute(&mut s, "REFRESH MATERIALIZED VIEW CONCURRENTLY mv");
    execute(&mut s, "DROP INDEX mv_u3");
    execute(&mut s, "CREATE UNIQUE INDEX mv_u4 ON mv (a) WHERE (a > 0)");
    let err = s.simple_query("REFRESH MATERIALIZED VIEW CONCURRENTLY mv").expect_err("partial index");
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "cannot refresh materialized view \"public.mv\" concurrently");
    execute(&mut s, "DROP INDEX mv_u4");
    execute(&mut s, "CREATE UNIQUE INDEX mv_u5 ON mv (a) WHERE false");
    let err = s.simple_query("REFRESH MATERIALIZED VIEW CONCURRENTLY mv").expect_err("false predicate");
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "cannot refresh materialized view \"public.mv\" concurrently");
}

#[test]
fn pg_locks_includes_toast_and_indexes_for_alter_table() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE alterlock (f1 int PRIMARY KEY, f2 text); CREATE TABLE alterlock2 (f3 int PRIMARY KEY, f1 int)");
    let query = "SELECT CASE WHEN c.relname LIKE 'pg_toast%' THEN 'pg_toast' ELSE c.relname END, l.mode \
        FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
        WHERE l.locktype = 'relation' AND c.relnamespace = (SELECT oid FROM pg_namespace WHERE nspname = 'public') \
           OR (l.locktype = 'relation' AND c.relname LIKE 'pg_toast%') \
        ORDER BY 1, 2";
    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE alterlock SET (fillfactor = 100)");
    let got = rows(&mut s, query);
    execute(&mut s, "ROLLBACK");
    assert_eq!(got, [
        [Datum::Text("alterlock".into()), Datum::Text("ShareUpdateExclusiveLock".into())],
        [Datum::Text("pg_toast".into()), Datum::Text("ShareUpdateExclusiveLock".into())],
    ]);

    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE alterlock CLUSTER ON alterlock_pkey");
    let got = rows(&mut s, query);
    execute(&mut s, "ROLLBACK");
    assert_eq!(got, [
        [Datum::Text("alterlock".into()), Datum::Text("ShareUpdateExclusiveLock".into())],
        [Datum::Text("alterlock_pkey".into()), Datum::Text("ShareUpdateExclusiveLock".into())],
    ]);

    execute(&mut s, "BEGIN");
    execute(&mut s, "ALTER TABLE alterlock2 ADD FOREIGN KEY (f1) REFERENCES alterlock (f1)");
    let got = rows(&mut s, query);
    execute(&mut s, "ROLLBACK");
    assert_eq!(got, [
        [Datum::Text("alterlock".into()), Datum::Text("ShareRowExclusiveLock".into())],
        [Datum::Text("alterlock2".into()), Datum::Text("ShareRowExclusiveLock".into())],
        [Datum::Text("alterlock2_pkey".into()), Datum::Text("AccessShareLock".into())],
        [Datum::Text("alterlock_pkey".into()), Datum::Text("AccessShareLock".into())],
    ]);
}
