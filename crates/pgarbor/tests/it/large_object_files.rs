//! Relative names in `lo_import` and `lo_export` start in the data directory: the one that holds the
//! database file. Errors are PostgreSQL 18.6's.

use crate::support;

use pgarbor::{Database, OpenOptions, Session};
use pgarbor_types::Datum;
use support::{execute, rows, session};

fn failure(s: &mut Session, sql: &str) -> String {
    let e = s.simple_query(sql).expect_err(sql);
    format!("{} {}", e.sqlstate.code(), e.message)
}

#[test]
fn relative_names_start_beside_the_database_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let path = dir.path().join("lo.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(9100, 'abc')");
    execute(&mut s, "SELECT lo_export(9100, 'sub/../out.bin')");
    assert_eq!(std::fs::read(dir.path().join("out.bin")).unwrap(), b"abc");
    execute(&mut s, "SELECT lo_import('./out.bin', 9101)");
    assert_eq!(rows(&mut s, "SELECT lo_get(9101) = 'abc'"), vec![vec![Datum::Bool(true)]]);
    assert_eq!(
        failure(&mut s, "SELECT lo_import('nope')"),
        "58P01 could not open server file \"nope\": No such file or directory"
    );
    assert_eq!(failure(&mut s, "SELECT lo_import('sub')"), "42809 could not read server file \"sub\": Is a directory");
    assert_eq!(
        failure(&mut s, "SELECT lo_export(9100, 'sub')"),
        "42809 could not create server file \"sub\": Is a directory"
    );
    // The open database is not a file to export to under any of its names.
    assert!(failure(&mut s, "SELECT lo_export(9100, 'sub/../lo.pga')").starts_with("55006 "));
    assert_eq!(rows(&mut s, "SELECT lo_get(9101) = 'abc'"), vec![vec![Datum::Bool(true)]]);
}

#[test]
fn a_database_in_memory_has_an_empty_data_directory() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "SELECT lo_from_bytea(9100, 'abc')");
    for name in ["nope", "", "a/b"] {
        let expected = format!("58P01 could not open server file \"{name}\": No such file or directory");
        assert_eq!(failure(&mut s, &format!("SELECT lo_import('{name}')")), expected);
    }
    assert_eq!(failure(&mut s, "SELECT lo_import('.')"), "42809 could not read server file \".\": Is a directory");
    let long = failure(&mut s, "SELECT lo_import('/' || repeat('x', 1100))");
    assert_eq!(long, format!("58P03 could not open server file \"/{}\": File name too long", "x".repeat(1022)));
    for sql in ["SELECT lo_export(9100, 'out.bin')", "SELECT lo_import('../x')"] {
        assert!(failure(&mut s, sql).starts_with("0A000 "), "{sql}");
    }
}
