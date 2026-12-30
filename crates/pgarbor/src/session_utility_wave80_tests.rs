//! Smoke tests for Wave 80 mega-file splits: `parser.rs` rewrite modules (`MERGE`, `TABLESAMPLE`,
//! `ON CONFLICT`, `ROWS FROM`), `explain.rs` (`EXPLAIN (VERBOSE, COSTS OFF)`), and `vector_index.rs`
//! (pgvector HNSW + IVFFlat index creation and KNN queries).
use super::{scalar_text, Database, Result, SessionOptions};
use crate::{Datum, StatementResult};

#[test]
fn wave80_parser_explain_and_vector_index_smoke() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // parser.rs rewrites: ON CONFLICT, MERGE, TABLESAMPLE, ROWS FROM.
    s.simple_query(
        "CREATE TABLE w80_t(id int primary key, v int not null); \
         INSERT INTO w80_t VALUES (1, 10), (2, 20) \
         ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v; \
         INSERT INTO w80_t VALUES (1, 99) \
         ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v;",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT v::text FROM w80_t WHERE id = 1")?, "99");

    s.simple_query(
        "CREATE TABLE w80_src(id int, v int); \
         INSERT INTO w80_src VALUES (2, 200), (3, 300); \
         MERGE INTO w80_t t USING w80_src s ON t.id = s.id \
         WHEN MATCHED THEN UPDATE SET v = s.v \
         WHEN NOT MATCHED THEN INSERT (id, v) VALUES (s.id, s.v);",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT count(*)::text FROM w80_t")?, "3");
    assert_eq!(scalar_text(&mut s, "SELECT v::text FROM w80_t WHERE id = 2")?, "200");

    assert_eq!(
        scalar_text(&mut s, "SELECT count(*)::text FROM w80_t TABLESAMPLE SYSTEM (100)")?,
        "3"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(x::text, ',') FROM ROWS FROM (generate_series(1, 3)) AS r(x)",
        )?,
        "1,2,3"
    );

    // explain.rs split: EXPLAIN (VERBOSE, COSTS OFF) includes Output and node kind.
    let explain_res = s.simple_query("EXPLAIN (VERBOSE, COSTS OFF) SELECT id, v FROM w80_t WHERE id >= 2 ORDER BY id")?;
    let mut explain_lines = Vec::new();
    for stmt in &explain_res {
        if let StatementResult::Rows { rows, .. } = &stmt.result {
            for row in rows {
                if let Some(Datum::Text(t)) = row.first() {
                    explain_lines.push(t.as_str());
                }
            }
        }
    }
    let explain_text = explain_lines.join("\n");
    assert!(
        explain_text.contains("Output:") && explain_text.contains("w80_t"),
        "unexpected EXPLAIN output:\n{explain_text}"
    );

    // vector_index.rs split: pgvector HNSW + IVFFlat index creation and KNN queries.
    s.simple_query(
        "CREATE EXTENSION vector; \
         CREATE TABLE w80_vec(id int primary key, e vector(3)); \
         INSERT INTO w80_vec VALUES (1, '[0,0,0]'), (2, '[1,0,0]'), (3, '[0,2,0]'), (4, '[5,5,5]'); \
         CREATE INDEX w80_vec_hnsw ON w80_vec USING hnsw (e vector_l2_ops); \
         CREATE INDEX w80_vec_ivf ON w80_vec USING ivfflat (e vector_l2_ops) WITH (lists = 1);",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT id::text FROM w80_vec ORDER BY e <-> '[0.9,0.1,0]' LIMIT 1",
        )?,
        "2"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT id::text FROM w80_vec ORDER BY e <=> '[0,1,0]' LIMIT 1",
        )?,
        "3"
    );
    Ok(())
}

#[cfg(test)]
#[path = "session_utility_wave81_tests.rs"]
mod session_utility_wave81_tests;
