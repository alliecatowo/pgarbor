//! The server file functions see an empty data directory and never the host's files. Errors are
//! PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn failure(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

fn value(s: &mut Session, sql: &str) -> Datum {
    rows(s, sql).into_iter().next().and_then(|row| row.into_iter().next()).expect(sql)
}

#[test]
fn a_missing_file_is_null_or_an_error() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for call in [
        "pg_read_file('nope', true)",
        "pg_read_file('nope', 0, 10, true)",
        "pg_read_binary_file('nope', true)",
        "pg_stat_file('nope', true)",
        "pg_read_file(NULL)",
        "pg_current_logfile()",
        "pg_current_logfile('csvlog')",
    ] {
        assert_eq!(value(&mut s, &format!("SELECT {call} IS NULL")), Datum::Bool(true), "{call}");
    }
    for (call, error) in [
        ("pg_read_file('a/../b//c/')", "58P01 could not open file \"b/c\" for reading: No such file or directory"),
        ("pg_read_binary_file('nope')", "58P01 could not open file \"nope\" for reading: No such file or directory"),
        ("pg_read_file('nope', 0, -1, true)", "22023 requested length cannot be negative"),
        ("pg_read_file('nope', 0, 2000000000, true)", "22023 requested length too large"),
        ("pg_read_file('.')", "42809 could not read file \".\": Is a directory"),
        ("pg_stat_file('nope')", "58P01 could not stat file \"nope\": No such file or directory"),
        ("pg_ls_dir('nope')", "58P01 could not open directory \"nope\": No such file or directory"),
        ("pg_ls_logdir()", "58P01 could not open directory \"log\": No such file or directory"),
        ("pg_ls_tmpdir(1)", "42704 tablespace with OID 1 does not exist"),
        ("pg_ls_replslotdir('nope')", "42704 replication slot \"nope\" does not exist"),
        ("pg_current_logfile('x')", "22023 log format \"x\" is not supported"),
    ] {
        assert_eq!(failure(&mut s, &format!("SELECT {call}")), error, "{call}");
    }
}

#[test]
fn the_data_directory_is_empty() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for listing in [
        "pg_ls_dir('.')",
        "pg_ls_dir('nope', true, true)",
        "pg_ls_dir('.', NULL, true)",
        "pg_ls_waldir()",
        "pg_ls_tmpdir()",
        "pg_ls_tmpdir(1663)",
        "pg_ls_archive_statusdir()",
        "pg_ls_summariesdir()",
        "pg_ls_logicalsnapdir()",
        "pg_ls_logicalmapdir()",
    ] {
        assert_eq!(value(&mut s, &format!("SELECT count(*) FROM {listing}")), Datum::Int8(0), "{listing}");
    }
    let dots = rows(&mut s, "SELECT ls FROM pg_ls_dir('.', false, true) AS ls ORDER BY 1");
    assert_eq!(dots, vec![vec![Datum::text(".")], vec![Datum::text("..")]]);
    assert_eq!(
        rows(&mut s, "SELECT isdir, creation, modification = pg_postmaster_start_time() FROM pg_stat_file('x/..')"),
        vec![vec![Datum::Bool(true), Datum::Null, Datum::Bool(true)]]
    );
    assert_eq!(
        rows(&mut s, "SELECT * FROM pg_stat_file('nope', true)"),
        vec![vec![Datum::Null; 6]]
    );
}

#[test]
fn host_files_are_out_of_reach() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    // This file exists on the host, so neither its contents nor "no such file" may come back.
    let host = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");
    for call in [
        format!("pg_read_file('{host}')"),
        format!("pg_read_file('{host}', true)"),
        format!("pg_stat_file('{host}', true)"),
        "pg_ls_dir('/', true, false)".to_string(),
        "pg_ls_dir('..')".to_string(),
        "pg_read_binary_file('x/../../y', true)".to_string(),
    ] {
        assert!(failure(&mut s, &format!("SELECT {call}")).starts_with("0A000 "), "{call}");
    }
}

#[test]
fn only_granted_roles_may_call_them() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    for sql in ["CREATE ROLE plain", "CREATE ROLE monitor IN ROLE pg_monitor", "SET ROLE plain"] {
        execute(&mut s, sql);
    }
    for (call, function) in [
        ("pg_read_file('nope', true)", "pg_read_file"),
        ("pg_ls_waldir()", "pg_ls_waldir"),
        ("pg_rotate_logfile()", "pg_rotate_logfile"),
    ] {
        assert_eq!(
            failure(&mut s, &format!("SELECT {call}")),
            format!("42501 permission denied for function {function}")
        );
    }
    for sql in [
        "RESET ROLE",
        "GRANT EXECUTE ON FUNCTION pg_read_file(text) TO plain",
        "GRANT EXECUTE ON FUNCTION pg_read_file(text, bigint, bigint) TO plain",
        "GRANT EXECUTE ON FUNCTION pg_ls_dir(text) TO plain",
        "SET ROLE plain",
    ] {
        execute(&mut s, sql);
    }
    for (call, error) in [
        ("pg_read_file('/etc/passwd')", "42501 absolute path not allowed"),
        ("pg_read_file('/x', 0, -1)", "22023 requested length cannot be negative"),
        ("pg_read_file('/x', 0, 2000000000)", "42501 absolute path not allowed"),
        ("pg_ls_dir('x/../..')", "42501 path must be in or below the data directory"),
        ("pg_read_file('nope')", "58P01 could not open file \"nope\" for reading: No such file or directory"),
    ] {
        assert_eq!(failure(&mut s, &format!("SELECT {call}")), error, "{call}");
    }
    execute(&mut s, "RESET ROLE");
    execute(&mut s, "SET ROLE monitor");
    assert_eq!(value(&mut s, "SELECT count(*) FROM pg_ls_waldir()"), Datum::Int8(0));
}

#[test]
fn there_is_no_log_file_to_rotate() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    let results = s.simple_query("SELECT pg_rotate_logfile()").expect("a warning is not an error");
    assert_eq!(
        results[0].notices.iter().map(|n| n.message.as_str()).collect::<Vec<_>>(),
        ["rotation not possible because log collection not active"]
    );
}
