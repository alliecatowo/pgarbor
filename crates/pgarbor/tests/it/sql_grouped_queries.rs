//! Grouped and windowed queries that the recorded cases do not reach. Expected results are PostgreSQL
//! 18.6's.
use pgarbor::{Database, Session};
use pgarbor_types::Datum;
use crate::support::{execute, rows, session};

const TABLE: &str = "CREATE TABLE t(id int, a int, b text, v numeric);
    INSERT INTO t VALUES (1,1,'x',1.5),(2,2,'y',2),(3,2,'z',null),(4,null,'x',4)";

/// The rows of `query` in its order, each as its composite text.
fn texts(s: &mut Session, query: &str) -> String {
    match rows(s, &format!("SELECT string_agg(q::text, ' ') FROM ({query}) q")).swap_remove(0).swap_remove(0) {
        Datum::Text(text) => text.to_string(),
        other => panic!("{query}: {other:?}"),
    }
}

#[test]
fn window_functions_read_the_rows_of_grouping_sets() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, TABLE);
    for (query, expected) in [
        ("SELECT a, rank() OVER (ORDER BY sum(id)) FROM t GROUP BY CUBE (a) ORDER BY 1, 2", "(1,1) (2,3) (,2) (,4)"),
        ("SELECT a, sum(count(*)) OVER () FROM t GROUP BY CUBE (a) ORDER BY 1, 2", "(1,8) (2,8) (,8) (,8)"),
        ("SELECT a, lag(a) OVER (ORDER BY a) FROM t GROUP BY ROLLUP (a) ORDER BY 1, 2", "(1,) (2,1) (,2) (,)"),
        (
            "SELECT a, grouping(a), sum(sum(id)) OVER (PARTITION BY grouping(a)), count(*) OVER () \
             FROM t GROUP BY ROLLUP (a) ORDER BY 2, 1",
            "(1,0,10,4) (2,0,10,4) (,0,10,4) (,1,10,4)",
        ),
        (
            "SELECT DISTINCT grouping(a), dense_rank() OVER (ORDER BY grouping(a)) FROM t GROUP BY ROLLUP (a) ORDER BY 1",
            "(0,1) (1,2)",
        ),
    ] {
        assert_eq!(texts(&mut s, query), expected, "{query}");
    }
}
