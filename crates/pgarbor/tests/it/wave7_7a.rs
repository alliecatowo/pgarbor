//! Wave 7 Lane 7A integration tests: bulk serial inserts, `generate_series` fast path,
//! scalar INT4/INT8/OID bulk B-tree index builds, fused `ValidateNotNull` + `HeapCount`.

use crate::support;

use pgarbor::Database;
use pgarbor_common::SqlState;
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn exec_err(s: &mut pgarbor::Session, sql: &str) -> pgarbor_common::PgError {
    s.simple_query(sql).expect_err(&format!("expected error for: {sql}"))
}

#[test]
fn bulk_serial_inserts_preserve_values_order_and_log_cnt() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t (id serial PRIMARY KEY, val int NOT NULL, label text)");
    execute(
        &mut s,
        "INSERT INTO t (val, label) SELECT g, 'r' FROM generate_series(1, 5000) g",
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*)::bigint, min(id), max(id), sum(id::bigint)::bigint FROM t"),
        vec![vec![
            Datum::Int8(5000),
            Datum::Int4(1),
            Datum::Int4(5000),
            Datum::Int8(5000 * 5001 / 2),
        ]]
    );
    assert_eq!(
        rows(&mut s, "SELECT last_value, log_cnt, is_called FROM t_id_seq"),
        vec![vec![Datum::Int8(5000), Datum::Int8(32 - ((5000 - 1) % 33)), Datum::Bool(true)]]
    );
    // Second batch appends strictly past max key cleanly.
    execute(
        &mut s,
        "INSERT INTO t (val, label) SELECT g, 's' FROM generate_series(5001, 5500) g",
    );
    assert_eq!(
        rows(&mut s, "SELECT count(*)::bigint, min(id), max(id) FROM t"),
        vec![vec![Datum::Int8(5500), Datum::Int4(1), Datum::Int4(5500)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT last_value, log_cnt, is_called FROM t_id_seq"),
        vec![vec![Datum::Int8(5500), Datum::Int8(32 - ((5500 - 1) % 33)), Datum::Bool(true)]]
    );
}

#[test]
fn bulk_serial_fixed_width_and_error_fallbacks() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE f (id serial PRIMARY KEY, v int NOT NULL)");
    execute(&mut s, "INSERT INTO f (v) SELECT generate_series(1, 5000)");
    assert_eq!(
        rows(&mut s, "SELECT count(*)::bigint, min(id), max(id), min(v), max(v) FROM f"),
        vec![vec![
            Datum::Int8(5000),
            Datum::Int4(1),
            Datum::Int4(5000),
            Datum::Int4(1),
            Datum::Int4(5000),
        ]]
    );
    // NOT NULL violation in bulk input fails with 23502; sequences are non-transactional so
    // PG 18.7 advances last_value through row 250 (5000 -> 5250).
    let err = exec_err(
        &mut s,
        "INSERT INTO f (v) SELECT CASE WHEN g = 250 THEN NULL ELSE g END FROM generate_series(1, 300) g",
    );
    assert_eq!(err.sqlstate, SqlState::NOT_NULL_VIOLATION);
    assert_eq!(err.detail.as_deref(), Some("Failing row contains (5250, null)."));
    assert_eq!(rows(&mut s, "SELECT last_value FROM f_id_seq"), vec![vec![Datum::Int8(5250)]]);

    // Duplicate key inside bulk input fails with 23505 via row-by-row replay.
    execute(&mut s, "CREATE TABLE u (k int PRIMARY KEY, v int)");
    let err = exec_err(&mut s, "INSERT INTO u SELECT g % 100, g FROM generate_series(1, 300) g");
    assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);
    assert_eq!(rows(&mut s, "SELECT count(*)::bigint FROM u"), vec![vec![Datum::Int8(0)]]);
}

#[test]
fn add_primary_key_int4_int8_oid_and_stats_parity() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");

    // INT4 unsorted with default autovacuum (fuses heap count + ValidateNotNull).
    execute(&mut s, "CREATE TABLE p4 (a int, b text)");
    execute(&mut s, "INSERT INTO p4 SELECT (g * 7919) % 5000, 'x' FROM generate_series(0, 4999) g");
    execute(&mut s, "ALTER TABLE p4 ADD PRIMARY KEY (a)");
    assert_eq!(rows(&mut s, "SELECT a FROM p4 WHERE a = 4999"), vec![vec![Datum::Int4(4999)]]);
    let st4 = rows(&mut s, "SELECT reltuples::int4, relpages > 0, relallvisible FROM pg_class WHERE relname = 'p4'");
    assert_eq!(st4, vec![vec![Datum::Int4(5000), Datum::Bool(true), Datum::Int4(0)]]);

    // INT8 unsorted including negative values.
    execute(&mut s, "CREATE TABLE p8 (a bigint)");
    execute(&mut s, "INSERT INTO p8 SELECT ((g * 7919) % 2000)::bigint - 1000 FROM generate_series(0, 1999) g");
    execute(&mut s, "ALTER TABLE p8 ADD PRIMARY KEY (a)");
    assert_eq!(rows(&mut s, "SELECT min(a), max(a) FROM p8"), vec![vec![Datum::Int8(-1000), Datum::Int8(999)]]);
    assert_eq!(rows(&mut s, "SELECT a FROM p8 WHERE a = -1000"), vec![vec![Datum::Int8(-1000)]]);

    // OID unsorted including values > i32::MAX (unsigned ordering).
    execute(&mut s, "CREATE TABLE po (a oid)");
    execute(&mut s, "INSERT INTO po SELECT (3000000000::bigint + ((g * 17) % 500))::oid FROM generate_series(0, 499) g");
    execute(&mut s, "INSERT INTO po VALUES (5::oid)");
    execute(&mut s, "ALTER TABLE po ADD PRIMARY KEY (a)");
    assert_eq!(
        rows(&mut s, "SELECT min(a), max(a) FROM po"),
        vec![vec![Datum::Oid(5), Datum::Oid(3_000_000_499)]]
    );
    assert_eq!(rows(&mut s, "SELECT a FROM po WHERE a = 3000000100::oid"), vec![vec![Datum::Oid(3_000_000_100)]]);

    // autovacuum_enabled = false leaves reltuples untouched (-1).
    execute(&mut s, "CREATE TABLE pav (a int NOT NULL) WITH (autovacuum_enabled = false)");
    execute(&mut s, "INSERT INTO pav SELECT generate_series(1, 500)");
    execute(&mut s, "ALTER TABLE pav ADD PRIMARY KEY (a)");
    let stav = rows(&mut s, "SELECT reltuples::int4 FROM pg_class WHERE relname = 'pav'");
    assert_eq!(stav, vec![vec![Datum::Int4(-1)]]);
}

#[test]
fn add_primary_key_error_priority_and_validate_not_null_raw() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");

    // Duplicate + NULL on the same column: 23505 wins over 23502.
    execute(&mut s, "CREATE TABLE e1 (a int)");
    execute(&mut s, "INSERT INTO e1 VALUES (NULL), (1), (2), (1)");
    let err = exec_err(&mut s, "ALTER TABLE e1 ADD PRIMARY KEY (a)");
    assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);

    // NULL without duplicates: 23502 via fused ValidateNotNull.
    execute(&mut s, "CREATE TABLE e2 (a int)");
    execute(&mut s, "INSERT INTO e2 VALUES (1), (NULL), (3)");
    let err = exec_err(&mut s, "ALTER TABLE e2 ADD PRIMARY KEY (a)");
    assert_eq!(err.sqlstate, SqlState::NOT_NULL_VIOLATION);
    assert!(err.message.contains("contains null values"));

    // NULL on PK column (a) + duplicate on second UNIQUE column (b): phase-2 23505 beats phase-3 23502.
    execute(&mut s, "CREATE TABLE e3 (a int, b int)");
    execute(&mut s, "INSERT INTO e3 VALUES (1, 10), (NULL, 10), (3, 20)");
    let err = exec_err(&mut s, "ALTER TABLE e3 ADD PRIMARY KEY (a), ADD UNIQUE (b)");
    assert_eq!(err.sqlstate, SqlState::UNIQUE_VIOLATION);

    // Standalone ALTER COLUMN SET NOT NULL (raw scan path).
    execute(&mut s, "CREATE TABLE e4 (a int, b text)");
    execute(&mut s, "INSERT INTO e4 SELECT g, 'ok' FROM generate_series(1, 500) g");
    execute(&mut s, "ALTER TABLE e4 ALTER COLUMN b SET NOT NULL");
    execute(&mut s, "CREATE TABLE e5 (a int, b text)");
    execute(&mut s, "INSERT INTO e5 SELECT g, CASE WHEN g = 400 THEN NULL ELSE 'ok' END FROM generate_series(1, 500) g");
    let err = exec_err(&mut s, "ALTER TABLE e5 ALTER COLUMN b SET NOT NULL");
    assert_eq!(err.sqlstate, SqlState::NOT_NULL_VIOLATION);
}
