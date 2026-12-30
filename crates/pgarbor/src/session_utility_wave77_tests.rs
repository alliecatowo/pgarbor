//! End-to-end tests for Wave 77 closures: `SQL-34` (`ALTER SCHEMA` non-PG operations return `42601`)
//! and `SQL-01` (`cte_search.rs` using `parser::parse_one` for `CYCLE` / `SEARCH` recursive CTEs).
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave77_sql34_alter_schema_and_sql01_cte_search_cycle() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // SQL-34: ALTER SCHEMA supports only RENAME TO and OWNER TO (PG 18.7 gram.y).
    s.simple_query("CREATE SCHEMA w77_s;")?;
    for bad in [
        "ALTER SCHEMA w77_s SET DEFAULT COLLATE \"C\"",
        "ALTER SCHEMA w77_s ADD REPLICA r1",
        "ALTER SCHEMA w77_s DROP REPLICA r1",
        "ALTER SCHEMA w77_s SET OPTIONS (foo = 'bar')",
    ] {
        let e = s.simple_query(bad).expect_err("non-PG ALTER SCHEMA must fail with 42601");
        assert_eq!(e.sqlstate, pgarbor_common::SqlState::SYNTAX_ERROR, "sql={bad}, got={e:?}");
    }
    s.simple_query("ALTER SCHEMA w77_s RENAME TO w77_s2; ALTER SCHEMA w77_s2 OWNER TO postgres;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname = 'w77_s2'")?,
        "w77_s2"
    );

    // SQL-01: recursive CTE CYCLE with E'...' marks (incl. E'\\n' / E'\\') and SEARCH DEPTH FIRST.
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE g(a, b) AS (VALUES (1, 2), (2, 1), (2, 3)), \
             r(x) AS ( \
               SELECT 1 \
               UNION ALL \
               SELECT g.b FROM r JOIN g ON g.a = r.x \
             ) CYCLE x SET is_cycle TO E'Y' DEFAULT E'N' USING path \
             SELECT string_agg(x || ':' || is_cycle, ',' ORDER BY path) FROM r",
        )?,
        "1:N,2:N,1:Y,3:N"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE g(a, b) AS (VALUES (1, 2), (2, 1)), \
             r(x) AS ( \
               SELECT 1 \
               UNION ALL \
               SELECT g.b FROM r JOIN g ON g.a = r.x \
             ) CYCLE x SET is_cycle TO E'\\\\n' DEFAULT E'\\\\' USING path \
             SELECT string_agg(octet_length(is_cycle)::text, ',' ORDER BY path) FROM r",
        )?,
        "1,1,2"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "WITH RECURSIVE t(id, parent) AS (VALUES (1, NULL::int), (2, 1), (3, 1), (4, 2)), \
             r(id) AS ( \
               SELECT id FROM t WHERE parent IS NULL \
               UNION ALL \
               SELECT t.id FROM t JOIN r ON t.parent = r.id \
             ) SEARCH DEPTH FIRST BY id SET ordercol \
             SELECT string_agg(id::text, ',' ORDER BY ordercol) FROM r",
        )?,
        "1,2,4,3"
    );
    Ok(())
}

#[cfg(test)]
#[path = "session_utility_wave78_tests.rs"]
mod session_utility_wave78_tests;
