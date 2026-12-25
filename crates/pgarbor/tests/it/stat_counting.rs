//! `track_counts` and the live rows of a refreshed materialized view, as PostgreSQL counts them.
use crate::support;
use pgarbor::Database;
use support::{execute, seen, session};

#[test]
fn nothing_is_counted_without_track_counts() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "SET track_counts = off");
    execute(s, "CREATE TABLE t(a int)");
    execute(s, "INSERT INTO t SELECT generate_series(1, 10)");
    execute(s, "SELECT count(*) FROM t");
    execute(s, "SELECT pg_stat_force_next_flush()");
    assert_eq!(seen(s, "SELECT n_tup_ins, seq_scan, n_live_tup FROM pg_stat_user_tables WHERE relname = 't'"), "0|0|0");
}

#[test]
fn a_refresh_replaces_the_live_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE u(a int PRIMARY KEY)");
    execute(s, "INSERT INTO u VALUES (1), (2), (3)");
    execute(s, "CREATE MATERIALIZED VIEW mv AS SELECT * FROM u");
    execute(s, "REFRESH MATERIALIZED VIEW mv");
    execute(s, "SELECT pg_stat_force_next_flush()");
    assert_eq!(seen(s, "SELECT n_tup_ins, n_live_tup FROM pg_stat_all_tables WHERE relname = 'mv'"), "6|3");
}
