//! Two-session behavior of ON CONFLICT DO NOTHING and of concurrent CREATE.
use crate::support::{execute, session, while_waiting, while_waiting_at_most};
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

#[test]
fn an_exclusion_constraint_waits_for_any_running_update_of_the_row() {
    let db = Database::in_memory().unwrap();
    let mut first = session(&db, "main");
    execute(&mut first, "CREATE TABLE e(id int, r int4range, EXCLUDE USING gist (r WITH &&))");
    for (end, shown) in [("DELETE FROM e", ""), ("SELECT 1", "23P01 conflicting key value violates exclusion constraint \"e_r_excl\"")] {
        execute(&mut first, "TRUNCATE e");
        execute(&mut first, "INSERT INTO e VALUES (1, '[1,5)')");
        execute(&mut first, "BEGIN");
        execute(&mut first, "UPDATE e SET id = 9");
        let waited = while_waiting(&db, &["INSERT INTO e VALUES (2, '[2,3)')"], || {
            execute(&mut first, end);
            execute(&mut first, "COMMIT");
        });
        assert_eq!(waited, [shown], "{end}");
    }
}

#[test]
fn on_conflict_waits_for_the_writer_of_the_row_when_an_exclusion_constraint_arbitrates_too() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(a int PRIMARY KEY, r int4range, note text, EXCLUDE USING gist (r WITH &&))");
    execute(&mut a, "INSERT INTO t VALUES (1, '[1,2)', 'x')");
    execute(&mut a, "BEGIN; UPDATE t SET note = 'y' WHERE a = 1");
    let insert = ["INSERT INTO t VALUES (1, '[5,6)', 'z') ON CONFLICT DO NOTHING", "SELECT a, note FROM t"];
    let seen = while_waiting(&db, &insert, || execute(&mut a, "COMMIT"));
    assert_eq!(seen, ["", "1|y"]);
}

#[test]
#[should_panic(expected = "then fails")]
fn a_failing_step_beside_a_waiting_session_is_reported() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(a int)");
    execute(&mut a, "BEGIN; LOCK TABLE t");
    while_waiting_at_most(&db, "1s", &["SELECT * FROM t"], || panic!("then fails"));
}
