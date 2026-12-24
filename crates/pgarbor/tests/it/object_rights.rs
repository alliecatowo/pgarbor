//! Who may maintain, drop and comment on an object they do not own.

use crate::support;

use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn maintenance_and_drops_ask_for_their_rights() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in [
        "CREATE ROLE u",
        "CREATE ROLE g",
        "CREATE ROLE so",
        "CREATE ROLE adm CREATEROLE",
        "CREATE ROLE mem",
        "CREATE ROLE tgt",
        "GRANT tgt TO adm WITH ADMIN OPTION",
        "GRANT tgt TO mem",
        "CREATE SCHEMA c AUTHORIZATION so",
        "GRANT USAGE ON SCHEMA c TO u, g",
        "CREATE TABLE c.s(a int PRIMARY KEY, b int)",
        "CREATE INDEX si ON c.s(b)",
        "ALTER TABLE c.s CLUSTER ON si",
        "GRANT SELECT ON c.s TO u",
        "CREATE MATERIALIZED VIEW c.m AS SELECT a FROM c.s",
        "GRANT MAINTAIN ON c.s, c.m TO g",
        "CREATE TYPE c.ct AS (x int)",
        "CREATE DOMAIN c.d AS int",
        "CREATE FUNCTION c.f(int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE OPERATOR c.=== (LEFTARG = int, RIGHTARG = int, FUNCTION = int4eq)",
        "CREATE TABLE c.i(a int)",
        "CREATE TABLE c.ic() INHERITS (c.i)",
        "ALTER TABLE c.i OWNER TO u",
        "SET ROLE u",
    ] {
        execute(&mut s, sql);
    }
    for (sql, error) in [
        ("CLUSTER c.s", "permission denied for table s"),
        ("CLUSTER c.s USING si", "permission denied for table s"),
        ("CLUSTER c.s USING nosuch", "permission denied for table s"),
        ("REINDEX TABLE c.s", "permission denied for table s"),
        ("REINDEX TABLE CONCURRENTLY c.s", "permission denied for table s"),
        ("REINDEX INDEX c.si", "permission denied for index si"),
        ("REINDEX TABLE pg_class", "permission denied for table pg_class"),
        ("REINDEX INDEX pg_class_oid_index", "permission denied for index pg_class_oid_index"),
        ("REFRESH MATERIALIZED VIEW c.m", "permission denied for materialized view m"),
        ("ALTER TABLE c.s SET WITHOUT CLUSTER", "must be owner of table s"),
        ("ALTER TABLE c.i ALTER a SET NOT NULL", "must be owner of table ic"),
        ("ALTER TABLE c.i ADD CHECK (a > 0)", "must be owner of table ic"),
        ("DROP TABLE c.s", "must be owner of table s"),
        ("DROP TYPE c.ct", "must be owner of type c.ct"),
        ("DROP FUNCTION c.f(int)", "must be owner of function c.f"),
        ("DROP OPERATOR c.===(int, int)", "must be owner of operator c.==="),
        ("ALTER FUNCTION c.f(int) SET SCHEMA c", "permission denied for schema c"),
        ("DROP OWNED BY so", "permission denied to drop objects"),
        ("COMMENT ON ROLE u IS 'x'", "permission denied"),
    ] {
        assert_eq!(seen(&mut s, sql), format!("42501 {error}"), "{sql}");
    }
    // Membership in a role is not enough to comment on it; CREATEROLE with its ADMIN option is.
    execute(&mut s, "SET ROLE mem");
    assert_eq!(seen(&mut s, "COMMENT ON ROLE tgt IS 'x'"), "42501 permission denied");
    for sql in [
        "SET ROLE adm", "COMMENT ON ROLE tgt IS 'x'",
        "SET ROLE g", "CLUSTER c.s", "REINDEX TABLE c.s", "REINDEX INDEX c.si", "REFRESH MATERIALIZED VIEW c.m",
        // The owner of the schema drops what is in it, whoever owns that.
        "SET ROLE so", "DROP MATERIALIZED VIEW c.m", "DROP INDEX c.si", "DROP TABLE c.s", "DROP TYPE c.ct", "DROP DOMAIN c.d",
        "DROP FUNCTION c.f(int)", "DROP OPERATOR c.===(int, int)", "DROP TABLE c.i CASCADE",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "ALTER SCHEMA c OWNER TO u"), "42501 must be able to SET ROLE \"u\"");
}
