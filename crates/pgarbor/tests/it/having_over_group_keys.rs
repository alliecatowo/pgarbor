//! HAVING over a grouping expression reads the grouped value, however it could be folded (PostgreSQL 18.7).

use pgarbor::{Database, SessionOptions, StatementResult};
use pgarbor_types::Datum;

#[test]
fn folding_does_not_reach_into_a_grouping_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE b (a bool)").unwrap();
    s.simple_query("INSERT INTO b VALUES (true)").unwrap();
    for from in ["b", "(VALUES (true)) t(a)", "(SELECT true a) t"] {
        let sql = format!("SELECT NOT a FROM {from} GROUP BY ROLLUP (NOT a) HAVING NOT NOT a");
        let out = s.simple_query(&sql).unwrap();
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
        assert_eq!(*rows, vec![vec![Datum::Bool(false)]], "{sql}");
    }
}

#[test]
fn a_condition_from_outside_stops_at_the_grouping_expression() {
    let db = Database::in_memory().unwrap();
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query("CREATE TABLE t (a bool)").unwrap();
    s.simple_query("INSERT INTO t VALUES (true), (false)").unwrap();
    for (sql, value) in [
        ("SELECT * FROM (SELECT NOT (NOT a) x FROM t GROUP BY NOT a) q WHERE x", true),
        ("SELECT * FROM (SELECT NOT a x FROM t GROUP BY NOT a) q WHERE NOT x", false),
    ] {
        let out = s.simple_query(sql).unwrap();
        let StatementResult::Rows { rows, .. } = &out[0].result else { panic!("expected rows") };
        assert_eq!(*rows, vec![vec![Datum::Bool(value)]], "{sql}");
    }
}
