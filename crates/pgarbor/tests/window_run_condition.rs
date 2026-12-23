//! Window run conditions, set-returning grouping keys and operators (expected values from PostgreSQL 18.6).
mod support;
use pgarbor::{Database, Session};
use support::{rows, session};

fn same(s: &mut Session, query: &str, expected: &str) {
    let actual = format!("SELECT string_agg(q::text, ' ') FROM ({query}) q");
    let actual = format!("{:?}", rows(s, &actual));
    assert_eq!(actual, format!("{:?}", rows(s, &format!("SELECT '{expected}'::text"))), "{query}");
}

#[test]
fn a_run_condition_ends_the_scan() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    // The eighth row would divide by zero; nothing after the third is read.
    same(
        s,
        "SELECT * FROM (SELECT x, count(1/(x-8)) OVER (ORDER BY x) c FROM generate_series(1,10) g(x)) t WHERE c <= 2",
        "(1,1) (2,2)",
    );
    same(
        s,
        "SELECT * FROM (SELECT x, x%3 p, row_number() OVER (PARTITION BY x%3 ORDER BY x) rn \
         FROM generate_series(1,9) g(x)) t WHERE rn <= 1",
        "(3,0,1) (1,1,1) (2,2,1)",
    );
    same(
        s,
        "SELECT * FROM (SELECT x, x%2 p, row_number() OVER (PARTITION BY x%2 ORDER BY x) rn, \
         count(*) OVER (PARTITION BY x%2) c FROM generate_series(1,6) g(x)) t WHERE rn < 3",
        "(2,0,1,3) (4,0,2,3) (1,1,1,3) (3,1,2,3)",
    );
    same(s, "SELECT * FROM (SELECT x, rank() OVER (ORDER BY x/2) r FROM generate_series(1,9) g(x)) t WHERE r = 4", "(4,4) (5,4)");
    // The end comes from a row of the query around.
    same(
        s,
        "SELECT o.x, (SELECT count(*) FROM (SELECT row_number() OVER (ORDER BY g) rn FROM generate_series(1,10) g) t \
         WHERE rn <= o.x) FROM (VALUES (3), (5)) o(x)",
        "(3,3) (5,5)",
    );
}

#[test]
fn sets_as_grouping_keys_and_operators() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    same(s, "SELECT unnest('{1,1,3}'::int[]) u, count(*) FROM (VALUES (1)) v(a) GROUP BY 1 ORDER BY 1", "(1,2) (3,1)");
    support::execute(s, "CREATE OPERATOR |@| (PROCEDURE = unnest, RIGHTARG = anyarray)");
    same(s, "SELECT |@|ARRAY[1,2]", "(1) (2)");
}
