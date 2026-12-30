//! End-to-end tests for Wave 73 closures (`SQL-16` exclusion constraint operator resolution,
//! `SQL-25` view `ON CONFLICT` with sublink/non-simple columns & whole-row refs,
//! `TYP-42` `XMLSERIALIZE INDENT` with internal DTD subset).

use super::{scalar_text, Database, Result, SessionOptions};

#[path = "session_utility_wave74_tests.rs"]
mod wave74_tests;

#[test]
fn wave73_exclusion_constraint_srf_operator_returns_42809() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "CREATE EXTENSION btree_gist; \
         CREATE TABLE w73_ex_ok (a int, EXCLUDE USING gist (a WITH =)); \
         CREATE FUNCTION w73_srf_eq(int, int) RETURNS SETOF boolean LANGUAGE sql IMMUTABLE AS \
           'SELECT $1 = $2'; \
         CREATE OPERATOR === (LEFTARG = int, RIGHTARG = int, PROCEDURE = w73_srf_eq);",
    )?;
    // SRF/non-commutative operator rejects with 42809 (NOT 0A000 SQL-16).
    let err = s
        .simple_query("CREATE TABLE w73_ex_bad (a int, EXCLUDE USING gist (a WITH ===));")
        .expect_err("SRF operator in exclusion constraint");
    assert_eq!(err.sqlstate.code(), "42809", "err={err}");
    assert!(err.message.contains("is not commutative"), "err={err}");
    Ok(())
}

#[test]
fn wave73_view_on_conflict_sublink_and_whole_row() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    s.simple_query(
        "CREATE TABLE w73_ref (id int PRIMARY KEY, label text); \
         INSERT INTO w73_ref VALUES (1, 'one'), (2, 'two'); \
         CREATE TABLE w73_base (id int PRIMARY KEY, val text); \
         INSERT INTO w73_base VALUES (1, 'init'); \
         CREATE VIEW w73_v AS \
           SELECT b.id, b.val, (SELECT r.label FROM w73_ref r WHERE r.id = b.id) AS lbl \
           FROM w73_base b;",
    )?;
    // INSERT ... ON CONFLICT DO UPDATE through view exercising EXCLUDED.<sublink_col>,
    // nested (SELECT EXCLUDED.<sublink_col>), WHERE EXCLUDED.<sublink_col>, and whole-row EXCLUDED.
    s.simple_query(
        "INSERT INTO w73_v (id, val) VALUES (1, 'upd') \
         ON CONFLICT (id) DO UPDATE SET \
           val = EXCLUDED.val || ':' || COALESCE(EXCLUDED.lbl, 'none') || ':' || \
                 COALESCE((SELECT EXCLUDED.lbl), 'none') || ':' || (EXCLUDED::text) \
         WHERE EXCLUDED.lbl = 'one';",
    )?;
    assert_eq!(scalar_text(&mut s, "SELECT val FROM w73_base WHERE id = 1")?, "upd:one:one:(1,upd,one)");
    Ok(())
}

#[test]
fn wave73_xmlserialize_indent_internal_dtd_subset() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;
    let doc_out = scalar_text(
        &mut s,
        r#"SELECT xmlserialize(DOCUMENT '<!DOCTYPE a [<!ELEMENT a (b*)><!ENTITY x "hi">]><a><b>&x;</b><b>2</b></a>' AS text INDENT)"#,
    )?;
    assert_eq!(
        doc_out,
        "<!DOCTYPE a [\n<!ELEMENT a (b*)>\n<!ENTITY x \"hi\">\n]>\n<a>\n  <b>&x;</b>\n  <b>2</b>\n</a>"
    );
    let content_out = scalar_text(
        &mut s,
        r#"SELECT xmlserialize(CONTENT '<!DOCTYPE a [<!ELEMENT a (#PCDATA)>]><a>hi</a>' AS text INDENT)"#,
    )?;
    assert_eq!(content_out, "<!DOCTYPE a [\n<!ELEMENT a (#PCDATA)>\n]>\n<a>hi</a>\n");
    let no_indent = scalar_text(
        &mut s,
        r#"SELECT xmlserialize(DOCUMENT '<!DOCTYPE a [<!ELEMENT a (#PCDATA)>]><a>hi</a>' AS text NO INDENT)"#,
    )?;
    assert_eq!(no_indent, "<!DOCTYPE a [<!ELEMENT a (#PCDATA)>]><a>hi</a>");
    let sys_hdr = scalar_text(
        &mut s,
        r#"SELECT xmlserialize(DOCUMENT '<!DOCTYPE a SYSTEM ''foo.dtd''><a>hi</a>' AS text INDENT)"#,
    )?;
    assert_eq!(sys_hdr, "<!DOCTYPE a SYSTEM \"foo.dtd\">\n<a>hi</a>");
    Ok(())
}
