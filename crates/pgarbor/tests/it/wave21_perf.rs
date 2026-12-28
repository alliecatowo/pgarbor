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

#[test]
#[ignore]
fn bench_wave25_scan_agg_join() {
    use std::time::Instant;

    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE b_pk (id int primary key, v text);
         INSERT INTO b_pk SELECT g, 'payload-' || lpad(g::text, 8, '0') FROM generate_series(1, 100000) g;
         CREATE TABLE b_join_a (id int primary key, k int);
         INSERT INTO b_join_a SELECT g, g % 100 FROM generate_series(1, 20000) g;
         CREATE TABLE b_join_b (id int primary key, a_id int, w int);
         INSERT INTO b_join_b SELECT g, (g % 20000) + 1, g % 1000 FROM generate_series(1, 40000) g;
         ANALYZE b_pk;
         ANALYZE b_join_a;
         ANALYZE b_join_b;",
    )
    .unwrap();

    let agg_sql = "SELECT count(*), sum(id) FROM b_pk";
    let join_sql = "SELECT a.k, count(*), sum(b.w) FROM b_join_a a JOIN b_join_b b ON a.id = b.a_id GROUP BY a.k ORDER BY a.k LIMIT 10";

    eprintln!("=== EXPLAIN agg_100k ===");
    for row in s.query(&format!("EXPLAIN {agg_sql}"), &[]).unwrap().rows() {
        if let Datum::Text(t) = &row[0] {
            eprintln!("  {t}");
        }
    }
    eprintln!("=== EXPLAIN hash_join_agg_20kx40k ===");
    for row in s.query(&format!("EXPLAIN {join_sql}"), &[]).unwrap().rows() {
        if let Datum::Text(t) = &row[0] {
            eprintln!("  {t}");
        }
    }

    // Warm up
    let agg_res = s.query(agg_sql, &[]).unwrap();
    assert_eq!(agg_res.rows(), &[vec![Datum::Int8(100_000), Datum::Int8(5_000_050_000)]]);
    let join_res = s.query(join_sql, &[]).unwrap();
    assert_eq!(join_res.rows().len(), 10);

    let iters = 15usize;
    let empty_sql = "SELECT count(*) FROM b_pk WHERE false";
    let mut empty_times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let r = s.query(empty_sql, &[]).unwrap();
        empty_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.rows(), &[vec![Datum::Int8(0)]]);
    }
    empty_times.sort_by(f64::total_cmp);

    let mut alloc_times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let mut sink = 0i64;
        for i in 0..100_000i32 {
            let v = vec![Datum::Int4(i), Datum::Null];
            if let Datum::Int4(x) = v[0] {
                sink = sink.wrapping_add(i64::from(x));
            }
        }
        std::hint::black_box(sink);
        alloc_times.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    alloc_times.sort_by(f64::total_cmp);

    let count_sql = "SELECT count(*) FROM b_pk";
    let mut count_times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let r = s.query(count_sql, &[]).unwrap();
        count_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.rows(), &[vec![Datum::Int8(100_000)]]);
    }
    count_times.sort_by(f64::total_cmp);
    let mut agg_times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let r = s.query(agg_sql, &[]).unwrap();
        agg_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.rows().len(), 1);
    }
    let mut join_times = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        let r = s.query(join_sql, &[]).unwrap();
        join_times.push(t0.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(r.rows().len(), 10);
    }
    agg_times.sort_by(f64::total_cmp);
    join_times.sort_by(f64::total_cmp);
    eprintln!(
        "wave25 bench (median of {iters}): empty={:.3}ms alloc_100k_vec2={:.2}ms count_100k={:.2}ms (min={:.2}ms) agg_100k={:.2}ms (min={:.2}ms) hash_join_agg_20kx40k={:.2}ms (min={:.2}ms)",
        empty_times[iters / 2],
        alloc_times[iters / 2],
        count_times[iters / 2],
        count_times[0],
        agg_times[iters / 2],
        agg_times[0],
        join_times[iters / 2],
        join_times[0]
    );
}

#[test]
fn wave25_fast_agg_and_projection_semantics() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w25_agg (i4 int, i8 bigint, f8 double precision, pad text);
         CREATE TABLE w25_empty (i4 int, i8 bigint, f8 double precision, pad text);
         CREATE TABLE w25_f8_edge (f8 double precision);",
    )
    .unwrap();

    // Empty table: count(*) = 0, count(col) = 0, sum/avg/min/max = NULL.
    let empty_row = s
        .query(
            "SELECT count(*), count(i4), sum(i4), avg(i4), min(i4), max(i4),
                    sum(i8), avg(i8), min(i8), max(i8),
                    sum(f8), avg(f8), min(f8), max(f8)
             FROM w25_empty",
            &[],
        )
        .unwrap();
    assert_eq!(
        empty_row.rows(),
        &[vec![
            Datum::Int8(0),
            Datum::Int8(0),
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
        ]]
    );

    // Mixed NULLs + large int8 sum exceeding i64::MAX + exact numeric avg + dropped text column.
    s.simple_query(
        "INSERT INTO w25_agg VALUES
           (1, 9223372036854775807, 1.5, 'drop-me-1'),
           (NULL, NULL, NULL, 'drop-me-2'),
           (2, 9223372036854775807, 2.5, 'drop-me-3'),
           (4, -5, 5.0, 'drop-me-4');",
    )
    .unwrap();
    let res = s
        .query(
            "SELECT count(*), count(i4), sum(i4), avg(i4)::text, min(i4), max(i4),
                    sum(i8)::text, min(i8), max(i8),
                    sum(f8), avg(f8), min(f8), max(f8)
             FROM w25_agg",
            &[],
        )
        .unwrap();
    assert_eq!(
        res.rows(),
        &[vec![
            Datum::Int8(4),
            Datum::Int8(3),
            Datum::Int8(7),
            Datum::Text("2.3333333333333333".into()),
            Datum::Int4(1),
            Datum::Int4(4),
            Datum::Text("18446744073709551609".into()),
            Datum::Int8(-5),
            Datum::Int8(i64::MAX),
            Datum::Float8(9.0),
            Datum::Float8(3.0),
            Datum::Float8(1.5),
            Datum::Float8(5.0),
        ]]
    );

    // All-NULL rows: count(*) = 2, count(col) = 0, others = NULL.
    s.simple_query("CREATE TABLE w25_nulls (i4 int, i8 bigint, f8 double precision, pad text); INSERT INTO w25_nulls VALUES (NULL, NULL, NULL, 'a'), (NULL, NULL, NULL, 'b');").unwrap();
    let all_null = s
        .query("SELECT count(*), count(i4), sum(i4), sum(i8), sum(f8), avg(f8), min(i4), max(f8) FROM w25_nulls", &[])
        .unwrap();
    assert_eq!(
        all_null.rows(),
        &[vec![
            Datum::Int8(2),
            Datum::Int8(0),
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
            Datum::Null,
        ]]
    );

    // Float8 overflow (sum & avg), -0.0 preservation, NaN ordering.
    s.simple_query("INSERT INTO w25_f8_edge VALUES ('-0.0'), ('-0.0')").unwrap();
    let neg_zero = s.query("SELECT sum(f8)::text FROM w25_f8_edge", &[]).unwrap();
    assert_eq!(neg_zero.rows(), &[vec![Datum::Text("-0".into())]]);

    s.simple_query("INSERT INTO w25_f8_edge VALUES (1.0), ('NaN'::float8), ('Infinity'::float8)").unwrap();
    let nan_mm = s.query("SELECT min(f8), max(f8)::text FROM w25_f8_edge", &[]).unwrap();
    assert_eq!(nan_mm.rows(), &[vec![Datum::Float8(0.0), Datum::Text("NaN".into())]]);

    s.simple_query("CREATE TABLE w25_f8_ovf (f8 double precision); INSERT INTO w25_f8_ovf VALUES (1e308), (1e308);").unwrap();
    let err = s.simple_query("SELECT sum(f8) FROM w25_f8_ovf").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    let err = s.simple_query("SELECT avg(f8) FROM w25_f8_ovf").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");

    // Fast single-int-key HashAgg with NULL group, HAVING, and spill under small work_mem.
    s.simple_query(
        "CREATE TABLE w25_grp (k int, v int, pad text);
         INSERT INTO w25_grp SELECT g % 1000, g % 17, 'pad-' || g::text FROM generate_series(1, 5000) g;
         INSERT INTO w25_grp VALUES (NULL, 42, 'null-key'), (NULL, 8, 'null-key-2');",
    )
    .unwrap();
    let mem_rows = s
        .query("SELECT k, count(*), sum(v), min(v), max(v) FROM w25_grp GROUP BY k ORDER BY k NULLS LAST", &[])
        .unwrap();
    assert_eq!(mem_rows.rows().len(), 1001);
    assert_eq!(
        mem_rows.rows().last().unwrap(),
        &vec![Datum::Null, Datum::Int8(2), Datum::Int8(50), Datum::Int4(8), Datum::Int4(42)]
    );
    s.simple_query("SET work_mem = '64kB'").unwrap();
    let spilled_rows = s
        .query("SELECT k, count(*), sum(v), min(v), max(v) FROM w25_grp GROUP BY k ORDER BY k NULLS LAST", &[])
        .unwrap();
    assert_eq!(spilled_rows.rows(), mem_rows.rows());
    s.simple_query("RESET work_mem").unwrap();
}

#[test]
fn wave25_fast_int_hash_join_cross_type_null_outer_and_spill() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w25_a4 (id int, label text);
         CREATE TABLE w25_b8 (a_id bigint, w int);
         CREATE TABLE w25_c2 (a_id smallint, w int);
         INSERT INTO w25_a4 VALUES (1, 'one'), (2, 'two'), (3, 'three'), (NULL, 'null-a');
         INSERT INTO w25_b8 VALUES (1, 10), (1, 20), (2, 30), (99, 40), (NULL, 50);
         INSERT INTO w25_c2 VALUES (1, 5), (3, 7), (NULL, 9);",
    )
    .unwrap();

    // Cross-type int4 = int8 INNER / LEFT / RIGHT / FULL / SEMI / ANTI (NULL != NULL).
    let inner = s
        .query("SELECT a.id, b.w FROM w25_a4 a JOIN w25_b8 b ON a.id = b.a_id ORDER BY a.id, b.w", &[])
        .unwrap();
    assert_eq!(
        inner.rows(),
        &[
            vec![Datum::Int4(1), Datum::Int4(10)],
            vec![Datum::Int4(1), Datum::Int4(20)],
            vec![Datum::Int4(2), Datum::Int4(30)],
        ]
    );
    let left = s
        .query("SELECT a.id, b.w FROM w25_a4 a LEFT JOIN w25_b8 b ON a.id = b.a_id ORDER BY a.id NULLS LAST, b.w NULLS LAST", &[])
        .unwrap();
    assert_eq!(
        left.rows(),
        &[
            vec![Datum::Int4(1), Datum::Int4(10)],
            vec![Datum::Int4(1), Datum::Int4(20)],
            vec![Datum::Int4(2), Datum::Int4(30)],
            vec![Datum::Int4(3), Datum::Null],
            vec![Datum::Null, Datum::Null],
        ]
    );
    let semi = s
        .query("SELECT a.id FROM w25_a4 a WHERE EXISTS (SELECT 1 FROM w25_b8 b WHERE a.id = b.a_id) ORDER BY a.id", &[])
        .unwrap();
    assert_eq!(semi.rows(), &[vec![Datum::Int4(1)], vec![Datum::Int4(2)]]);
    let anti = s
        .query("SELECT a.id FROM w25_a4 a WHERE NOT EXISTS (SELECT 1 FROM w25_b8 b WHERE a.id = b.a_id) ORDER BY a.id NULLS LAST", &[])
        .unwrap();
    assert_eq!(anti.rows(), &[vec![Datum::Int4(3)], vec![Datum::Null]]);
    let cross2 = s
        .query("SELECT b.a_id, c.w FROM w25_b8 b JOIN w25_c2 c ON b.a_id = c.a_id ORDER BY b.a_id, b.w, c.w", &[])
        .unwrap();
    assert_eq!(
        cross2.rows(),
        &[
            vec![Datum::Int8(1), Datum::Int4(5)],
            vec![Datum::Int8(1), Datum::Int4(5)],
        ]
    );

    // Multi-batch spill parity on single-integer-key hash join.
    s.simple_query(
        "CREATE TABLE w25_sp_a (id int, k int, pad text);
         CREATE TABLE w25_sp_b (id int, a_id bigint, w int, pad text);
         INSERT INTO w25_sp_a SELECT g, g % 50, 'a-pad-' || g::text FROM generate_series(1, 3000) g;
         INSERT INTO w25_sp_a VALUES (NULL, 99, 'null-a');
         INSERT INTO w25_sp_b SELECT g, (g % 3500) + 1, g % 100, 'b-pad-' || g::text FROM generate_series(1, 4000) g;
         INSERT INTO w25_sp_b VALUES (9999, NULL, 777, 'null-b');",
    )
    .unwrap();
    let j_sql = "SELECT a.k, count(*), sum(b.w) FROM w25_sp_a a LEFT JOIN w25_sp_b b ON a.id = b.a_id GROUP BY a.k ORDER BY a.k NULLS LAST";
    let want = s.query(j_sql, &[]).unwrap();
    s.simple_query("SET work_mem = '64kB'").unwrap();
    let got = s.query(j_sql, &[]).unwrap();
    assert_eq!(got.rows(), want.rows());
    s.simple_query("RESET work_mem").unwrap();
}

#[test]
fn wave26_zero_alloc_scan_overlay_overflow_limit_and_read_view() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w26_empty (id int, v text);
         CREATE TABLE w26_ovl (id int primary key, payload text);
         INSERT INTO w26_ovl SELECT g, 'base-' || g::text FROM generate_series(1, 50) g;
         CREATE TABLE w26_big (id int primary key, body text);",
    )
    .unwrap();

    // 1. Empty table scans & aggregates.
    assert_eq!(
        s.query("SELECT count(*), sum(id) FROM w26_empty", &[]).unwrap().rows(),
        &[vec![Datum::Int8(0), Datum::Null]]
    );
    assert!(s.query("SELECT id, v FROM w26_empty", &[]).unwrap().rows().is_empty());

    // 2. Uncommitted overlay inserts, updates, and deletes interleaved with snapshot rows,
    //    plus savepoint rollback and ReadView consistency.
    s.simple_query(
        "BEGIN;
         INSERT INTO w26_ovl VALUES (0, 'ins-before');
         UPDATE w26_ovl SET payload = 'upd-10' WHERE id = 10;
         DELETE FROM w26_ovl WHERE id = 20;
         INSERT INTO w26_ovl VALUES (51, 'ins-after');
         SAVEPOINT sp1;
         INSERT INTO w26_ovl VALUES (99, 'rolled-back');
         UPDATE w26_ovl SET payload = 'temp-upd-30' WHERE id = 30;
         DELETE FROM w26_ovl WHERE id = 40;
         ROLLBACK TO SAVEPOINT sp1;",
    )
    .unwrap();
    let ovl_agg = s.query("SELECT count(*), sum(id) FROM w26_ovl", &[]).unwrap();
    // Base sum(1..=50) = 1275; +0 -20 +51 = 1306; count = 50 + 2 - 1 = 51.
    assert_eq!(ovl_agg.rows(), &[vec![Datum::Int8(51), Datum::Int8(1306)]]);
    let check_10 = s.query("SELECT payload FROM w26_ovl WHERE id = 10", &[]).unwrap();
    assert_eq!(check_10.rows(), &[vec![Datum::Text("upd-10".into())]]);
    let check_30 = s.query("SELECT payload FROM w26_ovl WHERE id = 30", &[]).unwrap();
    assert_eq!(check_30.rows(), &[vec![Datum::Text("base-30".into())]]);
    let check_40 = s.query("SELECT count(*) FROM w26_ovl WHERE id = 40", &[]).unwrap();
    assert_eq!(check_40.rows(), &[vec![Datum::Int8(1)]]);
    let check_99 = s.query("SELECT count(*) FROM w26_ovl WHERE id = 99", &[]).unwrap();
    assert_eq!(check_99.rows(), &[vec![Datum::Int8(0)]]);
    s.simple_query("COMMIT").unwrap();

    // 3. Overflow (>2KB) values and LIMIT early termination.
    let big_a = "A".repeat(12_000);
    let big_b = "B".repeat(16_500);
    let big_c = "C".repeat(20_000);
    s.simple_query(&format!(
        "INSERT INTO w26_big VALUES (1, '{big_a}'), (2, '{big_b}'), (3, '{big_c}');"
    ))
    .unwrap();
    let got_big = s.query("SELECT id, length(body), body FROM w26_big ORDER BY id", &[]).unwrap();
    assert_eq!(
        got_big.rows(),
        &[
            vec![Datum::Int4(1), Datum::Int4(12_000), Datum::Text(big_a)],
            vec![Datum::Int4(2), Datum::Int4(16_500), Datum::Text(big_b)],
            vec![Datum::Int4(3), Datum::Int4(20_000), Datum::Text(big_c)],
        ]
    );
    let lim_big = s.query("SELECT id FROM w26_big ORDER BY id LIMIT 1", &[]).unwrap();
    assert_eq!(lim_big.rows(), &[vec![Datum::Int4(1)]]);

    // 4. Multi-batch (>1024) table with single-scalar projection, LIMIT, NULLs, ALTER TABLE ADD COLUMN
    //    fast default, and EXPLAIN (ANALYZE, BUFFERS).
    s.simple_query(
        "CREATE TABLE w26_many (id int, pad text);
         INSERT INTO w26_many SELECT CASE WHEN g % 10 = 0 THEN NULL ELSE g END, 'p-' || g::text
         FROM generate_series(1, 3000) g;
         ALTER TABLE w26_many ADD COLUMN extra int DEFAULT 7;
         INSERT INTO w26_many VALUES (3001, 'new', 11);
         ANALYZE w26_many;",
    )
    .unwrap();
    let many_agg = s
        .query("SELECT count(*), count(id), sum(id), sum(extra) FROM w26_many", &[])
        .unwrap();
    // Sum(1..=3000) = 4501500; sum of multiples of 10 (10..=3000, 300 terms) = 10 * 300*301/2 = 451500;
    // non-null sum = 4050000 + 3001 = 4053001; sum(extra) = 3000*7 + 11 = 21011.
    assert_eq!(
        many_agg.rows(),
        &[vec![
            Datum::Int8(3001),
            Datum::Int8(2701),
            Datum::Int8(4_053_001),
            Datum::Int8(21_011),
        ]]
    );
    let lim = s.query("SELECT id FROM w26_many LIMIT 5", &[]).unwrap();
    assert_eq!(lim.rows().len(), 5);
    let extra_agg = s.query("SELECT sum(extra) FROM w26_many", &[]).unwrap();
    assert_eq!(extra_agg.rows(), &[vec![Datum::Int8(21_011)]]);

    let exp = s
        .query("EXPLAIN (ANALYZE, BUFFERS) SELECT count(*), sum(id) FROM w26_many", &[])
        .unwrap();
    let exp_text: Vec<String> = exp
        .rows()
        .iter()
        .filter_map(|r| match &r[0] {
            Datum::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect();
    assert!(
        exp_text.iter().any(|l| l.contains("Buffers:")),
        "expected Buffers line in EXPLAIN (ANALYZE, BUFFERS), got: {exp_text:?}"
    );
}

#[test]
fn wave27_reused_row_and_values_fast_path() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();

    // 1. Plain scalar fold + mid-stream fallback (short rows from ADD COLUMN DEFAULT) + wide text.
    let big = "W".repeat(12_000);
    s.simple_query(&format!(
        "CREATE TABLE w27_t (id int, i8 bigint, f8 float8, pad text);
         INSERT INTO w27_t
         SELECT CASE WHEN g % 10 = 0 THEN NULL ELSE g END,
                g::bigint,
                g::float8,
                CASE WHEN g = 1 THEN '{big}' ELSE 'p-' || g::text END
         FROM generate_series(1, 2000) g;
         ALTER TABLE w27_t ADD COLUMN extra int DEFAULT 7;
         INSERT INTO w27_t VALUES (2001, 2001, 2001.0, 'after-alter', 11), (2002, NULL, NULL, 'null-after', NULL);
         ANALYZE w27_t;"
    ))
    .unwrap();

    // Expected sums:
    // id: sum(1..=2000) - sum(10,20..2000) = 2001000 - 201000 = 1800000; + 2001 + 2002 = 1804003
    // count(id) = 1800 + 2 = 1802
    // extra: 2000 * 7 + 11 = 14011
    let r = s
        .query("SELECT count(*), count(id), sum(id), min(id), max(id) FROM w27_t", &[])
        .unwrap();
    assert_eq!(
        r.rows(),
        &[vec![
            Datum::Int8(2002),
            Datum::Int8(1802),
            Datum::Int8(1_804_003),
            Datum::Int4(1),
            Datum::Int4(2002),
        ]]
    );
    let r_count = s.query("SELECT count(*) FROM w27_t", &[]).unwrap();
    assert_eq!(r_count.rows(), &[vec![Datum::Int8(2002)]]);
    let r_extra = s.query("SELECT count(*), sum(extra) FROM w27_t", &[]).unwrap();
    assert_eq!(r_extra.rows(), &[vec![Datum::Int8(2002), Datum::Int8(14_011)]]);
    let r_having = s.query("SELECT count(*), sum(id) FROM w27_t HAVING count(*) > 5000", &[]).unwrap();
    assert!(r_having.rows().is_empty());
    let r_lim0 = s.query("SELECT count(*), sum(id) FROM w27_t LIMIT 0", &[]).unwrap();
    assert!(r_lim0.rows().is_empty());
    let r_lim1 = s.query("SELECT count(*), sum(id) FROM w27_t LIMIT 1", &[]).unwrap();
    assert_eq!(r_lim1.rows(), &[vec![Datum::Int8(2002), Datum::Int8(1_804_003)]]);

    // 2. EXPLAIN (ANALYZE, BUFFERS) reports exact rows=2002, loops=1, and Buffers: on both
    //    count(*) and count(*), sum(id) fast-fold paths.
    for q in [
        "EXPLAIN (ANALYZE, BUFFERS) SELECT count(*) FROM w27_t",
        "EXPLAIN (ANALYZE, BUFFERS) SELECT count(*), sum(id) FROM w27_t",
        "EXPLAIN (ANALYZE, BUFFERS) SELECT count(*), sum(extra) FROM w27_t",
    ] {
        let exp = s.query(q, &[]).unwrap();
        let lines: Vec<String> = exp
            .rows()
            .iter()
            .filter_map(|row| match &row[0] {
                Datum::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        let joined = lines.join("\n");
        assert!(joined.contains("rows=2002.00 loops=1"), "expected rows=2002.00 loops=1 in:\n{joined}");
        assert!(joined.contains("Buffers:"), "expected Buffers: in:\n{joined}");
    }

    // 3. Overflow semantics on fold_plain_scalar (float8 sum/avg 22003, int8 -> numeric).
    s.simple_query(
        "CREATE TABLE w27_ovf_f8 (x float8);
         INSERT INTO w27_ovf_f8 VALUES (1e308), (1e308);
         CREATE TABLE w27_ovf_i8 (x bigint);
         INSERT INTO w27_ovf_i8 VALUES (9223372036854775807), (9223372036854775807);
         CREATE TABLE w27_empty (x int);
         CREATE TABLE w27_nulls (x int, f float8);
         INSERT INTO w27_nulls VALUES (NULL, NULL), (NULL, NULL);",
    )
    .unwrap();
    assert_eq!(s.simple_query("SELECT sum(x) FROM w27_ovf_f8").unwrap_err().sqlstate.code(), "22003");
    assert_eq!(s.simple_query("SELECT avg(x) FROM w27_ovf_f8").unwrap_err().sqlstate.code(), "22003");
    assert_eq!(
        s.query("SELECT sum(x)::text FROM w27_ovf_i8", &[]).unwrap().rows(),
        &[vec![Datum::Text("18446744073709551614".into())]]
    );
    assert_eq!(
        s.query("SELECT count(*), sum(x), avg(x), min(x), max(x) FROM w27_empty", &[]).unwrap().rows(),
        &[vec![Datum::Int8(0), Datum::Null, Datum::Null, Datum::Null, Datum::Null]]
    );
    assert_eq!(
        s.query("SELECT count(*), count(x), sum(x), sum(f), min(f), max(f) FROM w27_nulls", &[]).unwrap().rows(),
        &[vec![Datum::Int8(2), Datum::Int8(0), Datum::Null, Datum::Null, Datum::Null, Datum::Null]]
    );

    // 4. Single-int-key HashAgg via next_into.
    s.simple_query(
        "CREATE TABLE w27_grp (k int, v int);
         INSERT INTO w27_grp SELECT g % 50, g FROM generate_series(1, 5000) g;
         INSERT INTO w27_grp VALUES (NULL, 100), (NULL, 50);",
    )
    .unwrap();
    let grp = s
        .query("SELECT k, count(*), sum(v) FROM w27_grp GROUP BY k ORDER BY k NULLS LAST", &[])
        .unwrap();
    assert_eq!(grp.rows().len(), 51);
    assert_eq!(
        grp.rows().last().unwrap(),
        &vec![Datum::Null, Datum::Int8(2), Datum::Int8(150)]
    );

    // 5. Constant and mixed VALUES fast paths with NULLs, text, filter, and LIMIT.
    let vals_const = s
        .query("SELECT a, b FROM (VALUES (1, 'a'), (2, NULL), (3, 'c'), (4, 'd')) AS t(a, b) WHERE a >= 2 LIMIT 2", &[])
        .unwrap();
    assert_eq!(
        vals_const.rows(),
        &[
            vec![Datum::Int4(2), Datum::Null],
            vec![Datum::Int4(3), Datum::Text("c".into())],
        ]
    );
    let vals_mixed = s
        .query("SELECT a, b FROM (VALUES (1, 10 + 1), (2, NULL), (3, 30 + 3)) AS t(a, b) WHERE a <> 2", &[])
        .unwrap();
    assert_eq!(
        vals_mixed.rows(),
        &[
            vec![Datum::Int4(1), Datum::Int4(11)],
            vec![Datum::Int4(3), Datum::Int4(33)],
        ]
    );
}

#[test]
fn wave28_bulk_insert_fast_bind_correctness() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w28_types (
             c2 int2,
             c4 int4,
             c8 int8,
             ct text,
             cb bool,
             cd text DEFAULT 'def'
         );
         CREATE TABLE w28_vc (v varchar(5));
         CREATE TABLE w28_ident (id int GENERATED ALWAYS AS IDENTITY, val text);
         CREATE TABLE w28_gen (a int, g int GENERATED ALWAYS AS (a * 2) STORED);",
    )
    .unwrap();

    // Multi-row VALUES covering all 5 fast types, NULL, DEFAULT, and signed integer bounds.
    s.simple_query(
        "INSERT INTO w28_types (c2, c4, c8, ct, cb, cd) VALUES
           (-32768, -2147483648, -9223372036854775808, '', false, DEFAULT),
           (32767, 2147483647, 9223372036854775807, 'hello', true, 'custom'),
           (0, 42, 42, 'it''s', true, default),
           (NULL, NULL, NULL, NULL, NULL, NULL);",
    )
    .unwrap();
    let rows = s
        .query("SELECT c2, c4, c8, ct, cb, cd FROM w28_types ORDER BY c2 NULLS LAST", &[])
        .unwrap();
    assert_eq!(
        rows.rows(),
        &[
            vec![Datum::Int2(i16::MIN), Datum::Int4(i32::MIN), Datum::Int8(i64::MIN), Datum::Text("".into()), Datum::Bool(false), Datum::Text("def".into())],
            vec![Datum::Int2(0), Datum::Int4(42), Datum::Int8(42), Datum::Text("it's".into()), Datum::Bool(true), Datum::Text("def".into())],
            vec![Datum::Int2(i16::MAX), Datum::Int4(i32::MAX), Datum::Int8(i64::MAX), Datum::Text("hello".into()), Datum::Bool(true), Datum::Text("custom".into())],
            vec![Datum::Null, Datum::Null, Datum::Null, Datum::Null, Datum::Null, Datum::Null],
        ]
    );

    // Overflow error (22003) and varchar(5) length error (22001) fall back cleanly.
    let ovf_sql = "INSERT INTO w28_types (c4) VALUES (1), (2147483648)";
    let err = s.simple_query(ovf_sql).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "integer out of range");

    let ovf_i2_sql = "INSERT INTO w28_types (c2) VALUES (32768)";
    let err = s.simple_query(ovf_i2_sql).unwrap_err();
    assert_eq!(err.sqlstate.code(), "22003");
    assert_eq!(err.message, "smallint out of range");

    let vc_err = s.simple_query("INSERT INTO w28_vc (v) VALUES ('ok'), ('toolong')").unwrap_err();
    assert_eq!(vc_err.sqlstate.code(), "22001");

    // Wrong column count (42601) with exact PG position.
    let extra_sql = "INSERT INTO w28_types (c4, ct) VALUES (1, 'a'), (2, 'b', 'surplus')";
    let err = s.simple_query(extra_sql).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "INSERT has more expressions than target columns");
    assert_eq!(err.position, Some((extra_sql.find("'surplus'").unwrap() + 1) as u32));

    let short_sql = "INSERT INTO w28_types (c4, ct) VALUES (1, 'a'), (2)";
    let err = s.simple_query(short_sql).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "INSERT has more target columns than expressions");
    assert_eq!(err.position, Some((short_sql.find("ct").unwrap() + 1) as u32));

    // Identity GENERATED ALWAYS: DEFAULT allowed, OVERRIDING USER/SYSTEM VALUE, non-DEFAULT rejected (428C9).
    s.simple_query(
        "INSERT INTO w28_ident (id, val) VALUES (DEFAULT, 'd1'), (DEFAULT, 'd2');
         INSERT INTO w28_ident (id, val) OVERRIDING USER VALUE VALUES (999, 'u1'), (1000, 'u2');
         INSERT INTO w28_ident (id, val) OVERRIDING SYSTEM VALUE VALUES (50, 's1'), (51, 's2');",
    )
    .unwrap();
    let err = s.simple_query("INSERT INTO w28_ident (id, val) VALUES (DEFAULT, 'ok'), (77, 'bad')").unwrap_err();
    assert_eq!(err.sqlstate.code(), "428C9");
    let ident_rows = s.query("SELECT id, val FROM w28_ident ORDER BY val", &[]).unwrap();
    assert_eq!(
        ident_rows.rows(),
        &[
            vec![Datum::Int4(1), Datum::Text("d1".into())],
            vec![Datum::Int4(2), Datum::Text("d2".into())],
            vec![Datum::Int4(50), Datum::Text("s1".into())],
            vec![Datum::Int4(51), Datum::Text("s2".into())],
            vec![Datum::Int4(3), Datum::Text("u1".into())],
            vec![Datum::Int4(4), Datum::Text("u2".into())],
        ]
    );

    // Generated stored column: DEFAULT allowed, non-DEFAULT rejected (428C9).
    s.simple_query("INSERT INTO w28_gen (a, g) VALUES (3, DEFAULT), (5, DEFAULT)").unwrap();
    let err = s.simple_query("INSERT INTO w28_gen (a, g) VALUES (7, 14)").unwrap_err();
    assert_eq!(err.sqlstate.code(), "428C9");
    let gen_rows = s.query("SELECT a, g FROM w28_gen ORDER BY a", &[]).unwrap();
    assert_eq!(
        gen_rows.rows(),
        &[
            vec![Datum::Int4(3), Datum::Int4(6)],
            vec![Datum::Int4(5), Datum::Int4(10)],
        ]
    );
}

#[test]
fn wave28_bulk_insert_50k_breakdown() {
    use pgarbor_catalog::testing;
    use pgarbor_plan::context::{PlanContext, PlanOptions};
    use pgarbor_plan::inline::FunctionInlining;
    use pgarbor_sql::binder::{bind, BindContext, BindSession};
    use pgarbor_sql::ir::BoundStatement;
    use pgarbor_sql::parser::cursor::{parse_simple, SimpleStatement};
    use pgarbor_types::context::IoConfig;
    use std::time::Instant;

    let n = 50_000usize;
    let mut sql = String::with_capacity(n * 18 + 48);
    sql.push_str("INSERT INTO t (id, val) VALUES ");
    for i in 1..=n {
        if i > 1 {
            sql.push(',');
        }
        use std::fmt::Write;
        let _ = write!(&mut sql, "({i},'v{i}')");
    }

    // Measure parse + bind + plan directly against a standalone catalog snapshot.
    let (mut kv, env0) = testing::bootstrapped().unwrap();
    let ddl_raw = match parse_simple("CREATE TABLE t (id int, val text)").unwrap().pop().unwrap() {
        SimpleStatement::Ordinary(r) => r,
        other => panic!("expected ordinary statement, got {other:?}"),
    };
    let bind_ctx0 = BindContext {
        env: &env0,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let spec = match bind(&ddl_raw, &bind_ctx0).unwrap().statement {
        BoundStatement::CreateTable(spec) => *spec,
        other => panic!("expected CreateTable, got {other:?}"),
    };
    let (_, env) = testing::run(&mut kv, &env0, |txn| txn.create_table(&spec).map(|_| ())).unwrap();

    let t0 = Instant::now();
    let raw = match parse_simple(&sql).unwrap().pop().unwrap() {
        SimpleStatement::Ordinary(r) => r,
        other => panic!("expected ordinary statement, got {other:?}"),
    };
    let parse_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let bind_ctx = BindContext {
        env: &env,
        session: BindSession { database: "postgres".to_string() },
        io_config: IoConfig::default(),
        statement_timestamp: 0,
        declared_params: Vec::new(),
        transform_null_equals: false,
    };
    let t0 = Instant::now();
    let bound = bind(&raw, &bind_ctx).unwrap();
    let bind_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let plan_ctx = PlanContext {
        env: &env,
        param_types: bound.param_types,
        param_values: None,
        options: PlanOptions::default(),
        rows_written: None,
        notices: Default::default(),
        functions: FunctionInlining::default(),
    };
    let t0 = Instant::now();
    let _plan = pgarbor_plan::plan(&bound.statement, &plan_ctx).unwrap();
    let plan_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // End-to-end execution through the embedded session API.
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE t (id int, val text)").unwrap();
    let t0 = Instant::now();
    let outs = s.simple_query(&sql).unwrap();
    let total_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let exec_est_ms = (total_ms - parse_ms - bind_ms - plan_ms).max(0.0);

    assert_eq!(outs[0].result.tag(), "INSERT 0 50000");
    let check = s
        .query("SELECT count(*), min(id), max(id) FROM t", &[])
        .unwrap();
    assert_eq!(check.rows(), &[vec![Datum::Int8(50_000), Datum::Int4(1), Datum::Int4(50_000)]]);
    eprintln!(
        "wave28 50k breakdown: parse={parse_ms:.2}ms bind={bind_ms:.2}ms plan={plan_ms:.2}ms \
         exec_est={exec_est_ms:.2}ms total={total_ms:.2}ms"
    );
}

#[test]
fn wave29_next_into_pipeline_and_hash_join_all_types() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(
        "CREATE TABLE w29_a (id int, grp int, flag bool);
         CREATE TABLE w29_b (a_id int, val int, flag bool);
         INSERT INTO w29_a VALUES
           (1, 10, true), (1, 10, false), (2, 20, true), (3, 30, false), (NULL, 40, true);
         INSERT INTO w29_b VALUES
           (1, 100, true), (1, 200, false), (2, 300, false), (4, 400, true), (NULL, 500, false);
         SET enable_nestloop = off;
         SET enable_mergejoin = off;",
    )
    .unwrap();

    // INNER JOIN (duplicates, NULLs) through Filter -> Project -> HashAgg (next_into).
    assert_eq!(
        s.query(
            "SELECT count(*), sum(b.val) FROM w29_a a JOIN w29_b b ON a.id = b.a_id",
            &[],
        )
        .unwrap()
        .rows(),
        &[vec![Datum::Int8(5), Datum::Int8(900)]]
    );
    assert_eq!(
        s.query(
            "SELECT a.grp, count(*), sum(b.val)
             FROM w29_a a JOIN w29_b b ON a.id = b.a_id AND b.flag
             WHERE a.flag
             GROUP BY a.grp ORDER BY a.grp",
            &[],
        )
        .unwrap()
        .rows(),
        &[vec![Datum::Int4(10), Datum::Int8(1), Datum::Int8(100)]]
    );

    // LEFT / RIGHT / FULL / SEMI / ANTI with duplicate keys, NULLs, and residual quals.
    assert_eq!(
        s.query(
            "SELECT a.id, b.val FROM w29_a a LEFT JOIN w29_b b ON a.id = b.a_id AND b.flag
             ORDER BY a.id NULLS LAST, b.val NULLS LAST",
            &[],
        )
        .unwrap()
        .rows(),
        &[
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(2), Datum::Null],
            vec![Datum::Int4(3), Datum::Null],
            vec![Datum::Null, Datum::Null],
        ]
    );
    assert_eq!(
        s.query(
            "SELECT a.id, b.val FROM w29_a a RIGHT JOIN w29_b b ON a.id = b.a_id AND a.flag
             ORDER BY b.val",
            &[],
        )
        .unwrap()
        .rows(),
        &[
            vec![Datum::Int4(1), Datum::Int4(100)],
            vec![Datum::Int4(1), Datum::Int4(200)],
            vec![Datum::Int4(2), Datum::Int4(300)],
            vec![Datum::Null, Datum::Int4(400)],
            vec![Datum::Null, Datum::Int4(500)],
        ]
    );
    assert_eq!(
        s.query(
            "SELECT count(*), count(a.id), count(b.val)
             FROM w29_a a FULL JOIN w29_b b ON a.id = b.a_id AND a.flag AND b.flag",
            &[],
        )
        .unwrap()
        .rows(),
        &[vec![Datum::Int8(9), Datum::Int8(4), Datum::Int8(5)]]
    );
    assert_eq!(
        s.query(
            "SELECT a.id, count(*) FROM w29_a a
             WHERE EXISTS (SELECT 1 FROM w29_b b WHERE a.id = b.a_id AND b.flag)
             GROUP BY a.id ORDER BY a.id",
            &[],
        )
        .unwrap()
        .rows(),
        &[vec![Datum::Int4(1), Datum::Int8(2)]]
    );
    assert_eq!(
        s.query(
            "SELECT a.id, count(*) FROM w29_a a
             WHERE NOT EXISTS (SELECT 1 FROM w29_b b WHERE a.id = b.a_id)
             GROUP BY a.id ORDER BY a.id NULLS LAST",
            &[],
        )
        .unwrap()
        .rows(),
        &[vec![Datum::Int4(3), Datum::Int8(1)], vec![Datum::Null, Datum::Int8(1)]]
    );
}
