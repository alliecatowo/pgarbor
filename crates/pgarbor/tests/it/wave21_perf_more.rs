use super::*;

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
