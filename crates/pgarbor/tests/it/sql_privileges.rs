//! Privileges on configuration parameters, databases, types and default privileges beyond the recorded cases.

use crate::support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// SQLSTATE and message of the error `sql` must raise.
fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn text(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql)
        .into_iter()
        .map(|row| match row.into_iter().next() {
            Some(Datum::Text(t)) => t,
            other => format!("{other:?}"),
        })
        .collect()
}

fn denied(parameter: &str) -> (String, String) {
    ("42501".to_string(), format!("permission denied to set parameter \"{parameter}\""))
}

#[test]
fn parameter_privileges_are_shared_and_enforced() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE member; CREATE ROLE holder; GRANT holder TO member");
    execute(&mut s, "GRANT CREATE ON SCHEMA public TO member");
    // Old spellings and letter case name the same row.
    execute(&mut s, "GRANT SET, ALTER SYSTEM ON PARAMETER Sort_Mem, my.Custom, log_statement TO holder WITH GRANT OPTION");
    let stored = "SELECT parname || ' ' || paracl::text FROM pg_parameter_acl ORDER BY parname";
    assert_eq!(
        text(&mut s, stored),
        ["log_statement", "my.custom", "work_mem"].map(|p| format!("{p} {{postgres=sA/postgres,holder=s*A*/postgres}}"))
    );
    // An unknown parameter is reported before an unknown role; REVOKE ignores it.
    let unknown = error(&mut s, "GRANT SET ON PARAMETER nosuch TO nobody_at_all");
    assert_eq!(unknown, ("42704".to_string(), "unrecognized configuration parameter \"nosuch\"".to_string()));
    execute(&mut s, "REVOKE SET ON PARAMETER nosuch FROM holder");
    for (sql, message) in [
        ("GRANT SELECT ON PARAMETER work_mem TO holder", "invalid privilege type SELECT for parameter"),
        ("GRANT SET ON SCHEMA public TO holder", "invalid privilege type SET for schema"),
        ("GRANT ALTER SYSTEM ON SCHEMA public TO holder", "invalid privilege type ALTER SYSTEM for schema"),
    ] {
        assert_eq!(error(&mut s, sql), ("0LP01".to_string(), message.to_string()));
    }

    // The privilege is inherited, and follows the user a function runs as.
    execute(&mut s, "SET ROLE member");
    execute(&mut s, "SET log_statement = 'ddl'; RESET log_statement");
    execute(&mut s, "DO $$ BEGIN SET log_statement = 'mod'; END $$");
    assert_eq!(error(&mut s, "SET log_min_messages = 'error'"), denied("log_min_messages"));
    let message = "permission denied for parameter enable_seqscan".to_string();
    assert_eq!(error(&mut s, "GRANT SET ON PARAMETER enable_seqscan TO holder"), ("42501".to_string(), message));
    execute(&mut s, "CREATE FUNCTION f() RETURNS text LANGUAGE sql SET log_statement = 'ddl' AS $$ SELECT current_setting('log_statement') $$");
    assert_eq!(text(&mut s, "SELECT f()"), ["ddl"]);
    execute(&mut s, "RESET ROLE; REVOKE SET ON PARAMETER log_statement FROM holder; SET ROLE member");
    assert_eq!(error(&mut s, "SELECT f()"), denied("log_statement"));
    // A stored custom parameter needs the privilege as well.
    execute(&mut s, "ALTER ROLE member SET my.custom = 'x'");
    assert_eq!(error(&mut s, "ALTER ROLE member SET my.other = 'x'"), denied("my.other"));

    // Dropping what the role holds removes the rows it alone was in.
    execute(&mut s, "RESET ROLE");
    let e = s.simple_query("DROP ROLE holder").expect_err("privileges remain");
    assert!(e.detail.clone().is_some_and(|d| d.contains("privileges for parameter work_mem")));
    execute(&mut s, "DROP OWNED BY holder");
    assert_eq!(text(&mut s, stored), Vec::<String>::new());

    // Another database of the branch shows the same rows.
    execute(&mut s, "GRANT SET ON PARAMETER log_statement TO holder");
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".to_string(), ..SessionOptions::default() };
    let mut other = db.session("main", options).expect("connect to the other database");
    assert_eq!(text(&mut other, stored), ["log_statement {postgres=sA/postgres,holder=s/postgres}"]);
}

#[test]
fn defaults_are_sorted_and_reads_miss_the_statement_own_large_objects() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a; CREATE ROLE b");
    execute(&mut s, "ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO b");
    execute(&mut s, "ALTER DEFAULT PRIVILEGES GRANT UPDATE ON TABLES TO a");
    execute(&mut s, "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC");
    execute(&mut s, "ALTER DEFAULT PRIVILEGES REVOKE USAGE ON TYPES FROM PUBLIC");
    execute(&mut s, "CREATE TABLE t (id int); CREATE TYPE pair AS (x int)");
    let sorted = ["{=r/postgres,postgres=arwdDxtm/postgres,a=w/postgres,b=a/postgres}"];
    assert_eq!(text(&mut s, "SELECT relacl::text FROM pg_class WHERE relname = 't'"), sorted);
    assert_eq!(text(&mut s, "SELECT defaclacl::text FROM pg_default_acl WHERE defaclobjtype = 'r'"), sorted);
    // A composite type takes the defaults for types, a table's row type does not.
    let types = "SELECT typname || ' ' || coalesce(typacl::text, '-') FROM pg_type WHERE typname IN ('t', 'pair') ORDER BY 1";
    assert_eq!(text(&mut s, types), ["pair {postgres=U/postgres}", "t -"]);

    // SELECT is checked on the object as the statement sees it, UPDATE on its latest state.
    let sql = "SELECT has_largeobject_privilege('a', lo_create(5001), 'SELECT')::text, \
               has_largeobject_privilege('a', lo_create(5002), 'UPDATE')::text";
    assert_eq!(rows(&mut s, sql), vec![vec![Datum::Null, Datum::Text("false".to_string())]]);
    assert_eq!(text(&mut s, "SELECT has_largeobject_privilege('a', 5001, 'SELECT')::text"), ["false"]);
    let missing = ("42704".to_string(), "large object 5003 does not exist".to_string());
    assert_eq!(error(&mut s, "SELECT lo_get(lo_from_bytea(5003, 'x'))"), missing);
}

#[test]
fn type_usage_is_required_wherever_a_type_is_built_in() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; GRANT CREATE ON SCHEMA public TO u");
    execute(&mut s, "CREATE DOMAIN d AS int; CREATE TYPE c AS (a int); CREATE TABLE r (a int); CREATE TABLE own (a int)");
    execute(&mut s, "ALTER TABLE own OWNER TO u; CREATE TABLE uses (a int DEFAULT ('(1)'::c).a CHECK (a > ('(1)'::c).a))");
    execute(&mut s, "GRANT SELECT ON uses TO u");
    execute(&mut s, "REVOKE USAGE ON TYPE d, c, r, macaddr FROM PUBLIC");
    execute(&mut s, "SET ROLE u");
    for (name, sql) in [
        ("d", "CREATE TABLE x (a d[])"),
        ("r", "CREATE TABLE x (a r)"),
        ("macaddr", "CREATE TABLE x (a macaddr)"),
        ("c", "CREATE TABLE x OF c"),
        ("d", "ALTER TABLE own ALTER a TYPE d"),
        ("d", "CREATE VIEW x AS SELECT 1::d AS a"),
        ("d", "CREATE DOMAIN x AS d"),
        ("d", "CREATE TYPE x AS (a d)"),
        ("d", "CREATE TYPE x AS RANGE (subtype = d)"),
        ("d", "CREATE FUNCTION x(d) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("d", "CREATE FUNCTION x() RETURNS SETOF d LANGUAGE sql AS 'SELECT 1'"),
        ("c", "CREATE DOMAIN x AS int CHECK (VALUE > ('(1)'::c).a)"),
        ("c", "CREATE DOMAIN x AS int DEFAULT ('(1)'::c).a"),
        ("c", "CREATE FUNCTION x(a int DEFAULT ('(1)'::c).a) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("c", "CREATE FUNCTION x() RETURNS int BEGIN ATOMIC SELECT ('(1)'::c).a; END"),
        ("c", "CREATE VIEW x AS SELECT ('(1)'::c).a"),
        ("c", "CREATE VIEW x AS SELECT 1 AS a WHERE EXISTS (SELECT '(1)'::c)"),
        ("c", "CREATE TABLE x (a int DEFAULT ('(1)'::c).a)"),
        ("c", "CREATE TABLE x (a int CHECK (a > ('(1)'::c).a))"),
        ("c", "CREATE TABLE x (a int) PARTITION BY RANGE ((a + ('(1)'::c).a))"),
        ("c", "ALTER TABLE own ALTER a SET DEFAULT ('(1)'::c).a"),
        ("c", "ALTER TABLE own OF c"),
        ("c", "CREATE POLICY x ON own USING (('(1)'::c).a > 0)"),
        ("c", "CREATE RULE x AS ON INSERT TO own DO ALSO SELECT '(1)'::c"),
        ("c", "CREATE TRIGGER x BEFORE UPDATE ON own FOR EACH ROW WHEN (new.a > ('(1)'::c).a) \
               EXECUTE FUNCTION suppress_redundant_updates_trigger()"),
        ("public.d", "CREATE INDEX ON own ((a::d))"),
        ("public.c", "CREATE INDEX ON own (a) WHERE a > ('(1)'::c).a"),
        ("c", "CREATE TABLE x (LIKE uses INCLUDING CONSTRAINTS)"),
        ("c", "CREATE TABLE x (LIKE uses INCLUDING DEFAULTS)"),
    ] {
        assert_eq!(error(&mut s, sql), ("42501".to_string(), format!("permission denied for type {name}")), "{sql}");
    }
    // Using a type in an expression needs no privilege.
    execute(&mut s, "SELECT 1::d");
    let held = "SELECT concat_ws(',', has_type_privilege('d', 'USAGE'), has_type_privilege('d[]', 'USAGE'), \
                has_type_privilege('macaddr', 'USAGE'), has_type_privilege('int4', 'USAGE'))";
    assert_eq!(text(&mut s, held), ["f,f,f,t"]);
    execute(&mut s, "RESET ROLE; GRANT USAGE ON TYPE r, macaddr TO u; SET ROLE u; CREATE TABLE x (a r, b macaddr)");
    execute(&mut s, "RESET ROLE; DROP TABLE x");
    for (sql, message) in [
        ("GRANT USAGE ON TYPE _int4 TO u", "cannot set privileges of array types"),
        ("GRANT USAGE ON TYPE int4multirange TO u", "cannot set privileges of multirange types"),
    ] {
        assert_eq!(error(&mut s, sql), ("0LP01".to_string(), message.to_string()));
    }
    for sql in ["GRANT USAGE ON DOMAIN public.c TO u", "COMMENT ON DOMAIN public.c IS 'x'", "COMMENT ON CONSTRAINT k ON DOMAIN public.c IS 'x'"] {
        assert_eq!(error(&mut s, sql), ("42809".to_string(), "\"public.c\" is not a domain".to_string()), "{sql}");
    }
    // The row type's privileges go with the table, and with the role that held them.
    execute(&mut s, "DROP TABLE r; DROP OWNED BY u; DROP ROLE u");
    let left = "SELECT typname || ' ' || typacl::text FROM pg_type WHERE typacl IS NOT NULL ORDER BY 1";
    assert_eq!(text(&mut s, left), ["c {postgres=U/postgres}", "d {postgres=U/postgres}", "macaddr {postgres=U/postgres}"]);
}

#[test]
fn the_temporary_schema_follows_temporary_on_the_database() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; REVOKE TEMP ON DATABASE postgres FROM PUBLIC; SET ROLE u");
    let sql = "CREATE TEMP TABLE x (a int)";
    let e = s.simple_query(sql).expect_err("no TEMPORARY");
    assert_eq!(e.message, "permission denied to create temporary tables in database \"postgres\"");
    assert_eq!(e.position, Some(19));
    let e = s.simple_query("CREATE TEMP TABLE x AS SELECT 1").expect_err("no TEMPORARY");
    assert_eq!((e.sqlstate.code().to_string(), e.position), ("42501".to_string(), None));

    // Once the schema exists the error names it.
    execute(&mut s, "RESET ROLE; CREATE TEMP TABLE made (a int); SET ROLE u");
    let e = s.simple_query(sql).expect_err("no TEMPORARY");
    assert!(e.message.starts_with("permission denied for schema pg_temp_"), "{}", e.message);
    assert_eq!(e.position, Some(19));
    let held = "SELECT concat_ws(',', has_schema_privilege(pg_my_temp_schema(), 'CREATE'), \
                has_schema_privilege(pg_my_temp_schema(), 'USAGE'))";
    assert_eq!(text(&mut s, held), ["f,t"]);
    execute(&mut s, "RESET ROLE; GRANT TEMP ON DATABASE postgres TO u; SET ROLE u");
    execute(&mut s, sql);
    execute(&mut s, "CREATE AGGREGATE pg_temp.total(int) (SFUNC = int4pl, STYPE = int)");
    assert_eq!(text(&mut s, held), ["t,t"]);
}

fn login(db: &Database, user: &str, options: &[(&str, &str)]) -> pgarbor_common::Result<Session> {
    let startup_gucs = options.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect();
    db.connect(None, SessionOptions { user: user.to_string(), startup_gucs, ..SessionOptions::default() })
}

#[test]
fn stored_settings_apply_at_login_and_role_is_what_reset_returns_to() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE a LOGIN; CREATE ROLE b LOGIN; CREATE ROLE c; GRANT c TO a");
    execute(&mut s, "ALTER DATABASE postgres SET ROLE c");
    execute(&mut s, "ALTER ROLE ALL SET work_mem = '1MB'; ALTER DATABASE postgres SET work_mem = '2MB'");
    execute(&mut s, "ALTER ROLE b SET work_mem = '3MB'; ALTER ROLE b IN DATABASE postgres SET work_mem = '4MB'");
    execute(&mut s, "ALTER ROLE b SET search_path = x, \"Y z\"; ALTER ROLE b SET TIME ZONE 'UTC'");
    let stored = "SELECT rolconfig::text FROM pg_roles WHERE rolname = 'b'";
    assert_eq!(text(&mut s, stored), ["{work_mem=3MB,\"search_path=x, \\\"Y z\\\"\",TimeZone=UTC}"]);

    let mut a = login(&db, "a", &[]).expect("login");
    let current = "SELECT current_user || ' ' || current_setting('role')";
    assert_eq!(text(&mut a, current), ["c c"]);
    for (sql, want) in [
        ("SET ROLE NONE", "a none"),
        ("RESET ALL", "a none"),
        ("RESET ROLE", "c c"),
        ("SET ROLE NONE; SET SESSION AUTHORIZATION DEFAULT", "c c"),
        ("SET SESSION AUTHORIZATION a", "a none"),
        ("SET ROLE TO DEFAULT", "c c"),
        ("BEGIN; SET LOCAL ROLE NONE; RESET ROLE; SET ROLE NONE; ROLLBACK", "c c"),
        ("SET ROLE NONE; DISCARD ALL", "c c"),
    ] {
        for part in sql.split("; ") {
            execute(&mut a, part);
        }
        assert_eq!(text(&mut a, current), [want], "{sql}");
    }

    // A role the user may not set is a warning when it is stored and fatal when the client asks for it.
    let mut b = login(&db, "b", &[]).expect("login");
    assert_eq!(text(&mut b, current), ["b none"]);
    assert_eq!(text(&mut b, "SHOW work_mem"), ["4MB"]);
    let e = login(&db, "b", &[("role", "a")]).err().expect("not a member");
    assert_eq!((e.sqlstate.code(), e.message.as_str()), ("42501", "permission denied to set role \"a\""));

    // Who may store a setting is checked before the setting.
    let owner = ("42501".to_string(), "must be owner of database postgres".to_string());
    assert_eq!(error(&mut b, "ALTER DATABASE postgres SET nosuch = 1"), owner);
    execute(&mut s, "ALTER DATABASE postgres SET role = nosuch");
    execute(&mut s, "ALTER DATABASE postgres RESET ROLE");
    let mut a = login(&db, "a", &[]).expect("login");
    assert_eq!(text(&mut a, current), ["a none"]);
}

#[test]
fn system_catalog_privileges_can_be_granted_and_revoked() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    let acl = "SELECT coalesce(relacl::text, 'null') FROM pg_class WHERE oid = 'pg_authid'::regclass";
    assert_eq!(text(&mut s, acl), ["{postgres=arwdDxtm/postgres}"]);
    execute(&mut s, "CREATE ROLE reader; GRANT SELECT ON pg_authid TO reader; REVOKE SELECT ON pg_class FROM PUBLIC");
    assert_eq!(text(&mut s, acl), ["{postgres=arwdDxtm/postgres,reader=r/postgres}"]);
    execute(&mut s, "SET ROLE reader; SELECT rolname FROM pg_authid");
    let denied = ("42501".to_string(), "permission denied for table pg_class".to_string());
    assert_eq!(error(&mut s, "SELECT relname FROM pg_class"), denied);
    execute(&mut s, "RESET ROLE");
    let held = error(&mut s, "DROP ROLE reader");
    assert_eq!(held.0, "2BP01");
}

#[test]
fn a_backend_is_signalled_with_the_rights_of_the_executing_role() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE signaller LOGIN; CREATE ROLE owner LOGIN; CREATE ROLE member LOGIN; GRANT owner TO member");
    execute(&mut s, "GRANT pg_signal_backend TO signaller");
    execute(
        &mut s,
        "CREATE FUNCTION cancel_as_signaller(int) RETURNS bool LANGUAGE sql SECURITY DEFINER AS 'SELECT pg_cancel_backend($1)';
         ALTER FUNCTION cancel_as_signaller OWNER TO signaller",
    );
    let own = |s: &mut Session| text(s, "SELECT pg_backend_pid()::text")[0].clone();
    let superuser = own(&mut s);
    let mut target = login(&db, "owner", &[]).expect("login");
    let target = own(&mut target);

    // The definer of the function has no right to a backend of a superuser, whoever calls it.
    let refused = error(&mut s, &format!("SELECT cancel_as_signaller({superuser})"));
    assert_eq!(refused, ("42501".to_string(), "permission denied to cancel query".to_string()));
    for user in ["signaller", "member"] {
        let mut s = login(&db, user, &[]).expect("login");
        let refused = error(&mut s, &format!("SELECT pg_terminate_backend({superuser})"));
        assert_eq!(refused, ("42501".to_string(), "permission denied to terminate process".to_string()));
        // `pg_signal_backend` and the membership in the role both allow this one.
        assert_eq!(text(&mut s, &format!("SELECT pg_cancel_backend({target})::text")), ["true"]);
    }
    execute(&mut s, "REVOKE owner FROM member; SET ROLE member");
    let refused = error(&mut s, &format!("SELECT pg_cancel_backend({target})"));
    assert_eq!(refused, ("42501".to_string(), "permission denied to cancel query".to_string()));
}

#[test]
fn privileges_come_before_policies_and_maintenance_defers_no_trigger() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE reader LOGIN; CREATE TABLE t (a int, b int)");
    execute(&mut s, "ALTER TABLE t ENABLE ROW LEVEL SECURITY; CREATE VIEW v AS SELECT * FROM t");
    execute(&mut s, "CREATE POLICY p ON t USING (a IN (SELECT a FROM v))");
    execute(&mut s, "SET ROLE reader");
    let refused = ("42501".to_string(), "permission denied for table t".to_string());
    assert_eq!(error(&mut s, "COPY t FROM STDIN"), refused);
    assert_eq!(error(&mut s, "COPY t TO STDOUT"), refused);
    execute(&mut s, "RESET ROLE; GRANT SELECT ON t, v TO reader; SET ROLE reader");
    // The policy reads `t` through a view, which reads it as its owner, a superuser: no policy applies there.
    assert!(rows(&mut s, "SELECT * FROM t").is_empty());

    execute(&mut s, "RESET ROLE; CREATE TABLE log (a int)");
    execute(&mut s, "CREATE FUNCTION noop() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'");
    execute(
        &mut s,
        "CREATE CONSTRAINT TRIGGER late AFTER INSERT ON log INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION noop()",
    );
    execute(&mut s, "CREATE FUNCTION writes() RETURNS bool LANGUAGE sql AS 'INSERT INTO public.log VALUES (1); SELECT true'");
    assert_eq!(
        error(&mut s, "CREATE MATERIALIZED VIEW m AS SELECT writes()"),
        ("42501".to_string(), "cannot fire deferred trigger within security-restricted operation".to_string())
    );
}

#[test]
fn a_grant_on_a_pinned_object_depends_on_the_grantee() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE ROLE u; GRANT USAGE ON TYPE pg_catalog.int4 TO u; GRANT EXECUTE ON FUNCTION pg_sleep(float8) TO u");
    let recorded = "SELECT concat_ws(' ', classid::regclass, objid, objsubid, deptype) FROM pg_shdepend \
                    WHERE refobjid = 'u'::regrole ORDER BY objid";
    assert_eq!(text(&mut s, recorded), ["pg_type 23 0 a", "pg_proc 2626 0 a"]);
    assert_eq!(error(&mut s, "DROP ROLE u").0, "2BP01");
    execute(&mut s, "REVOKE USAGE ON TYPE int4 FROM u; REVOKE EXECUTE ON FUNCTION pg_sleep(float8) FROM u");
    assert_eq!(text(&mut s, recorded), Vec::<String>::new());
    execute(&mut s, "DROP ROLE u");
}
