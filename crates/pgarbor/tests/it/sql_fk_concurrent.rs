//! Referential integrity sees rows committed after the deleting transaction's snapshot.
use pgarbor::{Database, Session, SessionOptions};
use std::time::Duration;

fn pair(action: &str) -> (Database, Session, Session) {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let b = db.session("main", SessionOptions::default()).expect("session b");
    let setup = format!(
        "CREATE TABLE p(id int primary key); CREATE TABLE c(r int REFERENCES p ON DELETE {action}); \
         INSERT INTO p VALUES (1)"
    );
    a.simple_query(&setup).expect("setup");
    (db, a, b)
}

fn state(s: &mut Session, sql: &str) -> Option<String> {
    s.simple_query(sql).err().map(|e| e.sqlstate.code().to_string())
}

/// `b` deletes the parent while `a` holds an uncommitted child of it.
fn delete_while_child_is_inserted(action: &str, expected: Option<&str>) {
    let (db, mut a, b) = pair(action);
    drop(b);
    assert_eq!(state(&mut a, "BEGIN; INSERT INTO c VALUES (1)"), None);
    // Sessions are not Send: the deleting one is made on its own thread.
    let db = std::sync::Arc::new(db);
    let theirs = db.clone();
    let deleter = std::thread::spawn(move || {
        let mut b = theirs.session("main", SessionOptions::default()).expect("session b");
        state(&mut b, "DELETE FROM p WHERE id = 1")
    });
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(state(&mut a, "COMMIT"), None);
    let got = deleter.join().expect("deleter");
    assert_eq!(got.as_deref(), expected, "{action}");
    let mut b = db.session("main", SessionOptions::default()).expect("session c");
    // No orphan: dividing by zero would report one.
    let orphans = "SELECT 1 / (CASE WHEN count(*) = 0 THEN 1 ELSE 0 END) FROM c \
                   WHERE r IS NOT NULL AND r NOT IN (SELECT id FROM p)";
    assert_eq!(state(&mut b, orphans), None, "{action}");
}

#[test]
fn read_committed_delete_sees_the_child_it_waited_for() {
    delete_while_child_is_inserted("NO ACTION", Some("23503"));
    delete_while_child_is_inserted("CASCADE", None);
    delete_while_child_is_inserted("SET NULL", None);
}

#[test]
fn repeatable_read_delete_sees_later_children() {
    for (action, expected) in [("NO ACTION", "23503"), ("CASCADE", "40001"), ("SET NULL", "40001")] {
        let (_db, mut a, mut b) = pair(action);
        assert_eq!(state(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM c"), None);
        assert_eq!(state(&mut a, "INSERT INTO c VALUES (1)"), None);
        assert_eq!(state(&mut b, "DELETE FROM p WHERE id = 1").as_deref(), Some(expected), "{action}");
    }
}

/// PG's `RI_FKey_check` reads the latest keys of a partitioned referenced table, so a parent
/// committed after the transaction's snapshot counts (isolation/fk-snapshot).
#[test]
fn repeatable_read_insert_sees_a_later_partitioned_parent() {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let mut b = db.session("main", SessionOptions::default()).expect("session b");
    let setup = "CREATE TABLE p(id int primary key) PARTITION BY LIST (id); \
                 CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); CREATE TABLE c(r int REFERENCES p)";
    assert_eq!(state(&mut a, setup), None);
    assert_eq!(state(&mut b, "BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM p"), None);
    assert_eq!(state(&mut a, "INSERT INTO p VALUES (1)"), None);
    assert_eq!(state(&mut b, "INSERT INTO c VALUES (1); COMMIT"), None);
}

/// The key a partition gets by ATTACH is validated over the rows it has, under the constraint's name.
#[test]
fn attach_partition_validates_the_cloned_key() {
    let db = Database::in_memory().expect("database");
    let mut a = db.session("main", SessionOptions::default()).expect("session a");
    let setup = "CREATE TABLE p(id int primary key); \
                 CREATE TABLE c(r int REFERENCES p) PARTITION BY LIST (r); \
                 CREATE TABLE c1(r int); INSERT INTO c1 VALUES (1)";
    assert_eq!(state(&mut a, setup), None);
    let attach = "ALTER TABLE c ATTACH PARTITION c1 FOR VALUES IN (1)";
    let error = a.simple_query(attach).err().expect("no parent");
    assert_eq!(error.sqlstate.code(), "23503");
    assert_eq!(error.message, "insert or update on table \"c1\" violates foreign key constraint \"c_r_fkey\"");
    assert_eq!(state(&mut a, "INSERT INTO p VALUES (1)"), None);
    assert_eq!(state(&mut a, attach), None);
}
