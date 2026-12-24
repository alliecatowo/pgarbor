//! Grouping sets and ordered aggregates. Plans checked against PostgreSQL 18.6.
use pgarbor::{Database, Session, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(s: &mut Session, sql: &str) -> Vec<Vec<Datum>> {
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.sqlstate.code(), e.message));
    match &out.last().expect("a statement").result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

fn plan(s: &mut Session, query: &str) -> String {
    rows(s, &format!("EXPLAIN (COSTS OFF) {query}"))
        .iter()
        .map(|r| match &r[0] {
            Datum::Text(line) => line.trim().to_string(),
            other => panic!("expected text: {other:?}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// PostgreSQL 18.6 with `enable_hashagg` off, on the same data: the rollups, their sorts, and the order of the rows.
#[test]
fn grouping_sets_are_planned_as_rollups() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE t(a int, b int, c int);
         INSERT INTO t VALUES (1, 1, 10), (1, 2, 20), (2, 1, 30);
         SET enable_hashagg = off",
    )
    .expect("setup");
    let query = "SELECT a, b, sum(c) FROM t GROUP BY CUBE(a, b)";
    assert_eq!(
        plan(&mut s, query),
        "GroupAggregate\nGroup Key: a, b\nGroup Key: a\nGroup Key: ()\nSort Key: b\nGroup Key: b\n->  Sort\n\
         Sort Key: a, b\n->  Seq Scan on t"
    );
    let got: Vec<String> = rows(&mut s, query).iter().map(|r| format!("{:?}", r[0..2].to_vec())).collect();
    assert_eq!(got.len(), 8);
    assert!(got[0].contains("Int4(1), Int4(1)"), "{got:?}");

    // The input is sorted once for the aggregate that needs it.
    assert_eq!(
        plan(&mut s, "SELECT count(DISTINCT b), array_agg(c ORDER BY b, c) FROM t"),
        "Aggregate\n->  Sort\nSort Key: b, c\n->  Seq Scan on t"
    );
}

/// PostgreSQL 18.6: two targets that are one expression are two grouping keys, and a rollup leaves one of them NULL.
#[test]
fn equal_grouping_keys_are_told_apart() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let cases = [
        ("SELECT g a1, g a2 FROM generate_series(1,3) g GROUP BY a1, ROLLUP(a2) ORDER BY 1,2", "1,1 1,- 2,2 2,- 3,3 3,-"),
        ("SELECT g a1, g a2, g a3 FROM generate_series(1,2) g GROUP BY a2, ROLLUP(a1) ORDER BY 1,2", "1,1,1 2,2,2 -,1,- -,2,-"),
        ("SELECT g a1, g a2, g a3 FROM generate_series(1,1) g GROUP BY a3, ROLLUP(a2) ORDER BY 1,2,3", "1,1,1 -,-,1"),
        ("SELECT g a1, g a2 FROM generate_series(1,2) g GROUP BY a2, ROLLUP(a1) HAVING g IS NOT NULL ORDER BY 1,2", "1,1 2,2 -,1 -,2"),
        ("SELECT g a1, g a2, count(*) FROM generate_series(1,2) g GROUP BY a2, ROLLUP(a1) HAVING g + count(*) > 2 ORDER BY 1,2", "2,2,1"),
        ("SELECT g+1 a1, g+1 a2 FROM generate_series(1,2) g GROUP BY a1, ROLLUP(a2) ORDER BY 1,2", "2,2 2,- 3,3 3,-"),
        ("SELECT g a1, g a2, grouping(g) FROM generate_series(1,2) g GROUP BY ROLLUP(a1, a2) ORDER BY 1,2,3", "1,1,0 1,-,0 2,2,0 2,-,0 -,-,1"),
        ("SELECT g a1, g a2, count(*) OVER (PARTITION BY g) FROM generate_series(1,2) g GROUP BY a1, ROLLUP(a2) ORDER BY 1,2", "1,1,2 1,-,2 2,2,2 2,-,2"),
        ("SELECT g a1, g a2 FROM generate_series(1,2) g GROUP BY a1, ROLLUP(a2) HAVING g > 1 ORDER BY 1,2", "2,2 2,-"),
    ];
    for (query, expected) in cases {
        let cell = |d: &Datum| match d {
            Datum::Null => "-".to_string(),
            Datum::Int4(v) => v.to_string(),
            Datum::Int8(v) => v.to_string(),
            other => panic!("expected an integer: {other:?}"),
        };
        let got: Vec<String> = rows(&mut s, query).iter().map(|r| r.iter().map(cell).collect::<Vec<_>>().join(",")).collect();
        assert_eq!(got.join(" "), expected, "{query}");
    }
}
