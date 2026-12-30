use super::{
    format_bit_literal, format_vec, ids_from, rand_f32_unit_range, session, setup_db, splitmix64,
};
use crate::support::execute;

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
