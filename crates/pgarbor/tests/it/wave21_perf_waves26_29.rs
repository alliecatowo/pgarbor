use pgarbor::{Database, SessionOptions};
use pgarbor_types::Datum;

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
