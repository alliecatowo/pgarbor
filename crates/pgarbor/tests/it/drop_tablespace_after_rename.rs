//! DROP TABLESPACE that waits for a transaction which renames the tablespace keeps to the one it named (PostgreSQL 18.7,
//! isolation spec tablespace-dependency-locking).

use crate::support::{execute, session, while_waiting};
use pgarbor::Database;

#[test]
fn a_drop_that_waits_for_a_rename_still_sees_what_depends_on_the_tablespace() {
    let db = Database::in_memory().expect("create");
    let mut s = session(&db, "main");
    execute(&mut s, "SET allow_in_place_tablespaces = true");
    execute(&mut s, "CREATE TABLESPACE moved LOCATION ''");
    execute(&mut s, "BEGIN; ALTER TABLESPACE moved RENAME TO renamed");
    let seen = while_waiting(&db, &["DROP TABLESPACE moved"], || {
        execute(&mut s, "CREATE TABLE t (a int) PARTITION BY RANGE (a) TABLESPACE renamed; COMMIT");
    });
    assert!(seen[0].contains("tablespace \"moved\" cannot be dropped because some objects depend on it"), "{seen:?}");
}
