//! End-to-end tests for Wave 71 closures (`CAT-EXT-05` GiST extension opclass options,
//! `SQL-01` join alias lists with `SEARCH`/`CYCLE`, `FDW-1` `ANALYZE` on foreign tables).

#[path = "session_utility_wave72_tests.rs"]
mod wave72_tests;

use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave71_gist_ext_opclass_options_and_cte_search_join_aliases() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // CAT-EXT-05: PG 18.7 GiST extension opclass options + pg_get_indexdef + validation.
    s.simple_query(
        "CREATE EXTENSION pg_trgm; \
         CREATE EXTENSION hstore; \
         CREATE EXTENSION ltree; \
         CREATE EXTENSION intarray; \
         CREATE TABLE w71_op (s text, h hstore, l ltree, la ltree[], ia int[]); \
         CREATE INDEX w71_i_trgm ON w71_op USING gist (s gist_trgm_ops(siglen=64)); \
         CREATE INDEX w71_i_hstore ON w71_op USING gist (h gist_hstore_ops(siglen=32)); \
         CREATE INDEX w71_i_ltree ON w71_op USING gist (l gist_ltree_ops(siglen=28)); \
         CREATE INDEX w71_i_ltree_arr ON w71_op USING gist (la gist__ltree_ops(siglen=28)); \
         CREATE INDEX w71_i_int ON w71_op USING gist (ia gist__int_ops(numranges=100)); \
         CREATE INDEX w71_i_intbig ON w71_op USING gist (ia gist__intbig_ops(siglen=32));",
    )?;
    assert_eq!(
        scalar_text(&mut s, "SELECT pg_get_indexdef('w71_i_trgm'::regclass)")?,
        "CREATE INDEX w71_i_trgm ON public.w71_op USING gist (s gist_trgm_ops (siglen='64'))"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT pg_get_indexdef('w71_i_int'::regclass)")?,
        "CREATE INDEX w71_i_int ON public.w71_op USING gist (ia gist__int_ops (numranges='100'))"
    );

    // PG 18.7 gist_ltree_ops bounds (4..=2024) and multiple-of-4 validator.
    let err = s
        .simple_query("CREATE INDEX w71_bad_lt1 ON w71_op USING gist (l gist_ltree_ops(siglen=3));")
        .expect_err("ltree siglen=3");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.detail.as_deref(), Some("Valid values are between \"4\" and \"2024\"."));
    let err = s
        .simple_query("CREATE INDEX w71_bad_lt2 ON w71_op USING gist (l gist_ltree_ops(siglen=6));")
        .expect_err("ltree siglen=6");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "siglen value must be a multiple of 4");

    // Table named `gist` with BRIN index must not trigger GiST opclass option rules.
    s.simple_query("CREATE TABLE gist (c int); CREATE INDEX w71_gist_tbl_brin ON gist USING brin (c int4_minmax_multi_ops(values_per_range=16));")?;

    // SQL-01: join alias lists with SEARCH DEPTH FIRST / BREADTH FIRST / CYCLE + parenthesized single table.
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(a, b) AS ( \
               SELECT 1, 10 \
               UNION ALL \
               SELECT j.x + 1, j.y FROM (t JOIN (VALUES (1)) v(k) ON t.a = v.k) AS j(x, y, z) WHERE j.x < 3 \
             ) SEARCH DEPTH FIRST BY a SET seq \
             SELECT string_agg(a::text || ':' || seq::text, ',' ORDER BY seq) FROM t"
        )?,
        "1:{(1)},2:{(1),(2)}"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(a, b) AS ( \
               SELECT 1, 10 \
               UNION ALL \
               SELECT j.x + 1, j.y FROM t AS j(x, y) WHERE j.x < 2 \
             ) SEARCH BREADTH FIRST BY a SET seq \
             SELECT count(*)::text FROM t"
        )?,
        "2"
    );
    // Parenthesized single table with alias is a syntax error in PG 18.7 (42601).
    let err = s
        .simple_query(
            "WITH RECURSIVE t(a, b) AS ( \
               SELECT 1, 10 \
               UNION ALL \
               SELECT j.x + 1, j.y FROM (t) AS j(x, y) WHERE j.x < 2 \
             ) SEARCH BREADTH FIRST BY a SET seq SELECT * FROM t",
        )
        .expect_err("parenthesized single table alias");
    assert_eq!(err.sqlstate.code(), "42601");
    let err = s
        .simple_query(
            "WITH RECURSIVE t(a, b) AS ( \
               SELECT 1, 10 \
               UNION ALL \
               SELECT j.x + 1, j.y FROM (t JOIN (VALUES (1)) v(k) ON t.a = v.k) AS j(x, y, z, w) WHERE j.x < 2 \
             ) CYCLE a SET is_cycle USING path SELECT * FROM t",
        )
        .expect_err("too many join aliases");
    assert_eq!(err.sqlstate.code(), "42P10");

    // FDW-1: ANALYZE VERBOSE on a file_fdw CSV foreign table populates pg_class & pg_stats.
    let dir = std::env::temp_dir().join(format!("pgarbor_w71_fdw_{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("mkdir temp dir");
    let csv = dir.join("sample.csv");
    std::fs::write(&csv, "1,alpha\n2,beta\n3,\n").expect("write csv");
    let sql = format!(
        "CREATE EXTENSION file_fdw; \
         CREATE SERVER w71_fs FOREIGN DATA WRAPPER file_fdw; \
         CREATE FOREIGN TABLE w71_ft (a int, b text) SERVER w71_fs OPTIONS (filename '{}', format 'csv'); \
         ANALYZE VERBOSE w71_ft;",
        csv.display()
    );
    let res = s.simple_query(&sql);
    let _ = std::fs::remove_dir_all(&dir);
    res?;
    assert_eq!(
        scalar_text(&mut s, "SELECT reltuples::int::text || '/' || relpages::text FROM pg_class WHERE relname = 'w71_ft'")?,
        "3/1"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT string_agg(attname || ':' || (null_frac > 0)::text, ',' ORDER BY attname) FROM pg_stats WHERE tablename = 'w71_ft'")?,
        "a:false,b:true"
    );
    Ok(())
}
