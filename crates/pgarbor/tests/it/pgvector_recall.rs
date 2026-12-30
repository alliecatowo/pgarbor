use super::{
    explain_text, f8_val, format_bit_literal, format_vec, i4_val, ids_from, rand_f32_unit_range,
    session, setup_db, splitmix64, text_val,
};
use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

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
