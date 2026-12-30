//! End-to-end tests for Wave 68 closures (parallel DDL/analyze races, `CAT-EXT-03`, TS P2-3/P2-4,
//! `SQL-EXT-01`/`SQL-EXT-02`, and `SEC-LABEL-KIND`).

use super::{scalar_text, Database, Result, SessionOptions};

#[path = "session_utility_wave69_tests.rs"]
mod session_utility_wave69_tests;

#[test]
fn wave68_parallel_ddl_analyze_ts_and_seclabel_closures() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s1 = db.session("main", SessionOptions::default())?;
    let mut s2 = db.session("main", SessionOptions::default())?;

    // Group-9 subselect regression: CREATE TYPE + CREATE TEMP TABLE using that row type run in parallel DDL.
    s1.simple_query("BEGIN; CREATE TYPE w68_rec AS (x numeric); CREATE TEMP TABLE w68_pdt (id int, a w68_rec);")?;
    s2.simple_query("BEGIN; CREATE TABLE w68_peer(id int); INSERT INTO w68_peer VALUES (1);")?;
    s1.simple_query("INSERT INTO w68_pdt VALUES (1, ROW(1.5)::w68_rec);")?;
    assert_eq!(scalar_text(&mut s1, "SELECT count(*)::text FROM w68_pdt")?, "1");
    s2.simple_query("COMMIT;")?;
    s1.simple_query("COMMIT;")?;

    // Group-7 vacuum regression: ANALYZE clears relhassubclass even while another session holds parallel DDL lock.
    s2.simple_query("BEGIN; CREATE TABLE w68_holder(id int);")?;
    s1.simple_query("BEGIN; CREATE TABLE w68_parent(); CREATE TABLE w68_child() INHERITS (w68_parent);")?;
    s1.simple_query("DROP TABLE w68_child; ANALYZE w68_parent;")?;
    assert_eq!(
        scalar_text(&mut s1, "SELECT relhassubclass::text FROM pg_class WHERE oid = 'w68_parent'::regclass")?,
        "false"
    );
    s1.simple_query("COMMIT;")?;
    s2.simple_query("COMMIT;")?;

    // SEC-LABEL-KIND: SECURITY LABEL ON LARGE OBJECT checks provider before OID parse / LO existence (PG 18.7 22023).
    let err = s1
        .simple_query("SECURITY LABEL ON LARGE OBJECT 12345 IS 'x';")
        .expect_err("no seclabel provider loaded");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "no security label providers have been loaded");
    let err = s1
        .simple_query("SECURITY LABEL FOR no_such_provider ON LARGE OBJECT 9999999999999 IS 'x';")
        .expect_err("unknown provider before OID range check");
    assert_eq!(err.sqlstate.code(), "22023");
    assert!(err.message.contains("not loaded"), "msg={}", err.message);
    assert_eq!(
        scalar_text(
            &mut s1,
            "SELECT type || '|' || coalesce(schema, '<NULL>') || '|' || coalesce(name, '<NULL>') || '|' || identity \
             FROM pg_identify_object(2613, 12345, 0)",
        )?,
        "large object|<NULL>|<NULL>|12345"
    );

    // SQL-EXT-01: ALTER TRIGGER ... DEPENDS ON EXTENSION resolves cleanly (nonexistent ext -> 42704, not 0A000).
    s1.simple_query(
        "CREATE TABLE w68_trg_t(a int); \
         CREATE FUNCTION w68_trg_fn() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$; \
         CREATE TRIGGER w68_trg BEFORE INSERT ON w68_trg_t FOR EACH ROW EXECUTE FUNCTION w68_trg_fn();",
    )?;
    let err = s1
        .simple_query("ALTER TRIGGER w68_trg ON w68_trg_t DEPENDS ON EXTENSION no_such_w68_ext;")
        .expect_err("missing extension 42704");
    assert_eq!(err.sqlstate.code(), "42704");

    // CAT-EXT-TS P2-3: non-owner SET SCHEMA checks schema existence/CREATE before ownership.
    s1.simple_query("CREATE ROLE w68_u; CREATE SCHEMA w68_s_no_create; CREATE SCHEMA w68_s_ok; GRANT CREATE ON SCHEMA w68_s_ok TO w68_u;")?;
    s1.simple_query("SET ROLE w68_u;")?;
    let err = s1
        .simple_query("ALTER TEXT SEARCH CONFIGURATION pg_catalog.english SET SCHEMA no_such_w68_s;")
        .expect_err("3F000 before owner");
    assert_eq!(err.sqlstate.code(), "3F000");
    let err = s1
        .simple_query("ALTER TEXT SEARCH DICTIONARY pg_catalog.simple SET SCHEMA w68_s_no_create;")
        .expect_err("42501 schema before owner");
    assert_eq!(err.sqlstate.code(), "42501");
    assert!(err.message.contains("permission denied for schema"), "msg={}", err.message);
    let err = s1
        .simple_query("ALTER TEXT SEARCH CONFIGURATION pg_catalog.english SET SCHEMA w68_s_ok;")
        .expect_err("42501 owner");
    assert_eq!(err.sqlstate.code(), "42501");
    assert!(err.message.contains("must be owner"), "msg={}", err.message);
    s1.simple_query("RESET ROLE;")?;

    // CAT-EXT-TS P2-4: DROP TEXT SEARCH PARSER on moved built-in reports described schema-qualified name.
    s1.simple_query("BEGIN; ALTER TEXT SEARCH PARSER pg_catalog.default SET SCHEMA w68_s_ok;")?;
    let err = s1
        .simple_query("DROP TEXT SEARCH PARSER w68_s_ok.default;")
        .expect_err("2BP01 pinned parser");
    assert_eq!(err.sqlstate.code(), "2BP01");
    assert!(err.message.contains("w68_s_ok.\"default\""), "msg={}", err.message);
    s1.simple_query("ROLLBACK;")?;
    Ok(())
}
