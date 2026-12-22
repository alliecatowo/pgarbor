//! Amendment pgarbor-branches-apply: carry a branch's changes to its parent, or list every conflict.
use crate::support;
use pgarbor::Database;
use pgarbor_types::Datum;
use support::*;

/// A database whose `main` ran `schema`, with `child` forked from it.
fn forked(schema: &str) -> Database {
    let db = Database::in_memory().unwrap();
    execute(&mut session(&db, "main"), schema);
    db.create_branch("child", "main").unwrap();
    db
}

#[test]
fn a_deferred_violation_fails_the_dry_run_and_leaves_the_parents_sequence_alone() {
    let db = forked(
        "CREATE TABLE p (id int PRIMARY KEY);
         CREATE TABLE c (id serial PRIMARY KEY, p int REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1), (2)",
    );
    execute(&mut session(&db, "child"), "INSERT INTO c (p) VALUES (1)");
    execute(&mut session(&db, "main"), "DELETE FROM p WHERE id = 1");
    for dry_run in [true, false] {
        let err = db.apply_branch("child", dry_run).unwrap_err();
        assert_eq!(err.sqlstate.code(), "23503", "dry_run {dry_run}: {err:?}");
    }
    let mut main = session(&db, "main");
    assert!(rows(&mut main, "SELECT id FROM c").is_empty());
    assert_eq!(rows(&mut main, "SELECT nextval('c_id_seq')"), vec![vec![Datum::Int8(1)]]);
}

#[test]
fn a_child_row_moved_before_its_parent_row_was_deleted_survives_the_cascade() {
    let db = forked(
        "CREATE TABLE p (id int PRIMARY KEY);
         CREATE TABLE c (id int PRIMARY KEY, p int REFERENCES p ON DELETE CASCADE);
         INSERT INTO p VALUES (1), (2);
         INSERT INTO c VALUES (10, 1)",
    );
    execute(&mut session(&db, "child"), "UPDATE c SET p = 2 WHERE id = 10; DELETE FROM p WHERE id = 1");
    let report = db.apply_branch("child", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!((report.inserted, report.updated, report.deleted), (0, 1, 1));
    let mut main = session(&db, "main");
    assert_eq!(rows(&mut main, "SELECT id, p FROM c"), vec![vec![Datum::Int4(10), Datum::Int4(2)]]);
}

#[test]
fn row_conflicts_are_listed_together_with_schema_changes() {
    let db = forked("CREATE TABLE t (id int PRIMARY KEY, v text); INSERT INTO t VALUES (1, 'a'), (2, 'b')");
    execute(
        &mut session(&db, "child"),
        "UPDATE t SET v = 'child'; CREATE TABLE extra (x int); CREATE POLICY own ON t USING (true)",
    );
    execute(&mut session(&db, "main"), "UPDATE t SET v = 'main' WHERE id = 1");
    let report = db.apply_branch("child", false).unwrap();
    assert!(!report.applied);
    assert_eq!(
        report.conflicts,
        [
            "table public.extra changed on the branch (schema changes are not applied)",
            "policy own on table public.t changed on the branch (schema changes are not applied)",
            "row (\"id\") = ('1') of table public.t changed on both sides",
        ]
    );
    let mut main = session(&db, "main");
    let text = |v: &str| vec![Datum::Text(v.to_string())];
    assert_eq!(rows(&mut main, "SELECT v FROM t ORDER BY id"), vec![text("main"), text("b")]);
}

#[test]
fn collected_statistics_are_not_a_schema_change() {
    let db = forked("CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1), (2)");
    execute(&mut session(&db, "child"), "INSERT INTO t VALUES (3)");
    execute(&mut session(&db, "child"), "ANALYZE t");
    let report = db.apply_branch("child", false).unwrap();
    assert!(report.applied, "{:?}", report.conflicts);
    assert_eq!(ids(&mut session(&db, "main")), expected_ids(&[1, 2, 3]));
}
