//! Wave 1 small parity sweep checks against PostgreSQL 18.7.

use crate::support;

use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::{rows, session};

fn explain_text(s: &mut Session, sql: &str) -> String {
    let text = |row: Vec<Datum>| match row.into_iter().next() {
        Some(Datum::Text(line) | Datum::Json(line)) => line.to_string(),
        other => format!("{other:?}"),
    };
    rows(s, sql).into_iter().map(text).collect::<Vec<_>>().join("\n")
}

#[test]
fn explain_json_and_yaml_put_strategy_and_partial_mode_before_parallel_aware() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");

    let json = explain_text(&mut s, "EXPLAIN (FORMAT JSON, COSTS OFF) SELECT count(*) FROM (SELECT 1 a) t");
    let node_type = json.find("\"Node Type\": \"Aggregate\"").expect("Node Type");
    let strategy = json.find("\"Strategy\": \"Plain\"").expect("Strategy");
    let partial_mode = json.find("\"Partial Mode\": \"Simple\"").expect("Partial Mode");
    let parallel_aware = json.find("\"Parallel Aware\": false").expect("Parallel Aware");
    let async_capable = json.find("\"Async Capable\": false").expect("Async Capable");
    assert!(
        node_type < strategy && strategy < partial_mode && partial_mode < parallel_aware && parallel_aware < async_capable,
        "unexpected JSON key order:\n{json}"
    );

    let yaml = explain_text(&mut s, "EXPLAIN (FORMAT YAML, COSTS OFF) SELECT count(*) FROM (SELECT 1 a) t");
    let y_node_type = yaml.find("Node Type: \"Aggregate\"").expect("YAML Node Type");
    let y_strategy = yaml.find("Strategy: \"Plain\"").expect("YAML Strategy");
    let y_partial_mode = yaml.find("Partial Mode: \"Simple\"").expect("YAML Partial Mode");
    let y_parallel_aware = yaml.find("Parallel Aware: false").expect("YAML Parallel Aware");
    let y_async_capable = yaml.find("Async Capable: false").expect("YAML Async Capable");
    assert!(
        y_node_type < y_strategy
            && y_strategy < y_partial_mode
            && y_partial_mode < y_parallel_aware
            && y_parallel_aware < y_async_capable,
        "unexpected YAML key order:\n{yaml}"
    );

    let setop_json = explain_text(&mut s, "EXPLAIN (FORMAT JSON, COSTS OFF) SELECT 1 INTERSECT SELECT 1");
    let s_node_type = setop_json.find("\"Node Type\": \"SetOp\"").expect("SetOp Node Type");
    let s_strategy = setop_json.find("\"Strategy\":").expect("SetOp Strategy");
    let s_parallel_aware = setop_json.find("\"Parallel Aware\": false").expect("SetOp Parallel Aware");
    let s_async_capable = setop_json.find("\"Async Capable\": false").expect("SetOp Async Capable");
    let s_command = setop_json.find("\"Command\": \"Intersect\"").expect("SetOp Command");
    assert!(
        s_node_type < s_strategy
            && s_strategy < s_parallel_aware
            && s_parallel_aware < s_async_capable
            && s_async_capable < s_command,
        "unexpected SetOp JSON key order:\n{setop_json}"
    );
}
