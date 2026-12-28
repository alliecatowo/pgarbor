//! Which ACLs GRANT and REVOKE store, and on which objects. Results are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn one(s: &mut Session, sql: &str) -> Datum {
    rows(s, sql).remove(0).remove(0)
}

fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message.clone())
}

fn new_session(dir: &tempfile::TempDir) -> (Database, Session) {
    let db = Database::create(&dir.path().join("acl.pga"), OpenOptions::default()).unwrap();
    let s = session(&db, "main");
    (db, s)
}

#[test]
fn revoke_membership_options() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(&mut s, "CREATE ROLE a; CREATE ROLE b; GRANT a TO b; CREATE TABLE t(x int); GRANT SELECT ON t TO a");
    let flags = "SELECT concat_ws(',', admin_option, inherit_option, set_option) FROM pg_auth_members WHERE member = 'b'::regrole";
    assert_eq!(one(&mut s, "SELECT has_table_privilege('b', 't', 'select')"), Datum::Bool(true));
    execute(&mut s, "REVOKE INHERIT OPTION FOR a FROM b");
    assert_eq!(one(&mut s, flags), Datum::text("f,f,t"));
    assert_eq!(one(&mut s, "SELECT has_table_privilege('b', 't', 'select')"), Datum::Bool(false));
    execute(&mut s, "REVOKE SET OPTION FOR a FROM b");
    assert_eq!(one(&mut s, flags), Datum::text("f,f,f"));
}

#[test]
fn builtin_languages_and_tablespaces_have_an_acl() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(&mut s, "CREATE ROLE r; CREATE ROLE n; GRANT ALL ON SCHEMA public TO PUBLIC");
    execute(&mut s, "GRANT USAGE ON LANGUAGE sql TO r; REVOKE USAGE ON LANGUAGE sql, plpgsql FROM PUBLIC");
    let lang = "SELECT string_agg(lanname || '=' || lanacl::text, ' ' ORDER BY lanname) FROM pg_language";
    assert_eq!(one(&mut s, lang), Datum::text("plpgsql={postgres=U/postgres} sql={postgres=U/postgres,r=U/postgres}"));
    execute(&mut s, "SET ROLE n");
    let denied = |l: &str| ("42501".to_string(), format!("permission denied for language {l}"));
    assert_eq!(error(&mut s, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'"), denied("sql"));
    assert_eq!(error(&mut s, "DO $$ BEGIN NULL; END $$"), denied("plpgsql"));
    assert_eq!(error(&mut s, "GRANT USAGE ON LANGUAGE sql TO n"), denied("sql"));
    execute(&mut s, "RESET ROLE; SET ROLE r; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'; RESET ROLE");

    execute(&mut s, "GRANT CREATE ON TABLESPACE pg_default TO r");
    let space = "SELECT spcacl::text FROM pg_tablespace WHERE spcname = 'pg_default'";
    assert_eq!(one(&mut s, space), Datum::text("{postgres=C/postgres,r=C/postgres}"));
    let has = "SELECT concat_ws(',', has_tablespace_privilege('r', 'pg_default', 'create'), has_tablespace_privilege('n', 'pg_default', 'create'))";
    assert_eq!(one(&mut s, has), Datum::text("t,f"));
    assert_eq!(
        error(&mut s, "GRANT USAGE ON TABLESPACE pg_default TO r"),
        ("0LP01".into(), "invalid privilege type USAGE for tablespace".into())
    );
    assert_eq!(
        error(&mut s, "GRANT CREATE ON TABLESPACE nope TO r"),
        ("42704".into(), "tablespace \"nope\" does not exist".into())
    );
    let e = s.simple_query("DROP ROLE r").unwrap_err();
    assert_eq!(
        e.detail.as_deref(),
        Some("privileges for language sql\nprivileges for tablespace pg_default\nowner of function f()")
    );
    execute(&mut s, "DROP OWNED BY r; DROP ROLE r");
    assert_eq!(one(&mut s, space), Datum::text("{postgres=C/postgres}"));
    // TABLESPACE is no reserved word: a table may have that name.
    execute(&mut s, "CREATE TABLE tablespace(a int); GRANT SELECT ON tablespace TO n");
}

#[test]
fn the_default_acl_is_written_out_after_a_revoke() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE ROLE o; CREATE TABLE t(a int); CREATE VIEW v AS SELECT 1 x; CREATE SEQUENCE s; \
         CREATE TYPE ty AS ENUM ('a'); CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'; \
         REVOKE SELECT ON t, v FROM r; REVOKE ALL ON SEQUENCE s FROM r; GRANT USAGE ON TYPE ty TO r; \
         REVOKE USAGE ON TYPE ty FROM r; GRANT EXECUTE ON FUNCTION f() TO r; REVOKE EXECUTE ON FUNCTION f() FROM r",
    );
    let class = "SELECT string_agg(relname || '=' || relacl::text, ' ' ORDER BY relname) FROM pg_class WHERE relname IN ('t', 'v', 's')";
    assert_eq!(
        one(&mut s, class),
        Datum::text("s={postgres=rwU/postgres} t={postgres=arwdDxtm/postgres} v={postgres=arwdDxtm/postgres}")
    );
    assert_eq!(
        one(&mut s, "SELECT typacl::text FROM pg_type WHERE typname = 'ty'"),
        Datum::text("{=U/postgres,postgres=U/postgres}")
    );
    let proc = "SELECT proacl::text FROM pg_proc WHERE proname = 'f'";
    assert_eq!(one(&mut s, proc), Datum::text("{=X/postgres,postgres=X/postgres}"));
    execute(&mut s, "ALTER FUNCTION f() OWNER TO o");
    assert_eq!(one(&mut s, proc), Datum::text("{=X/o,o=X/o}"));
    // Columns and parameters go back to no ACL at all.
    execute(&mut s, "GRANT SELECT (a) ON t TO r; REVOKE SELECT (a) ON t FROM r");
    assert_eq!(one(&mut s, "SELECT attacl FROM pg_attribute WHERE attrelid = 't'::regclass AND attname = 'a'"), Datum::Null);
    execute(&mut s, "GRANT SET ON PARAMETER work_mem TO r; REVOKE SET ON PARAMETER work_mem FROM r");
    assert_eq!(one(&mut s, "SELECT count(*) FROM pg_parameter_acl"), Datum::Int8(0));
}

#[test]
fn privilege_functions_at_the_edges() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(&mut s, "CREATE ROLE r; CREATE TABLE t(a int, b int, c int); ALTER TABLE t DROP COLUMN b; CREATE VIEW v AS SELECT 1 x");
    // A superuser passes before the object is looked for, except for relations.
    for f in ["schema", "function", "language", "tablespace", "database", "type", "foreign_data_wrapper", "server"] {
        let privilege = match f {
            "function" => "execute",
            "tablespace" => "create",
            "database" => "connect",
            _ => "usage",
        };
        let call = |role: &str| format!("SELECT has_{f}_privilege('{role}', 99999::oid, '{privilege}')");
        assert_eq!(one(&mut s, &call("postgres")), Datum::Bool(true), "{f}");
        assert_eq!(one(&mut s, &call("r")), Datum::Null, "{f}");
    }
    assert_eq!(one(&mut s, "SELECT has_table_privilege('postgres', 99999::oid, 'select')"), Datum::Null);
    // Views have no system columns; a dropped column is NULL.
    assert_eq!(
        error(&mut s, "SELECT has_column_privilege('postgres', 'v'::regclass, 'ctid', 'references')"),
        ("42703".into(), "column \"ctid\" of relation \"v\" does not exist".into())
    );
    for (table, column, want) in [
        ("v", "(-1)::int2", Datum::Null),
        ("t", "(-1)::int2", Datum::Bool(true)),
        ("t", "(-9)::int2", Datum::Null),
        ("t", "2::int2", Datum::Null),
        ("t", "'ctid'", Datum::Bool(true)),
    ] {
        let sql = format!("SELECT has_column_privilege('postgres', '{table}'::regclass, {column}, 'select')");
        assert_eq!(one(&mut s, &sql), want, "{table} {column}");
    }
    for (call, state, message) in [
        ("has_column_privilege('t'::regclass, 'nope', 'bogus')", "42703", "column \"nope\" of relation \"t\" does not exist"),
        ("has_table_privilege('nope.t', 'usage')", "3F000", "schema \"nope\" does not exist"),
        ("has_table_privilege('a.b.c.d', 'select')", "42601", "improper relation name (too many dotted names): a.b.c.d"),
        ("has_table_privilege('x.y.t', 'select')", "0A000", "cross-database references are not implemented: \"x.y.t\""),
        ("to_regclass('x.y.t')", "0A000", "cross-database references are not implemented: \"x.y.t\""),
        ("to_regproc('x.y.t')", "0A000", "cross-database references are not implemented: x.y.t"),
        ("to_regtype('a.b.c.d')", "42601", "improper qualified name (too many dotted names): a.b.c.d"),
    ] {
        assert_eq!(error(&mut s, &format!("SELECT {call}")), (state.into(), message.into()), "{call}");
    }
    assert_eq!(one(&mut s, "SELECT to_regproc('abs')"), Datum::Null);
}

#[test]
fn row_security_active_follows_the_role() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE ROLE o; CREATE ROLE b BYPASSRLS; CREATE TABLE t(a int); CREATE TABLE u(a int); \
         ALTER TABLE t ENABLE ROW LEVEL SECURITY; ALTER TABLE t OWNER TO o",
    );
    let active = "SELECT row_security_active('t')";
    assert_eq!(one(&mut s, active), Datum::Bool(false));
    execute(&mut s, "SET ROLE r");
    assert_eq!(one(&mut s, active), Datum::Bool(true));
    assert_eq!(one(&mut s, "SELECT row_security_active('u')"), Datum::Bool(false));
    assert_eq!(one(&mut s, "SELECT row_security_active(99999::oid)"), Datum::Bool(false));
    execute(&mut s, "RESET ROLE; SET ROLE b");
    assert_eq!(one(&mut s, active), Datum::Bool(false));
    execute(&mut s, "RESET ROLE; SET ROLE o");
    assert_eq!(one(&mut s, active), Datum::Bool(false));
    execute(&mut s, "ALTER TABLE t FORCE ROW LEVEL SECURITY");
    assert_eq!(one(&mut s, active), Datum::Bool(true));
}

#[test]
fn grants_on_all_objects_of_a_schema_and_all_privileges_of_columns() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(
        &mut s,
        "CREATE ROLE r; CREATE ROLE d; CREATE SCHEMA s; GRANT USAGE ON SCHEMA s TO r WITH GRANT OPTION; \
         GRANT CREATE ON SCHEMA s TO r; CREATE VIEW s.v AS SELECT 1 x; CREATE TABLE s.t(a int, b int, c int); \
         CREATE FUNCTION s.f() RETURNS int LANGUAGE sql AS 'select 1'; CREATE PROCEDURE s.p() LANGUAGE sql AS 'select 1'; \
         GRANT EXECUTE ON ALL PROCEDURES IN SCHEMA s TO d; \
         GRANT ALL (a, b) ON s.t TO d; GRANT ALL PRIVILEGES (c) ON TABLE s.t TO d WITH GRANT OPTION; \
         REVOKE ALL PRIVILEGES (b) ON s.t FROM d; REVOKE GRANT OPTION FOR ALL (c) ON s.t FROM d",
    );
    let procs = "SELECT string_agg(concat(proname, proacl::text), ' ' ORDER BY proname) FROM pg_proc \
                 WHERE pronamespace = 's'::regnamespace";
    assert_eq!(one(&mut s, procs), Datum::text("f p{=X/postgres,postgres=X/postgres,d=X/postgres}"));
    let columns = "SELECT string_agg(concat(attname, attacl::text), ' ' ORDER BY attnum) FROM pg_attribute \
                   WHERE attrelid = 's.t'::regclass AND attnum > 0";
    assert_eq!(one(&mut s, columns), Datum::text("a{d=arwx/postgres} b c{d=arwx/postgres}"));
    execute(&mut s, "SET ROLE r");
    // The tables come before the older view.
    let denied = ("42501".to_string(), "permission denied for table t".to_string());
    assert_eq!(error(&mut s, "GRANT SELECT ON ALL TABLES IN SCHEMA s TO d"), denied);
}

#[test]
fn copy_and_lock_check_the_statement_before_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(&mut s, "CREATE ROLE r; CREATE TABLE t(a int); SET ROLE r");
    let hint = "Anyone can COPY to stdout or from stdin. psql's \\copy command also works for anyone.";
    for (sql, action, role) in [
        ("COPY t TO '/tmp/x'", "COPY to a file", "pg_write_server_files"),
        ("COPY t FROM '/tmp/x'", "COPY from a file", "pg_read_server_files"),
        ("COPY t TO PROGRAM 'cat'", "COPY to or from an external program", "pg_execute_server_program"),
    ] {
        let e = s.simple_query(sql).expect_err(sql);
        assert_eq!((e.sqlstate.code(), e.message.clone()), ("42501", format!("permission denied to {action}")), "{sql}");
        let detail = format!("Only roles with privileges of the \"{role}\" role may {action}.");
        assert_eq!((e.detail.clone(), e.hint.as_deref()), (Some(detail), Some(hint)), "{sql}");
    }
    let lock = error(&mut s, "LOCK TABLE nope");
    assert_eq!(lock, ("25P01".into(), "LOCK TABLE can only be used in transaction blocks".into()));
}

#[test]
fn table_list_after_a_routine_keyword_named_table_grants_every_table() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(&mut s, "CREATE ROLE r; CREATE SCHEMA routine; CREATE TABLE routine.t (x int); CREATE TABLE public.u (x int)");
    let acl = "SELECT string_agg(relname || '=' || relacl::text, ' ' ORDER BY relname) FROM pg_class \
               WHERE relnamespace IN ('routine'::regnamespace, 'public'::regnamespace) AND relname IN ('t', 'u')";
    execute(&mut s, "GRANT SELECT ON routine.t, public.u TO r");
    assert_eq!(one(&mut s, acl), Datum::text("t={postgres=arwdDxtm/postgres,r=r/postgres} u={postgres=arwdDxtm/postgres,r=r/postgres}"));
    execute(&mut s, "REVOKE SELECT ON routine.t, public.u FROM r");
    assert_eq!(one(&mut s, acl), Datum::text("t={postgres=arwdDxtm/postgres} u={postgres=arwdDxtm/postgres}"));
}

#[test]
fn routine_list_with_a_non_name_entry_is_a_syntax_error_before_any_grant() {
    let dir = tempfile::tempdir().unwrap();
    let (_db, mut s) = new_session(&dir);
    execute(&mut s, "CREATE ROLE r; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'select 1'");
    assert_eq!(error(&mut s, "GRANT EXECUTE ON FUNCTION f(), 42 TO r"), ("42601".into(), "syntax error at or near \"42\"".into()));
    assert_eq!(one(&mut s, "SELECT proacl::text FROM pg_proc WHERE proname = 'f'"), Datum::Null);
    execute(&mut s, "DROP FUNCTION f; DROP ROLE r");
}
