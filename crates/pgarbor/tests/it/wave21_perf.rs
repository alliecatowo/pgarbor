use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;

#[test]
fn multi_statement_bulk_insert_preserves_rows_and_timestamps() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE w21_bulk (id int primary key, v text)").unwrap();

    let n = 2_000usize;
    let mut sql = String::with_capacity(n * 48 + 16);
    sql.push_str("BEGIN;");
    for i in 0..n {
        sql.push_str(&format!("INSERT INTO w21_bulk VALUES ({i}, 'payload-{i:08}');"));
    }
    sql.push_str("COMMIT;");
    let outs = s.simple_query(&sql).unwrap();
    assert_eq!(outs.len(), n + 2);

    let count = s.query("SELECT count(*) FROM w21_bulk", &[]).unwrap();
    assert_eq!(count.rows(), &[vec![Datum::Int8(n as i64)]]);

    let autocommit = s
        .simple_query("SELECT transaction_timestamp() = statement_timestamp(), now() = transaction_timestamp()")
        .unwrap();
    assert_eq!(autocommit[0].result.rows(), &[vec![Datum::Bool(true), Datum::Bool(true)]]);

    let ts = s
        .simple_query("BEGIN; SELECT now() <= statement_timestamp(); SELECT now() <= statement_timestamp(); COMMIT;")
        .unwrap();
    assert_eq!(ts[1].result.rows(), &[vec![Datum::Bool(true)]]);
    assert_eq!(ts[2].result.rows(), &[vec![Datum::Bool(true)]]);
}

#[test]
fn multi_statement_activity_query_reports_full_text() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    let sql = "BEGIN; SELECT 1; SELECT query FROM pg_stat_activity WHERE pid = pg_backend_pid(); COMMIT;";
    let outs = s.simple_query(sql).unwrap();
    assert_eq!(outs[2].result.rows(), &[vec![Datum::Text(sql.into())]]);
}

#[test]
fn pure_dml_then_ddl_preserves_committed_catalog_checks() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w21_dml (id int primary key, v text);
         CREATE TYPE w21_enum AS ENUM ('a');",
    )
    .unwrap();

    // Pure DML first, then ALTER TYPE ADD VALUE: uncommitted enum value check must still fire.
    let err = s
        .simple_query(
            "BEGIN;
             INSERT INTO w21_dml VALUES (1, 'before-ddl');
             ALTER TYPE w21_enum ADD VALUE 'b';
             INSERT INTO w21_dml VALUES (2, 'b'::w21_enum::text);
             COMMIT;",
        )
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55P04");
    s.simple_query("ROLLBACK").unwrap();

    // Pure DML first, then CREATE TEMP TABLE ON COMMIT DROP: temp table must be dropped at COMMIT.
    s.simple_query(
        "BEGIN;
         INSERT INTO w21_dml VALUES (10, 'before-temp');
         CREATE TEMP TABLE w21_tmp (x int) ON COMMIT DROP;
         INSERT INTO w21_tmp VALUES (42);
         COMMIT;",
    )
    .unwrap();
    let err = s.simple_query("SELECT * FROM w21_tmp").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42P01");
    let count = s.query("SELECT count(*) FROM w21_dml", &[]).unwrap();
    assert_eq!(count.rows(), &[vec![Datum::Int8(1)]]);
}

#[test]
fn alter_foreign_table_guard_and_plain_insert_fast_path() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w22_plain (id int primary key, v text);
         CREATE TABLE w22_ident (id int generated always as identity, v text);
         INSERT INTO w22_plain VALUES (1, 'a'), (2, 'b');
         INSERT INTO w22_ident (id, v) OVERRIDING USER VALUE VALUES (99, 'u');
         INSERT INTO w22_ident (id, v) OVERRIDING SYSTEM VALUE VALUES (42, 's');
         INSERT INTO w22_ident VALUES (DEFAULT, 'd');",
    )
    .unwrap();
    let err = s.simple_query("INSERT INTO w22_ident VALUES (7, 'bad')").unwrap_err();
    assert_eq!(err.sqlstate.code(), "428C9");
    let rows = s.query("SELECT id, v FROM w22_ident ORDER BY v", &[]).unwrap();
    assert_eq!(
        rows.rows(),
        &[
            vec![Datum::Int4(2), Datum::Text("d".into())],
            vec![Datum::Int4(42), Datum::Text("s".into())],
            vec![Datum::Int4(1), Datum::Text("u".into())],
        ]
    );

    // Every ALTER FOREIGN TABLE variant handled by require_foreign_table still fires 42809 on a regular table.
    for sql in [
        "ALTER FOREIGN TABLE w22_plain ADD COLUMN extra int",
        "ALTER FOREIGN TABLE w22_plain RENAME TO w22_plain2",
        "ALTER FOREIGN TABLE w22_plain SET SCHEMA public",
        "ALTER FOREIGN TABLE w22_plain OWNER TO postgres",
    ] {
        let err = s.simple_query(sql).unwrap_err();
        assert_eq!(err.sqlstate.code(), "42809", "expected 42809 for {sql}, got {err:?}");
    }
}

#[test]
fn serial_default_fast_path_preserves_values_and_overflow_checks() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w23_s2 (id smallserial primary key, v int);
         CREATE TABLE w23_s4 (id serial primary key, v int);
         CREATE TABLE w23_s8 (id bigserial primary key, v int);
         CREATE TABLE w23_plain (id int primary key, v text);",
    )
    .unwrap();

    // Multi-statement serial inserts inside an explicit transaction hit eval_nextval_default.
    let mut sql = String::from("BEGIN;");
    for i in 0..200 {
        sql.push_str(&format!("INSERT INTO w23_s4 (v) VALUES ({i});"));
    }
    sql.push_str("COMMIT;");
    s.simple_query(&sql).unwrap();
    assert_eq!(
        s.query("SELECT count(*), min(id), max(id) FROM w23_s4", &[]).unwrap().rows(),
        &[vec![Datum::Int8(200), Datum::Int4(1), Datum::Int4(200)]]
    );

    // Sequence limit checks match PG 2200H for default smallserial/serial max values.
    s.simple_query("SELECT setval(pg_get_serial_sequence('w23_s2', 'id'), 32767, true)").unwrap();
    let err = s.simple_query("INSERT INTO w23_s2 (v) VALUES (1)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "2200H");

    s.simple_query("SELECT setval(pg_get_serial_sequence('w23_s4', 'id'), 2147483647, true)").unwrap();
    let err = s.simple_query("INSERT INTO w23_s4 (v) VALUES (1)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "2200H");

    // Narrow cast overflow checks match PG 22003 when a sequence exceeds target integer range.
    s.simple_query(
        "CREATE SEQUENCE w23_wide_s2 START 32768;
         CREATE TABLE w23_cast_s2 (id int2 default nextval('w23_wide_s2'), v int);
         CREATE SEQUENCE w23_wide_s4 START 2147483648;
         CREATE TABLE w23_cast_s4 (id int4 default nextval('w23_wide_s4'), v int);",
    )
    .unwrap();
    let err = s.simple_query("INSERT INTO w23_cast_s2 (v) VALUES (1)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "smallint out of range");
    let err = s.simple_query("INSERT INTO w23_cast_s4 (v) VALUES (1)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "integer out of range");

    s.simple_query("INSERT INTO w23_s8 (v) VALUES (10), (20)").unwrap();
    assert_eq!(
        s.query("SELECT id, v FROM w23_s8 ORDER BY id", &[]).unwrap().rows(),
        &[
            vec![Datum::Int8(1), Datum::Int4(10)],
            vec![Datum::Int8(2), Datum::Int4(20)],
        ]
    );

    // Multi-row VALUES plain insert in explicit transaction still preserves NOT NULL and PK errors.
    let err = s.simple_query("BEGIN; INSERT INTO w23_plain VALUES (1, 'a'), (1, 'b');").unwrap_err();
    assert_eq!(err.sqlstate.code(), "23505");
    s.simple_query("ROLLBACK").unwrap();
    let err = s.simple_query("BEGIN; INSERT INTO w23_plain VALUES (NULL, 'a');").unwrap_err();
    assert_eq!(err.sqlstate.code(), "23502");
    s.simple_query("ROLLBACK").unwrap();
}
