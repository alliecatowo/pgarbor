//! Partial indexes whose predicate follows from a condition of another form, as PostgreSQL 18.6 proves it.
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn predicates_over_names_and_text_are_proven_from_the_conditions() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    for ty in ["name", "text"] {
        s.simple_query(&format!(
            "CREATE TABLE o_{ty}(u int, s {ty}); CREATE INDEX p_{ty} ON o_{ty}(u) WHERE s < 'B'; SET enable_seqscan = off"
        ))
        .expect("setup");
        let out = s
            .simple_query(&format!("EXPLAIN (COSTS OFF) SELECT * FROM o_{ty} WHERE u = 1 AND s = 'ATAAAA'"))
            .expect("explain");
        let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
        assert!(
            rows.iter().any(|r| matches!(&r[0], Datum::Text(line) if line.contains(&format!("p_{ty}")))),
            "{ty}: {rows:?}"
        );
    }
}

#[test]
fn pattern_operators_are_estimated_like_the_comparisons() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE p(f text COLLATE \"C\"); INSERT INTO p SELECT chr(65 + g % 26) || 'AAA' FROM generate_series(0, 999) g; ANALYZE p",
    )
    .expect("setup");
    let mut top = |test: &str| {
        let out = s.simple_query(&format!("EXPLAIN SELECT * FROM p WHERE f {test} 'D'")).expect("explain");
        let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
        let Datum::Text(line) = &rows[0][0] else { panic!("expected text") };
        line.split(" width").next().unwrap_or_default().to_string()
    };
    for (pattern, plain) in [("~<~", "<"), ("~<=~", "<="), ("~>~", ">"), ("~>=~", ">=")] {
        assert_eq!(top(pattern), top(plain), "{pattern}");
    }
}

#[test]
fn an_or_on_one_column_is_searched_arm_by_arm_when_that_is_cheaper() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE g (a int NOT NULL, b int NOT NULL, c int NOT NULL);
         INSERT INTO g SELECT 1, 1, i FROM generate_series(1, 1000) i;
         INSERT INTO g SELECT i, 2, 2 FROM generate_series(1, 1000) i",
    )
    .expect("rows");
    s.simple_query("VACUUM ANALYZE g").expect("vacuum");
    s.simple_query(
        "CREATE INDEX g_a_b ON g (a, b); CREATE INDEX g_b_c ON g (b, c); CREATE STATISTICS g_s_ab (mcv) ON a, b FROM g; CREATE STATISTICS g_s_bc (mcv) ON b, c FROM g; ANALYZE g",
    )
    .expect("setup");
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT * FROM g WHERE a = 1 AND (b = 1 OR b = 2) AND c = 2").expect("explain");
    let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
    let plan: Vec<String> = rows.iter().map(|r| match &r[0] { Datum::Text(line) => line.trim().to_string(), other => panic!("{other:?}") }).collect();
    assert_eq!(
        plan,
        [
            "Bitmap Heap Scan on g",
            "Recheck Cond: (((b = 1) AND (c = 2)) OR ((a = 1) AND (b = 2)))",
            "Filter: ((a = 1) AND (c = 2))",
            "->  BitmapOr",
            "->  Bitmap Index Scan on g_b_c",
            "Index Cond: ((b = 1) AND (c = 2))",
            "->  Bitmap Index Scan on g_a_b",
            "Index Cond: ((a = 1) AND (b = 2))",
        ]
    );
}

#[test]
fn like_on_text_does_not_search_a_bpchar_class_and_partitioned_indexes_are_named() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE c(f text COLLATE \"C\"); CREATE INDEX ON c(f bpchar_ops); SET enable_seqscan = off;
         CREATE TABLE pt (id int) PARTITION BY RANGE (id); CREATE INDEX pt_idx ON pt(id)",
    )
    .expect("setup");
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT * FROM c WHERE f LIKE 'foo%'").expect("explain");
    let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
    let searched = rows.iter().any(|r| matches!(&r[0], Datum::Text(line) if line.contains("Index Cond")));
    assert!(!searched, "{rows:?}");
    let e = s.simple_query("ALTER INDEX pt_idx ALTER COLUMN id SET (n_distinct = 100)").expect_err("refused");
    assert_eq!(e.detail.as_deref(), Some("This operation is not supported for partitioned indexes."));
}
