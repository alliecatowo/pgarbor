use super::{
    explain_text, f8_val, format_bit_literal, format_vec, i4_val, ids_from, rand_f32_unit_range,
    session, setup_db, splitmix64, text_val,
};
use crate::support::{execute, rows};
use pgarbor::Database;
use pgarbor_types::contrib::vector::Halfvec;
use pgarbor_types::Datum;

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
