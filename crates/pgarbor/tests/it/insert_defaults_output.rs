//! EXPLAIN VERBOSE of a single-row INSERT: its Result lists every column of the table in order, the value the statement
//! gives, then the default of each other column (`NULL` for a column with none), as PostgreSQL 18.7 prints it.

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
fn insert_single_row_lists_defaults_in_column_order() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE foo (f1 int, f2 text, f3 int DEFAULT 42, f4 bigint DEFAULT 99)");
    let single = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) INSERT INTO foo VALUES (4)");
    assert_eq!(
        single,
        [
            "Insert on public.foo",
            "  ->  Result",
            "        Output: 4, NULL::text, 42, '99'::bigint",
        ]
    );
}

#[test]
fn insert_of_a_list_of_rows_names_the_list_columns_with_their_table() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    execute(&mut s, "CREATE TABLE it1 (a int, b int DEFAULT 7, c text)");
    let defaults = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) INSERT INTO it1 (c, a) VALUES ('p', 1), ('q', 2)");
    assert_eq!(
        defaults,
        [
            "Insert on public.it1",
            "  ->  Values Scan on \"*VALUES*\"",
            "        Output: \"*VALUES*\".column2, 7, \"*VALUES*\".column1",
        ]
    );
    let returned = plan(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) INSERT INTO it1 VALUES (1), (2) RETURNING a");
    assert_eq!(
        returned,
        [
            "Insert on public.it1",
            "  Output: it1.a",
            "  ->  Values Scan on \"*VALUES*\"",
            "        Output: \"*VALUES*\".column1, 7, NULL::text",
        ]
    );
}
