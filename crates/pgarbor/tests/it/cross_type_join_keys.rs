//! Equality of two types of one operator family is a hash and merge join condition, as in PostgreSQL 18.6.
use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn integers_of_two_widths_join_by_hash_and_merge() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE n(x int2); CREATE TABLE w(x int8); INSERT INTO n SELECT generate_series(1, 1000); \
         INSERT INTO w SELECT generate_series(501, 1500); ANALYZE n; ANALYZE w; SET enable_nestloop = off",
    )
    .expect("setup");
    for (off, node) in [("enable_mergejoin", "Hash Join"), ("enable_hashjoin", "Merge Join")] {
        s.simple_query(&format!("RESET enable_mergejoin; RESET enable_hashjoin; SET {off} = off")).expect("set");
        let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT count(*) FROM n, w WHERE n.x = w.x").expect("explain");
        let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
        assert!(rows.iter().any(|r| matches!(&r[0], Datum::Text(line) if line.contains(node))), "{node}: {rows:?}");
        let out = s.simple_query("SELECT count(*) FROM n, w WHERE n.x = w.x").expect("join");
        let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
        assert_eq!(rows[0][0], Datum::Int8(500), "{node}");
    }
}

/// PostgreSQL costs a nested loop over a side without rows as if it had one, so hashing that side wins.
#[test]
fn a_side_that_gives_no_rows_is_still_hashed() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE i8(q1 int8, q2 int8); INSERT INTO i8 VALUES (1,2),(3,4),(5,6),(7,8),(9,10); ANALYZE i8")
        .expect("setup");
    let out = s
        .simple_query("EXPLAIN (COSTS OFF) SELECT * FROM i8 t1 LEFT JOIN (i8 t2 JOIN i8 t3 ON false) ON t1.q1 = t2.q1")
        .expect("explain");
    let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
    assert_eq!(rows[0][0], Datum::Text("Hash Left Join".into()), "{rows:?}");
}

/// PostgreSQL does not look into a sub-plan when it asks whether a join condition is volatile, so it can be hashed.
#[test]
fn a_condition_with_a_correlated_sub_select_is_hashed() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query(
        "CREATE TABLE a(x int); CREATE TABLE b(x int); INSERT INTO a SELECT generate_series(1, 100); \
         INSERT INTO b SELECT generate_series(1, 100); ANALYZE a; ANALYZE b; SET enable_nestloop = off; SET enable_mergejoin = off",
    )
    .expect("setup");
    let out = s.simple_query("EXPLAIN (COSTS OFF) SELECT * FROM a, b WHERE a.x = (SELECT b.x)").expect("explain");
    let StatementResult::Rows { rows, .. } = &out.last().expect("a statement").result else { panic!("expected rows") };
    assert_eq!(rows[0][0], Datum::Text("Hash Join".into()), "{rows:?}");
}
