//! Issue #24: `reset_branch_with_recovery` creates the recovery snapshot and resets the branch in one
//! validated write. A failed reset (missing target, duplicate recovery label, busy branch) must leave
//! the snapshot list and the branch head unchanged, so the same recovery label can be retried.
use crate::support;
use pgarbor::{BranchInfo, Database};
use pgarbor_branches::{BranchRef, ResetTarget};
use support::*;

/// Full listed record (snapshot labels, head commit, timestamps) of an active branch.
fn state(db: &Database, name: &str) -> BranchInfo {
    db.list_branches(false)
        .unwrap()
        .into_iter()
        .find(|b| b.name == name)
        .unwrap_or_else(|| panic!("branch {name} not listed"))
}

/// `main` holds rows 1,2 in snapshot "before" and rows 1,2,3 at its head.
fn main_with_snapshot() -> Database {
    let db = Database::in_memory().unwrap();
    seed(&mut session(&db, "main"));
    db.create_snapshot("main", "before").unwrap();
    execute(&mut session(&db, "main"), "INSERT INTO t VALUES (3)");
    db
}

#[test]
fn failed_reset_to_missing_snapshot_keeps_state_then_retry_with_same_label_succeeds() {
    let db = main_with_snapshot();
    let before = state(&db, "main");

    let err = db
        .reset_branch_with_recovery("main", ResetTarget::Snapshot("missing".into()), Some("rescue"), false)
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(state(&db, "main"), before, "failed reset must not add a snapshot or move the head");
    assert_eq!(ids(&mut session(&db, "main")), expected_ids(&[1, 2, 3]));

    let info = db
        .reset_branch_with_recovery("main", ResetTarget::Snapshot("before".into()), Some("rescue"), false)
        .unwrap();
    assert_eq!(info.snapshots, vec!["before".to_string(), "rescue".to_string()]);
    assert!(info.head_seq > before.head_seq);
    assert_eq!(ids(&mut session(&db, "main")), expected_ids(&[1, 2]));

    // The recovery snapshot holds the pre-reset head, row 3 included.
    db.create_branch_from_snapshot("recovered", "main", "rescue").unwrap();
    assert_eq!(ids(&mut session(&db, "recovered")), expected_ids(&[1, 2, 3]));
}

#[test]
fn duplicate_recovery_label_fails_without_reset() {
    let db = main_with_snapshot();
    let before = state(&db, "main");

    let err = db
        .reset_branch_with_recovery("main", ResetTarget::Snapshot("before".into()), Some("before"), false)
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42710");
    assert_eq!(state(&db, "main"), before);
    assert_eq!(ids(&mut session(&db, "main")), expected_ids(&[1, 2, 3]));
}

#[test]
fn busy_branch_reset_leaves_no_recovery_snapshot_and_can_be_retried() {
    let db = Database::in_memory().unwrap();
    seed(&mut session(&db, "main"));
    db.create_branch("busy", "main").unwrap();
    let mut busy = session(&db, "busy");
    execute(&mut busy, "INSERT INTO t VALUES (3)");
    let before = state(&db, "busy");

    let err = db
        .reset_branch_with_recovery("busy", ResetTarget::Parent, Some("rescue"), false)
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55006");
    assert_eq!(state(&db, "busy"), before, "busy reset must not leave a recovery snapshot behind");
    assert_eq!(ids(&mut busy), expected_ids(&[1, 2, 3]));

    drop(busy);
    let info = db
        .reset_branch_with_recovery("busy", ResetTarget::Parent, Some("rescue"), false)
        .unwrap();
    assert_eq!(info.snapshots, vec!["rescue".to_string()]);
    assert_eq!(ids(&mut session(&db, "busy")), expected_ids(&[1, 2]));
    db.create_branch_from_snapshot("recovered", "busy", "rescue").unwrap();
    assert_eq!(ids(&mut session(&db, "recovered")), expected_ids(&[1, 2, 3]));
}

#[test]
fn plain_reset_branch_still_takes_no_recovery_snapshot() {
    let db = main_with_snapshot();
    db.create_branch("other", "main").unwrap();
    let info = db.reset_branch("main", ResetTarget::Branch(BranchRef::name("other")), false).unwrap();
    assert_eq!(info.snapshots, vec!["before".to_string()]);
}
