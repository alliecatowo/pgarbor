//! Wave 4H integration tests: PG 18.7 syntax error parity (#236, OPEN #11/#15).

use pgarbor::{Database, OpenOptions, SessionOptions};

fn temp_db() -> (tempfile::TempDir, Database) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("test.pga");
    let db = Database::create(&path, OpenOptions::default()).expect("create database");
    (dir, db)
}

#[test]
fn set_search_path_placeholder_matches_pg187() {
    let (_dir, db) = temp_db();
    let mut sess = db.session("main", SessionOptions::default()).expect("session");
    for (sql, near, pos) in [
        ("SET search_path = $1", "$1", 19),
        ("SET search_path TO $1", "$1", 20),
        ("SET search_path = 'public', $1", "$1", 29),
        ("SET LOCAL work_mem TO $1", "$1", 23),
        ("SET TIME ZONE $1", "$1", 15),
        ("RESET $1", "$1", 7),
        ("SHOW $1", "$1", 6),
        ("ALTER DATABASE postgres SET search_path = $1", "$1", 43),
    ] {
        let out = sess.simple_query(sql);
        let err = out.error.expect(sql);
        assert_eq!(err.sqlstate.code(), "42601", "{sql}");
        assert_eq!(err.message, format!("syntax error at or near \"{near}\""), "{sql}");
        assert_eq!(err.position, Some(pos), "{sql}");
    }
}

#[test]
fn copy_format_json_matches_pg187() {
    let (_dir, db) = temp_db();
    let mut sess = db.session("main", SessionOptions::default()).expect("session");
    for (sql, near, pos) in [
        ("COPY (SELECT 1) TO STDOUT (FORMAT json)", "FORMAT", 28),
        ("COPY (SELECT 1) TO STDOUT (format json)", "format", 28),
        ("COPY (SELECT 1) TO STDOUT (Format json)", "Format", 28),
        ("COPY (SELECT 1) TO STDOUT (FORMAT text, FORMAT json)", "FORMAT", 41),
    ] {
        let out = sess.simple_query(sql);
        let err = out.error.expect(sql);
        assert_eq!(err.sqlstate.code(), "42601", "{sql}");
        assert_eq!(err.message, format!("syntax error at or near \"{near}\""), "{sql}");
        assert_eq!(err.position, Some(pos), "{sql}");
    }

    let out = sess.simple_query("COPY (SELECT 1) TO STDOUT (FORMAT \"json\")");
    let err = out.error.expect("quoted json format");
    assert_eq!(err.sqlstate.code(), "22023");
    assert_eq!(err.message, "COPY format \"json\" not recognized");
}

#[test]
fn keyword_case_preserved_in_index_and_recursive_view_syntax_errors() {
    let (_dir, db) = temp_db();
    let mut sess = db.session("main", SessionOptions::default()).expect("session");

    let out = sess.simple_query("CREATE INDEX IF NOT EXISTS on t (a)");
    let err = out.error.expect("index syntax error");
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"on\"");
    assert_eq!(err.position, Some(28));

    let out = sess.simple_query("CREATE RECURSIVE VIEW v as SELECT 1");
    let err = out.error.expect("recursive view syntax error");
    assert_eq!(err.sqlstate.code(), "42601");
    assert_eq!(err.message, "syntax error at or near \"as\"");
    assert_eq!(err.position, Some(25));
}
