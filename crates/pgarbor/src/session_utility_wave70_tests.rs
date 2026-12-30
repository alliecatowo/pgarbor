//! End-to-end tests for Wave 70 closures (`TYP-53` anonymous record coercion, `SQL-28` trigger
//! `WHEN` system columns).

#[path = "session_utility_wave71_tests.rs"]
mod wave71_tests;

use super::{scalar_text, Database, Result, SessionOptions};

#[test]
fn wave70_anon_record_coercion_and_trigger_when_sys_cols() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // TYP-53: unshaped anonymous record coercion to named composite & anonymous record.
    s.simple_query("CREATE TYPE w70_c AS (a int, b text);")?;
    assert_eq!(scalar_text(&mut s, "SELECT ((ROW(1, NULL)::record)::w70_c)::text")?, "(1,)");
    assert_eq!(scalar_text(&mut s, "SELECT ((ROW(1, 'hello')::record)::w70_c)::text")?, "(1,hello)");
    assert_eq!(scalar_text(&mut s, "SELECT ((ROW(1, NULL)::record)::record)::text")?, "(1,)");

    // Dropped target column preserved cleanly when coercing anonymous record.
    s.simple_query("CREATE TYPE w70_drop AS (a int, dead int, b text); ALTER TYPE w70_drop DROP ATTRIBUTE dead CASCADE;")?;
    assert_eq!(scalar_text(&mut s, "SELECT ((ROW(7, 'ok')::record)::w70_drop)::text")?, "(7,ok)");

    // Column-count mismatch still raises 42846 with PG's DETAIL.
    let err = s.simple_query("SELECT (ROW(1)::record)::w70_c;").expect_err("too few columns");
    assert_eq!(err.sqlstate.code(), "42846");
    assert_eq!(err.detail.as_deref(), Some("Input has too few columns."));
    let err = s.simple_query("SELECT (ROW(1, 'x', 3)::record)::w70_c;").expect_err("too many columns");
    assert_eq!(err.sqlstate.code(), "42846");
    assert_eq!(err.detail.as_deref(), Some("Input has too many columns."));

    // Array field inside unshaped anonymous record (Auditor A P1-1) & domain constraints (P1-2).
    s.simple_query("CREATE TYPE w70_arr_c AS (a int[]);")?;
    assert_eq!(scalar_text(&mut s, "SELECT ((ROW(ARRAY[1,2])::record)::w70_arr_c)::text")?, "(\"{1,2}\")");
    s.simple_query("CREATE DOMAIN w70_nn AS int NOT NULL; CREATE TYPE w70_nn_c AS (a w70_nn);")?;
    let err = s.simple_query("SELECT (ROW(NULL)::record)::w70_nn_c;").expect_err("domain NOT NULL");
    assert_eq!(err.sqlstate.code(), "23502");
    s.simple_query("CREATE DOMAIN w70_pos AS int CHECK (VALUE > 0); CREATE TYPE w70_pos_c AS (a w70_pos);")?;
    let err = s.simple_query("SELECT (ROW(-1)::record)::w70_pos_c;").expect_err("domain CHECK");
    assert_eq!(err.sqlstate.code(), "23514");

    // SQL-28: system columns in trigger WHEN conditions (PG 18.7 trigger.c:626).
    s.simple_query(
        "CREATE TABLE w70_t(id int, v text); \
         CREATE TABLE w70_log(msg text); \
         CREATE FUNCTION w70_tf() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN \
           INSERT INTO w70_log VALUES (TG_OP || ':' || TG_WHEN); \
           RETURN COALESCE(NEW, OLD); \
         END; $$; \
         CREATE TRIGGER w70_aft_ins AFTER INSERT ON w70_t FOR EACH ROW \
           WHEN (NEW.ctid IS NOT NULL AND NEW.xmin IS NOT NULL) EXECUTE FUNCTION w70_tf(); \
         CREATE TRIGGER w70_bef_upd BEFORE UPDATE ON w70_t FOR EACH ROW \
           WHEN (OLD.ctid IS NOT NULL AND OLD.xmin = OLD.xmin) EXECUTE FUNCTION w70_tf(); \
         CREATE TRIGGER w70_aft_upd AFTER UPDATE ON w70_t FOR EACH ROW \
           WHEN (OLD.ctid <> NEW.ctid) EXECUTE FUNCTION w70_tf(); \
         CREATE TRIGGER w70_bef_del BEFORE DELETE ON w70_t FOR EACH ROW \
           WHEN (OLD.tableoid = 'w70_t'::regclass) EXECUTE FUNCTION w70_tf();",
    )?;
    // BEFORE trigger referencing NEW system column stays 0A000 per PG 18.7 trigger.c:639-643.
    let err = s
        .simple_query("CREATE TRIGGER w70_bad BEFORE INSERT ON w70_t FOR EACH ROW WHEN (NEW.ctid IS NOT NULL) EXECUTE FUNCTION w70_tf();")
        .expect_err("BEFORE NEW.ctid");
    assert_eq!(err.sqlstate.code(), "0A000");

    s.simple_query("INSERT INTO w70_t VALUES (1, 'a');")?;
    s.simple_query("UPDATE w70_t SET v = 'b' WHERE id = 1;")?;
    s.simple_query("DELETE FROM w70_t WHERE id = 1;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT string_agg(msg, ',' ORDER BY ctid) FROM w70_log")?,
        "INSERT:AFTER,UPDATE:BEFORE,UPDATE:AFTER,DELETE:BEFORE"
    );
    let tdef = scalar_text(
        &mut s,
        "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'w70_bef_upd'",
    )?;
    assert!(tdef.contains("old.ctid"), "tdef={tdef}");
    assert!(tdef.contains("old.xmin"), "tdef={tdef}");
    Ok(())
}
