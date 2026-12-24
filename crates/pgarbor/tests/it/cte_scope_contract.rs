use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

fn rows(sql: &str) -> Vec<Vec<Datum>> {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    match &out[0].result {
        StatementResult::Rows { rows, .. } => rows.clone(),
        other => panic!("expected rows: {other:?}"),
    }
}

#[test]
fn recursive_series() {
    let r = rows("WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t WHERE n < 100) SELECT sum(n), count(*) FROM t");
    assert_eq!(r.len(), 1);
}

#[test]
fn chained_ctes() {
    let r = rows("WITH a AS (SELECT 1 AS x), b AS (SELECT x FROM a WHERE x > (SELECT sum(x)/10 FROM a)) SELECT * FROM b");
    assert_eq!(r.len(), 1);
}

#[test]
fn simple_cte() {
    assert_eq!(rows("WITH a AS (SELECT 1 AS x) SELECT * FROM a").len(), 1);
}

#[test]
fn nested_with_inside_cte_body_and_sublink() {
    let r = rows("WITH a AS (SELECT 1 AS x), b AS (WITH c AS (SELECT x FROM a) SELECT x FROM c UNION ALL SELECT x FROM a) SELECT (SELECT count(*) FROM b), x FROM a");
    assert_eq!(r, vec![vec![Datum::Int8(2), Datum::Int4(1)]]);
}

#[test]
fn infinite_recursion_is_stopped_lazily_by_limit() {
    let r = rows("WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM t) SELECT n FROM t LIMIT 10");
    assert_eq!(r.len(), 10);
    assert_eq!(r[9], vec![Datum::Int4(10)]);
}

#[test]
fn manual_cycle_detection_terminates() {
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE TABLE graph (id int, link int, data text); INSERT INTO graph VALUES (1, 2, 'x'), (2, 3, 'y'), (3, 1, 'z'), (3, 4, 'w')").expect("setup");
    let out = s.simple_query("WITH RECURSIVE sg(id, link, depth, is_cycle, path) AS (SELECT g.id, g.link, 0, false, ARRAY[g.id] FROM graph g UNION ALL SELECT g.id, g.link, sg.depth + 1, g.id = ANY(path), path || g.id FROM graph g, sg WHERE g.id = sg.link AND NOT is_cycle) SELECT count(*) FROM sg").expect("query");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(*rows, vec![vec![Datum::Int8(16)]]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn recursion_only_evaluates_demanded_seed_rows() {
    let db = Database::in_memory().expect("db");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    s.simple_query("CREATE SEQUENCE seq").expect("sequence");
    s.simple_query("WITH RECURSIVE t(n) AS (SELECT nextval('seq') FROM generate_series(1,10) UNION ALL SELECT n+1 FROM t) SELECT n FROM t LIMIT 1").expect("one row");
    let out = s.simple_query("SELECT currval('seq')").expect("currval");
    match &out[0].result {
        StatementResult::Rows { rows, .. } => assert_eq!(*rows, vec![vec![Datum::Int8(1)]]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn search_and_cycle_pass_on_repeated_column_names_they_do_not_name() {
    for clause in ["SEARCH DEPTH FIRST BY n SET ord", "SEARCH BREADTH FIRST BY n SET ord", "CYCLE n SET c USING p"] {
        let r = rows(&format!(
            "WITH RECURSIVE t(n, x, x) AS (VALUES (1, 10, 20) UNION ALL SELECT n + 1, 11, 21 FROM t WHERE n < 2) \
             {clause} SELECT * FROM t"
        ));
        let got: Vec<_> = r.iter().map(|row| row[..3].to_vec()).collect();
        let int = |v| Datum::Int4(v);
        assert_eq!(got, [[int(1), int(10), int(20)], [int(2), int(11), int(21)]], "{clause}");
    }
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let out = s.simple_query(
        "WITH RECURSIVE t(n, x, x) AS (VALUES (1, 10, 20) UNION ALL SELECT n + 1, 10, 20 FROM t WHERE n < 2) \
         SEARCH DEPTH FIRST BY x SET ord SELECT * FROM t",
    );
    let failed = format!("{out:?}");
    assert!(failed.contains("column reference \\\"x\\\" is ambiguous"), "{failed}");
}

#[test]
fn the_cycle_mark_takes_the_common_type_of_both_values() {
    let cycle = |mark: &str, select: &str| {
        format!(
            "WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n % 3 + 1 FROM t) \
             CYCLE n SET hit TO {mark} USING path SELECT {select} FROM t"
        )
    };
    for (mark, seed, closing) in [("1.5 DEFAULT 0", "0", "1.5"), ("1 DEFAULT 2.5", "2.5", "1"), ("'2' DEFAULT 0", "0", "2")] {
        let got = rows(&cycle(mark, "hit::text"));
        let want: Vec<_> = [seed, seed, seed, closing].iter().map(|v| vec![Datum::text(*v)]).collect();
        assert_eq!(got, want, "{mark}");
    }
    let db = Database::in_memory().expect("create");
    let mut s = db.session("main", SessionOptions::default()).expect("session");
    let e = s.simple_query(&cycle("1 DEFAULT true", "hit")).expect_err("no common type");
    assert_eq!(e.sqlstate.0, *b"42804");
    assert_eq!(e.message, "CYCLE types integer and boolean cannot be matched");
}

/// A correlated EXISTS over a UNION ALL that reads the outer WITH keeps its CTE references when the semijoin
/// is pulled up: PostgreSQL returns the one row whose value the union has.
#[test]
fn a_semijoin_over_a_set_operation_that_reads_an_outer_cte() {
    let r = rows(
        "WITH c AS (SELECT 1 AS x) SELECT t.a::text FROM (VALUES (1), (2)) t(a) \
         WHERE EXISTS (SELECT 1 FROM (SELECT x FROM c UNION ALL SELECT x FROM c) u WHERE u.x = t.a)",
    );
    assert_eq!(r.len(), 1);
}
