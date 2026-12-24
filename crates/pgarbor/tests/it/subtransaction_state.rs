//! What a subtransaction gives back when it ends: the read-only setting, and LISTEN and NOTIFY.
//! Expectations from PostgreSQL 18.6.
use crate::support::{execute, seen, session};
use pgarbor::{Database, Session};

fn show(s: &mut Session, name: &str) -> String {
    seen(s, &format!("SHOW transaction_{name}"))
}

fn payloads(s: &mut Session) -> Vec<String> {
    s.take_notifications().into_iter().map(|n| n.payload).collect()
}

#[test]
fn chaining_keeps_the_characteristics_the_abort_left() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    for end in ["COMMIT AND CHAIN", "ROLLBACK AND CHAIN"] {
        execute(&mut s, "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE");
        execute(&mut s, "SAVEPOINT b");
        assert_eq!(seen(&mut s, "SELECT 1/0"), "22012 division by zero");
        execute(&mut s, end);
        assert_eq!(["read_only", "isolation", "deferrable"].map(|n| show(&mut s, n)), ["on", "serializable", "on"], "{end}");
        assert_eq!(seen(&mut s, "INSERT INTO t VALUES (1)"), "25006 cannot execute INSERT in a read-only transaction");
        // The chained block has no BEGIN whose modes the failure could undo.
        execute(&mut s, end);
        assert_eq!(show(&mut s, "read_only"), "on", "{end}");
        execute(&mut s, "ROLLBACK");

        execute(&mut s, "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY");
        assert_eq!(seen(&mut s, "SELECT 1/0"), "22012 division by zero");
        execute(&mut s, end);
        assert_eq!(["read_only", "isolation"].map(|n| show(&mut s, n)), ["off", "read committed"], "{end}");
        execute(&mut s, "ROLLBACK");
    }
}

#[test]
fn read_only_ends_with_the_savepoint_that_set_it() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    for (end, after) in [
        ("RELEASE a", "off"),
        ("ROLLBACK TO a", "off"),
        ("ROLLBACK AND CHAIN", "off"),
        ("COMMIT AND CHAIN", "on"),
    ] {
        execute(&mut s, "BEGIN");
        execute(&mut s, "SAVEPOINT a");
        execute(&mut s, "SET TRANSACTION READ ONLY");
        execute(&mut s, end);
        assert_eq!(show(&mut s, "read_only"), after, "{end}");
        execute(&mut s, "ROLLBACK");
    }
}

#[test]
fn notifications_of_a_rolled_back_savepoint_are_dropped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "LISTEN a");
    for sql in ["BEGIN", "NOTIFY a, '1'", "SAVEPOINT s", "NOTIFY a, '2'", "LISTEN b", "UNLISTEN a"] {
        execute(&mut s, sql);
    }
    assert_eq!(seen(&mut s, "SELECT 1/0"), "22012 division by zero");
    execute(&mut s, "ROLLBACK TO s");
    execute(&mut s, "COMMIT");
    assert_eq!(payloads(&mut s), ["1"]);
    assert_eq!(seen(&mut s, "SELECT pg_listening_channels()"), "a");
}

#[test]
fn notifications_of_a_failed_plpgsql_block_are_dropped() {
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "LISTEN a");
    execute(
        &mut s,
        "DO $$ BEGIN PERFORM pg_notify('a', '1');
           BEGIN PERFORM pg_notify('a', '2'); RAISE 'x'; EXCEPTION WHEN OTHERS THEN PERFORM pg_notify('a', '3'); END;
           BEGIN PERFORM pg_notify('a', '4'); EXCEPTION WHEN OTHERS THEN NULL; END;
         END $$",
    );
    assert_eq!(payloads(&mut s), ["1", "3", "4"]);
}

#[test]
fn read_only_refusal_names_the_whole_statement() {
    // PG names the top-level command (`CreateCommandName` of the planned statement): a data-modifying CTE
    // under a SELECT is refused as SELECT, and SELECT INTO has its own name.
    let db = Database::in_memory().unwrap();
    let mut s = session(&db, "main");
    execute(&mut s, "CREATE TABLE t(a int)");
    for (sql, want) in [
        ("WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x", "SELECT"),
        ("WITH x AS (INSERT INTO t VALUES (1) RETURNING *) SELECT * FROM x", "SELECT"),
        ("SELECT * INTO z FROM t", "SELECT INTO"),
        ("WITH x AS (DELETE FROM t RETURNING *) DELETE FROM t", "DELETE"),
    ] {
        execute(&mut s, "BEGIN READ ONLY");
        assert_eq!(seen(&mut s, sql), format!("25006 cannot execute {want} in a read-only transaction"), "{sql}");
        execute(&mut s, "ROLLBACK");
    }
}
