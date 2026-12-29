//! Native Rust `pgvector 0.8` integration tests: types, binary send/recv, operators, scalar
//! functions, casts, aggregates, HNSW + IVFFlat indexes, iterative scan with WHERE/RLS filters,
//! DML maintenance, and zero-copy CoW branching.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::contrib::vector::{Halfvec, Sparsevec, Vector};
use pgarbor_types::Datum;
use support::{execute, rows};

fn session(db: &Database, branch: &str, user: &str) -> Session {
    let options = SessionOptions { user: user.into(), ..Default::default() };
    db.session(branch, options).expect("session")
}

fn text_val(s: &mut Session, sql: &str) -> String {
    match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Datum::Text(t)) => t,
        other => panic!("expected text, got {other:?} for: {sql}"),
    }
}

fn f8_val(s: &mut Session, sql: &str) -> f64 {
    match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Datum::Float8(v)) => v,
        other => panic!("expected float8, got {other:?} for: {sql}"),
    }
}

fn i4_val(s: &mut Session, sql: &str) -> i32 {
    match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
        Some(Datum::Int4(v)) => v,
        other => panic!("expected int4, got {other:?} for: {sql}"),
    }
}

fn ids_from(s: &mut Session, sql: &str) -> Vec<i32> {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.into_iter().next() {
            Some(Datum::Int4(v)) => v,
            other => panic!("expected int4 id, got {other:?} for: {sql}"),
        })
        .collect()
}

fn explain_text(s: &mut Session, sql: &str) -> String {
    rows(s, sql)
        .into_iter()
        .map(|r| match r.into_iter().next() {
            Some(Datum::Text(t)) => t,
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn setup_db() -> (Database, Session) {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main", "postgres");
    execute(&mut s, "CREATE EXTENSION vector");
    (db, s)
}

#[test]
fn extension_metadata_and_types() {
    let (_db, mut s) = setup_db();
    assert_eq!(text_val(&mut s, "SELECT extversion FROM pg_extension WHERE extname = 'vector'"), "0.8.0");
    assert_eq!(text_val(&mut s, "SELECT ' [ 1.0, 2.5, -0.0 ] '::vector::text"), "[1,2.5,0]");
    assert_eq!(text_val(&mut s, "SELECT '[1, 2.5, -0.5]'::halfvec::text"), "[1,2.5,-0.5]");
    assert_eq!(text_val(&mut s, "SELECT '{3:2.0, 1:1.5, 2:0}/5'::sparsevec::text"), "{1:1.5,3:2}/5");
    assert_eq!(text_val(&mut s, "SELECT '{}/5'::sparsevec::text"), "{}/5");

    // NaN / Inf / empty / overdim rejections.
    for bad in [
        "SELECT '[]'::vector",
        "SELECT '[NaN,1]'::vector",
        "SELECT '[inf,1]'::vector",
        "SELECT '[-inf,1]'::vector",
        "SELECT '[70000]'::halfvec",
        "SELECT '{0:1}/5'::sparsevec",
        "SELECT '{6:1}/5'::sparsevec",
        "SELECT '{1:1,1:2}/5'::sparsevec",
        "SELECT '[1,2]'::vector <-> '[1,2,3]'::vector",
        "SELECT '[1,2]'::halfvec <=> '[1,2,3]'::halfvec",
        "SELECT '{1:1}/2'::sparsevec <+> '{1:1}/3'::sparsevec",
    ] {
        assert!(s.simple_query(bad).is_err(), "expected error for: {bad}");
    }
}

#[test]
fn binary_wire_send_recv_roundtrips() {
    // vector: u16 BE dim, u16 BE unused=0, [f32 BE; dim]
    let v = Vector::parse("[1,-2.5,3.25]").expect("parse vector");
    let vb = v.send();
    assert_eq!(vb.len(), 4 + 3 * 4);
    assert_eq!(&vb[..4], &[0, 3, 0, 0]);
    assert_eq!(Vector::receive(&vb).expect("recv vector").to_text(), "[1,-2.5,3.25]");

    // halfvec: u16 BE dim, u16 BE unused=0, [f16 BE; dim]
    let h = Halfvec::parse("[1,2.5,-0.5]").expect("parse halfvec");
    let hb = h.send();
    assert_eq!(hb.len(), 4 + 3 * 2);
    assert_eq!(&hb[..4], &[0, 3, 0, 0]);
    assert_eq!(Halfvec::receive(&hb).expect("recv halfvec").to_text(), "[1,2.5,-0.5]");

    // sparsevec: i32 BE dim, i32 BE nnz, i32 BE unused=0, [i32 BE; nnz] (0-based), [f32 BE; nnz]
    let sp = Sparsevec::parse("{1:1.5,4:2.5}/5").expect("parse sparsevec");
    let sb = sp.send();
    assert_eq!(sb.len(), 12 + 2 * 8);
    assert_eq!(&sb[0..4], &5i32.to_be_bytes());
    assert_eq!(&sb[4..8], &2i32.to_be_bytes());
    assert_eq!(&sb[8..12], &0i32.to_be_bytes());
    assert_eq!(&sb[12..16], &0i32.to_be_bytes());
    assert_eq!(&sb[16..20], &3i32.to_be_bytes());
    assert_eq!(Sparsevec::receive(&sb).expect("recv sparsevec").to_text(), "{1:1.5,4:2.5}/5");
}

#[test]
fn distance_operators_functions_casts_and_aggregates() {
    let (_db, mut s) = setup_db();

    // Distance operators (vector)
    assert!((f8_val(&mut s, "SELECT '[0,0]'::vector <-> '[3,4]'::vector") - 5.0).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT '[1,0]'::vector <=> '[0,1]'::vector") - 1.0).abs() < 1e-9);
    // <#> is NEGATIVE inner product for ORDER BY ASC
    assert!((f8_val(&mut s, "SELECT '[1,2]'::vector <#> '[3,4]'::vector") - (-11.0)).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT inner_product('[1,2]'::vector, '[3,4]'::vector)") - 11.0).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT '[1,2]'::vector <+> '[4,-2]'::vector") - 7.0).abs() < 1e-9);

    // Distance operators (halfvec & sparsevec)
    assert!((f8_val(&mut s, "SELECT '[0,0]'::halfvec <-> '[3,4]'::halfvec") - 5.0).abs() < 1e-6);
    assert!((f8_val(&mut s, "SELECT '[1,2]'::halfvec <#> '[3,4]'::halfvec") - (-11.0)).abs() < 1e-6);
    assert!((f8_val(&mut s, "SELECT '{1:3,2:4}/5'::sparsevec <-> '{}/5'::sparsevec") - 5.0).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT '{1:1,3:2}/5'::sparsevec <#> '{1:3,3:4}/5'::sparsevec") - (-11.0)).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT '{1:1,3:2}/5'::sparsevec <+> '{1:4,3:-2}/5'::sparsevec") - 7.0).abs() < 1e-9);

    // Bit distances & binary_quantize
    assert!((f8_val(&mut s, "SELECT B'1010' <~> B'1100'") - 2.0).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT B'1010' <%> B'1100'") - (2.0 / 3.0)).abs() < 1e-9);
    assert_eq!(text_val(&mut s, "SELECT binary_quantize('[1,-2,3,0]'::vector)::text"), "1010");

    // Arithmetic & concat & comparisons
    assert_eq!(text_val(&mut s, "SELECT ('[1,2]'::vector + '[3,4]'::vector)::text"), "[4,6]");
    assert_eq!(text_val(&mut s, "SELECT ('[5,3]'::vector - '[1,2]'::vector)::text"), "[4,1]");
    assert_eq!(text_val(&mut s, "SELECT ('[2,3]'::vector * '[4,5]'::vector)::text"), "[8,15]");
    assert_eq!(text_val(&mut s, "SELECT ('[1,2]'::vector || '[3,4]'::vector)::text"), "[1,2,3,4]");
    assert_eq!(i4_val(&mut s, "SELECT vector_cmp('[1,2]'::vector, '[1,3]'::vector)"), -1);
    assert_eq!(text_val(&mut s, "SELECT ('[1,2]'::vector < '[1,3]'::vector)::text"), "true");

    // Scalar functions
    assert_eq!(i4_val(&mut s, "SELECT vector_dims('[1,2,3]'::vector)"), 3);
    assert!((f8_val(&mut s, "SELECT vector_norm('[3,4]'::vector)") - 5.0).abs() < 1e-9);
    assert!((f8_val(&mut s, "SELECT vector_norm(l2_normalize('[3,4]'::vector))") - 1.0).abs() < 1e-6);
    assert_eq!(text_val(&mut s, "SELECT subvector('[1,2,3,4,5]'::vector, 2, 3)::text"), "[2,3,4]");
    assert_eq!(i4_val(&mut s, "SELECT halfvec_dims('[1,2,3]'::halfvec)"), 3);
    assert!((f8_val(&mut s, "SELECT halfvec_norm('[3,4]'::halfvec)") - 5.0).abs() < 1e-6);
    assert_eq!(i4_val(&mut s, "SELECT sparsevec_dims('{1:1}/5'::sparsevec)"), 5);
    assert!((f8_val(&mut s, "SELECT l2_norm('{1:3,2:4}/5'::sparsevec)") - 5.0).abs() < 1e-9);

    // Casts
    assert_eq!(text_val(&mut s, "SELECT ARRAY[1,2,3]::float4[]::vector::text"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT ARRAY[1,2,3]::float8[]::vector::text"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT ARRAY[1,2,3]::numeric[]::vector::text"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT '[1,2,3]'::vector::float4[]::text"), "{1,2,3}");
    assert_eq!(text_val(&mut s, "SELECT '[1,0,3]'::vector::halfvec::text"), "[1,0,3]");
    assert_eq!(text_val(&mut s, "SELECT '[1,0,3]'::vector::sparsevec::text"), "{1:1,3:3}/3");
    assert_eq!(text_val(&mut s, "SELECT '{1:1,3:3}/3'::sparsevec::vector::text"), "[1,0,3]");
    assert_eq!(text_val(&mut s, "SELECT '{1:1,3:3}/3'::sparsevec::halfvec::text"), "[1,0,3]");
    assert_eq!(text_val(&mut s, "SELECT '[1,0,3]'::halfvec::sparsevec::text"), "{1:1,3:3}/3");

    // Aggregates
    execute(&mut s, "CREATE TABLE aggs (v vector, h halfvec)");
    execute(&mut s, "INSERT INTO aggs VALUES ('[1,2]', '[1,2]'), ('[3,6]', '[3,6]')");
    assert_eq!(text_val(&mut s, "SELECT avg(v)::text FROM aggs"), "[2,4]");
    assert_eq!(text_val(&mut s, "SELECT sum(v)::text FROM aggs"), "[4,8]");
    assert_eq!(text_val(&mut s, "SELECT avg(h)::text FROM aggs"), "[2,4]");
    assert_eq!(text_val(&mut s, "SELECT sum(h)::text FROM aggs"), "[4,8]");
}

#[test]
fn hnsw_index_explain_recall_iterative_scan_rls_and_dml() {
    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE items (id int PRIMARY KEY, cat text, emb vector)");

    // Seed 120 vectors on a 2D unit-ish circle, with only every 12th row in category 'rare'.
    for i in 0..120i32 {
        let angle = (i as f64) * 2.0 * std::f64::consts::PI / 120.0;
        let x = angle.cos();
        let y = angle.sin();
        let cat = if i % 12 == 0 { "rare" } else { "common" };
        execute(
            &mut s,
            &format!("INSERT INTO items VALUES ({i}, '{cat}', '[{x:.6},{y:.6}]')"),
        );
    }

    execute(&mut s, "CREATE INDEX items_emb_hnsw ON items USING hnsw (emb vector_cosine_ops)");

    // EXPLAIN must choose Index Scan using items_emb_hnsw.
    let plan = explain_text(
        &mut s,
        "EXPLAIN SELECT id FROM items ORDER BY emb <=> '[1,0]' LIMIT 5",
    );
    assert!(
        plan.contains("Index Scan using items_emb_hnsw"),
        "expected HNSW Index Scan in EXPLAIN, got:\n{plan}"
    );

    // Unfiltered KNN recall vs exact.
    execute(&mut s, "SET hnsw.ef_search = 64");
    let hnsw_ids = ids_from(&mut s, "SELECT id FROM items ORDER BY emb <=> '[1,0]' LIMIT 5");
    assert_eq!(hnsw_ids.len(), 5);
    assert_eq!(hnsw_ids[0], 0, "exact nearest neighbor should be id 0");

    // Filtered KNN with iterative_scan = relaxed_order returns full k=5 rare rows.
    execute(&mut s, "SET hnsw.ef_search = 10");
    execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");
    let rare = ids_from(
        &mut s,
        "SELECT id FROM items WHERE cat = 'rare' ORDER BY emb <=> '[1,0]' LIMIT 5",
    );
    assert_eq!(rare.len(), 5, "iterative_scan must return full 5 rare rows, got {rare:?}");
    assert!(rare.iter().all(|id| id % 12 == 0));

    // Strict order mode also returns full k=5 rare rows.
    execute(&mut s, "SET hnsw.iterative_scan = strict_order");
    let strict_rare = ids_from(
        &mut s,
        "SELECT id FROM items WHERE cat = 'rare' ORDER BY emb <=> '[1,0]' LIMIT 5",
    );
    assert_eq!(strict_rare.len(), 5);

    // DML maintenance: DELETE id=0, UPDATE id=1 to far side, INSERT id=200 right on query.
    execute(&mut s, "DELETE FROM items WHERE id = 0");
    execute(&mut s, "UPDATE items SET emb = '[-1,0]' WHERE id = 1");
    execute(&mut s, "INSERT INTO items VALUES (200, 'rare', '[1,0]')");
    let after_dml = ids_from(&mut s, "SELECT id FROM items ORDER BY emb <=> '[1,0]' LIMIT 3");
    assert_eq!(after_dml[0], 200);
    assert!(!after_dml.contains(&0));
}

#[test]
fn hnsw_iterative_scan_with_rls() {
    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE ROLE reader LOGIN");
    execute(&mut s, "CREATE TABLE docs (id int PRIMARY KEY, owner text, emb vector)");
    execute(&mut s, "GRANT SELECT ON docs TO reader");
    for i in 0..80i32 {
        let angle = (i as f64) * 2.0 * std::f64::consts::PI / 80.0;
        let owner = if i % 10 == 0 { "reader" } else { "other" };
        execute(
            &mut s,
            &format!("INSERT INTO docs VALUES ({i}, '{owner}', '[{:.6},{:.6}]')", angle.cos(), angle.sin()),
        );
    }
    execute(&mut s, "ALTER TABLE docs ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "CREATE POLICY docs_own ON docs FOR SELECT USING (owner = current_user)");
    execute(&mut s, "CREATE INDEX docs_emb_hnsw ON docs USING hnsw (emb vector_cosine_ops)");

    execute(&mut s, "SET ROLE reader");
    execute(&mut s, "SET hnsw.ef_search = 8");
    execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");
    let visible = ids_from(&mut s, "SELECT id FROM docs ORDER BY emb <=> '[1,0]' LIMIT 5");
    assert_eq!(visible.len(), 5, "RLS + iterative_scan should return 5 visible rows, got {visible:?}");
    assert!(visible.iter().all(|id| id % 10 == 0));
}

#[test]
fn ivfflat_index_recall_and_dml() {
    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE pts (id int PRIMARY KEY, emb vector)");
    for i in 0..60i32 {
        let x = i as f64;
        execute(&mut s, &format!("INSERT INTO pts VALUES ({i}, '[{x},0]')"));
    }
    execute(&mut s, "CREATE INDEX pts_ivf ON pts USING ivfflat (emb vector_l2_ops)");
    execute(&mut s, "SET ivfflat.probes = 100");
    let nearest = ids_from(&mut s, "SELECT id FROM pts ORDER BY emb <-> '[30,0]' LIMIT 3");
    assert_eq!(nearest[0], 30);
    assert!(nearest.contains(&29) && nearest.contains(&31));

    // DELETE & INSERT maintenance
    execute(&mut s, "DELETE FROM pts WHERE id = 30");
    execute(&mut s, "INSERT INTO pts VALUES (999, '[30,0]')");
    let after = ids_from(&mut s, "SELECT id FROM pts ORDER BY emb <-> '[30,0]' LIMIT 2");
    assert_eq!(after[0], 999);
    assert!(!after.contains(&30));
}

#[test]
fn cow_branch_with_hnsw_index() {
    let (db, mut main_s) = setup_db();
    execute(&mut main_s, "CREATE TABLE emb_t (id int PRIMARY KEY, emb vector)");
    for i in 0..40i32 {
        let x = i as f64;
        execute(&mut main_s, &format!("INSERT INTO emb_t VALUES ({i}, '[{x},0]')"));
    }
    execute(&mut main_s, "CREATE INDEX emb_t_hnsw ON emb_t USING hnsw (emb vector_l2_ops)");

    // Zero-copy CoW branch.
    db.create_branch("child", "main").expect("create branch");

    // Diverge on child and main independently.
    let mut child_s = session(&db, "child", "postgres");
    execute(&mut child_s, "INSERT INTO emb_t VALUES (100, '[10,0]')");
    execute(&mut child_s, "DELETE FROM emb_t WHERE id = 10");

    execute(&mut main_s, "INSERT INTO emb_t VALUES (200, '[10,0]')");

    let child_top = ids_from(&mut child_s, "SELECT id FROM emb_t ORDER BY emb <-> '[10,0]' LIMIT 2");
    assert_eq!(child_top[0], 100);
    assert!(!child_top.contains(&10));
    assert!(!child_top.contains(&200));

    let main_top = ids_from(&mut main_s, "SELECT id FROM emb_t ORDER BY emb <-> '[10,0]' LIMIT 2");
    assert!(main_top.contains(&10) && main_top.contains(&200));
    assert!(!main_top.contains(&100));
}

#[test]
fn typmod_parsing_format_type_and_dimension_enforcement() {
    let (_db, mut s) = setup_db();

    execute(
        &mut s,
        "CREATE TABLE typed_vecs (
            id int PRIMARY KEY,
            v vector(3),
            h halfvec(4),
            s sparsevec(5),
            va vector(2)[]
        )",
    );

    // format_type(atttypid, atttypmod) reports exact typmods for pg_dump / ORMs / PostgREST.
    assert_eq!(text_val(&mut s, "SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a WHERE a.attrelid = 'typed_vecs'::regclass AND a.attname = 'v'"), "vector(3)");
    assert_eq!(text_val(&mut s, "SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a WHERE a.attrelid = 'typed_vecs'::regclass AND a.attname = 'h'"), "halfvec(4)");
    assert_eq!(text_val(&mut s, "SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a WHERE a.attrelid = 'typed_vecs'::regclass AND a.attname = 's'"), "sparsevec(5)");
    assert_eq!(text_val(&mut s, "SELECT format_type(a.atttypid, a.atttypmod) FROM pg_attribute a WHERE a.attrelid = 'typed_vecs'::regclass AND a.attname = 'va'"), "vector(2)[]");

    // Valid inserts and casts.
    execute(
        &mut s,
        "INSERT INTO typed_vecs VALUES (1, '[1,2,3]', '[1,2,3,4]', '{1:1.5,5:2}/5', ARRAY['[1,2]'::vector(2)])",
    );
    assert_eq!(text_val(&mut s, "SELECT v::text FROM typed_vecs WHERE id = 1"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT h::text FROM typed_vecs WHERE id = 1"), "[1,2,3,4]");
    assert_eq!(text_val(&mut s, "SELECT s::text FROM typed_vecs WHERE id = 1"), "{1:1.5,5:2}/5");
    assert_eq!(text_val(&mut s, "SELECT '[1,2,3]'::vector(3)::text"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT '{1:1}/30522'::sparsevec(30522)::text"), "{1:1}/30522");

    // Exact dimension mismatch -> SQLSTATE 22000 "expected N dimensions, not M".
    for (sql, expected_msg) in [
        ("INSERT INTO typed_vecs(id, v) VALUES (2, '[1,2]')", "expected 3 dimensions, not 2"),
        ("INSERT INTO typed_vecs(id, v) VALUES (2, '[1,2,3,4]'::vector)", "expected 3 dimensions, not 4"),
        ("INSERT INTO typed_vecs(id, v) VALUES (2, ARRAY[1,2]::float4[])", "expected 3 dimensions, not 2"),
        ("INSERT INTO typed_vecs(id, h) VALUES (2, '[1,2,3]')", "expected 4 dimensions, not 3"),
        ("INSERT INTO typed_vecs(id, s) VALUES (2, '{1:1}/3')", "expected 5 dimensions, not 3"),
        ("UPDATE typed_vecs SET v = '[1,2]'::vector WHERE id = 1", "expected 3 dimensions, not 2"),
        ("SELECT '[1,2]'::vector(3)", "expected 3 dimensions, not 2"),
        ("SELECT '[1,2]'::vector::vector(3)", "expected 3 dimensions, not 2"),
        ("SELECT '[1,2,3]'::vector::halfvec(4)", "expected 4 dimensions, not 3"),
        ("SELECT '[1,2,3]'::vector::sparsevec(5)", "expected 5 dimensions, not 3"),
    ] {
        let err = s.simple_query(sql).expect_err(&format!("expected error for: {sql}"));
        assert_eq!(err.sqlstate.code(), "22000", "wrong sqlstate for {sql}: {err:?}");
        assert_eq!(err.message, expected_msg, "wrong message for {sql}");
    }

    // pg_input_is_valid / pg_input_error_info integrate with typmod validation.
    assert_eq!(text_val(&mut s, "SELECT pg_input_is_valid('[1,2,3]', 'vector(3)')::text"), "true");
    assert_eq!(text_val(&mut s, "SELECT pg_input_is_valid('[1,2]', 'vector(3)')::text"), "false");
    assert_eq!(
        text_val(&mut s, "SELECT (pg_input_error_info('[1,2]', 'vector(3)')).sql_error_code"),
        "22000"
    );

    // Typmod range validation -> SQLSTATE 22023.
    for bad in [
        "CREATE TABLE bad_v0 (v vector(0))",
        "CREATE TABLE bad_vbig (v vector(16001))",
        "CREATE TABLE bad_hbig (h halfvec(16001))",
        "CREATE TABLE bad_s0 (s sparsevec(0))",
        "CREATE TABLE bad_sbig (s sparsevec(1000000001))",
        "CREATE TABLE bad_v2 (v vector(3, 4))",
    ] {
        let err = s.simple_query(bad).expect_err(&format!("expected error for: {bad}"));
        assert_eq!(err.sqlstate.code(), "22023", "wrong sqlstate for {bad}: {err:?}");
    }
}

#[test]
fn vector_index_options_validation_and_am_introspection() {
    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE opt_t (id int PRIMARY KEY, emb vector(4))");
    for i in 0..40i32 {
        execute(
            &mut s,
            &format!("INSERT INTO opt_t VALUES ({i}, '[{i},{},{},0]')", i * 2, i % 5),
        );
    }

    // Valid HNSW and IVFFlat options.
    execute(&mut s, "CREATE INDEX opt_hnsw ON opt_t USING hnsw (emb vector_l2_ops) WITH (m = 8, ef_construction = 32)");
    execute(&mut s, "CREATE INDEX opt_ivf ON opt_t USING ivfflat (emb vector_l2_ops) WITH (lists = 4)");

    // pg_indexes / pg_get_indexdef report hnsw/ivfflat and stored WITH options.
    let hnsw_def = text_val(&mut s, "SELECT indexdef FROM pg_indexes WHERE indexname = 'opt_hnsw'");
    assert!(hnsw_def.contains("USING hnsw"), "unexpected hnsw indexdef: {hnsw_def}");
    assert!(hnsw_def.contains("m='8'") || hnsw_def.contains("m=8"), "missing m in: {hnsw_def}");
    assert!(
        hnsw_def.contains("ef_construction='32'") || hnsw_def.contains("ef_construction=32"),
        "missing ef_construction in: {hnsw_def}"
    );
    let ivf_def = text_val(&mut s, "SELECT indexdef FROM pg_indexes WHERE indexname = 'opt_ivf'");
    assert!(ivf_def.contains("USING ivfflat"), "unexpected ivfflat indexdef: {ivf_def}");
    assert!(ivf_def.contains("lists='4'") || ivf_def.contains("lists=4"), "missing lists in: {ivf_def}");

    // ALTER INDEX SET validates cross-option invariant ef_construction >= 2 * m.
    let err = s
        .simple_query("ALTER INDEX opt_hnsw SET (m = 20)")
        .expect_err("ef_construction 32 < 2 * 20 should fail");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "ef_construction must be greater than or equal to 2 * m");
    execute(&mut s, "ALTER INDEX opt_hnsw SET (m = 12, ef_construction = 48)");

    // Invalid CREATE INDEX options rejected with 22023.
    for bad in [
        "CREATE INDEX b1 ON opt_t USING hnsw (emb vector_l2_ops) WITH (m = 1)",
        "CREATE INDEX b2 ON opt_t USING hnsw (emb vector_l2_ops) WITH (m = 101, ef_construction = 300)",
        "CREATE INDEX b3 ON opt_t USING hnsw (emb vector_l2_ops) WITH (ef_construction = 3)",
        "CREATE INDEX b4 ON opt_t USING hnsw (emb vector_l2_ops) WITH (m = 20, ef_construction = 32)",
        "CREATE INDEX b5 ON opt_t USING hnsw (emb vector_l2_ops) WITH (lists = 4)",
        "CREATE INDEX b6 ON opt_t USING ivfflat (emb vector_l2_ops) WITH (lists = 0)",
        "CREATE INDEX b7 ON opt_t USING ivfflat (emb vector_l2_ops) WITH (lists = 32769)",
        "CREATE INDEX b8 ON opt_t USING ivfflat (emb vector_l2_ops) WITH (m = 8)",
    ] {
        let err = s.simple_query(bad).expect_err(&format!("expected error for: {bad}"));
        assert_eq!(err.sqlstate.code(), "22023", "wrong sqlstate for {bad}: {err:?}");
    }

    // pg_am reports hnsw and ivfflat cleanly.
    let ams: Vec<String> = rows(&mut s, "SELECT amname FROM pg_am WHERE amname IN ('hnsw', 'ivfflat') ORDER BY amname")
        .into_iter()
        .filter_map(|r| match r.into_iter().next() {
            Some(Datum::Text(t)) => Some(t),
            _ => None,
        })
        .collect();
    assert_eq!(ams, vec!["hnsw", "ivfflat"]);

    // pg_indexam_has_property / pg_index_has_property / pg_index_column_has_property report vector AM traits (not gist).
    assert_eq!(
        text_val(&mut s, "SELECT pg_indexam_has_property((SELECT oid FROM pg_am WHERE amname = 'hnsw'), 'can_multi_col')::text"),
        "false"
    );
    assert_eq!(
        text_val(&mut s, "SELECT pg_indexam_has_property((SELECT oid FROM pg_am WHERE amname = 'hnsw'), 'can_include')::text"),
        "false"
    );
    assert_eq!(
        text_val(&mut s, "SELECT pg_index_has_property('opt_hnsw'::regclass, 'clusterable')::text"),
        "false"
    );
    assert_eq!(
        text_val(&mut s, "SELECT pg_index_has_property('opt_hnsw'::regclass, 'bitmap_scan')::text"),
        "false"
    );
    assert_eq!(
        text_val(&mut s, "SELECT pg_index_column_has_property('opt_hnsw'::regclass, 1, 'distance_orderable')::text"),
        "true"
    );
    assert_eq!(
        text_val(&mut s, "SELECT pg_index_column_has_property('opt_hnsw'::regclass, 1, 'search_nulls')::text"),
        "false"
    );

    // amvalidate validates pgvector operator classes cleanly.
    assert_eq!(
        text_val(
            &mut s,
            "SELECT amvalidate(oid)::text FROM pg_opclass WHERE opcname = 'vector_l2_ops' AND opcmethod = (SELECT oid FROM pg_am WHERE amname = 'hnsw')"
        ),
        "true"
    );
    assert_eq!(
        text_val(
            &mut s,
            "SELECT amvalidate(oid)::text FROM pg_opclass WHERE opcname = 'vector_cosine_ops' AND opcmethod = (SELECT oid FROM pg_am WHERE amname = 'ivfflat')"
        ),
        "true"
    );

    // pg_relation_size returns realistic positive page-aligned byte sizes for HNSW and IVFFlat indexes.
    let hnsw_sz = match rows(&mut s, "SELECT pg_relation_size('opt_hnsw'::regclass)")[0][0] {
        Datum::Int8(v) => v,
        ref other => panic!("expected int8, got {other:?}"),
    };
    let ivf_sz = match rows(&mut s, "SELECT pg_relation_size('opt_ivf'::regclass)")[0][0] {
        Datum::Int8(v) => v,
        ref other => panic!("expected int8, got {other:?}"),
    };
    assert!(hnsw_sz >= 8192 && hnsw_sz % 8192 == 0, "unexpected hnsw size: {hnsw_sz}");
    assert!(ivf_sz >= 8192 && ivf_sz % 8192 == 0, "unexpected ivfflat size: {ivf_sz}");
}

#[test]
fn hybrid_search_pgvector_fts_and_rrf_score() {
    let (_db, mut s) = setup_db();

    // Direct RRF function checks (1-rank, 2-rank, default k=60, custom k, NULL ranks).
    assert!((f8_val(&mut s, "SELECT rrf_score(1)") - 1.0 / 61.0).abs() < 1e-12);
    assert!((f8_val(&mut s, "SELECT rrf_score(1, 2)") - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
    assert!((f8_val(&mut s, "SELECT rrf_score(1, 2, 10.0)") - (1.0 / 11.0 + 1.0 / 12.0)).abs() < 1e-12);
    assert!((f8_val(&mut s, "SELECT rrf_score(NULL, 2)") - 1.0 / 62.0).abs() < 1e-12);
    assert!((f8_val(&mut s, "SELECT rrf_score(NULL, NULL)") - 0.0).abs() < 1e-12);

    // Hybrid search: pgvector cosine distance + FTS ts_rank fused via Reciprocal Rank Fusion.
    execute(
        &mut s,
        "CREATE TABLE kb (
            id int PRIMARY KEY,
            body text,
            tsv tsvector,
            emb vector(3)
        )",
    );
    execute(
        &mut s,
        "INSERT INTO kb VALUES
            (1, 'postgres vector search with hnsw index', to_tsvector('english', 'postgres vector search with hnsw index'), '[1,0,0]'),
            (2, 'hybrid semantic vector search and full text ranking', to_tsvector('english', 'hybrid semantic vector search and full text ranking'), '[0.95,0.3,0]'),
            (3, 'cats dogs birds pets', to_tsvector('english', 'cats dogs birds pets'), '[0,1,0]'),
            (4, 'postgres transactions and mvcc durability', to_tsvector('english', 'postgres transactions and mvcc durability'), '[0.7,0.7,0]')",
    );
    execute(&mut s, "CREATE INDEX kb_emb_idx ON kb USING hnsw (emb vector_cosine_ops) WITH (m = 8, ef_construction = 32)");

    let fused = ids_from(
        &mut s,
        "WITH vec AS (
            SELECT id, row_number() OVER (ORDER BY emb <=> '[0.98,0.2,0]') AS rnk
            FROM kb
            ORDER BY emb <=> '[0.98,0.2,0]'
            LIMIT 4
        ),
        fts AS (
            SELECT id, row_number() OVER (ORDER BY ts_rank(tsv, plainto_tsquery('english', 'postgres vector search')) DESC) AS rnk
            FROM kb
            WHERE tsv @@ plainto_tsquery('english', 'postgres vector search')
            ORDER BY ts_rank(tsv, plainto_tsquery('english', 'postgres vector search')) DESC
            LIMIT 4
        )
        SELECT coalesce(vec.id, fts.id) AS id
        FROM vec
        FULL OUTER JOIN fts ON vec.id = fts.id
        ORDER BY rrf_score(vec.rnk, fts.rnk) DESC, id ASC
        LIMIT 3",
    );
    assert_eq!(fused.len(), 3);
    assert!(fused[0] == 1 || fused[0] == 2, "top hybrid hit should be doc 1 or 2, got {fused:?}");
    assert!(!fused[..2].contains(&3), "irrelevant doc 3 must not outrank hybrid matches: {fused:?}");
}

#[test]
fn bm25_score_and_hybrid_bm25_hnsw_rrf_search() {
    let (_db, mut s) = setup_db();

    // Default 4-arg call (k1=1.2, b=0.75), 5-arg call, and explicit 6-arg call.
    let avg_exact = f8_val(&mut s, "SELECT bm25_score(to_tsvector('english', 'postgres vector search'), plainto_tsquery('english', 'postgres'), 3, 3.0)");
    assert!((avg_exact - 1.0).abs() < 1e-12, "expected 1.0 at tf=1, dl=avgdl, got {avg_exact}");
    let shorter = f8_val(&mut s, "SELECT bm25_score(to_tsvector('english', 'postgres'), plainto_tsquery('english', 'postgres'), 1, 5.0)");
    let longer = f8_val(&mut s, "SELECT bm25_score(to_tsvector('english', 'postgres'), plainto_tsquery('english', 'postgres'), 10, 5.0)");
    assert!(shorter > longer, "shorter doc ({shorter}) should outscore longer doc ({longer})");
    let b_zero_a = f8_val(&mut s, "SELECT bm25_score(to_tsvector('english', 'postgres'), plainto_tsquery('english', 'postgres'), 1, 5.0, 1.2, 0.0)");
    let b_zero_b = f8_val(&mut s, "SELECT bm25_score(to_tsvector('english', 'postgres'), plainto_tsquery('english', 'postgres'), 50, 5.0, 1.2, 0.0)");
    assert!((b_zero_a - b_zero_b).abs() < 1e-12);
    // Weighted tsvector (A > D).
    let wt_a = f8_val(&mut s, "SELECT bm25_score(setweight(to_tsvector('english', 'postgres'), 'A'), to_tsquery('english', 'postgres'), 1, 1.0)");
    let wt_d = f8_val(&mut s, "SELECT bm25_score(setweight(to_tsvector('english', 'postgres'), 'D'), to_tsquery('english', 'postgres'), 1, 1.0)");
    assert!(wt_a > wt_d, "weight A ({wt_a}) should outscore weight D ({wt_d})");

    // Validation errors -> 22023.
    for bad in [
        "SELECT bm25_score(to_tsvector('english', 'a'), to_tsquery('english', 'a'), 1, 1.0, -0.5, 0.75)",
        "SELECT bm25_score(to_tsvector('english', 'a'), to_tsquery('english', 'a'), 1, 1.0, 1.2, 1.5)",
        "SELECT bm25_score(to_tsvector('english', 'a'), to_tsquery('english', 'a'), 1, 1.0, 1.2, -0.1)",
    ] {
        let err = s.simple_query(bad).expect_err(&format!("expected error for: {bad}"));
        assert_eq!(err.sqlstate.code(), "22023", "wrong sqlstate for {bad}: {err:?}");
    }

    // Hybrid RAG search: BM25 lexical ranking + pgvector HNSW cosine ranking fused via rrf_score.
    execute(
        &mut s,
        "CREATE TABLE rag_docs (
            id int PRIMARY KEY,
            title text,
            body text,
            tsv tsvector,
            doc_len int4,
            emb vector(3)
        )",
    );
    execute(
        &mut s,
        "INSERT INTO rag_docs VALUES
            (1, 'postgres hnsw', 'postgres vector hnsw cosine search engine postgres vector', \
             setweight(to_tsvector('english', 'postgres hnsw'), 'A') || setweight(to_tsvector('english', 'postgres vector hnsw cosine search engine postgres vector'), 'D'), 10, '[0.99,0.1,0]'),
            (2, 'hybrid rag', 'hybrid bm25 vector search with rrf fusion', \
             setweight(to_tsvector('english', 'hybrid rag'), 'A') || setweight(to_tsvector('english', 'hybrid bm25 vector search with rrf fusion'), 'D'), 9, '[0.95,0.3,0]'),
            (3, 'gardening', 'watering tomatoes and pruning roses in spring', \
             setweight(to_tsvector('english', 'gardening'), 'A') || setweight(to_tsvector('english', 'watering tomatoes and pruning roses in spring'), 'D'), 8, '[0,1,0]'),
            (4, 'mvcc storage', 'postgres transactions wal durability and branching', \
             setweight(to_tsvector('english', 'mvcc storage'), 'A') || setweight(to_tsvector('english', 'postgres transactions wal durability and branching'), 'D'), 7, '[0.6,0.8,0]')",
    );
    execute(
        &mut s,
        "CREATE INDEX rag_docs_emb_hnsw ON rag_docs USING hnsw (emb vector_cosine_ops) WITH (m = 8, ef_construction = 32)",
    );

    let fused = ids_from(
        &mut s,
        "WITH stats AS (
            SELECT avg(doc_len)::float8 AS avgdl FROM rag_docs
        ),
        vec AS (
            SELECT id, row_number() OVER (ORDER BY emb <=> '[0.98,0.15,0]') AS rnk
            FROM rag_docs
            ORDER BY emb <=> '[0.98,0.15,0]'
            LIMIT 4
        ),
        bm25 AS (
            SELECT r.id,
                   row_number() OVER (
                       ORDER BY bm25_score(r.tsv, to_tsquery('english', 'postgres | vector | hnsw'), r.doc_len, stats.avgdl) DESC, r.id ASC
                   ) AS rnk
            FROM rag_docs r, stats
            WHERE bm25_score(r.tsv, to_tsquery('english', 'postgres | vector | hnsw'), r.doc_len, stats.avgdl) > 0
            ORDER BY bm25_score(r.tsv, to_tsquery('english', 'postgres | vector | hnsw'), r.doc_len, stats.avgdl) DESC, r.id ASC
            LIMIT 4
        )
        SELECT coalesce(vec.id, bm25.id) AS id
        FROM vec
        FULL OUTER JOIN bm25 ON vec.id = bm25.id
        ORDER BY rrf_score(vec.rnk, bm25.rnk) DESC, id ASC
        LIMIT 3",
    );
    assert_eq!(fused.len(), 3);
    assert_eq!(fused[0], 1, "doc 1 matches both top BM25 and top HNSW cosine: {fused:?}");
    assert!(!fused[..2].contains(&3), "irrelevant doc 3 must not appear in top 2: {fused:?}");
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn rand_f32_unit_range(state: &mut u64) -> f32 {
    let r = (splitmix64(state) >> 40) as f32 / ((1u32 << 24) as f32);
    r * 2.0 - 1.0
}

fn format_vec(v: &[f32]) -> String {
    let mut s = String::with_capacity(v.len() * 10 + 2);
    s.push('[');
    for (i, x) in v.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&format!("{x:.6}"));
    }
    s.push(']');
    s
}

#[test]
fn hnsw_wave20_near_parallel_cosine_reproducer() {
    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE w20 (id int PRIMARY KEY, name text, emb vector(3))");

    // 5 orthogonal target vectors (item-0 has exact distance 0.0 to [0,0,1])
    // and 35 near-parallel noise vectors lying in the z=0 plane.
    for i in 0..40i32 {
        let z = if i < 5 { 1.0 } else { 0.0 };
        let y = 0.1 * ((i % 5) as f64);
        execute(
            &mut s,
            &format!("INSERT INTO w20 VALUES ({i}, 'item-{i}', '[{i},{y:.6},{z:.6}]')"),
        );
    }

    let exact_order: Vec<String> = rows(&mut s, "SELECT name FROM w20 ORDER BY emb <=> '[0,0,1]', id LIMIT 40")
        .into_iter()
        .map(|r| match r.into_iter().next() {
            Some(Datum::Text(t)) => t,
            other => panic!("expected text, got {other:?}"),
        })
        .collect();
    assert_eq!(exact_order[0], "item-0", "seqscan sanity check failed: {exact_order:?}");

    for (m, ef_construction) in [(8, 32), (16, 64)] {
        let idx_name = format!("w20_hnsw_m{m}_ef{ef_construction}");
        execute(
            &mut s,
            &format!(
                "CREATE INDEX {idx_name} ON w20 USING hnsw (emb vector_cosine_ops) \
                 WITH (m = {m}, ef_construction = {ef_construction})"
            ),
        );
        let plan = explain_text(&mut s, "EXPLAIN SELECT name FROM w20 ORDER BY emb <=> '[0,0,1]' LIMIT 10");
        assert!(plan.contains(&format!("Index Scan using {idx_name}")), "expected index scan for {idx_name}:\n{plan}");

        execute(&mut s, "SET hnsw.ef_search = 100");
        execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");

        let got_rows = rows(&mut s, "SELECT name, (emb <=> '[0,0,1]') FROM w20 ORDER BY emb <=> '[0,0,1]' LIMIT 40");
        let got_names: Vec<String> = got_rows
            .iter()
            .map(|r| match &r[0] {
                Datum::Text(t) => t.clone(),
                other => panic!("expected text, got {other:?}"),
            })
            .collect();
        let top_dist = match &got_rows[0][1] {
            Datum::Float8(v) => *v,
            other => panic!("expected float8, got {other:?}"),
        };

        eprintln!(
            "wave20 m={m} ef_c={ef_construction}: returned={}/40 top={} (dist={top_dist:.6})",
            got_names.len(),
            got_names[0]
        );
        assert_eq!(got_names[0], "item-0", "m={m} ef_c={ef_construction}: top neighbor was {}, got {:?}", got_names[0], &got_names[..got_names.len().min(10)]);
        assert!(top_dist.abs() < 1e-9, "m={m} ef_c={ef_construction}: expected dist 0.0, got {top_dist}");
        assert_eq!(got_names.len(), exact_order.len(), "m={m} ef_c={ef_construction}: recall incomplete ({}/40)", got_names.len());
        assert_eq!(
            &got_names[..5],
            &exact_order[..5],
            "m={m} ef_c={ef_construction}: top-5 mismatch: got {:?}, expected {:?}",
            &got_names[..5],
            &exact_order[..5]
        );

        // Exercise DELETE + re-INSERT on target item-0 while keeping index consistent.
        execute(&mut s, "DELETE FROM w20 WHERE id = 0");
        execute(&mut s, "INSERT INTO w20 VALUES (0, 'item-0', '[0,0,1]')");
        let after_reinsert = text_val(&mut s, "SELECT name FROM w20 ORDER BY emb <=> '[0,0,1]' LIMIT 1");
        assert_eq!(after_reinsert, "item-0", "m={m} ef_c={ef_construction}: failed after delete+reinsert");

        execute(&mut s, &format!("DROP INDEX {idx_name}"));
    }
}

#[test]
fn hnsw_1000vec_recall_l2_cosine_ip() {
    use pgarbor_types::contrib::vector::{dense_cosine_distance, dense_dot, dense_l2_squared};
    use std::collections::HashSet;

    let n = 1000usize;
    let dim = 16usize;
    let n_queries = 25usize;
    let k = 10usize;
    let mut rng = 0x1234_5678_9ABC_DEF0u64;

    let data: Vec<Vec<f32>> = (0..n)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();
    let queries: Vec<Vec<f32>> = (0..n_queries)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();

    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE vecs (id int PRIMARY KEY, emb vector(16))");
    // Bulk insert in chunks to keep test runtime fast.
    for chunk_start in (0..n).step_by(50) {
        let chunk_end = (chunk_start + 50).min(n);
        let mut sql = String::from("INSERT INTO vecs VALUES ");
        for (idx, i) in (chunk_start..chunk_end).enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("({i}, '{}')", format_vec(&data[i])));
        }
        execute(&mut s, &sql);
    }

    for (opclass, op, name, dist_fn) in [
        ("vector_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("vector_cosine_ops", "<=>", "cosine", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
        ("vector_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
    ] {
        let idx_name = format!("vecs_hnsw_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx_name} ON vecs USING hnsw (emb {opclass}) WITH (m = 16, ef_construction = 64)"),
        );
        execute(&mut s, "SET hnsw.ef_search = 100");
        execute(&mut s, "SET hnsw.iterative_scan = off");

        let mut total_hits = 0usize;
        for q in &queries {
            let mut truth: Vec<(f64, i32)> = data
                .iter()
                .enumerate()
                .map(|(i, v)| (dist_fn(q, v), i as i32))
                .collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let truth_top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();

            let q_lit = format_vec(q);
            let got = ids_from(
                &mut s,
                &format!("SELECT id FROM vecs ORDER BY emb {op} '{q_lit}' LIMIT {k}"),
            );
            total_hits += got.iter().filter(|id| truth_top.contains(id)).count();
        }
        let recall = total_hits as f64 / ((n_queries * k) as f64);
        eprintln!("hnsw 1000-vec 16-d {opclass} recall@{k} = {recall:.4} ({total_hits}/{})", n_queries * k);
        assert!(recall >= 0.95, "{opclass} recall@{k} too low: {recall:.4}");

        execute(&mut s, &format!("DROP INDEX {idx_name}"));
    }
}

fn format_bit_literal(bytes: &[u8], bit_len: u32) -> String {
    let mut s = String::with_capacity(bit_len as usize);
    for i in 0..bit_len {
        let b = bytes[(i / 8) as usize];
        s.push(if (b & (0x80 >> (i % 8))) != 0 { '1' } else { '0' });
    }
    s
}

#[test]
fn bit_hamming_and_jaccard_hnsw_ivfflat_and_recall() {
    use pgarbor_types::contrib::vector::{bit_hamming_bytes, bit_jaccard_bytes};
    use std::collections::HashSet;

    let (_db, mut s) = setup_db();

    // Non-byte-aligned trailing bits check in shared popcount helpers.
    assert!((bit_hamming_bytes(&[0b1010_1111], &[0b1100_0000], 4) - 2.0).abs() < 1e-12);
    assert!((bit_jaccard_bytes(&[0b1010_1111], &[0b1100_0000], 4) - (2.0 / 3.0)).abs() < 1e-12);
    assert!((bit_jaccard_bytes(&[0b0000_0000], &[0b0000_0000], 8) - 0.0).abs() < 1e-12);

    // Build 256 64-bit random signatures and test HNSW Algorithm 4 recall + IVFFlat + DML + iterative_scan.
    let n = 256usize;
    let bit_len = 64u32;
    let n_queries = 15usize;
    let k = 8usize;
    let mut rng = 0xCAFE_BABE_DEAD_BEEFu64;

    let make_sig = |rng: &mut u64| -> Vec<u8> {
        let mut out = vec![0u8; (bit_len / 8) as usize];
        for b in &mut out {
            *b = (splitmix64(rng) & 0xFF) as u8;
        }
        out
    };

    let data: Vec<Vec<u8>> = (0..n).map(|_| make_sig(&mut rng)).collect();
    let queries: Vec<Vec<u8>> = (0..n_queries).map(|_| make_sig(&mut rng)).collect();

    execute(&mut s, "CREATE TABLE bvecs (id int PRIMARY KEY, cat text, b bit(64))");
    for chunk_start in (0..n).step_by(32) {
        let chunk_end = (chunk_start + 32).min(n);
        let mut sql = String::from("INSERT INTO bvecs VALUES ");
        for (idx, i) in (chunk_start..chunk_end).enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            let cat = if i % 16 == 0 { "rare" } else { "common" };
            sql.push_str(&format!("({i}, '{cat}', B'{}')", format_bit_literal(&data[i], bit_len)));
        }
        execute(&mut s, &sql);
    }

    // 1. HNSW bit_hamming_ops (<~>) and bit_jaccard_ops (<%>).
    for (opclass, op, name, dist_fn) in [
        (
            "bit_hamming_ops",
            "<~>",
            "hamming",
            bit_hamming_bytes as fn(&[u8], &[u8], u32) -> f64,
        ),
        (
            "bit_jaccard_ops",
            "<%>" ,
            "jaccard",
            bit_jaccard_bytes as fn(&[u8], &[u8], u32) -> f64,
        ),
    ] {
        let idx_name = format!("bvecs_hnsw_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx_name} ON bvecs USING hnsw (b {opclass}) WITH (m = 16, ef_construction = 64)"),
        );
        let plan = explain_text(
            &mut s,
            &format!("EXPLAIN SELECT id FROM bvecs ORDER BY b {op} B'{}' LIMIT {k}", format_bit_literal(&queries[0], bit_len)),
        );
        assert!(plan.contains(&format!("Index Scan using {idx_name}")), "expected HNSW scan for {opclass}:\n{plan}");

        // Verify amvalidate passes for bit opclasses.
        assert_eq!(
            text_val(
                &mut s,
                &format!("SELECT amvalidate(oid)::text FROM pg_opclass WHERE opcname = '{opclass}' AND opcmethod = (SELECT oid FROM pg_am WHERE amname = 'hnsw')")
            ),
            "true"
        );

        execute(&mut s, "SET hnsw.ef_search = 80");
        execute(&mut s, "SET hnsw.iterative_scan = off");

        let mut total_hits = 0usize;
        for q in &queries {
            let mut truth: Vec<(f64, i32)> = data
                .iter()
                .enumerate()
                .map(|(i, v)| (dist_fn(q, v, bit_len), i as i32))
                .collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            // Accept ties at the k-th distance boundary.
            let kth_dist = truth[k - 1].0;
            let truth_set: HashSet<i32> = truth
                .iter()
                .filter(|&&(d, _)| d <= kth_dist + 1e-12)
                .map(|&(_, id)| id)
                .collect();

            let q_lit = format_bit_literal(q, bit_len);
            let got = ids_from(
                &mut s,
                &format!("SELECT id FROM bvecs ORDER BY b {op} B'{q_lit}' LIMIT {k}"),
            );
            assert_eq!(got.len(), k);
            total_hits += got.iter().filter(|id| truth_set.contains(id)).count();
        }
        let recall = total_hits as f64 / ((n_queries * k) as f64);
        eprintln!("hnsw bit(64) {opclass} recall@{k} = {recall:.4} ({total_hits}/{})", n_queries * k);
        assert!(recall >= 0.90, "{opclass} recall@{k} too low: {recall:.4}");

        // Filtered iterative_scan on bit HNSW.
        execute(&mut s, "SET hnsw.ef_search = 10");
        execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");
        let q0 = format_bit_literal(&queries[0], bit_len);
        let rare = ids_from(
            &mut s,
            &format!("SELECT id FROM bvecs WHERE cat = 'rare' ORDER BY b {op} B'{q0}' LIMIT 5"),
        );
        assert_eq!(rare.len(), 5, "{opclass} iterative_scan returned {rare:?}");
        assert!(rare.iter().all(|id| id % 16 == 0));

        execute(&mut s, &format!("DROP INDEX {idx_name}"));
    }

    // 2. IVFFlat bit_hamming_ops & bit_jaccard_ops + DML maintenance.
    for (opclass, op, name) in [
        ("bit_hamming_ops", "<~>", "hamming"),
        ("bit_jaccard_ops", "<%>", "jaccard"),
    ] {
        let idx_name = format!("bvecs_ivf_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx_name} ON bvecs USING ivfflat (b {opclass}) WITH (lists = 4)"),
        );
        let plan = explain_text(
            &mut s,
            &format!("EXPLAIN SELECT id FROM bvecs ORDER BY b {op} B'{}' LIMIT 3", format_bit_literal(&data[0], bit_len)),
        );
        assert!(plan.contains(&format!("Index Scan using {idx_name}")), "expected IVFFlat scan for {opclass}:\n{plan}");

        execute(&mut s, "SET ivfflat.probes = 4");
        let exact_lit = format_bit_literal(&data[0], bit_len);
        let top = ids_from(&mut s, &format!("SELECT id FROM bvecs ORDER BY b {op} B'{exact_lit}' LIMIT 1"));
        assert_eq!(top, vec![0]);

        // Verify DELETE + INSERT maintenance.
        let new_sig = format_bit_literal(&data[0], bit_len);
        execute(&mut s, "DELETE FROM bvecs WHERE id = 0");
        execute(&mut s, &format!("INSERT INTO bvecs VALUES (900, 'rare', B'{new_sig}')"));
        let after = ids_from(&mut s, &format!("SELECT id FROM bvecs ORDER BY b {op} B'{exact_lit}' LIMIT 1"));
        assert_eq!(after, vec![900]);
        execute(&mut s, "DELETE FROM bvecs WHERE id = 900");
        execute(&mut s, &format!("INSERT INTO bvecs VALUES (0, 'rare', B'{exact_lit}')"));

        execute(&mut s, &format!("DROP INDEX {idx_name}"));
    }

    // 3. Non-byte-aligned bit(13) HNSW & all-zeros Jaccard edge case.
    execute(&mut s, "CREATE TABLE b13 (id int PRIMARY KEY, b bit(13))");
    execute(
        &mut s,
        "INSERT INTO b13 VALUES (1, B'0000000000000'), (2, B'1111111111111'), (3, B'1010101010101'), (4, B'1010101010100')",
    );
    execute(&mut s, "CREATE INDEX b13_hnsw_h ON b13 USING hnsw (b bit_hamming_ops) WITH (m = 4, ef_construction = 16)");
    execute(&mut s, "CREATE INDEX b13_hnsw_j ON b13 USING hnsw (b bit_jaccard_ops) WITH (m = 4, ef_construction = 16)");
    assert_eq!(ids_from(&mut s, "SELECT id FROM b13 ORDER BY b <~> B'1010101010101' LIMIT 2"), vec![3, 4]);
    assert_eq!(ids_from(&mut s, "SELECT id FROM b13 ORDER BY b <%> B'0000000000000' LIMIT 1"), vec![1]);
    assert!((f8_val(&mut s, "SELECT b <%> B'0000000000000' FROM b13 WHERE id = 1") - 0.0).abs() < 1e-12);
}

#[test]
fn bit_expression_index_and_halfvec_sparsevec_indexes() {
    let (_db, mut s) = setup_db();

    // 1. halfvec HNSW & IVFFlat (l2, cosine, ip, l1).
    execute(&mut s, "CREATE TABLE hvecs (id int PRIMARY KEY, h halfvec(4))");
    for i in 0..40i32 {
        let a = (i as f64) * 0.1;
        execute(&mut s, &format!("INSERT INTO hvecs VALUES ({i}, '[{:.4},{:.4},0.1,0]')", a.cos(), a.sin()));
    }
    execute(&mut s, "CREATE INDEX hv_hnsw_l2 ON hvecs USING hnsw (h halfvec_l2_ops) WITH (m = 8, ef_construction = 32)");
    execute(&mut s, "CREATE INDEX hv_hnsw_cos ON hvecs USING hnsw (h halfvec_cosine_ops) WITH (m = 8, ef_construction = 32)");
    execute(&mut s, "CREATE INDEX hv_ivf_l2 ON hvecs USING ivfflat (h halfvec_l2_ops) WITH (lists = 4)");
    execute(&mut s, "CREATE INDEX hv_ivf_cos ON hvecs USING ivfflat (h halfvec_cosine_ops) WITH (lists = 4)");
    execute(&mut s, "SET hnsw.ef_search = 64");
    execute(&mut s, "SET ivfflat.probes = 4");
    let hv_plan = explain_text(&mut s, "EXPLAIN SELECT id FROM hvecs ORDER BY h <=> '[1,0,0.1,0]'::halfvec LIMIT 3");
    assert!(hv_plan.contains("Index Scan using hv_hnsw_cos"), "expected halfvec cosine HNSW:\n{hv_plan}");
    assert_eq!(ids_from(&mut s, "SELECT id FROM hvecs ORDER BY h <=> '[1,0,0.1,0]'::halfvec LIMIT 1"), vec![0]);
    assert_eq!(ids_from(&mut s, "SELECT id FROM hvecs ORDER BY h <-> '[1,0,0.1,0]'::halfvec LIMIT 1"), vec![0]);

    // 2. sparsevec HNSW & IVFFlat (l2, cosine).
    execute(&mut s, "CREATE TABLE svecs (id int PRIMARY KEY, sv sparsevec(8))");
    execute(
        &mut s,
        "INSERT INTO svecs VALUES \
            (1, '{1:1,2:0.5}/8'), \
            (2, '{1:0.9,2:0.6}/8'), \
            (3, '{5:1,6:1}/8'), \
            (4, '{7:2}/8'), \
            (5, '{1:0.2,8:1}/8')",
    );
    execute(&mut s, "CREATE INDEX sv_hnsw_l2 ON svecs USING hnsw (sv sparsevec_l2_ops) WITH (m = 4, ef_construction = 16)");
    execute(&mut s, "CREATE INDEX sv_hnsw_cos ON svecs USING hnsw (sv sparsevec_cosine_ops) WITH (m = 4, ef_construction = 16)");
    execute(&mut s, "CREATE INDEX sv_ivf_l2 ON svecs USING ivfflat (sv sparsevec_l2_ops) WITH (lists = 2)");
    execute(&mut s, "CREATE INDEX sv_ivf_cos ON svecs USING ivfflat (sv sparsevec_cosine_ops) WITH (lists = 2)");
    let sv_plan = explain_text(&mut s, "EXPLAIN SELECT id FROM svecs ORDER BY sv <=> '{1:1,2:0.5}/8'::sparsevec LIMIT 2");
    assert!(sv_plan.contains("Index Scan using sv_hnsw_cos"), "expected sparsevec cosine HNSW:\n{sv_plan}");
    assert_eq!(ids_from(&mut s, "SELECT id FROM svecs ORDER BY sv <=> '{1:1,2:0.5}/8'::sparsevec LIMIT 2"), vec![1, 2]);
    assert_eq!(ids_from(&mut s, "SELECT id FROM svecs ORDER BY sv <-> '{1:1,2:0.5}/8'::sparsevec LIMIT 2"), vec![1, 2]);

    // 3. Expression index on binary_quantize(embedding)::bit(64) using bit_hamming_ops.
    execute(&mut s, "CREATE TABLE bq_docs (id int PRIMARY KEY, embedding vector(64))");
    let mut rng = 0x9988_7766_5544_3322u64;
    for i in 0..32i32 {
        let v: Vec<f32> = (0..64).map(|_| rand_f32_unit_range(&mut rng)).collect();
        execute(&mut s, &format!("INSERT INTO bq_docs VALUES ({i}, '{}')", format_vec(&v)));
    }
    execute(
        &mut s,
        "CREATE INDEX bq_docs_hnsw ON bq_docs USING hnsw ((binary_quantize(embedding)::bit(64)) bit_hamming_ops) WITH (m = 8, ef_construction = 32)",
    );
    let q_lit = text_val(&mut s, "SELECT (binary_quantize(embedding)::bit(64))::text FROM bq_docs WHERE id = 7");
    let bq_plan = explain_text(
        &mut s,
        &format!("EXPLAIN SELECT id FROM bq_docs ORDER BY (binary_quantize(embedding)::bit(64)) <~> B'{q_lit}' LIMIT 1"),
    );
    assert!(
        bq_plan.contains("Index Scan using bq_docs_hnsw"),
        "expected expression HNSW scan on binary_quantize(embedding)::bit(64):\n{bq_plan}"
    );
    assert_eq!(
        ids_from(
            &mut s,
            &format!("SELECT id FROM bq_docs ORDER BY (binary_quantize(embedding)::bit(64)) <~> B'{q_lit}' LIMIT 1")
        ),
        vec![7]
    );
}

#[test]
fn pg_jsonschema_validation_drafts_and_check_constraint() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main", "postgres");
    execute(&mut s, "CREATE EXTENSION pg_jsonschema");
    assert_eq!(
        text_val(&mut s, "SELECT extversion FROM pg_extension WHERE extname = 'pg_jsonschema'"),
        "0.3.3"
    );

    let b = |s: &mut Session, sql: &str| -> bool {
        match rows(s, sql).into_iter().next().and_then(|r| r.into_iter().next()) {
            Some(Datum::Bool(v)) => v,
            other => panic!("expected bool, got {other:?} for: {sql}"),
        }
    };

    // Boolean schemas & jsonschema_is_valid.
    assert!(b(&mut s, "SELECT json_matches_schema('true', '\"anything\"')"));
    assert!(!b(&mut s, "SELECT json_matches_schema('false', '123')"));
    assert!(b(&mut s, "SELECT jsonschema_is_valid('{\"type\":\"object\"}')"));
    assert!(!b(&mut s, "SELECT jsonschema_is_valid('123')"));

    // Type (single + union), integer accepts 1.0, rejects 1.5 and true.
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"type\":\"integer\"}', '1.0'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"type\":\"integer\"}', '1.5'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"type\":\"integer\"}', 'true'::jsonb)"));
    assert!(b(&mut s, "SELECT json_matches_schema('{\"type\":[\"string\",\"null\"]}', 'null')"));
    assert!(!b(&mut s, "SELECT json_matches_schema('{\"type\":[\"string\",\"null\"]}', '42')"));

    // Numeric: Draft 4 boolean exclusiveMinimum/Maximum + Draft 7/2020-12 numeric form + exact multipleOf.
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"minimum\":5,\"exclusiveMinimum\":true}', '5'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"minimum\":5,\"exclusiveMinimum\":true}', '5.1'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"maximum\":10,\"exclusiveMaximum\":true}', '10'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"exclusiveMinimum\":5,\"exclusiveMaximum\":10}', '7'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"exclusiveMinimum\":5,\"exclusiveMaximum\":10}', '5'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"multipleOf\":0.1}', '0.3'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"multipleOf\":0.2}', '0.3'::jsonb)"));

    // String: minLength/maxLength (Unicode code points) + unanchored pattern.
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"minLength\":2,\"maxLength\":3}', '\"hé\"'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"minLength\":3}', '\"hé\"'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"pattern\":\"^[a-z]+@[a-z]+\\\\.[a-z]+$\"}', '\"a@b.co\"'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"pattern\":\"^[a-z]+@[a-z]+\\\\.[a-z]+$\"}', '\"nope\"'::jsonb)"));

    // Arrays: Draft 2020-12 prefixItems + items, Draft 7 tuple items + additionalItems, min/max/uniqueItems.
    let s2020 = r#"{"type":"array","prefixItems":[{"type":"string"},{"type":"integer"}],"items":{"type":"boolean"}}"#;
    assert!(b(&mut s, &format!("SELECT jsonb_matches_schema('{s2020}', '[\"ok\", 1, true, false]'::jsonb)")));
    assert!(!b(&mut s, &format!("SELECT jsonb_matches_schema('{s2020}', '[\"ok\", 1, \"no\"]'::jsonb)")));

    let s7_tuple = r#"{"items":[{"type":"integer"},{"type":"string"}],"additionalItems":false}"#;
    assert!(b(&mut s, &format!("SELECT jsonb_matches_schema('{s7_tuple}', '[1, \"a\"]'::jsonb)")));
    assert!(!b(&mut s, &format!("SELECT jsonb_matches_schema('{s7_tuple}', '[1, \"a\", 3]'::jsonb)")));

    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"minItems\":2,\"maxItems\":3,\"uniqueItems\":true}', '[1,2]'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"uniqueItems\":true}', '[1,1.0]'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"minItems\":2}', '[1]'::jsonb)"));

    // Objects: properties, required, additionalProperties (bool & schema).
    let obj_s = r#"{"type":"object","required":["name"],"properties":{"name":{"type":"string"},"age":{"type":"integer","minimum":0}},"additionalProperties":false}"#;
    assert!(b(&mut s, &format!("SELECT jsonb_matches_schema('{obj_s}', '{{\"name\":\"Ada\",\"age\":30}}'::jsonb)")));
    assert!(!b(&mut s, &format!("SELECT jsonb_matches_schema('{obj_s}', '{{\"age\":30}}'::jsonb)")));
    assert!(!b(&mut s, &format!("SELECT jsonb_matches_schema('{obj_s}', '{{\"name\":\"Ada\",\"extra\":1}}'::jsonb)")));

    // enum, const, allOf, anyOf, oneOf, not.
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"enum\":[\"a\",1,null]}', '1.0'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"const\":{\"a\":1,\"b\":2}}', '{\"b\":2,\"a\":1}'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"allOf\":[{\"minimum\":1},{\"maximum\":5}]}', '3'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"anyOf\":[{\"type\":\"string\"},{\"type\":\"integer\"}]}', '5'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"oneOf\":[{\"multipleOf\":3},{\"multipleOf\":5}]}', '9'::jsonb)"));
    assert!(!b(&mut s, "SELECT jsonb_matches_schema('{\"oneOf\":[{\"multipleOf\":3},{\"multipleOf\":5}]}', '15'::jsonb)"));
    assert!(b(&mut s, "SELECT jsonb_matches_schema('{\"not\":{\"type\":\"string\"}}', '42'::jsonb)"));

    // $defs / definitions + local JSON-pointer $ref (with recursion depth limit).
    let ref_s = r##"{"$defs":{"posInt":{"type":"integer","minimum":1}},"type":"object","properties":{"n":{"$ref":"#/$defs/posInt","maximum":10}}}"##;
    assert!(b(&mut s, &format!("SELECT jsonb_matches_schema('{ref_s}', '{{\"n\":5}}'::jsonb)")));
    assert!(!b(&mut s, &format!("SELECT jsonb_matches_schema('{ref_s}', '{{\"n\":15}}'::jsonb)")));
    assert!(!b(&mut s, &format!("SELECT jsonb_matches_schema('{ref_s}', '{{\"n\":0}}'::jsonb)")));

    let def_s = r##"{"definitions":{"tag":{"type":"string","minLength":1}},"type":"array","items":{"$ref":"#/definitions/tag"}}"##;
    assert!(b(&mut s, &format!("SELECT json_matches_schema('{def_s}', '[\"rust\",\"pg\"]')")));
    assert!(!b(&mut s, &format!("SELECT json_matches_schema('{def_s}', '[\"rust\",\"\"]')")));

    // Infinite self-reference hits recursion guard cleanly (22023), never overflows stack.
    let err = s
        .simple_query("SELECT jsonb_matches_schema('{\"$ref\":\"#\"}'::json, '{}'::jsonb)")
        .expect_err("self-recursive $ref must error cleanly");
    assert_eq!(err.sqlstate.code(), "22023");

    // CHECK constraint enforcement with jsonb_matches_schema.
    execute(
        &mut s,
        r#"CREATE TABLE customers (
            id int PRIMARY KEY,
            metadata jsonb NOT NULL CHECK (
                jsonb_matches_schema(
                    '{"type":"object","required":["email"],"properties":{"email":{"type":"string","pattern":"@"},"tier":{"enum":["free","pro"]}},"additionalProperties":false}',
                    metadata
                )
            )
        )"#,
    );
    execute(&mut s, r#"INSERT INTO customers VALUES (1, '{"email":"a@b.com","tier":"pro"}')"#);
    let chk_err = s
        .simple_query(r#"INSERT INTO customers VALUES (2, '{"email":"bad","tier":"gold"}')"#)
        .expect_err("invalid metadata must violate CHECK constraint");
    assert_eq!(chk_err.sqlstate.code(), "23514");
    let extra_err = s
        .simple_query(r#"INSERT INTO customers VALUES (3, '{"email":"a@b.com","nope":1}')"#)
        .expect_err("additionalProperties=false must violate CHECK constraint");
    assert_eq!(extra_err.sqlstate.code(), "23514");
    assert_eq!(i4_val(&mut s, "SELECT count(*)::int FROM customers"), 1);
}

#[test]
fn hnsw_bulk_build_all_kinds_dml_and_branch() {
    use pgarbor_types::contrib::vector::{bit_hamming_bytes, bit_jaccard_bytes, dense_cosine_distance, dense_l2_squared};
    use std::collections::HashSet;

    let (db, mut s) = setup_db();
    let mut rng = 0xA1B2_C3D4_E5F6_0718u64;

    // 1. vector (cosine)
    let n = 128usize;
    let dim = 16usize;
    let k = 8usize;
    let vec_data: Vec<Vec<f32>> = (0..n)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();
    let vec_q: Vec<f32> = (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect();

    execute(&mut s, "CREATE TABLE bulk_v (id int PRIMARY KEY, emb vector(16))");
    for chunk_start in (0..n).step_by(32) {
        let mut sql = String::from("INSERT INTO bulk_v VALUES ");
        for (idx, i) in (chunk_start..(chunk_start + 32).min(n)).enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("({i}, '{}')", format_vec(&vec_data[i])));
        }
        execute(&mut s, &sql);
    }
    execute(&mut s, "CREATE INDEX bulk_v_hnsw ON bulk_v USING hnsw (emb vector_cosine_ops) WITH (m = 16, ef_construction = 64)");
    execute(&mut s, "SET hnsw.ef_search = 80");
    let mut truth_v: Vec<(f64, i32)> = vec_data
        .iter()
        .enumerate()
        .map(|(i, v)| (dense_cosine_distance(&vec_q, v), i as i32))
        .collect();
    truth_v.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let top_v: HashSet<i32> = truth_v.iter().take(k).map(|&(_, id)| id).collect();
    let got_v = ids_from(&mut s, &format!("SELECT id FROM bulk_v ORDER BY emb <=> '{}' LIMIT {k}", format_vec(&vec_q)));
    let hits_v = got_v.iter().filter(|id| top_v.contains(id)).count();
    assert!(hits_v >= k - 1, "bulk vector cosine recall too low: {hits_v}/{k} ({got_v:?})");

    // 2. halfvec (l2)
    execute(&mut s, "CREATE TABLE bulk_h (id int PRIMARY KEY, emb halfvec(16))");
    for chunk_start in (0..n).step_by(32) {
        let mut sql = String::from("INSERT INTO bulk_h VALUES ");
        for (idx, i) in (chunk_start..(chunk_start + 32).min(n)).enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("({i}, '{}')", format_vec(&vec_data[i])));
        }
        execute(&mut s, &sql);
    }
    execute(&mut s, "CREATE INDEX bulk_h_hnsw ON bulk_h USING hnsw (emb halfvec_l2_ops) WITH (m = 16, ef_construction = 64)");
    let mut truth_h: Vec<(f64, i32)> = vec_data
        .iter()
        .enumerate()
        .map(|(i, v)| (dense_l2_squared(&vec_q, v), i as i32))
        .collect();
    truth_h.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let top_h: HashSet<i32> = truth_h.iter().take(k).map(|&(_, id)| id).collect();
    let got_h = ids_from(&mut s, &format!("SELECT id FROM bulk_h ORDER BY emb <-> '{}'::halfvec LIMIT {k}", format_vec(&vec_q)));
    let hits_h = got_h.iter().filter(|id| top_h.contains(id)).count();
    assert!(hits_h >= k - 1, "bulk halfvec l2 recall too low: {hits_h}/{k} ({got_h:?})");

    // 3. sparsevec (l2)
    execute(&mut s, "CREATE TABLE bulk_s (id int PRIMARY KEY, emb sparsevec(16))");
    for i in 0..48i32 {
        let a = ((i % 16) + 1) as usize;
        let b = (((i * 3) % 16) + 1) as usize;
        let lit = if a == b {
            format!("{{{a}:{:.3}}}/16", 1.0 + (i as f32) * 0.05)
        } else {
            format!("{{{a}:1,{b}:{:.3}}}/16", 0.5 + (i as f32) * 0.02)
        };
        execute(&mut s, &format!("INSERT INTO bulk_s VALUES ({i}, '{lit}')"));
    }
    execute(&mut s, "CREATE INDEX bulk_s_hnsw ON bulk_s USING hnsw (emb sparsevec_l2_ops) WITH (m = 8, ef_construction = 32)");
    let got_s = ids_from(&mut s, "SELECT id FROM bulk_s ORDER BY emb <-> '{1:1}/16'::sparsevec LIMIT 1").into_iter().next();
    assert_eq!(got_s, Some(0), "sparsevec bulk exact hit should be id 0");

    // 4. bit (bit_hamming_ops & bit_jaccard_ops)
    let bit_len = 64u32;
    let bit_data: Vec<Vec<u8>> = (0..n)
        .map(|_| (0..(bit_len / 8)).map(|_| (splitmix64(&mut rng) & 0xFF) as u8).collect())
        .collect();
    let bit_q: Vec<u8> = (0..(bit_len / 8)).map(|_| (splitmix64(&mut rng) & 0xFF) as u8).collect();
    let bit_q_lit = format_bit_literal(&bit_q, bit_len);

    execute(&mut s, "CREATE TABLE bulk_b (id int PRIMARY KEY, b bit(64))");
    for chunk_start in (0..n).step_by(32) {
        let mut sql = String::from("INSERT INTO bulk_b VALUES ");
        for (idx, i) in (chunk_start..(chunk_start + 32).min(n)).enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("({i}, B'{}')", format_bit_literal(&bit_data[i], bit_len)));
        }
        execute(&mut s, &sql);
    }
    execute(&mut s, "CREATE INDEX bulk_b_ham ON bulk_b USING hnsw (b bit_hamming_ops) WITH (m = 16, ef_construction = 64)");
    execute(&mut s, "CREATE INDEX bulk_b_jac ON bulk_b USING hnsw (b bit_jaccard_ops) WITH (m = 16, ef_construction = 64)");
    for (op, name, dist_fn) in [
        ("<~>", "hamming", bit_hamming_bytes as fn(&[u8], &[u8], u32) -> f64),
        ("<%>", "jaccard", bit_jaccard_bytes as fn(&[u8], &[u8], u32) -> f64),
    ] {
        let mut truth: Vec<(f64, i32)> = bit_data
            .iter()
            .enumerate()
            .map(|(i, v)| (dist_fn(&bit_q, v, bit_len), i as i32))
            .collect();
        truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let kth = truth[k - 1].0;
        let truth_set: HashSet<i32> = truth
            .iter()
            .filter(|&&(d, _)| d <= kth + 1e-12)
            .map(|&(_, id)| id)
            .collect();
        let got = ids_from(&mut s, &format!("SELECT id FROM bulk_b ORDER BY b {op} B'{bit_q_lit}' LIMIT {k}"));
        let hits = got.iter().filter(|id| truth_set.contains(id)).count();
        assert!(hits >= k - 1, "bulk bit {name} recall too low: {hits}/{k}");
    }

    // 5. Incremental INSERT / UPDATE / DELETE + REINDEX + CoW branching after bulk build.
    let q_lit = format_vec(&vec_q);
    let far_lit = format_vec(&vec![0.0; dim]);
    let target_id = truth_v[0].1;

    db.create_branch("bulk_child", "main").expect("create branch");
    let mut child = session(&db, "bulk_child", "postgres");
    execute(&mut child, "SET hnsw.ef_search = 80");

    // Mutate child: delete target, insert exact match 900, update another row to exact query on bit table.
    execute(&mut child, &format!("DELETE FROM bulk_v WHERE id = {target_id}"));
    execute(&mut child, &format!("INSERT INTO bulk_v VALUES (900, '{q_lit}')"));
    execute(&mut child, &format!("UPDATE bulk_v SET emb = '{far_lit}' WHERE id = {}", truth_v[1].1));
    execute(&mut child, &format!("DELETE FROM bulk_b WHERE id = 0"));
    execute(&mut child, &format!("INSERT INTO bulk_b VALUES (901, B'{bit_q_lit}')"));

    let child_v_top = ids_from(&mut child, &format!("SELECT id FROM bulk_v ORDER BY emb <=> '{q_lit}' LIMIT 3"));
    assert_eq!(child_v_top[0], 900);
    assert!(!child_v_top.contains(&target_id));

    let child_b_top = ids_from(&mut child, &format!("SELECT id FROM bulk_b ORDER BY b <~> B'{bit_q_lit}' LIMIT 1"));
    assert_eq!(child_b_top, vec![901]);

    // Main branch remains completely isolated.
    let main_v_top = ids_from(&mut s, &format!("SELECT id FROM bulk_v ORDER BY emb <=> '{q_lit}' LIMIT 3"));
    assert_eq!(main_v_top[0], target_id);
    assert!(!main_v_top.contains(&900));

    // REINDEX exercises the bulk in-memory builder on an existing index.
    execute(&mut s, "REINDEX INDEX bulk_v_hnsw");
    let after_reindex = ids_from(&mut s, &format!("SELECT id FROM bulk_v ORDER BY emb <=> '{q_lit}' LIMIT 3"));
    assert_eq!(after_reindex[0], target_id);
}

#[test]
#[ignore]
fn bench_hnsw_2000vec_64d() {
    use pgarbor_types::contrib::vector::dense_cosine_distance;
    use std::collections::HashSet;
    use std::time::Instant;

    let n = 2000usize;
    let dim = 64usize;
    let n_queries = 50usize;
    let k = 10usize;
    let mut rng = 0xDEAD_BEEF_CAFE_BABEu64;

    let data: Vec<Vec<f32>> = (0..n)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();
    let queries: Vec<Vec<f32>> = (0..n_queries)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();

    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE bench_v (id int PRIMARY KEY, emb vector(64))");
    for chunk_start in (0..n).step_by(50) {
        let chunk_end = (chunk_start + 50).min(n);
        let mut sql = String::from("INSERT INTO bench_v VALUES ");
        for (idx, i) in (chunk_start..chunk_end).enumerate() {
            if idx > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("({i}, '{}')", format_vec(&data[i])));
        }
        execute(&mut s, &sql);
    }

    let t_build = Instant::now();
    execute(
        &mut s,
        "CREATE INDEX bench_v_hnsw ON bench_v USING hnsw (emb vector_cosine_ops) WITH (m = 16, ef_construction = 64)",
    );
    let build_ms = t_build.elapsed().as_secs_f64() * 1000.0;

    execute(&mut s, "SET hnsw.ef_search = 100");
    execute(&mut s, "SET hnsw.iterative_scan = off");

    let q_sqls: Vec<String> = queries
        .iter()
        .map(|q| format!("SELECT id FROM bench_v ORDER BY emb <=> '{}' LIMIT {k}", format_vec(q)))
        .collect();

    let mut total_hits = 0usize;
    let mut all_got = Vec::with_capacity(n_queries);
    let t_cold = Instant::now();
    all_got.push(ids_from(&mut s, &q_sqls[0]));
    let cold_ms = t_cold.elapsed().as_secs_f64() * 1000.0;
    let t_warm = Instant::now();
    for sql in &q_sqls[1..] {
        all_got.push(ids_from(&mut s, sql));
    }
    let warm_total_ms = t_warm.elapsed().as_secs_f64() * 1000.0;
    let warm_avg_ms = warm_total_ms / ((n_queries - 1) as f64);
    let search_total_ms = cold_ms + warm_total_ms;
    let search_avg_ms = search_total_ms / (n_queries as f64);

    // Measure warm plan-cached latency (repeat the same 50 queries at ef_s=100, then ef_s=40).
    let t_warm_ef100 = Instant::now();
    for sql in &q_sqls {
        let _ = ids_from(&mut s, sql);
    }
    let warm_ef100_avg_ms = t_warm_ef100.elapsed().as_secs_f64() * 1000.0 / (n_queries as f64);

    execute(&mut s, "SET hnsw.ef_search = 40");
    let t_ef40 = Instant::now();
    for sql in &q_sqls {
        let _ = ids_from(&mut s, sql);
    }
    let ef40_avg_ms = t_ef40.elapsed().as_secs_f64() * 1000.0 / (n_queries as f64);

    for (q, got) in queries.iter().zip(all_got.iter()) {
        let mut truth: Vec<(f64, i32)> = data
            .iter()
            .enumerate()
            .map(|(i, v)| (dense_cosine_distance(q, v), i as i32))
            .collect();
        truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let truth_top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
        total_hits += got.iter().filter(|id| truth_top.contains(id)).count();
    }
    let recall = total_hits as f64 / ((n_queries * k) as f64);
    eprintln!(
        "BENCH HNSW 2000x64d cosine (m=16, ef_c=64, ef_s=100): build={build_ms:.2} ms, \
         search_avg={search_avg_ms:.3} ms/q (cold={cold_ms:.3} ms, warm_uncached_sql={warm_avg_ms:.3} ms/q, \
         warm_ef100={warm_ef100_avg_ms:.3} ms/q, warm_ef40={ef40_avg_ms:.3} ms/q), \
         total={search_total_ms:.2} ms for {n_queries}q, recall@{k}={recall:.4} ({total_hits}/{})",
        n_queries * k
    );
    assert!(recall >= 0.99, "2000x64d cosine recall@{k} dropped below 0.99: {recall:.4}");
}

#[test]
fn hnsw_cache_invalidation_isolation_and_all_metrics() {
    use pgarbor_types::contrib::vector::{
        bit_hamming_bytes, bit_jaccard_bytes, dense_cosine_distance, dense_dot, dense_l2_squared,
    };
    use std::collections::HashSet;

    // 1. Cross-Database isolation: two separate in-memory DBs with identical DDL/OIDs.
    let (db_a, mut sa) = setup_db();
    let (db_b, mut sb) = setup_db();
    for s in [&mut sa, &mut sb] {
        execute(s, "CREATE TABLE iso (id int PRIMARY KEY, emb vector(4))");
    }
    execute(&mut sa, "INSERT INTO iso VALUES (1, '[1,0,0,0]'), (2, '[0,1,0,0]'), (3, '[0,0,1,0]')");
    execute(&mut sb, "INSERT INTO iso VALUES (10, '[0,0,1,0]'), (20, '[0,1,0,0]'), (30, '[1,0,0,0]')");
    for s in [&mut sa, &mut sb] {
        execute(s, "CREATE INDEX iso_hnsw ON iso USING hnsw (emb vector_cosine_ops) WITH (m = 4, ef_construction = 16)");
        execute(s, "SET hnsw.ef_search = 16");
    }
    assert_eq!(ids_from(&mut sa, "SELECT id FROM iso ORDER BY emb <=> '[1,0,0,0]' LIMIT 1"), vec![1]);
    assert_eq!(ids_from(&mut sb, "SELECT id FROM iso ORDER BY emb <=> '[1,0,0,0]' LIMIT 1"), vec![30]);
    // Repeat hits on both DBs remain isolated.
    assert_eq!(ids_from(&mut sa, "SELECT id FROM iso ORDER BY emb <=> '[1,0,0,0]' LIMIT 1"), vec![1]);
    assert_eq!(ids_from(&mut sb, "SELECT id FROM iso ORDER BY emb <=> '[1,0,0,0]' LIMIT 1"), vec![30]);
    drop(db_b);
    let _ = db_a;

    // 2. Uncommitted DML, ROLLBACK, SAVEPOINT / ROLLBACK TO, COMMIT, REINDEX, SERIALIZABLE.
    let (db, mut s) = setup_db();
    execute(&mut s, "CREATE TABLE inv (id int PRIMARY KEY, emb vector(3))");
    execute(&mut s, "INSERT INTO inv VALUES (1, '[1,0,0]'), (2, '[0,1,0]'), (3, '[0,0,1]')");
    execute(&mut s, "CREATE INDEX inv_hnsw ON inv USING hnsw (emb vector_cosine_ops) WITH (m = 4, ef_construction = 16)");
    execute(&mut s, "SET hnsw.ef_search = 16");

    // Warm the cache on committed snapshot.
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![1]);
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![1]);

    // Uncommitted DELETE + INSERT seen immediately, reverted on ROLLBACK.
    execute(&mut s, "BEGIN");
    execute(&mut s, "DELETE FROM inv WHERE id = 1");
    execute(&mut s, "INSERT INTO inv VALUES (99, '[1,0,0]')");
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![99]);
    execute(&mut s, "ROLLBACK");
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![1]);

    // SAVEPOINT + ROLLBACK TO.
    execute(&mut s, "BEGIN");
    execute(&mut s, "INSERT INTO inv VALUES (50, '[0.99,0.1,0]')");
    execute(&mut s, "SAVEPOINT sp1");
    execute(&mut s, "DELETE FROM inv WHERE id = 1");
    execute(&mut s, "INSERT INTO inv VALUES (77, '[1,0,0]')");
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![77]);
    execute(&mut s, "ROLLBACK TO SAVEPOINT sp1");
    let after_sp = ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 2");
    assert_eq!(after_sp, vec![1, 50]);
    execute(&mut s, "COMMIT");
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 2"), vec![1, 50]);

    // SERIALIZABLE isolation bypasses cache cleanly.
    execute(&mut s, "BEGIN TRANSACTION ISOLATION LEVEL SERIALIZABLE");
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 2"), vec![1, 50]);
    execute(&mut s, "COMMIT");

    // Branch isolation with warm cache on both branches.
    db.create_branch("cache_child", "main").expect("create branch");
    let mut child = session(&db, "cache_child", "postgres");
    execute(&mut child, "SET hnsw.ef_search = 16");
    assert_eq!(ids_from(&mut child, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![1]);
    execute(&mut child, "DELETE FROM inv WHERE id = 1");
    execute(&mut child, "INSERT INTO inv VALUES (888, '[1,0,0]')");
    assert_eq!(ids_from(&mut child, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![888]);
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 1"), vec![1]);

    // REINDEX preserves exact search results.
    execute(&mut s, "REINDEX INDEX inv_hnsw");
    assert_eq!(ids_from(&mut s, "SELECT id FROM inv ORDER BY emb <=> '[1,0,0]' LIMIT 2"), vec![1, 50]);

    // 3. Cached recall@10 across l2, cosine, ip, hamming, jaccard.
    let n = 200usize;
    let dim = 16usize;
    let k = 10usize;
    let n_q = 10usize;
    let mut rng = 0x55AA_33CC_11EE_7799u64;
    let data: Vec<Vec<f32>> = (0..n).map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect()).collect();
    let queries: Vec<Vec<f32>> = (0..n_q).map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect()).collect();

    execute(&mut s, "CREATE TABLE mvec (id int PRIMARY KEY, emb vector(16))");
    for start in (0..n).step_by(50) {
        let mut sql = String::from("INSERT INTO mvec VALUES ");
        for (j, i) in (start..(start + 50).min(n)).enumerate() {
            if j > 0 { sql.push(','); }
            sql.push_str(&format!("({i}, '{}')", format_vec(&data[i])));
        }
        execute(&mut s, &sql);
    }
    execute(&mut s, "SET hnsw.ef_search = 100");
    execute(&mut s, "SET hnsw.iterative_scan = off");
    for (opclass, op, name, dist_fn) in [
        ("vector_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("vector_cosine_ops", "<=>", "cosine", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
        ("vector_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
    ] {
        execute(&mut s, &format!("CREATE INDEX mvec_{name} ON mvec USING hnsw (emb {opclass}) WITH (m = 16, ef_construction = 64)"));
        let mut hits = 0usize;
        for q in &queries {
            let mut truth: Vec<(f64, i32)> = data.iter().enumerate().map(|(i, v)| (dist_fn(q, v), i as i32)).collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
            let got = ids_from(&mut s, &format!("SELECT id FROM mvec ORDER BY emb {op} '{}' LIMIT {k}", format_vec(q)));
            hits += got.iter().filter(|id| top.contains(id)).count();
        }
        assert_eq!(hits, n_q * k, "cached HNSW {name} recall@{k} = {hits}/{}", n_q * k);
        execute(&mut s, &format!("DROP INDEX mvec_{name}"));
    }

    let bit_len = 64u32;
    let bdata: Vec<Vec<u8>> = (0..n)
        .map(|_| (0..(bit_len / 8)).map(|_| (splitmix64(&mut rng) & 0xFF) as u8).collect())
        .collect();
    let bqueries: Vec<Vec<u8>> = (0..n_q)
        .map(|_| (0..(bit_len / 8)).map(|_| (splitmix64(&mut rng) & 0xFF) as u8).collect())
        .collect();
    execute(&mut s, "CREATE TABLE mbvec (id int PRIMARY KEY, b bit(64))");
    for start in (0..n).step_by(50) {
        let mut sql = String::from("INSERT INTO mbvec VALUES ");
        for (j, i) in (start..(start + 50).min(n)).enumerate() {
            if j > 0 { sql.push(','); }
            sql.push_str(&format!("({i}, B'{}')", format_bit_literal(&bdata[i], bit_len)));
        }
        execute(&mut s, &sql);
    }
    for (opclass, op, name, dist_fn) in [
        ("bit_hamming_ops", "<~>", "hamming", bit_hamming_bytes as fn(&[u8], &[u8], u32) -> f64),
        ("bit_jaccard_ops", "<%>", "jaccard", bit_jaccard_bytes as fn(&[u8], &[u8], u32) -> f64),
    ] {
        execute(&mut s, &format!("CREATE INDEX mbvec_{name} ON mbvec USING hnsw (b {opclass}) WITH (m = 16, ef_construction = 64)"));
        let mut hits = 0usize;
        for q in &bqueries {
            let mut truth: Vec<(f64, i32)> = bdata.iter().enumerate().map(|(i, v)| (dist_fn(q, v, bit_len), i as i32)).collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let kth = truth[k - 1].0;
            let top: HashSet<i32> = truth.iter().filter(|&&(d, _)| d <= kth + 1e-12).map(|&(_, id)| id).collect();
            let got = ids_from(&mut s, &format!("SELECT id FROM mbvec ORDER BY b {op} B'{}' LIMIT {k}", format_bit_literal(q, bit_len)));
            hits += got.iter().filter(|id| top.contains(id)).count();
        }
        assert_eq!(hits, n_q * k, "cached HNSW {name} recall@{k} = {hits}/{}", n_q * k);
        execute(&mut s, &format!("DROP INDEX mbvec_{name}"));
    }
}

#[test]
fn halfvec_sparsevec_all_opclasses_cache_and_iterative_scan() {
    use pgarbor_types::contrib::vector::{dense_cosine_distance, dense_dot, dense_l1, dense_l2_squared};
    use std::collections::HashSet;

    let (_db, mut s) = setup_db();
    let n = 120usize;
    let dim = 16usize;
    let n_q = 10usize;
    let k = 10usize;
    let mut rng = 0x2026_1228_3002_CAFEu64;

    let data: Vec<Vec<f32>> = (0..n)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();
    let queries: Vec<Vec<f32>> = (0..n_q)
        .map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect())
        .collect();

    // 1. halfvec: ALL 4 HNSW opclasses (l2, ip, cosine, l1) + ALL 3 IVFFlat opclasses (l2, ip, cosine).
    execute(&mut s, "CREATE TABLE hv_all (id int PRIMARY KEY, cat text, h halfvec(16))");
    for start in (0..n).step_by(40) {
        let mut sql = String::from("INSERT INTO hv_all VALUES ");
        for (j, i) in (start..(start + 40).min(n)).enumerate() {
            if j > 0 {
                sql.push(',');
            }
            let cat = if i % 10 == 0 { "rare" } else { "common" };
            sql.push_str(&format!("({i}, '{cat}', '{}')", format_vec(&data[i])));
        }
        execute(&mut s, &sql);
    }

    let hv_data: Vec<Vec<f32>> = data
        .iter()
        .map(|v| Halfvec::from_f32_slice(v).expect("halfvec").to_f32_vec())
        .collect();
    let hv_queries: Vec<Vec<f32>> = queries
        .iter()
        .map(|q| Halfvec::from_f32_slice(q).expect("halfvec").to_f32_vec())
        .collect();

    execute(&mut s, "SET hnsw.ef_search = 100");
    execute(&mut s, "SET hnsw.iterative_scan = off");
    for (opclass, op, name, dist_fn) in [
        ("halfvec_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("halfvec_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
        ("halfvec_cosine_ops", "<=>", "cos", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
        ("halfvec_l1_ops", "<+>", "l1", dense_l1 as fn(&[f32], &[f32]) -> f64),
    ] {
        let idx = format!("hv_all_hnsw_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx} ON hv_all USING hnsw (h {opclass}) WITH (m = 16, ef_construction = 64)"),
        );
        assert_eq!(
            text_val(
                &mut s,
                &format!(
                    "SELECT amvalidate(oid)::text FROM pg_opclass \
                     WHERE opcname = '{opclass}' AND opcmethod = (SELECT oid FROM pg_am WHERE amname = 'hnsw')"
                )
            ),
            "true"
        );
        let q0_lit = format_vec(&queries[0]);
        let plan = explain_text(
            &mut s,
            &format!("EXPLAIN SELECT id FROM hv_all ORDER BY h {op} '{q0_lit}'::halfvec LIMIT {k}"),
        );
        assert!(plan.contains(&format!("Index Scan using {idx}")), "expected {idx}:\n{plan}");

        // Cold + warm query pass exercises HnswGraphCache for every halfvec opclass.
        let mut hits = 0usize;
        for (q_raw, q_hv) in queries.iter().zip(hv_queries.iter()) {
            let mut truth: Vec<(f64, i32)> = hv_data
                .iter()
                .enumerate()
                .map(|(i, v)| (dist_fn(q_hv, v), i as i32))
                .collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
            let qsql = format!("SELECT id FROM hv_all ORDER BY h {op} '{}'::halfvec LIMIT {k}", format_vec(q_raw));
            let cold = ids_from(&mut s, &qsql);
            let warm = ids_from(&mut s, &qsql);
            assert_eq!(cold, warm, "halfvec {opclass} cached vs cold mismatch");
            hits += warm.iter().filter(|id| top.contains(id)).count();
        }
        let recall = hits as f64 / ((n_q * k) as f64);
        assert!(recall >= 0.99, "halfvec HNSW {opclass} recall@{k} = {recall:.4}");

        // Filtered iterative scan on halfvec HNSW.
        execute(&mut s, "SET hnsw.ef_search = 8");
        execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");
        let rare = ids_from(
            &mut s,
            &format!("SELECT id FROM hv_all WHERE cat = 'rare' ORDER BY h {op} '{q0_lit}'::halfvec LIMIT 5"),
        );
        assert_eq!(rare.len(), 5, "halfvec HNSW {opclass} iterative_scan returned {rare:?}");
        assert!(rare.iter().all(|id| id % 10 == 0));

        execute(&mut s, "SET hnsw.ef_search = 100");
        execute(&mut s, "SET hnsw.iterative_scan = off");
        execute(&mut s, &format!("DROP INDEX {idx}"));
    }

    for (opclass, op, name, dist_fn) in [
        ("halfvec_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("halfvec_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
        ("halfvec_cosine_ops", "<=>", "cos", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
    ] {
        let idx = format!("hv_all_ivf_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx} ON hv_all USING ivfflat (h {opclass}) WITH (lists = 12)"),
        );
        assert_eq!(
            text_val(
                &mut s,
                &format!(
                    "SELECT amvalidate(oid)::text FROM pg_opclass \
                     WHERE opcname = '{opclass}' AND opcmethod = (SELECT oid FROM pg_am WHERE amname = 'ivfflat')"
                )
            ),
            "true"
        );
        let q0_lit = format_vec(&queries[0]);
        let plan = explain_text(
            &mut s,
            &format!("EXPLAIN SELECT id FROM hv_all ORDER BY h {op} '{q0_lit}'::halfvec LIMIT {k}"),
        );
        assert!(plan.contains(&format!("Index Scan using {idx}")), "expected {idx}:\n{plan}");

        execute(&mut s, "SET ivfflat.probes = 12");
        execute(&mut s, "SET ivfflat.iterative_scan = off");
        let mut truth: Vec<(f64, i32)> = hv_data
            .iter()
            .enumerate()
            .map(|(i, v)| (dist_fn(&hv_queries[0], v), i as i32))
            .collect();
        truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
        let got = ids_from(
            &mut s,
            &format!("SELECT id FROM hv_all ORDER BY h {op} '{q0_lit}'::halfvec LIMIT {k}"),
        );
        let hits = got.iter().filter(|id| top.contains(id)).count();
        assert_eq!(hits, k, "halfvec IVFFlat {opclass} full-probe recall@{k} = {hits}/{k}");

        // Filtered ivfflat.iterative_scan expands probes beyond 1 list.
        execute(&mut s, "SET ivfflat.probes = 1");
        execute(&mut s, "SET ivfflat.iterative_scan = relaxed_order");
        let rare = ids_from(
            &mut s,
            &format!("SELECT id FROM hv_all WHERE cat = 'rare' ORDER BY h {op} '{q0_lit}'::halfvec LIMIT 5"),
        );
        assert_eq!(rare.len(), 5, "halfvec IVFFlat {opclass} relaxed_order returned {rare:?}");
        assert!(rare.iter().all(|id| id % 10 == 0));

        execute(&mut s, "SET ivfflat.iterative_scan = strict_order");
        let strict_rows = rows(
            &mut s,
            &format!("SELECT id, (h {op} '{q0_lit}'::halfvec) FROM hv_all WHERE cat = 'rare' ORDER BY h {op} '{q0_lit}'::halfvec LIMIT 5"),
        );
        assert_eq!(strict_rows.len(), 5, "halfvec IVFFlat {opclass} strict_order count mismatch");
        let dists: Vec<f64> = strict_rows
            .iter()
            .map(|r| match r[1] {
                Datum::Float8(v) => v,
                ref other => panic!("expected float8, got {other:?}"),
            })
            .collect();
        assert!(dists.windows(2).all(|w| w[0] <= w[1] + 1e-12), "non-monotonic strict_order distances for {opclass}: {dists:?}");

        execute(&mut s, "SET ivfflat.iterative_scan = off");
        execute(&mut s, &format!("DROP INDEX {idx}"));
    }

    // 2. sparsevec: ALL 4 HNSW opclasses (l2, ip, cosine, l1) + ALL 3 IVFFlat opclasses (l2, ip, cosine).
    let make_sparse = |v: &[f32]| -> (String, Vec<f32>) {
        let mut dense = vec![0.0f32; dim];
        let mut pairs = Vec::new();
        for (idx, &val) in v.iter().enumerate() {
            if idx % 3 == 0 || val.abs() > 0.65 {
                let rounded = (val * 100.0).round() / 100.0;
                if rounded != 0.0 {
                    dense[idx] = rounded;
                    pairs.push(format!("{}:{rounded}", idx + 1));
                }
            }
        }
        (format!("{{{}}}/{dim}", pairs.join(",")), dense)
    };
    let sp_rows: Vec<(String, Vec<f32>)> = data.iter().map(|v| make_sparse(v)).collect();
    let sp_qs: Vec<(String, Vec<f32>)> = queries.iter().map(|q| make_sparse(q)).collect();

    execute(&mut s, "CREATE TABLE sv_all (id int PRIMARY KEY, cat text, sv sparsevec(16))");
    for start in (0..n).step_by(40) {
        let mut sql = String::from("INSERT INTO sv_all VALUES ");
        for (j, i) in (start..(start + 40).min(n)).enumerate() {
            if j > 0 {
                sql.push(',');
            }
            let cat = if i % 10 == 0 { "rare" } else { "common" };
            sql.push_str(&format!("({i}, '{cat}', '{}')", sp_rows[i].0));
        }
        execute(&mut s, &sql);
    }

    execute(&mut s, "SET hnsw.ef_search = 100");
    execute(&mut s, "SET hnsw.iterative_scan = off");
    for (opclass, op, name, dist_fn) in [
        ("sparsevec_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("sparsevec_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
        ("sparsevec_cosine_ops", "<=>", "cos", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
        ("sparsevec_l1_ops", "<+>", "l1", dense_l1 as fn(&[f32], &[f32]) -> f64),
    ] {
        let idx = format!("sv_all_hnsw_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx} ON sv_all USING hnsw (sv {opclass}) WITH (m = 16, ef_construction = 64)"),
        );
        assert_eq!(
            text_val(
                &mut s,
                &format!(
                    "SELECT amvalidate(oid)::text FROM pg_opclass \
                     WHERE opcname = '{opclass}' AND opcmethod = (SELECT oid FROM pg_am WHERE amname = 'hnsw')"
                )
            ),
            "true"
        );
        let q0_lit = &sp_qs[0].0;
        let plan = explain_text(
            &mut s,
            &format!("EXPLAIN SELECT id FROM sv_all ORDER BY sv {op} '{q0_lit}'::sparsevec LIMIT {k}"),
        );
        assert!(plan.contains(&format!("Index Scan using {idx}")), "expected {idx}:\n{plan}");

        let mut hits = 0usize;
        for (q_lit, q_dense) in &sp_qs {
            let mut truth: Vec<(f64, i32)> = sp_rows
                .iter()
                .enumerate()
                .map(|(i, (_, v))| (dist_fn(q_dense, v), i as i32))
                .collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
            let qsql = format!("SELECT id FROM sv_all ORDER BY sv {op} '{q_lit}'::sparsevec LIMIT {k}");
            let cold = ids_from(&mut s, &qsql);
            let warm = ids_from(&mut s, &qsql);
            assert_eq!(cold, warm, "sparsevec {opclass} cached vs cold mismatch");
            hits += warm.iter().filter(|id| top.contains(id)).count();
        }
        let recall = hits as f64 / ((n_q * k) as f64);
        assert!(recall >= 0.99, "sparsevec HNSW {opclass} recall@{k} = {recall:.4}");

        execute(&mut s, "SET hnsw.ef_search = 8");
        execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");
        let rare = ids_from(
            &mut s,
            &format!("SELECT id FROM sv_all WHERE cat = 'rare' ORDER BY sv {op} '{q0_lit}'::sparsevec LIMIT 5"),
        );
        assert_eq!(rare.len(), 5, "sparsevec HNSW {opclass} iterative_scan returned {rare:?}");
        assert!(rare.iter().all(|id| id % 10 == 0));

        execute(&mut s, "SET hnsw.ef_search = 100");
        execute(&mut s, "SET hnsw.iterative_scan = off");
        execute(&mut s, &format!("DROP INDEX {idx}"));
    }

    for (opclass, op, name, dist_fn) in [
        ("sparsevec_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("sparsevec_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
        ("sparsevec_cosine_ops", "<=>", "cos", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
    ] {
        let idx = format!("sv_all_ivf_{name}");
        execute(
            &mut s,
            &format!("CREATE INDEX {idx} ON sv_all USING ivfflat (sv {opclass}) WITH (lists = 12)"),
        );
        let q0_lit = &sp_qs[0].0;
        let plan = explain_text(
            &mut s,
            &format!("EXPLAIN SELECT id FROM sv_all ORDER BY sv {op} '{q0_lit}'::sparsevec LIMIT {k}"),
        );
        assert!(plan.contains(&format!("Index Scan using {idx}")), "expected {idx}:\n{plan}");

        execute(&mut s, "SET ivfflat.probes = 12");
        execute(&mut s, "SET ivfflat.iterative_scan = off");
        let mut truth: Vec<(f64, i32)> = sp_rows
            .iter()
            .enumerate()
            .map(|(i, (_, v))| (dist_fn(&sp_qs[0].1, v), i as i32))
            .collect();
        truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
        let got = ids_from(
            &mut s,
            &format!("SELECT id FROM sv_all ORDER BY sv {op} '{q0_lit}'::sparsevec LIMIT {k}"),
        );
        let hits = got.iter().filter(|id| top.contains(id)).count();
        assert_eq!(hits, k, "sparsevec IVFFlat {opclass} full-probe recall@{k} = {hits}/{k}");

        execute(&mut s, "SET ivfflat.probes = 1");
        execute(&mut s, "SET ivfflat.iterative_scan = relaxed_order");
        let rare = ids_from(
            &mut s,
            &format!("SELECT id FROM sv_all WHERE cat = 'rare' ORDER BY sv {op} '{q0_lit}'::sparsevec LIMIT 5"),
        );
        assert_eq!(rare.len(), 5, "sparsevec IVFFlat {opclass} relaxed_order returned {rare:?}");
        assert!(rare.iter().all(|id| id % 10 == 0));

        execute(&mut s, "SET ivfflat.iterative_scan = off");
        execute(&mut s, &format!("DROP INDEX {idx}"));
    }

    // 3. High-dimensional sparsevec(30522) (> VECTOR_MAX_DIM=16000) with HNSW + IVFFlat + DML.
    execute(&mut s, "CREATE TABLE sv_big (id int PRIMARY KEY, cat text, sv sparsevec(30522))");
    execute(
        &mut s,
        "INSERT INTO sv_big VALUES \
            (1, 'rare', '{10:1.0,20000:0.8}/30522'), \
            (2, 'common', '{10:0.9,20000:0.7}/30522'), \
            (3, 'common', '{500:1.0,30500:1.0}/30522'), \
            (4, 'rare', '{1000:1.0,25000:0.5}/30522'), \
            (5, 'common', '{2:2.0}/30522'), \
            (6, 'rare', '{10:0.5,20000:0.9}/30522')",
    );
    execute(
        &mut s,
        "CREATE INDEX sv_big_hnsw ON sv_big USING hnsw (sv sparsevec_cosine_ops) WITH (m = 4, ef_construction = 16)",
    );
    execute(
        &mut s,
        "CREATE INDEX sv_big_ivf ON sv_big USING ivfflat (sv sparsevec_l2_ops) WITH (lists = 3)",
    );
    execute(&mut s, "SET hnsw.ef_search = 16");
    execute(&mut s, "SET hnsw.iterative_scan = relaxed_order");
    let big_hnsw = ids_from(
        &mut s,
        "SELECT id FROM sv_big ORDER BY sv <=> '{10:1.0,20000:0.8}/30522'::sparsevec LIMIT 2",
    );
    assert_eq!(big_hnsw[0], 1);
    let big_hnsw_warm = ids_from(
        &mut s,
        "SELECT id FROM sv_big ORDER BY sv <=> '{10:1.0,20000:0.8}/30522'::sparsevec LIMIT 2",
    );
    assert_eq!(big_hnsw_warm[0], 1);

    execute(&mut s, "SET ivfflat.probes = 1");
    execute(&mut s, "SET ivfflat.iterative_scan = relaxed_order");
    let big_ivf_rare = ids_from(
        &mut s,
        "SELECT id FROM sv_big WHERE cat = 'rare' ORDER BY sv <-> '{10:1.0,20000:0.8}/30522'::sparsevec LIMIT 3",
    );
    assert_eq!(big_ivf_rare.len(), 3);
    assert!(big_ivf_rare.contains(&1) && big_ivf_rare.contains(&4) && big_ivf_rare.contains(&6));
}

#[test]
fn ivfflat_iterative_scan_modes_and_rls() {
    let (_db, mut s) = setup_db();
    execute(&mut s, "CREATE ROLE ivf_reader LOGIN");
    execute(&mut s, "CREATE TABLE ivf_items (id int PRIMARY KEY, cat text, owner text, emb vector(2))");
    execute(&mut s, "GRANT SELECT ON ivf_items TO ivf_reader");
    for i in 0..120i32 {
        let angle = (i as f64) * 2.0 * std::f64::consts::PI / 120.0;
        let cat = if i % 15 == 0 { "rare" } else { "common" };
        let owner = if i % 12 == 0 { "ivf_reader" } else { "other" };
        execute(
            &mut s,
            &format!("INSERT INTO ivf_items VALUES ({i}, '{cat}', '{owner}', '[{:.6},{:.6}]')", angle.cos(), angle.sin()),
        );
    }
    execute(&mut s, "CREATE INDEX ivf_items_cos ON ivf_items USING ivfflat (emb vector_cosine_ops) WITH (lists = 12)");

    // With iterative_scan = off and probes = 1, selective filter cannot fill LIMIT 5.
    execute(&mut s, "SET ivfflat.probes = 1");
    execute(&mut s, "SET ivfflat.iterative_scan = off");
    let off_rare = ids_from(
        &mut s,
        "SELECT id FROM ivf_items WHERE cat = 'rare' ORDER BY emb <=> '[1,0]' LIMIT 5",
    );
    assert!(off_rare.len() < 5, "expected fewer than 5 rows with probes=1 and iterative_scan=off, got {off_rare:?}");

    // With iterative_scan = relaxed_order, probes expand until LIMIT 5 is filled.
    execute(&mut s, "SET ivfflat.iterative_scan = relaxed_order");
    let relaxed = ids_from(
        &mut s,
        "SELECT id FROM ivf_items WHERE cat = 'rare' ORDER BY emb <=> '[1,0]' LIMIT 5",
    );
    assert_eq!(relaxed.len(), 5, "expected 5 rare rows with relaxed_order, got {relaxed:?}");
    assert!(relaxed.iter().all(|id| id % 15 == 0));

    // With iterative_scan = strict_order, distances remain monotonically non-decreasing.
    execute(&mut s, "SET ivfflat.iterative_scan = strict_order");
    let strict_rows = rows(
        &mut s,
        "SELECT id, (emb <=> '[1,0]') FROM ivf_items WHERE cat = 'rare' ORDER BY emb <=> '[1,0]' LIMIT 5",
    );
    assert_eq!(strict_rows.len(), 5);
    let dists: Vec<f64> = strict_rows
        .iter()
        .map(|r| match r[1] {
            Datum::Float8(v) => v,
            ref other => panic!("expected float8, got {other:?}"),
        })
        .collect();
    assert!(dists.windows(2).all(|w| w[0] <= w[1] + 1e-12), "strict_order distances not monotonic: {dists:?}");

    // RLS filtering with ivfflat.iterative_scan.
    execute(&mut s, "ALTER TABLE ivf_items ENABLE ROW LEVEL SECURITY");
    execute(&mut s, "CREATE POLICY ivf_own ON ivf_items FOR SELECT USING (owner = current_user)");
    execute(&mut s, "SET ROLE ivf_reader");
    execute(&mut s, "SET ivfflat.probes = 1");
    execute(&mut s, "SET ivfflat.iterative_scan = relaxed_order");
    let rls_rows = ids_from(&mut s, "SELECT id FROM ivf_items ORDER BY emb <=> '[1,0]' LIMIT 5");
    assert_eq!(rls_rows.len(), 5, "RLS + ivfflat.iterative_scan should return 5 rows, got {rls_rows:?}");
    assert!(rls_rows.iter().all(|id| id % 12 == 0));
}

#[test]
fn hnsw_concurrently_dml_vacuum_reindex_and_openai_1536d() {
    let (_db, mut s) = setup_db();

    // 1. CREATE INDEX CONCURRENTLY ... USING hnsw + UPDATE + DELETE + VACUUM + REINDEX.
    execute(&mut s, "CREATE TABLE conc_v (id int PRIMARY KEY, emb vector(4))");
    for i in 0..80i32 {
        let a = (i as f64) * 2.0 * std::f64::consts::PI / 80.0;
        execute(
            &mut s,
            &format!("INSERT INTO conc_v VALUES ({i}, '[{:.5},{:.5},0,0]')", a.cos(), a.sin()),
        );
    }
    execute(&mut s, "CREATE INDEX CONCURRENTLY conc_v_hnsw ON conc_v USING hnsw (emb vector_cosine_ops) WITH (m = 8, ef_construction = 32)");
    let plan = explain_text(&mut s, "EXPLAIN SELECT id FROM conc_v ORDER BY emb <=> '[1,0,0,0]' LIMIT 3");
    assert!(plan.contains("Index Scan using conc_v_hnsw"), "expected concurrent HNSW scan:\n{plan}");

    execute(&mut s, "SET hnsw.ef_search = 64");
    assert_eq!(ids_from(&mut s, "SELECT id FROM conc_v ORDER BY emb <=> '[1,0,0,0]' LIMIT 1"), vec![0]);

    // Heavy DML churn: UPDATE, DELETE, INSERT, VACUUM, REINDEX.
    execute(&mut s, "DELETE FROM conc_v WHERE id < 10");
    execute(&mut s, "UPDATE conc_v SET emb = '[1,0,0,0]' WHERE id = 40");
    execute(&mut s, "UPDATE conc_v SET emb = '[-1,0,0,0]' WHERE id = 79");
    execute(&mut s, "INSERT INTO conc_v VALUES (200, '[0.999,0.01,0,0]')");
    execute(&mut s, "VACUUM conc_v");

    let after_vac = ids_from(&mut s, "SELECT id FROM conc_v ORDER BY emb <=> '[1,0,0,0]' LIMIT 3");
    assert_eq!(after_vac[0], 40);
    assert_eq!(after_vac[1], 200);
    assert!(after_vac.iter().all(|&id| id >= 10));

    execute(&mut s, "REINDEX INDEX conc_v_hnsw");
    let after_reindex = ids_from(&mut s, "SELECT id FROM conc_v ORDER BY emb <=> '[1,0,0,0]' LIMIT 3");
    assert_eq!(after_reindex[0], 40);
    assert_eq!(after_reindex[1], 200);
    assert!(after_reindex.iter().all(|&id| id >= 10));

    // 2. vector(1536) OpenAI-dimension insert + HNSW KNN search + scalar/agg/cast parity.
    let dim = 1536usize;
    let mut rng = 0x0A15_3600_BEEF_1234u64;
    let mut oai_vecs: Vec<Vec<f32>> = Vec::with_capacity(24);
    for _ in 0..24 {
        oai_vecs.push((0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect());
    }
    execute(&mut s, "CREATE TABLE oai_docs (id int PRIMARY KEY, emb vector(1536))");
    for (i, v) in oai_vecs.iter().enumerate() {
        execute(&mut s, &format!("INSERT INTO oai_docs VALUES ({i}, '{}')", format_vec(v)));
    }
    execute(
        &mut s,
        "CREATE INDEX oai_docs_hnsw ON oai_docs USING hnsw (emb vector_cosine_ops) WITH (m = 8, ef_construction = 32)",
    );
    let q_lit = format_vec(&oai_vecs[13]);
    let oai_plan = explain_text(&mut s, &format!("EXPLAIN SELECT id FROM oai_docs ORDER BY emb <=> '{q_lit}' LIMIT 3"));
    assert!(oai_plan.contains("Index Scan using oai_docs_hnsw"), "expected OpenAI 1536-d HNSW scan:\n{oai_plan}");
    let top_oai = ids_from(&mut s, &format!("SELECT id FROM oai_docs ORDER BY emb <=> '{q_lit}' LIMIT 3"));
    assert_eq!(top_oai[0], 13, "expected exact 1536-d self-match id 13, got {top_oai:?}");
    let top_oai_warm = ids_from(&mut s, &format!("SELECT id FROM oai_docs ORDER BY emb <=> '{q_lit}' LIMIT 3"));
    assert_eq!(top_oai_warm, top_oai);

    // 3. Explicit edge-case checks for aggregates, helpers, and casts.
    assert_eq!(i4_val(&mut s, "SELECT vector_dims(subvector(emb, 10, 5)) FROM oai_docs WHERE id = 0"), 5);
    assert!((f8_val(&mut s, "SELECT vector_norm(l2_normalize(emb)) FROM oai_docs WHERE id = 0") - 1.0).abs() < 1e-5);
    assert_eq!(text_val(&mut s, "SELECT binary_quantize('[1,-1,0,2]'::vector)::text"), "1001");
    assert_eq!(text_val(&mut s, "SELECT avg(v)::text FROM (VALUES ('[1,2,3]'::vector), ('[3,6,9]'::vector)) AS t(v)"), "[2,4,6]");
    assert_eq!(text_val(&mut s, "SELECT sum(v)::text FROM (VALUES ('[1,2,3]'::vector), ('[3,6,9]'::vector)) AS t(v)"), "[4,8,12]");
    assert_eq!(text_val(&mut s, "SELECT ARRAY[1,2,3]::real[]::vector::text"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT ARRAY[1,2,3]::float8[]::vector::text"), "[1,2,3]");
    assert_eq!(text_val(&mut s, "SELECT ARRAY[1.5,2.5,3.5]::numeric[]::vector::text"), "[1.5,2.5,3.5]");
    assert_eq!(text_val(&mut s, "SELECT '[1,0,2.5]'::vector::halfvec::vector::text"), "[1,0,2.5]");
    assert_eq!(text_val(&mut s, "SELECT '[1,0,2.5]'::vector::sparsevec::vector::text"), "[1,0,2.5]");
}

#[test]
fn pgarbor_builtin_hybrid_bm25_rrf_sq8() {
    let db = Database::in_memory().expect("in-memory db");
    let mut s = session(&db, "main", "postgres");
    // Works with zero CREATE EXTENSION calls (built-in OIDs 9917..=9923).
    assert!(f8_val(&mut s, "SELECT pgarbor_bm25('postgres vector', 'postgres vector search')") > f8_val(&mut s, "SELECT pgarbor_bm25('postgres vector', 'postgres storage')"));
    assert_eq!(f8_val(&mut s, "SELECT pgarbor_bm25('postgres', 'unrelated text')"), 0.0);
    let rare = f8_val(&mut s, "SELECT pgarbor_bm25('hnsw', 'hnsw index', 2.0, 100, 2, 1.2, 0.75)");
    let common = f8_val(&mut s, "SELECT pgarbor_bm25('hnsw', 'hnsw index', 2.0, 100, 80, 1.2, 0.75)");
    assert!(rare > common && common > 0.0);
    assert!((f8_val(&mut s, "SELECT pgarbor_rrf(1, 2, 60)") - (1.0 / 61.0 + 1.0 / 62.0)).abs() < 1e-12);
    assert!((f8_val(&mut s, "SELECT pgarbor_rrf(NULL, 2, NULL)") - 1.0 / 62.0).abs() < 1e-12);
    assert_eq!(f8_val(&mut s, "SELECT pgarbor_rrf(0, -1, 60)"), 0.0);
    assert!((f8_val(&mut s, "SELECT pgarbor_rrf(ARRAY[1, NULL, 0, 4]::int[], 60)") - (1.0 / 61.0 + 1.0 / 64.0)).abs() < 1e-12);
    assert_eq!(f8_val(&mut s, "SELECT pgarbor_rrf(NULL::int[], 60)"), 0.0);
    assert!((f8_val(&mut s, "SELECT pgarbor_sq8_l2(pgarbor_sq8_quantize(ARRAY[0,0]::real[]), pgarbor_sq8_quantize(ARRAY[3,4]::real[]))") - 5.0).abs() < 0.05);
    assert!(f8_val(&mut s, "SELECT pgarbor_sq8_cosine(pgarbor_sq8_quantize(ARRAY[1,0,0]::real[]), pgarbor_sq8_quantize(ARRAY[0,1,0]::real[]))") > 0.99);
    assert_eq!(s.simple_query("SELECT pgarbor_rrf(1, 2, -1)").unwrap_err().sqlstate.code(), "22023");
    assert_eq!(s.simple_query("SELECT pgarbor_sq8_quantize(ARRAY[]::real[])").unwrap_err().sqlstate.code(), "22023");
    assert_eq!(s.simple_query("SELECT pgarbor_sq8_quantize(ARRAY[1, NULL]::real[])").unwrap_err().sqlstate.code(), "22023");
    assert_eq!(s.simple_query("SELECT pgarbor_sq8_l2(pgarbor_sq8_quantize(ARRAY[1,2]::real[]), pgarbor_sq8_quantize(ARRAY[1,2,3]::real[]))").unwrap_err().sqlstate.code(), "22000");
    // End-to-end hybrid SQL: SQ8 dense cosine + BM25 lexical + RRF fusion.
    execute(&mut s, "CREATE TABLE hdocs (id int PRIMARY KEY, body text, qemb bytea)");
    execute(&mut s, "INSERT INTO hdocs VALUES
        (1, 'postgres vector search hnsw index', pgarbor_sq8_quantize(ARRAY[0.99,0.1,0.0]::real[])),
        (2, 'hybrid bm25 search with rrf fusion', pgarbor_sq8_quantize(ARRAY[0.9,0.35,0.0]::real[])),
        (3, 'cats dogs birds pets gardening', pgarbor_sq8_quantize(ARRAY[0.0,1.0,0.0]::real[])),
        (4, 'postgres mvcc transactions wal', pgarbor_sq8_quantize(ARRAY[0.6,0.8,0.0]::real[]))");
    let ranked = ids_from(&mut s, "WITH q AS (SELECT pgarbor_sq8_quantize(ARRAY[0.98,0.15,0.0]::real[]) AS v),
        dense AS (SELECT id, row_number() OVER (ORDER BY pgarbor_sq8_cosine(qemb, q.v) ASC, id ASC)::int AS rnk FROM hdocs, q),
        lex AS (SELECT id, row_number() OVER (ORDER BY pgarbor_bm25('postgres vector hnsw', body) DESC, id ASC)::int AS rnk FROM hdocs WHERE pgarbor_bm25('postgres vector hnsw', body) > 0)
        SELECT coalesce(dense.id, lex.id) AS id FROM dense FULL OUTER JOIN lex ON dense.id = lex.id
        ORDER BY pgarbor_rrf(dense.rnk, lex.rnk, 60) DESC, id ASC LIMIT 3");
    assert_eq!(ranked[0], 1, "expected doc 1 ranked first, got {ranked:?}");
    assert!(!ranked[..2].contains(&3), "irrelevant doc 3 must not appear in top 2: {ranked:?}");
}

#[test]
fn hnsw_all_six_metrics_recall_at_10() {
    use pgarbor_types::contrib::vector::{
        bit_hamming_bytes, bit_jaccard_bytes, dense_cosine_distance, dense_dot, dense_l1, dense_l2_squared,
    };
    use std::collections::HashSet;

    let (_db, mut s) = setup_db();
    let n = 256usize;
    let dim = 16usize;
    let n_q = 15usize;
    let k = 10usize;
    let mut rng = 0x6F6F_7070_8080_9090u64;

    let data: Vec<Vec<f32>> = (0..n).map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect()).collect();
    let queries: Vec<Vec<f32>> = (0..n_q).map(|_| (0..dim).map(|_| rand_f32_unit_range(&mut rng)).collect()).collect();
    execute(&mut s, "CREATE TABLE r6v (id int PRIMARY KEY, emb vector(16))");
    for start in (0..n).step_by(64) {
        let mut sql = String::from("INSERT INTO r6v VALUES ");
        for (j, i) in (start..(start + 64).min(n)).enumerate() {
            if j > 0 { sql.push(','); }
            sql.push_str(&format!("({i}, '{}')", format_vec(&data[i])));
        }
        execute(&mut s, &sql);
    }

    execute(&mut s, "SET hnsw.ef_search = 128");
    execute(&mut s, "SET hnsw.iterative_scan = off");
    for (opclass, op, name, dist_fn) in [
        ("vector_l2_ops", "<->", "l2", dense_l2_squared as fn(&[f32], &[f32]) -> f64),
        ("vector_cosine_ops", "<=>", "cos", dense_cosine_distance as fn(&[f32], &[f32]) -> f64),
        ("vector_ip_ops", "<#>", "ip", (|a: &[f32], b: &[f32]| -dense_dot(a, b)) as fn(&[f32], &[f32]) -> f64),
        ("vector_l1_ops", "<+>", "l1", dense_l1 as fn(&[f32], &[f32]) -> f64),
    ] {
        execute(&mut s, &format!("CREATE INDEX r6v_{name} ON r6v USING hnsw (emb {opclass}) WITH (m = 16, ef_construction = 64)"));
        let mut hits = 0usize;
        for q in &queries {
            let mut truth: Vec<(f64, i32)> = data.iter().enumerate().map(|(i, v)| (dist_fn(q, v), i as i32)).collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let top: HashSet<i32> = truth.iter().take(k).map(|&(_, id)| id).collect();
            let got = ids_from(&mut s, &format!("SELECT id FROM r6v ORDER BY emb {op} '{}' LIMIT {k}", format_vec(q)));
            hits += got.iter().filter(|id| top.contains(id)).count();
        }
        let recall = hits as f64 / ((n_q * k) as f64);
        eprintln!("hnsw recall@{k} {opclass} = {recall:.4} ({hits}/{})", n_q * k);
        assert!(recall >= 0.99, "{opclass} recall@{k} = {recall:.4} < 0.99");
        execute(&mut s, &format!("DROP INDEX r6v_{name}"));
    }

    let bit_len = 64u32;
    let bdata: Vec<Vec<u8>> = (0..n).map(|_| (0..(bit_len / 8)).map(|_| (splitmix64(&mut rng) & 0xFF) as u8).collect()).collect();
    let bqs: Vec<Vec<u8>> = (0..n_q).map(|_| (0..(bit_len / 8)).map(|_| (splitmix64(&mut rng) & 0xFF) as u8).collect()).collect();
    execute(&mut s, "CREATE TABLE r6b (id int PRIMARY KEY, b bit(64))");
    for start in (0..n).step_by(64) {
        let mut sql = String::from("INSERT INTO r6b VALUES ");
        for (j, i) in (start..(start + 64).min(n)).enumerate() {
            if j > 0 { sql.push(','); }
            sql.push_str(&format!("({i}, B'{}')", format_bit_literal(&bdata[i], bit_len)));
        }
        execute(&mut s, &sql);
    }
    for (opclass, op, name, dist_fn) in [
        ("bit_hamming_ops", "<~>", "ham", bit_hamming_bytes as fn(&[u8], &[u8], u32) -> f64),
        ("bit_jaccard_ops", "<%>", "jac", bit_jaccard_bytes as fn(&[u8], &[u8], u32) -> f64),
    ] {
        execute(&mut s, &format!("CREATE INDEX r6b_{name} ON r6b USING hnsw (b {opclass}) WITH (m = 16, ef_construction = 64)"));
        let mut hits = 0usize;
        for q in &bqs {
            let mut truth: Vec<(f64, i32)> = bdata.iter().enumerate().map(|(i, v)| (dist_fn(q, v, bit_len), i as i32)).collect();
            truth.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            let kth = truth[k - 1].0;
            let top: HashSet<i32> = truth.iter().filter(|&&(d, _)| d <= kth + 1e-12).map(|&(_, id)| id).collect();
            let got = ids_from(&mut s, &format!("SELECT id FROM r6b ORDER BY b {op} B'{}' LIMIT {k}", format_bit_literal(q, bit_len)));
            hits += got.iter().filter(|id| top.contains(id)).count();
        }
        let recall = hits as f64 / ((n_q * k) as f64);
        eprintln!("hnsw recall@{k} {opclass} = {recall:.4} ({hits}/{})", n_q * k);
        assert!(recall >= 0.99, "{opclass} recall@{k} = {recall:.4} < 0.99");
        execute(&mut s, &format!("DROP INDEX r6b_{name}"));
    }
}
