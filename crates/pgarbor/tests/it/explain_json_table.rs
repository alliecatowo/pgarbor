//! The EXPLAIN text of a JSON_TABLE call. The values are PostgreSQL 18.6's (oracle).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn explain_lines(sql: &str) -> Vec<String> {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    match &out[0].result {
        StatementResult::Rows { rows, .. } => rows
            .iter()
            .filter_map(|r| match r.first() {
                Some(Datum::Text(t)) => Some(t.clone()),
                _ => None,
            })
            .collect(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn json_table_call_closes_its_column_list_without_a_space() {
    let lines = explain_lines(
        "EXPLAIN (COSTS OFF, VERBOSE) SELECT * FROM JSON_TABLE('[1]'::jsonb, '$[*]' COLUMNS (v int PATH '$')) jt",
    );
    assert!(
        lines.iter().any(|l| l.trim()
            == "Table Function Call: JSON_TABLE('[1]'::jsonb, '$[*]' AS json_table_path_0 COLUMNS (v integer PATH '$'))"),
        "{lines:?}"
    );
}
