use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;


#[path = "wave21_perf_waves26_29.rs"]
mod wave21_perf_waves26_29;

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

#[test]
fn multival_fast_parse_parity_and_fallbacks() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE public.w24_t (
             id bigint primary key,
             label text,
             flag boolean,
             n numeric,
             d text default 'def'
         );
         CREATE TABLE w24_ident (id int generated always as identity, v text);",
    )
    .unwrap();

    // Multi-line, tabs, schema-qualified, column list, escapes, signed i64 bounds, NULL/TRUE/FALSE/DEFAULT.
    let batch = "BEGIN;\n\
\tINSERT INTO public.w24_t\n\
\t  (id, label, flag, d)\n\
\tVALUES\n\
\t  (0, '', true, DEFAULT),\n\
\t  (1, 'it''s', False, default),\n\
\t  (-42, '''', TRUE, 'custom'),\n\
\t  (+7, 'a''', NULL, Default),\n\
\t  (9223372036854775807, '''a', false, 'max'),\n\
\t  (-9223372036854775808, 'a''b''c', true, 'min');\n\
COMMIT;";
    let outs = s.simple_query(batch).unwrap();
    assert_eq!(outs.len(), 3);
    assert_eq!(outs[1].result.tag(), "INSERT 0 6");

    let rows = s.query("SELECT id, label, flag, d FROM public.w24_t ORDER BY id", &[]).unwrap();
    assert_eq!(
        rows.rows(),
        &[
            vec![Datum::Int8(i64::MIN), Datum::Text("a'b'c".into()), Datum::Bool(true), Datum::Text("min".into())],
            vec![Datum::Int8(-42), Datum::Text("'".into()), Datum::Bool(true), Datum::Text("custom".into())],
            vec![Datum::Int8(0), Datum::Text("".into()), Datum::Bool(true), Datum::Text("def".into())],
            vec![Datum::Int8(1), Datum::Text("it's".into()), Datum::Bool(false), Datum::Text("def".into())],
            vec![Datum::Int8(7), Datum::Text("a'".into()), Datum::Null, Datum::Text("def".into())],
            vec![Datum::Int8(i64::MAX), Datum::Text("'a".into()), Datum::Bool(false), Datum::Text("max".into())],
        ]
    );

    // Compact no-space multi-row INSERT with -0/+0 and numeric overflow fallback.
    s.simple_query("CREATE TABLE w24_num (a bigint, b numeric)").unwrap();
    s.simple_query("INSERT INTO w24_num(a,b)VALUES(-0,9223372036854775808),(+0,-9223372036854775809)").unwrap();
    let num_rows = s.query("SELECT a, b::text FROM w24_num ORDER BY b", &[]).unwrap();
    assert_eq!(
        num_rows.rows(),
        &[
            vec![Datum::Int8(0), Datum::Text("-9223372036854775809".into())],
            vec![Datum::Int8(0), Datum::Text("9223372036854775808".into())],
        ]
    );

    // Exact 1-based character error positions across newlines and tabs.
    let bad_col = "INSERT INTO public.w24_t\n  (id, missing_col)\nVALUES\n  (10, 'x')";
    let err = s.simple_query(bad_col).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42703");
    assert_eq!(err.position, Some((bad_col.find("missing_col").unwrap() + 1) as u32));

    let bad_val = "INSERT INTO public.w24_t (id, label)\nVALUES\n  (10, 'ok'),\n\t('nope', 'bad')";
    let err = s.simple_query(bad_val).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22P02");
    assert_eq!(err.position, Some((bad_val.find("'nope'").unwrap() + 1) as u32));

    // Fallbacks stay accurate end-to-end.
    s.simple_query(
        "INSERT INTO public.w24_t (id, label, flag, n) VALUES
           (100, E'esc\\nline', true, 1::numeric),
           (101, $$dollar$$, false, 1 + 2),
           (102, 'café', NULL, 1.5); -- trailing comment",
    )
    .unwrap();
    s.simple_query(
        "INSERT INTO public.w24_t (id, /* inline comment */ label)
         VALUES (103, 'dup') ON CONFLICT (id) DO NOTHING",
    )
    .unwrap();
    let ret = s
        .simple_query("INSERT INTO public.w24_t (id, label) VALUES (104, 'ret') RETURNING id")
        .unwrap();
    assert_eq!(ret[0].result.rows(), &[vec![Datum::Int8(104)]]);
    s.simple_query("INSERT INTO w24_ident (id, v) OVERRIDING SYSTEM VALUE VALUES (77, 'ov')").unwrap();
    let err = s.simple_query("INSERT INTO public.w24_t (id, label) VALUES (105, 'x',)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    let err = s.simple_query("INSERT INTO public.w24_t (id, label) VALUES (106, 'x'),").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");

    let count = s.query("SELECT count(*) FROM public.w24_t WHERE id BETWEEN 100 AND 199", &[]).unwrap();
    assert_eq!(count.rows(), &[vec![Datum::Int8(5)]]);
}

#[test]
#[ignore]
fn bench_multival_parse_and_exec() {
    use std::time::Instant;

    let n_bulk = 50_000usize;
    let mut bulk_sql = String::with_capacity(n_bulk * 28 + 48);
    bulk_sql.push_str("INSERT INTO w24_bulk VALUES ");
    for i in 0..n_bulk {
        if i > 0 {
            bulk_sql.push(',');
        }
        bulk_sql.push_str(&format!("({i}, 'payload-{i:08}')"));
    }
    bulk_sql.push(';');

    let n_ser = 5_000usize;
    let mut ser_sql = String::with_capacity(n_ser * 16 + 48);
    ser_sql.push_str("INSERT INTO w24_ser (v) VALUES ");
    for i in 0..n_ser {
        if i > 0 {
            ser_sql.push(',');
        }
        ser_sql.push_str(&format!("({i})"));
    }
    ser_sql.push(';');

    // Also measure a newline-formatted 50k multi-row INSERT inside BEGIN; ...; COMMIT;.
    let mut nl_sql = String::with_capacity(bulk_sql.len() + n_bulk + 32);
    nl_sql.push_str("BEGIN;\nINSERT INTO w24_bulk_nl VALUES\n");
    for i in 0..n_bulk {
        if i > 0 {
            nl_sql.push_str(",\n");
        }
        nl_sql.push_str(&format!("  ({i}, 'payload-{i:08}')"));
    }
    nl_sql.push_str(";\nCOMMIT;");

    let t0 = Instant::now();
    let parsed_bulk = pgarbor_sql::parser::cursor::parse_simple(&bulk_sql).unwrap();
    let parse_bulk_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(parsed_bulk.len(), 1);

    let t0 = Instant::now();
    let parsed_ser = pgarbor_sql::parser::cursor::parse_simple(&ser_sql).unwrap();
    let parse_ser_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(parsed_ser.len(), 1);

    let t0 = Instant::now();
    let parsed_nl = pgarbor_sql::parser::cursor::parse_simple(&nl_sql).unwrap();
    let parse_nl_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(parsed_nl.len(), 3);

    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w24_bulk (id int primary key, v text);
         CREATE TABLE w24_bulk_nl (id int primary key, v text);
         CREATE TABLE w24_ser (id serial primary key, v int);",
    )
    .unwrap();

    let t0 = Instant::now();
    s.simple_query(&bulk_sql).unwrap();
    let exec_bulk_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t0 = Instant::now();
    s.simple_query(&nl_sql).unwrap();
    let exec_nl_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let t0 = Instant::now();
    s.simple_query(&ser_sql).unwrap();
    let exec_ser_ms = t0.elapsed().as_secs_f64() * 1000.0;

    assert_eq!(s.query("SELECT count(*) FROM w24_bulk", &[]).unwrap().rows(), &[vec![Datum::Int8(n_bulk as i64)]]);
    assert_eq!(s.query("SELECT count(*) FROM w24_bulk_nl", &[]).unwrap().rows(), &[vec![Datum::Int8(n_bulk as i64)]]);
    assert_eq!(s.query("SELECT count(*) FROM w24_ser", &[]).unwrap().rows(), &[vec![Datum::Int8(n_ser as i64)]]);

    eprintln!(
        "multival bench: parse_bulk_50k={parse_bulk_ms:.2}ms exec_bulk_50k={exec_bulk_ms:.2}ms \
         parse_nl_50k={parse_nl_ms:.2}ms exec_nl_50k={exec_nl_ms:.2}ms \
         parse_ser_5k={parse_ser_ms:.2}ms exec_ser_5k={exec_ser_ms:.2}ms"
    );
}

#[path = "wave21_perf_more.rs"]
mod more;
