//! The cumulative statistics of tables and functions (expected values from PostgreSQL 18.6).
use crate::support;
use pgarbor::Database;
use support::{execute, rows, session};

#[test]
fn changes_and_scans_are_counted_and_rollbacks_leave_dead_rows() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    let s = &mut s;
    execute(s, "CREATE TABLE t(a int PRIMARY KEY)");
    execute(s, "INSERT INTO t VALUES (1), (2), (3)");
    execute(s, "BEGIN");
    execute(s, "INSERT INTO t VALUES (4)");
    execute(s, "ROLLBACK");
    execute(s, "DELETE FROM t WHERE a = 1");
    let counted = "SELECT n_tup_ins, n_tup_del, n_live_tup, n_dead_tup FROM pg_stat_user_tables WHERE relname = 't'";
    assert_eq!(format!("{:?}", rows(s, counted)), format!("{:?}", rows(s, "SELECT 4::int8, 1::int8, 2::int8, 2::int8")));
    execute(s, "VACUUM t");
    let vacuumed = "SELECT n_dead_tup, vacuum_count FROM pg_stat_user_tables WHERE relname = 't'";
    assert_eq!(format!("{:?}", rows(s, vacuumed)), format!("{:?}", rows(s, "SELECT 0::int8, 1::int8")));
    execute(s, "CREATE ROLE stats_reader");
    execute(s, "SET ROLE stats_reader");
    let err = s.simple_query("SELECT pg_stat_reset()").expect_err("only superusers may reset");
    assert_eq!(err.sqlstate.code(), "42501");
}
