//! ON CONFLICT probes several unique indexes: a probe that waits holds no key of an earlier arbiter.
use crate::support::{execute, session, while_waiting};
use pgarbor::Database;

#[test]
fn on_conflict_does_not_hold_the_free_key_of_one_arbiter_while_it_waits_for_another() {
    let db = Database::in_memory().unwrap();
    let mut a = session(&db, "main");
    execute(&mut a, "CREATE TABLE t(a int PRIMARY KEY, b int UNIQUE)");
    execute(&mut a, "BEGIN");
    execute(&mut a, "INSERT INTO t VALUES (9, 1)");
    // The insert finds the primary key 2 free and then waits for the uncommitted row that has b = 1.
    // The writer needs key 2 to go on, so the insert must not hold it while it waits.
    let waited = while_waiting(&db, &["INSERT INTO t VALUES (2, 1) ON CONFLICT DO NOTHING"], || {
        execute(&mut a, "INSERT INTO t VALUES (2, 9)");
        execute(&mut a, "COMMIT");
    });
    assert_eq!(waited, [""]);
}
