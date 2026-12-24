//! How EXPLAIN prints sort keys, grouping keys, index conditions and whole rows, as PostgreSQL 18.6 does.

use crate::support::{execute, rows};
use pgarbor::{Database, Session};
use pgarbor_types::Datum;

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    rows(s, sql).into_iter().map(|r| match &r[0] {
        Datum::Text(t) => t.to_string(),
        other => panic!("plan line is not text: {other:?}"),
    }).collect()
}

#[test]
fn sort_key_names_the_collation_of_a_column() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, r#"CREATE TABLE c10 (x text COLLATE "C", y text COLLATE "POSIX")"#);
    let lines = plan(&mut s, "EXPLAIN (COSTS OFF) SELECT * FROM c10 ORDER BY x DESC, y");
    assert_eq!(lines[1], r#"  Sort Key: x COLLATE "C" DESC, y COLLATE "POSIX""#);
}

#[test]
fn conflict_filter_names_the_whole_excluded_row() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE ic (key int PRIMARY KEY, fruit text)");
    let lines = plan(
        &mut s,
        "EXPLAIN (COSTS OFF) INSERT INTO ic AS i VALUES (23, 'Avocado') ON CONFLICT (key) DO UPDATE \
         SET fruit = excluded.fruit WHERE excluded.* IS NULL",
    );
    assert!(lines.contains(&"  Conflict Filter: (excluded.* IS NULL)".to_string()), "{lines:?}");
}

#[test]
fn whole_row_of_a_values_list_is_a_row_of_its_columns() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    let lines = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT r FROM (VALUES (1, 2), (3, 4)) r(a, b)");
    assert_eq!(lines[1], r#"  Output: ROW("*VALUES*".column1, "*VALUES*".column2)"#);
}

#[test]
fn distinct_keys_that_are_not_columns_are_parenthesized() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE d (c text) PARTITION BY LIST (c);
        CREATE TABLE d1 PARTITION OF d FOR VALUES IN ('a');
        CREATE TABLE d2 PARTITION OF d FOR VALUES IN ('b')");
    let lines = plan(&mut s, "EXPLAIN (COSTS OFF) SELECT DISTINCT lower(c) FROM d");
    assert_eq!(lines[1], "  Group Key: (lower(d.c))");
    let lines = plan(&mut s, "EXPLAIN (COSTS OFF) SELECT '123'::xid UNION SELECT '123'::xid");
    assert_eq!(lines[1], "  Group Key: ('123'::xid)");
}
