//! Commands on objects of another role: who may run them, and how the refusal names the object. Results are
//! PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn new_session(dir: &tempfile::TempDir) -> (Database, Session) {
    let db = Database::create(&dir.path().join("owner.pga"), OpenOptions::default()).unwrap();
    let s = session(&db, "main");
    (db, s)
}

fn denied(s: &mut Session, sql: &str, message: &str) {
    let e = s.simple_query(sql).expect_err(sql);
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", message), "{sql}");
}

#[test]
fn only_the_owner_alters_and_only_a_maintainer_rebuilds() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE ROLE m; CREATE ROLE g; GRANT pg_maintain TO m; \
         CREATE TABLE t(a int); CREATE UNIQUE INDEX i ON t(a); INSERT INTO t VALUES (2), (1); \
         CREATE TRIGGER x BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION suppress_redundant_updates_trigger(); \
         CREATE MATERIALIZED VIEW v AS SELECT a FROM t; GRANT SELECT ON v TO PUBLIC; \
         GRANT MAINTAIN ON t, v TO g; CREATE TYPE c AS (a int); \
         CREATE TABLE p(a int) PARTITION BY LIST (a); CREATE TABLE q(a int); SET ROLE r",
    );
    for (sql, message) in [
        ("ALTER TABLE t DISABLE TRIGGER x", "must be owner of table t"),
        ("ALTER TABLE t DISABLE TRIGGER ALL", "must be owner of table t"),
        ("ALTER TABLE t CLUSTER ON i", "must be owner of table t"),
        ("ALTER TABLE t SET WITHOUT CLUSTER", "must be owner of table t"),
        ("ALTER TABLE t DROP COLUMN nope", "must be owner of table t"),
        ("ALTER MATERIALIZED VIEW v CLUSTER ON nope", "must be owner of materialized view v"),
        ("ALTER TYPE c ADD ATTRIBUTE b int", "must be owner of table c"),
        ("ALTER TABLE p ATTACH PARTITION q FOR VALUES IN (1)", "must be owner of table p"),
        ("CLUSTER t USING nope", "permission denied for table t"),
        ("REINDEX TABLE t", "permission denied for table t"),
        ("REINDEX INDEX i", "permission denied for index i"),
        ("REINDEX TABLE CONCURRENTLY t", "permission denied for table t"),
        ("REINDEX SYSTEM", "must be owner of database postgres"),
        ("REINDEX DATABASE", "must be owner of database postgres"),
        ("REINDEX SCHEMA public", "must be owner of schema public"),
        ("REFRESH MATERIALIZED VIEW v", "permission denied for materialized view v"),
        ("REFRESH MATERIALIZED VIEW CONCURRENTLY v", "permission denied for materialized view v"),
        ("REFRESH MATERIALIZED VIEW t", "permission denied for table t"),
    ] {
        denied(&mut s, sql, message);
    }
    // MAINTAIN is enough to rebuild, and a refresh reads the tables as the owner of the view.
    for role in ["m", "g"] {
        execute(&mut s, &format!("RESET ROLE; INSERT INTO t SELECT max(a) + 1 FROM t; SET ROLE {role}"));
        execute(&mut s, "CLUSTER t USING i; REINDEX TABLE t; REINDEX INDEX i; REFRESH MATERIALIZED VIEW v");
        denied(&mut s, "ALTER TABLE t CLUSTER ON i", "must be owner of table t");
    }
    execute(&mut s, "RESET ROLE");
    assert_eq!(rows(&mut s, "SELECT count(*) FROM v"), vec![vec![Datum::Int8(4)]]);
    // MAINTAIN on a partitioned table does not reach its partitions.
    execute(
        &mut s,
        "CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2); \
         CREATE INDEX pi ON p(a); GRANT MAINTAIN ON p, p2 TO g; SET ROLE g",
    );
    execute(&mut s, "CLUSTER p USING pi");
    let clustered = "SELECT indrelid::regclass::text FROM pg_index WHERE indisclustered AND indrelid <> 't'::regclass";
    assert_eq!(rows(&mut s, clustered), vec![vec![Datum::text("p2")]]);
}

#[test]
fn owner_errors_name_the_object_as_the_command_does() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE ROLE d; CREATE ROLE w; GRANT d TO w WITH INHERIT FALSE; CREATE SCHEMA s; \
         GRANT USAGE, CREATE ON SCHEMA s TO r; \
         CREATE FUNCTION s.f() RETURNS int LANGUAGE sql AS 'select 1'; \
         CREATE PROCEDURE s.p() LANGUAGE sql AS 'select 1'; \
         CREATE AGGREGATE s.ag(int) (sfunc = int4pl, stype = int); \
         CREATE COLLATION s.co (locale = 'C'); CREATE TABLE s.t(a int, b int); \
         CREATE STATISTICS s.st ON a, b FROM s.t; CREATE POLICY po ON s.t; \
         CREATE TEXT SEARCH CONFIGURATION s.tc (copy = simple); CREATE OPERATOR FAMILY s.opf USING btree; \
         SET ROLE r",
    );
    for (sql, object) in [
        ("DROP FUNCTION s.f()", "function s.f"),
        ("DROP ROUTINE s.f()", "routine s.f"),
        ("DROP PROCEDURE s.p", "procedure s.p"),
        ("DROP AGGREGATE s.ag(int)", "aggregate s.ag"),
        ("DROP FUNCTION lower(text)", "function lower"),
        ("DROP TYPE int4", "type integer"),
        ("DROP COLLATION s.co", "collation s.co"),
        ("DROP STATISTICS s.st", "statistics object s.st"),
        ("DROP TABLE s.t", "table t"),
        ("DROP TEXT SEARCH CONFIGURATION s.tc", "text search configuration s.tc"),
        ("DROP OPERATOR FAMILY s.opf USING btree", "operator family btree.s.opf"),
        ("ALTER FUNCTION s.f() STABLE", "function s.f"),
        ("ALTER FUNCTION s.f() RENAME TO x", "function f"),
        ("ALTER PROCEDURE s.p() RENAME TO x", "function p"),
        ("ALTER AGGREGATE s.ag(int) RENAME TO x", "function ag"),
        ("CREATE OR REPLACE FUNCTION s.f() RETURNS int LANGUAGE sql AS 'select 2'", "function f"),
        ("ALTER STATISTICS s.st SET STATISTICS 5", "statistics object s.st"),
        ("ALTER STATISTICS s.st RENAME TO x", "statistics object st"),
        ("COMMENT ON FUNCTION s.f() IS 'x'", "function s.f"),
        ("COMMENT ON AGGREGATE s.ag(int) IS 'x'", "aggregate s.ag"),
        ("COMMENT ON TEXT SEARCH CONFIGURATION s.tc IS 'x'", "text search configuration s.tc"),
        ("COMMENT ON POLICY po ON s.t IS 'x'", "relation t"),
        ("COMMENT ON TABLE s.t IS 'x'", "table t"),
    ] {
        denied(&mut s, sql, &format!("must be owner of {object}"));
    }
    let mut detail = |role: &str, sql: &str, message: &str, detail: &str| {
        execute(&mut s, &format!("RESET ROLE; SET ROLE {role}"));
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.message.as_str(), e.detail.as_deref()), (message, Some(detail)), "{sql}");
    };
    let only = |what: &str| format!("Only roles with privileges of role \"d\" may {what} it.");
    detail("r", "DROP OWNED BY d", "permission denied to drop objects", &only("drop objects owned by"));
    let message = "permission denied to reassign objects";
    detail("r", "REASSIGN OWNED BY d TO r", message, &only("reassign objects owned by"));
    // Membership without INHERIT does not give the privileges of the role.
    detail("w", "REASSIGN OWNED BY w TO d", message, &only("reassign objects to"));
    let role = "The current user must have the CREATEROLE attribute.";
    detail("r", "COMMENT ON ROLE d IS 'x'", "permission denied", role);
}

#[test]
fn the_owner_of_the_schema_may_drop() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE SCHEMA s AUTHORIZATION r; CREATE TABLE s.t(a int); CREATE VIEW s.v AS SELECT 1; \
         CREATE FUNCTION s.f() RETURNS int LANGUAGE sql AS 'select 1'; CREATE TYPE s.e AS ENUM ('a'); \
         CREATE COLLATION s.co (locale = 'C'); SET ROLE r",
    );
    denied(&mut s, "ALTER TABLE s.t ADD b int", "must be owner of table t");
    denied(&mut s, "ALTER FUNCTION s.f() STABLE", "must be owner of function s.f");
    execute(&mut s, "DROP TABLE s.t; DROP VIEW s.v; DROP FUNCTION s.f(); DROP TYPE s.e; DROP COLLATION s.co");
}
