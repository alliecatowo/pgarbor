//! Two-session behavior of ON CONFLICT DO NOTHING and of concurrent CREATE.
use crate::support::{execute, session};
use pgarbor::Database;
use std::time::Duration;

#[test]
fn do_nothing_leaves_the_conflicting_row_unlocked() {
    let db = Database::in_memory().unwrap();
    let mut first = session(&db, "main");
    execute(&mut first, "CREATE TABLE t(a int PRIMARY KEY, b int)");
    execute(&mut first, "INSERT INTO t VALUES (1, 1)");
    execute(&mut first, "BEGIN");
    execute(&mut first, "INSERT INTO t VALUES (1, 2) ON CONFLICT DO NOTHING");
    let mut second = session(&db, "main");
    execute(&mut second, "SET lock_timeout = '1s'");
    execute(&mut second, "UPDATE t SET b = 3 WHERE a = 1");
    execute(&mut first, "COMMIT");
}

#[test]
fn concurrent_create_table_fails_at_the_type_name_index() {
    let db = Database::in_memory().unwrap();
    let mut first = session(&db, "main");
    execute(&mut first, "BEGIN");
    execute(&mut first, "CREATE TABLE t(a int)");
    std::thread::scope(|scope| {
        let second = scope.spawn(|| session(&db, "main").simple_query("CREATE TABLE t(a int)").map(|_| ()));
        std::thread::sleep(Duration::from_millis(500));
        execute(&mut first, "COMMIT");
        let err = second.join().expect("second session").expect_err("duplicate name");
        assert_eq!(err.sqlstate.code(), "23505", "{err:?}");
        assert_eq!(err.constraint.as_deref(), Some("pg_type_typname_nsp_index"));
    });
}
