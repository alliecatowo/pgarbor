//! Smoke tests for Wave 79 decompositions: `formatting` (`EEEE` scientific notation with
//! `e.unsigned_abs()`), `contrib/vector` distance ops, `pg_jsonschema` validation, `CREATE TABLE`
//! / `CREATE AGGREGATE` / `ALTER TABLE`, and `pg_get_viewdef` deparsing.
use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave79_formatting_vector_jsonschema_ddl_and_deparse() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // formatting: scientific notation EEEE across positive, negative, zero, and tiny floats.
    assert_eq!(
        scalar_text(&mut s, "SELECT trim(to_char(1.23e-45::float8, '9.99EEEE'))")?,
        "1.23e-45"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT trim(to_char(-1234.5::float8, '9.99EEEE'))")?,
        "-1.23e+03"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT trim(to_char(0.0::float8, '9.99EEEE'))")?,
        "0.00e+00"
    );

    // contrib/vector + pg_jsonschema extensions.
    s.simple_query("CREATE EXTENSION vector; CREATE EXTENSION pg_jsonschema;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT ('[1,2,3]'::vector <-> '[4,6,3]'::vector)::text")?,
        "5"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            r#"SELECT json_matches_schema('{"type":"object","required":["id"]}', '{"id":1}'::json)::text"#,
        )?,
        "true"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            r#"SELECT json_matches_schema('{"type":"object","required":["id"]}', '{}'::json)::text"#,
        )?,
        "false"
    );

    // CREATE TABLE + ALTER TABLE + CREATE AGGREGATE + pg_get_viewdef deparse.
    s.simple_query(
        "CREATE TABLE w79_t(id int primary key, v int not null); \
         ALTER TABLE w79_t ADD COLUMN tag text DEFAULT 'ok'; \
         INSERT INTO w79_t(id, v) VALUES (1, 10), (2, 20); \
         CREATE FUNCTION w79_add(a int, b int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT a + b $$; \
         CREATE AGGREGATE w79_sum(int) (SFUNC = w79_add, STYPE = int, INITCOND = '0'); \
         CREATE VIEW w79_v AS SELECT id, v, tag FROM w79_t WHERE v >= 10;",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT w79_sum(v)::text FROM w79_v")?, "30");
    let viewdef = scalar_text(&mut s, "SELECT pg_catalog.pg_get_viewdef('w79_v'::regclass)")?;
    assert!(viewdef.contains("w79_t") && viewdef.contains("tag"), "unexpected viewdef: {viewdef}");
    Ok(())
}

#[cfg(test)]
#[path = "session_utility_wave80_tests.rs"]
mod session_utility_wave80_tests;
