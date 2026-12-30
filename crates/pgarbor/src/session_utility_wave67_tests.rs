//! End-to-end tests for Wave 67 closures (`SQL-01`, `CAT-EXT-TS`, `CAT-10`).

use super::{scalar_text, Database, Result, SessionOptions};

#[path = "session_utility_wave68_tests.rs"]
mod session_utility_wave68_tests;

#[test]
fn wave67_sql01_cat_ext_ts_and_cat10_closures() -> Result<()> {
    let db = Database::in_memory()?;
    let mut s = db.session("main", SessionOptions::default())?;

    // SQL-01: invalid ALTER TABLE ... ALTER CONSTRAINT trailing tokens report PG 18.7 42601.
    s.simple_query("CREATE TABLE w67_ac(a int, CONSTRAINT w67_ac_chk CHECK (a > 0));")?;
    for (sql, pos) in [
        ("ALTER TABLE w67_ac ALTER CONSTRAINT w67_ac_chk FOO;", 48),
        ("ALTER TABLE w67_ac ALTER CONSTRAINT w67_ac_chk NOT FOO;", 52),
        ("ALTER TABLE w67_ac ALTER CONSTRAINT w67_ac_chk INITIALLY BOGUS;", 58),
        ("ALTER TABLE w67_ac ALTER CONSTRAINT w67_ac_chk NO DEFERRABLE;", 51),
    ] {
        let err = s.simple_query(sql).expect_err(sql);
        assert_eq!(err.sqlstate.code(), "42601", "sql={sql}");
        assert_eq!(err.position, Some(pos), "sql={sql} err={err:?}");
    }
    let err = s
        .simple_query("ALTER TABLE w67_ac ALTER CONSTRAINT w67_ac_chk NOT VALID;")
        .expect_err("NOT VALID remains 0A000");
    assert_eq!(err.sqlstate.code(), "0A000");

    // CAT-EXT-TS: altering built-in text search configs, dictionaries, parsers, and templates.
    s.simple_query("CREATE SCHEMA w67_ts_s; CREATE ROLE w67_ts_u;")?;
    s.simple_query("BEGIN;")?;
    s.simple_query("ALTER TEXT SEARCH CONFIGURATION pg_catalog.english RENAME TO w67_english;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT count(*)::text FROM pg_ts_config WHERE oid = 13248")?,
        "1"
    );
    assert_eq!(
        scalar_text(&mut s, "SELECT cfgname FROM pg_ts_config WHERE oid = 13248")?,
        "w67_english"
    );
    s.simple_query("ALTER TEXT SEARCH CONFIGURATION pg_catalog.w67_english SET SCHEMA w67_ts_s;")?;
    s.simple_query("ALTER TEXT SEARCH CONFIGURATION w67_ts_s.w67_english ALTER MAPPING FOR asciiword WITH simple;")?;
    s.simple_query("ALTER TEXT SEARCH DICTIONARY pg_catalog.simple (ACCEPT = false);")?;
    s.simple_query("ALTER TEXT SEARCH DICTIONARY pg_catalog.simple RENAME TO w67_simple;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT count(*)::text FROM pg_ts_dict WHERE oid = 3765")?,
        "1"
    );
    s.simple_query("ALTER TEXT SEARCH PARSER pg_catalog.default RENAME TO w67_default_prs;")?;
    s.simple_query("ALTER TEXT SEARCH TEMPLATE pg_catalog.simple RENAME TO w67_simple_tmpl;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text || '|' || (SELECT count(*)::text FROM pg_ts_template WHERE oid = 3727) \
             FROM pg_ts_parser WHERE oid = 3722",
        )?,
        "1|1"
    );
    s.simple_query("ROLLBACK;")?;
    assert_eq!(
        scalar_text(&mut s, "SELECT cfgname FROM pg_ts_config WHERE oid = 13248")?,
        "english"
    );
    s.simple_query("GRANT USAGE ON SCHEMA w67_ts_s TO w67_ts_u;")?;
    s.simple_query("SET ROLE w67_ts_u;")?;
    let err = s
        .simple_query("ALTER TEXT SEARCH PARSER pg_catalog.default SET SCHEMA w67_ts_s;")
        .expect_err("schema CREATE check precedes superuser check");
    assert_eq!(err.sqlstate.code(), "42501");
    assert!(err.message.contains("permission denied for schema"), "msg={}", err.message);
    s.simple_query("RESET ROLE;")?;
    s.simple_query("GRANT CREATE ON SCHEMA w67_ts_s TO w67_ts_u;")?;
    s.simple_query("SET ROLE w67_ts_u;")?;
    let err = s
        .simple_query("ALTER TEXT SEARCH PARSER pg_catalog.default SET SCHEMA w67_ts_s;")
        .expect_err("non-superuser cannot alter parser");
    assert_eq!(err.sqlstate.code(), "42501");
    assert!(err.message.contains("must be superuser"), "msg={}", err.message);
    s.simple_query("RESET ROLE;")?;

    // CAT-10: revoking built-in role memberships uses cluster-shared RoleMembership::dropped tombstones.
    s.simple_query("BEGIN;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT oid::text FROM pg_auth_members \
             WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "10309"
    );
    s.simple_query("REVOKE pg_read_all_stats FROM pg_monitor;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_auth_members \
             WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "0"
    );
    s.simple_query("ROLLBACK;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT oid::text FROM pg_auth_members \
             WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "10309"
    );

    // Cross-DB consistency: materialized-override revoke and unmaterialized revoke both replicate via shared catalog.
    s.simple_query("CREATE DATABASE w67_other;")?;
    s.simple_query("GRANT pg_read_all_stats TO pg_monitor WITH ADMIN OPTION, INHERIT FALSE;")?;
    s.simple_query("REVOKE pg_read_all_stats FROM pg_monitor;")?;
    s.simple_query("REVOKE pg_read_all_settings FROM pg_monitor;")?;
    let mut other = db.session("main", SessionOptions { database: "w67_other".into(), ..SessionOptions::default() })?;
    assert_eq!(
        scalar_text(
            &mut other,
            "SELECT count(*)::text FROM pg_auth_members \
             WHERE roleid IN ('pg_read_all_stats'::regrole, 'pg_read_all_settings'::regrole) \
               AND member = 'pg_monitor'::regrole",
        )?,
        "0"
    );
    other.simple_query("GRANT pg_read_all_stats TO pg_monitor;")?;
    assert_eq!(
        scalar_text(
            &mut s,
            "SELECT count(*)::text FROM pg_auth_members \
             WHERE roleid = 'pg_read_all_stats'::regrole AND member = 'pg_monitor'::regrole",
        )?,
        "1"
    );
    Ok(())
}
