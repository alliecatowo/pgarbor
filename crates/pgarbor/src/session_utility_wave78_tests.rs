//! End-to-end tests for Wave 78 closures: `SQL-34` (`ALTER ROLE` / `ALTER USER` non-PG clauses
//! return `42601`), `SQL-25` (`DO NOTHING`-only `MERGE` into a non-updatable view), `EXE-19`
//! (aggregate support-function DDL rejection + honest `STYPE = internal` `0A000`), and
//! `hash_builtin` (`lacks_hash_opclass` `42883` for `jsonpath` / `pg_snapshot` / `refcursor`).
use super::{scalar_text, Database, Result, SessionOptions};
use pgarbor_common::SqlState;

#[test]
fn wave78_sql34_sql25_exe19_and_hash_builtin() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // SQL-34: non-PG ALTER ROLE / ALTER USER clauses return 42601; valid RENAME TO succeeds.
    s.simple_query("CREATE ROLE w78_r; CREATE ROLE w78_m;")?;
    for bad in [
        "ALTER ROLE w78_r ADD MEMBER w78_m",
        "ALTER USER w78_r RENAME TO w78_r2 WITH PASSWORD 'x'",
        "ALTER USER w78_r ABORT ALL QUERIES",
    ] {
        let e = s
            .simple_query(bad)
            .expect_err(&format!("non-PG ALTER ROLE/USER must fail with 42601: {bad}"));
        assert_eq!(e.sqlstate, SqlState::SYNTAX_ERROR, "sql={bad}, got={e:?}");
    }
    s.simple_query("ALTER ROLE w78_r RENAME TO w78_r2;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT rolname FROM pg_catalog.pg_roles WHERE rolname = 'w78_r2'")?,
        "w78_r2"
    );

    // SQL-25: DO NOTHING-only MERGE on a non-updatable UNION view succeeds cleanly;
    // modifying MERGE action still rejects with 55000.
    s.simple_query("CREATE VIEW w78_uv AS SELECT 1 AS id UNION SELECT 2 AS id;")?;
    let ok = s.simple_query(
        "MERGE INTO w78_uv v USING (VALUES (1)) s(id) ON v.id = s.id \
         WHEN MATCHED THEN DO NOTHING;",
    )?;
    assert_eq!(ok[0].result.tag(), "MERGE 0");
    let err = s
        .simple_query(
            "MERGE INTO w78_uv v USING (VALUES (1)) s(id) ON v.id = s.id \
             WHEN MATCHED THEN DELETE;",
        )
        .expect_err("modifying MERGE into UNION view must reject with 55000");
    assert_eq!(err.sqlstate, SqlState(*b"55000"), "got={err:?}");

    // EXE-19: RETURNS SETOF aggregate support function rejected at DDL time (42804);
    // valid user-defined aggregate works; superuser STYPE=internal stays honest 0A000.
    s.simple_query(
        "CREATE FUNCTION w78_srf(s int, x int) RETURNS SETOF int LANGUAGE sql AS $$ SELECT s + x $$; \
         CREATE FUNCTION w78_add(s int, x int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT s + x $$;",
    )?;
    let srf_err = s
        .simple_query(
            "CREATE AGGREGATE w78_bad_agg(int) (SFUNC = w78_srf, STYPE = int, INITCOND = '0');",
        )
        .expect_err("SRF support function must fail at CREATE AGGREGATE");
    assert_eq!(srf_err.sqlstate, SqlState::DATATYPE_MISMATCH, "got={srf_err:?}");
    s.simple_query(
        "CREATE AGGREGATE w78_sum(int) (SFUNC = w78_add, STYPE = int, INITCOND = '0');",
    )?;
    assert_eq!(
        scalar_text(&mut s, "SELECT w78_sum(v)::text FROM (VALUES (10), (20), (5)) t(v)")?,
        "35"
    );
    s.simple_query(
        "CREATE AGGREGATE w78_int_agg(numeric) (SFUNC = pg_catalog.numeric_accum, STYPE = internal, FINALFUNC = pg_catalog.numeric_avg);",
    )?;
    let int_err = s
        .simple_query("SELECT w78_int_agg(v) FROM (VALUES (1::numeric), (2::numeric)) t(v)")
        .expect_err("STYPE=internal user aggregate must remain honest 0A000");
    assert_eq!(int_err.sqlstate, SqlState::FEATURE_NOT_SUPPORTED, "got={int_err:?}");

    // hash_builtin: newly added non-hashable built-in types return 42883.
    for q in [
        "SELECT pg_catalog.hash_array(ARRAY['$.a'::jsonpath])",
        "SELECT pg_catalog.hash_record(ROW('$.a'::jsonpath))",
    ] {
        let e = s.simple_query(q).expect_err("jsonpath has no hash opclass in PG 18.7");
        assert_eq!(e.sqlstate, SqlState::UNDEFINED_FUNCTION, "sql={q}, got={e:?}");
        assert_eq!(e.message, "could not identify a hash function for type jsonpath");
    }
    Ok(())
}

#[cfg(test)]
#[path = "session_utility_wave79_tests.rs"]
mod session_utility_wave79_tests;
