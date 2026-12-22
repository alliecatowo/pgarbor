//! Privileges on configuration parameters, databases, types and default privileges beyond the recorded cases.

mod support;

use pgarbor::{Database, Session, SessionOptions};
use pgarbor_types::Datum;
use support::{execute, rows, session};

/// SQLSTATE and message of the error `sql` must raise.
fn error(s: &mut Session, sql: &str) -> (String, String) {
    let e = s.simple_query(sql).expect_err(sql);
    (e.sqlstate.code().to_string(), e.message)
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
    assert!(e.detail.is_some_and(|d| d.contains("privileges for parameter work_mem")));
    execute(&mut s, "DROP OWNED BY holder");
    assert_eq!(text(&mut s, stored), Vec::<String>::new());

    // Another database of the branch shows the same rows.
    execute(&mut s, "GRANT SET ON PARAMETER log_statement TO holder");
    execute(&mut s, "CREATE DATABASE other");
    let options = SessionOptions { database: "other".to_string(), ..SessionOptions::default() };
    let mut other = db.session("main", options).expect("connect to the other database");
    assert_eq!(text(&mut other, stored), ["log_statement {postgres=sA/postgres,holder=s/postgres}"]);
}
