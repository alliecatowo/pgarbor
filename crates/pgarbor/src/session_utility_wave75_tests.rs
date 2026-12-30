//! End-to-end tests for Wave 75 closures: `CAT-49` (`amvalidate` for bloom)
//! and `SQL-13` (`expr_agg.rs` user-defined aggregate + window calls).
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave75_amvalidate_bloom_and_user_agg() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query("CREATE EXTENSION bloom")?;

    // Every bloom opclass validates cleanly (`true`, no invalid notices).
    let ok = scalar_text(
        &mut s,
        "SELECT count(*)::text FROM pg_catalog.pg_opclass oc \
         JOIN pg_catalog.pg_am am ON am.oid = oc.opcmethod \
         WHERE am.amname = 'bloom' AND pg_catalog.amvalidate(oc.oid)",
    )?;
    let total = scalar_text(
        &mut s,
        "SELECT count(*)::text FROM pg_catalog.pg_opclass oc \
         JOIN pg_catalog.pg_am am ON am.oid = oc.opcmethod \
         WHERE am.amname = 'bloom'",
    )?;
    assert_eq!(ok, total, "expected all bloom opclasses to validate true");
    assert_ne!(total, "0", "expected bloom opclasses to exist");

    // An incomplete bloom opclass (missing required hash support proc 1) validates false.
    s.simple_query(
        "CREATE OPERATOR CLASS w75_bad_bloom FOR TYPE int4 USING bloom AS OPERATOR 1 = (int4, int4);",
    )?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT pg_catalog.amvalidate(oc.oid)::text FROM pg_catalog.pg_opclass oc \
             WHERE oc.opcname = 'w75_bad_bloom'",
        )?,
        "false"
    );

    // User-defined aggregate + window call exercise `expr_agg.rs` paths cleanly.
    s.simple_query(
        "CREATE FUNCTION w75_add(int, int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT $1 + $2 $$; \
         CREATE AGGREGATE w75_sum(int) (SFUNC = w75_add, STYPE = int, INITCOND = '0'); \
         CREATE TABLE w75_t (k int, v int); \
         INSERT INTO w75_t VALUES (1, 10), (1, 20), (2, 5);",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT w75_sum(v)::text FROM w75_t")?, "35");
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT string_agg(x::text, ',' ORDER BY k) FROM \
             (SELECT k, w75_sum(v) OVER (PARTITION BY k) AS x FROM w75_t GROUP BY k, v) s",
        )?,
        "30,30,5"
    );
    Ok(())
}

#[path = "session_utility_wave76_tests.rs"]
mod wave76_tests;
