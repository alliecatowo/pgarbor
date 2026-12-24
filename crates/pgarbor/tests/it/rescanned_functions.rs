//! A function scan read more than once keeps its rows. Expected calls are PostgreSQL 18.7's.
use crate::support::{execute, session};
use pgarbor::{Database, Session};

fn notices(s: &mut Session, sql: &str) -> Vec<String> {
    let out = s.simple_query(sql).expect("query");
    out.iter().flat_map(|o| &o.notices).map(|n| n.message.clone()).collect()
}

#[test]
fn a_function_runs_again_only_for_other_parameters() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for sql in [
        "CREATE TABLE t (a int)",
        "INSERT INTO t VALUES (1), (2), (3)",
        "CREATE FUNCTION sr(int) RETURNS SETOF int LANGUAGE plpgsql STABLE AS $$begin raise notice 'sr %', $1; return next $1; end$$",
        "SET enable_hashjoin = off",
        "SET enable_mergejoin = off",
        "SET enable_material = off",
    ] {
        execute(&mut s, sql);
    }
    assert_eq!(notices(&mut s, "SELECT * FROM t, sr(7) q"), ["sr 7"]);
    assert_eq!(notices(&mut s, "SELECT * FROM t, LATERAL ROWS FROM (sr(7), sr(t.a)) r"), ["sr 7", "sr 1", "sr 2", "sr 3"]);
    assert_eq!(notices(&mut s, "SELECT a, (SELECT count(*) FROM sr(8) WHERE t.a > 0) FROM t"), ["sr 8"]);
    let lateral = "SELECT * FROM t t1, LATERAL (SELECT * FROM t t2, sr(t1.a) r OFFSET 0) z";
    assert_eq!(notices(&mut s, lateral), ["sr 1", "sr 2", "sr 3"]);
}
