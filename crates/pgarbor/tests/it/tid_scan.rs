//! Rows looked up by ctid. The plans are recorded from PostgreSQL 18.6.
use crate::support;
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use support::*;

fn plan(s: &mut Session, sql: &str) -> Vec<String> {
    let text = |row: &Vec<Datum>| match row.first() {
        Some(Datum::Text(line)) => line.to_string(),
        other => format!("{other:?}"),
    };
    rows(s, sql).iter().map(text).collect()
}

fn ints(s: &mut Session, sql: &str) -> Vec<Datum> {
    rows(s, sql).into_iter().flatten().collect()
}

#[test]
fn conditions_on_ctid_become_a_tid_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE tt(a int, b int); INSERT INTO tt SELECT g, g FROM generate_series(1, 1000) g").expect("table");
    let plans: [(&str, &[&str]); 6] = [
        ("ctid = '(0,1)' AND b = 2", &["Tid Scan on tt", "  TID Cond: (ctid = '(0,1)'::tid)", "  Filter: (b = 2)"]),
        (
            "ctid = ANY (ARRAY['(0,1)', '(0,2)']::tid[])",
            &["Tid Scan on tt", "  TID Cond: (ctid = ANY ('{\"(0,1)\",\"(0,2)\"}'::tid[]))"],
        ),
        (
            "ctid = '(0,1)' OR ctid = '(1,1)'",
            &["Tid Scan on tt", "  TID Cond: ((ctid = '(0,1)'::tid) OR (ctid = '(1,1)'::tid))"],
        ),
        (
            "(ctid = '(0,1)' AND a = 1) OR ctid = '(1,1)'",
            &[
                "Tid Scan on tt",
                "  TID Cond: ((ctid = '(0,1)'::tid) OR (ctid = '(1,1)'::tid))",
                "  Filter: (((ctid = '(0,1)'::tid) AND (a = 1)) OR (ctid = '(1,1)'::tid))",
            ],
        ),
        ("'(1,1)' <= ctid", &["Tid Range Scan on tt", "  TID Cond: ('(1,1)'::tid <= ctid)"]),
        (
            "ctid > '(1,1)' AND ctid < '(2,0)' AND a = 1",
            &[
                "Tid Range Scan on tt",
                "  TID Cond: ((ctid > '(1,1)'::tid) AND (ctid < '(2,0)'::tid))",
                "  Filter: (a = 1)",
            ],
        ),
    ];
    for (condition, expected) in plans {
        assert_eq!(plan(&mut s, &format!("EXPLAIN (COSTS OFF) SELECT * FROM tt WHERE {condition}")), *expected, "{condition}");
    }
}

#[test]
fn a_tid_scan_finds_rows_that_were_updated() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE tt(a int, b int); INSERT INTO tt SELECT g, g FROM generate_series(1, 1000) g").expect("table");
    s.simple_query("UPDATE tt SET b = 0 WHERE a IN (3, 5); DELETE FROM tt WHERE a = 4").expect("changes");
    for a in [1, 3, 5, 1000] {
        let found = ints(&mut s, &format!("SELECT a FROM tt WHERE ctid = (SELECT ctid FROM tt WHERE a = {a})"));
        assert_eq!(found, [Datum::Int4(a)]);
    }
    assert_eq!(ints(&mut s, "SELECT a FROM tt WHERE ctid IN ('(0,2)', '(0,1)', '(0,1)', NULL, '(0,0)', '(9999,1)')"), [
        Datum::Int4(1),
        Datum::Int4(2)
    ]);
    // The old places of updated and deleted rows are empty.
    assert!(ints(&mut s, "SELECT a FROM tt WHERE ctid = '(0,3)' OR ctid = '(0,4)'").is_empty());
    assert_eq!(ints(&mut s, "SELECT a FROM tt WHERE ctid >= '(0,1)' AND ctid < '(0,3)'"), [Datum::Int4(1), Datum::Int4(2)]);
    assert_eq!(ints(&mut s, "UPDATE tt SET b = 7 WHERE ctid = '(0,2)' RETURNING a"), [Datum::Int4(2)]);
}

#[test]
fn current_of_is_a_tid_scan() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    s.simple_query("CREATE TABLE c(a int PRIMARY KEY, b int); INSERT INTO c VALUES (1, 1), (2, 2)").expect("table");
    s.simple_query("BEGIN; DECLARE k CURSOR FOR SELECT * FROM c; FETCH k; SET LOCAL enable_tidscan = off").expect("cursor");
    assert_eq!(
        plan(&mut s, "EXPLAIN (COSTS OFF) DELETE FROM c WHERE CURRENT OF k"),
        ["Delete on c", "  ->  Tid Scan on c", "        TID Cond: CURRENT OF k"]
    );
    assert_eq!(
        plan(&mut s, "EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF, BUFFERS OFF) UPDATE c SET b = 5 WHERE CURRENT OF k"),
        [
            "Update on c (actual rows=0.00 loops=1)",
            "  ->  Tid Scan on c (actual rows=1.00 loops=1)",
            "        TID Cond: CURRENT OF k",
        ]
    );
    s.simple_query("COMMIT").expect("commit");
    assert_eq!(ints(&mut s, "SELECT b FROM c ORDER BY a"), [Datum::Int4(5), Datum::Int4(2)]);
}
