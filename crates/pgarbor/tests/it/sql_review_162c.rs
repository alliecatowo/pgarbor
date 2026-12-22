use crate::support::{execute, rows, session};
use pgarbor::Database;
use pgarbor_types::Datum;

#[test]
fn array_slice_update_takes_array_rhs() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int[])");
    execute(&mut s, "INSERT INTO t VALUES (ARRAY[1,2,3])");
    execute(&mut s, "UPDATE t SET a[1:2] = ARRAY[7,8]");
    assert_eq!(rows(&mut s, "SELECT a::text FROM t"), vec![vec![Datum::Text("{7,8,3}".into())]]);
}

#[test]
fn verbose_maintenance_distinguishes_database_and_skipped_targets() {
    let db = Database::in_memory().expect("database");
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    execute(&mut s, "CREATE TABLE p(a int) PARTITION BY RANGE (a)");
    execute(&mut s, "CREATE TABLE leaf PARTITION OF p FOR VALUES FROM (0) TO (10)");
    let notices = |s: &mut pgarbor::Session, sql: &str| {
        let output = s.simple_query(sql).expect(sql);
        output.into_iter().flat_map(|o| o.notices).map(|n| n.message).collect::<Vec<_>>()
    };
    assert!(notices(&mut s, "VACUUM (VERBOSE)").contains(&"vacuuming \"postgres.public.t\"".into()));
    assert!(notices(&mut s, "ANALYZE (VERBOSE)").contains(&"analyzing \"public.t\"".into()));
    assert_eq!(notices(&mut s, "VACUUM (VERBOSE) ONLY p"), vec!["VACUUM ONLY of partitioned table \"p\" has no effect"]);
    assert!(notices(&mut s, "VACUUM (VERBOSE, ONLY_DATABASE_STATS)").is_empty());
    execute(&mut s, "BEGIN");
    assert_eq!(s.simple_query("VACUUM ONLY p").expect_err("transaction restriction").sqlstate.code(), "25001");
    execute(&mut s, "ROLLBACK");
}
