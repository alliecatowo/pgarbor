use super::*;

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
