//! The statistics of the server and its databases (behavior from PostgreSQL 18.6).
mod support;
use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn server_views_count_checkpoints_commits_and_tuples() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    let same = |s: &mut _, query: &str, expected: &str| {
        assert_eq!(format!("{:?}", rows(s, query)), format!("{:?}", rows(s, expected)), "{query}");
    };
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t VALUES (1), (2)");
    execute(s, "CHECKPOINT");
    same(s, "SELECT num_requested, num_done FROM pg_stat_checkpointer", "SELECT 1::int8, 1::int8");
    let database = "SELECT xact_commit >= 2, tup_inserted FROM pg_stat_database WHERE datname = current_database()";
    same(s, database, "SELECT true, 2::int8");
    same(s, "SELECT count(*) FROM pg_stat_slru", "SELECT 8::int8");
    same(s, "SELECT count(*) FROM pg_stat_io", "SELECT 79::int8");
    execute(s, "SELECT pg_stat_reset_shared('checkpointer')");
    same(s, "SELECT num_requested FROM pg_stat_checkpointer", "SELECT 0::int8");
    let err = s.simple_query("SELECT pg_stat_reset_shared('unknown')").expect_err("unknown target");
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("22023", "unrecognized reset target: \"unknown\""));
}
