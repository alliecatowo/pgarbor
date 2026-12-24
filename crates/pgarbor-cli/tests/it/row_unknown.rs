//! Unknown literals inside `ROW(..)` stay unknown; outcomes are PostgreSQL 18.6's.
use serde_json::json;
use support::*;

use crate::support;

#[test]
fn a_row_literal_field_has_no_type_until_something_gives_it_one() {
    let c = Cli::new();
    c.init();
    assert_eq!(
        c.rows("main", "SELECT pg_typeof((s.x).f1)::text FROM (SELECT row('a', 1) x) s"),
        json!([["unknown"]])
    );
    assert_eq!(c.rows("main", "SELECT row('a') = row('a'::text)"), json!([[true]]));
    json_ok(c.sql("main", "CREATE VIEW v AS SELECT row('a', 1)::text AS t"));
    assert_eq!(c.rows("main", "SELECT pg_get_viewdef('v')"), json!([[" SELECT (ROW('a', 1))::text AS t;"]]));
    for failing in [
        "SELECT upper((s.x).f1) FROM (SELECT row('a') x) s",
        "SELECT x = x FROM (SELECT row('a') x) s",
        "SELECT (x).f1 FROM (SELECT coalesce(row('a', 2)) x) s",
        "SELECT ((x).f1).f1 FROM (SELECT row(row('a', 2), 3) x) s",
    ] {
        assert!(!c.sql("main", failing).status.success(), "{failing}");
    }
}

#[test]
fn a_cast_to_record_keeps_the_unknown_fields() {
    let c = Cli::new();
    c.init();
    for failing in [
        "SELECT ROW('a')::record = ROW('a')::record",
        "SELECT ROW('a')::record <> ROW('b')",
        "SELECT record_eq(ROW('a')::record, ROW('a')::record)",
        "SELECT ROW(1, NULL)::record = ROW(1, NULL)",
    ] {
        assert!(!c.sql("main", failing).status.success(), "{failing}");
    }
    // `IS DISTINCT FROM` looks through the cast and compares field by field.
    assert_eq!(c.rows("main", "SELECT ROW(1)::record = ROW(1)"), json!([[true]]));
    assert_eq!(c.rows("main", "SELECT ROW('a')::record IS NOT DISTINCT FROM ROW('a')::record"), json!([[true]]));
}

#[test]
fn a_record_that_is_not_a_written_row_cannot_become_a_composite() {
    let c = Cli::new();
    c.init();
    json_ok(c.sql("main", "CREATE TYPE cp AS (a int, b text); CREATE TABLE t (c cp, id int)"));
    for failing in [
        "INSERT INTO t SELECT ROW('7', 'w')",
        "INSERT INTO t (c) VALUES ((SELECT ROW('7', 'w')))",
        "UPDATE t SET c = s.r FROM (SELECT ROW(1, 'a') r) s",
        "UPDATE t SET (c, id) = (SELECT ROW(1, 'a'), 1)",
        "MERGE INTO t USING (VALUES (1, ROW('3', 'm'))) s (k, r) ON t.id = s.k WHEN NOT MATCHED THEN INSERT VALUES (s.r, 1)",
    ] {
        let output = c.sql("main", failing);
        let said = format!("{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(said.contains("cannot cast type record to cp") && said.contains("42846"), "{failing}: {said}");
    }
}
