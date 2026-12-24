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
            matches!(&rows[0][0], Datum::Text(line) if line.contains(&format!("p_{ty} on o_{ty}"))),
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
