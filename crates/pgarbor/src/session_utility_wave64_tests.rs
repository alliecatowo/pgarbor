//! End-to-end tests for Wave 64 closures (`CAT-EXT-08`, `CAT-10`, `TYP-60`, `D-P2-2`).

use super::{scalar_text, Database, Result, SessionOptions};

#[path = "session_utility_wave65_tests.rs"]
mod session_utility_wave65_tests;

#[test]
fn wave64_cat_ext_08_cat10_typ60_and_cursor_into_precedence() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // CAT-EXT-08: ALTER EXTENSION plpgsql ADD/DROP TABLE with single-row pg_extension.
    s.simple_query("CREATE TABLE w64_ext_t(a int);")?;
    s.simple_query("ALTER EXTENSION plpgsql ADD TABLE w64_ext_t;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT count(*)::text FROM pg_extension WHERE extname = 'plpgsql'")?,
        "1"
    );
    let err = s.simple_query("DROP TABLE w64_ext_t;").expect_err("extension member drop requires detach or CASCADE");
    assert_eq!(err.sqlstate.code(), "2BP01");
    s.simple_query("ALTER EXTENSION plpgsql DROP TABLE w64_ext_t;")?;
    s.simple_query("DROP TABLE w64_ext_t;")?;

    // CAT-10: GRANT options on built-in role membership + no duplicates + REVOKE option vs full revoke.
    s.simple_query("GRANT pg_read_all_stats TO pg_monitor WITH ADMIN OPTION, INHERIT FALSE;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text || '|' || string_agg(admin_option::text || ':' || inherit_option::text || ':' || set_option::text, ',') FROM pg_auth_members WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "1|true:false:true"
    );
    s.simple_query("REVOKE ADMIN OPTION FOR pg_read_all_stats FROM pg_monitor;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text || '|' || string_agg(admin_option::text || ':' || inherit_option::text, ',') FROM pg_auth_members WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "1|false:false"
    );
    s.simple_query("REVOKE pg_read_all_stats FROM pg_monitor;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_auth_members WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "0"
    );

    // TYP-60: physical size of anonymous records matches live PG 18.7 oracle.
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT pg_column_size(ROW(1, 'abc'))::text || ',' || pg_column_size(ROW(1, 'a'))::text || ',' || pg_column_size(ROW(NULL::int, NULL::text))::text || ',' || pg_column_size(ROW())::text",
        )?,
        "32,30,24,24"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT pg_column_size(r)::text FROM (SELECT ROW(1, 'abc') AS r) sub")?,
        "32"
    );
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT pg_column_size(ROW(ARRAY[1,2,3]))::text || ',' || pg_column_size(ROW('a'::tsquery))::text || ',' || pg_column_size(ROW(point(1,2)))::text || ',' || pg_column_size(ROW('01:02:03+00'::timetz))::text || ',' || pg_column_size(ROW('08:00:2b:01:02:03'::macaddr))::text || ',' || pg_column_size(ROW('08:00:2b:01:02:03:04:05'::macaddr8))::text || ',' || pg_column_size(ROW(repeat('a', 126)))::text || ',' || pg_column_size(ROW(repeat('a', 127)))::text",
        )?,
        "57,46,40,36,30,32,151,155"
    );

    // D-P2-2: SELECT ... INTO takes 42601 precedence over top-level DML CTE in DECLARE CURSOR.
    s.simple_query("CREATE TABLE w64_c(a int);")?;
    let err = s
        .simple_query("BEGIN; DECLARE c_w64 CURSOR FOR WITH d AS (DELETE FROM w64_c RETURNING 1) SELECT 1 INTO w64_c2;")
        .expect_err("SELECT INTO with top-level DML CTE must fail 42601");
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "SELECT ... INTO is not allowed here");
    s.simple_query("ROLLBACK;")?;
    Ok(())
}
