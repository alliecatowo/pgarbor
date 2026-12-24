//! EXPLAIN shows the arguments of a function in FROM with their constants folded, and a `json` PASSING value as `jsonb`.

use crate::support::rows;
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn function_scan_arguments_are_folded() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    let lines = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM generate_series(1 + 1, 3)");
    assert_eq!(lines[2][0], Datum::text("  Function Call: generate_series(2, 3)".to_string()));
    let lines = rows(
        &mut s,
        "EXPLAIN (VERBOSE, COSTS OFF) SELECT * FROM JSON_TABLE(jsonb 'null', '$' PASSING 1 + 2 AS a, json '1' AS b COLUMNS (id FOR ORDINALITY))",
    );
    let call = "  Table Function Call: JSON_TABLE('null'::jsonb, '$' AS json_table_path_0 PASSING 3 AS a, '1'::jsonb AS b COLUMNS (id FOR ORDINALITY))";
    assert_eq!(lines[2][0], Datum::text(call.to_string()));
}

#[test]
fn untyped_objectagg_key_is_not_labeled() {
    let db = Database::in_memory().expect("create");
    let mut s = crate::support::session(&db, "main");
    let lines = rows(&mut s, "EXPLAIN (VERBOSE, COSTS OFF) SELECT JSON_OBJECTAGG('b' : i) FROM generate_series(1, 2) i");
    assert_eq!(lines[1][0], Datum::text("  Output: JSON_OBJECTAGG('b' : i RETURNING json)".to_string()));
}
