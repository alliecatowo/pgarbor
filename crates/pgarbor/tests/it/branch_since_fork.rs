//! Amendment pgarbor-branches-05: reset a branch to its fork point, and report what each side changed
//! since the fork.
use crate::support;
use pgarbor::{Database, OpenOptions};
use pgarbor_branches::{BranchRef, ResetTarget, SpaceChanges};
use support::*;

/// `main` holds rows 1,2; `child` is forked from it, then row 3 goes to child and row 4 to main.
fn diverged(db: &Database) {
    seed(&mut session(db, "main"));
    db.create_branch("child", "main").unwrap();
    execute(&mut session(db, "child"), "INSERT INTO t VALUES (3)");
    execute(&mut session(db, "main"), "INSERT INTO t VALUES (4)");
}

fn total(spaces: &[SpaceChanges]) -> u64 {
    spaces.iter().map(|s| s.added + s.removed + s.changed).sum()
}

#[test]
fn reset_to_fork_undoes_only_the_childs_changes_after_compaction_and_reopen() {
    let dir = std::env::temp_dir().join(format!("pgarbor-since-fork-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("db.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    diverged(&db);
    execute(&mut session(&db, "child"), "CREATE TABLE extra (x int)");
    db.compact().unwrap();
    db.close().unwrap();
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    db.reset_branch_with_recovery("child", ResetTarget::ForkPoint, Some("mine"), false).unwrap();
    assert_eq!(ids(&mut session(&db, "child")), expected_ids(&[1, 2]));
    assert!(session(&db, "child").execute("SELECT * FROM extra", 0).is_err());
    assert_eq!(ids(&mut session(&db, "main")), expected_ids(&[1, 2, 4]));
    // Nothing was lost: the recovery snapshot holds the discarded head.
    db.create_branch_from_snapshot("rescued", "child", "mine").unwrap();
    assert_eq!(ids(&mut session(&db, "rescued")), expected_ids(&[1, 2, 3]));

    // The fork point stays, so the branch can diverge and go back again.
    execute(&mut session(&db, "child"), "INSERT INTO t VALUES (5)");
    db.reset_branch("child", ResetTarget::ForkPoint, false).unwrap();
    assert_eq!(ids(&mut session(&db, "child")), expected_ids(&[1, 2]));
    db.reset_branch("child", ResetTarget::Parent, false).unwrap();
    assert_eq!(ids(&mut session(&db, "child")), expected_ids(&[1, 2, 4]));
    db.close().unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn reset_to_fork_refuses_a_busy_branch_and_changes_nothing() {
    let db = Database::in_memory().unwrap();
    diverged(&db);
    let mut open = session(&db, "child");
    let err = db.reset_branch("child", ResetTarget::ForkPoint, false).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55006");
    assert_eq!(ids(&mut open), expected_ids(&[1, 2, 3]));
}

#[test]
fn compare_since_fork_separates_the_two_sides() {
    let db = Database::in_memory().unwrap();
    seed(&mut session(&db, "main"));
    db.create_branch("child", "main").unwrap();
    let clean = db.compare_branches_since_fork("main", "child").unwrap();
    assert_eq!((clean.forked.as_str(), total(&clean.a.spaces), total(&clean.b.spaces)), ("child", 0, 0));

    execute(&mut session(&db, "main"), "INSERT INTO t VALUES (4)");
    let parent_only = db.compare_branches_since_fork("main", "child").unwrap();
    assert!(total(&parent_only.a.spaces) > 0);
    assert_eq!(total(&parent_only.b.spaces), 0, "what the parent did is not the child's change");
    assert!(parent_only.both.is_empty());

    execute(&mut session(&db, "child"), "INSERT INTO t VALUES (3)");
    let report = db.compare_branches_since_fork("child", "main").unwrap();
    assert_eq!((report.forked.as_str(), report.a.branch.name.as_str()), ("child", "child"));
    assert!(total(&report.a.spaces) > 0 && total(&report.b.spaces) > 0);
    // Same result as the engine call the CLI makes.
    let engine = db
        .engine()
        .branches()
        .compare_since_fork(&BranchRef::name("child"), &BranchRef::name("main"), &Default::default())
        .unwrap();
    assert_eq!(engine, report);
}

#[test]
fn missing_fork_points_are_55000() {
    let db = Database::in_memory().unwrap();
    diverged(&db);
    db.create_branch("sibling", "main").unwrap();
    let err = db.reset_branch("main", ResetTarget::ForkPoint, false).unwrap_err();
    assert_eq!((err.sqlstate.code(), err.message.as_str()), ("55000", "branch \"main\" has no fork point"));
    let err = db.compare_branches_since_fork("child", "sibling").unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");

    assert!(db.release_branch_fork("child").unwrap());
    assert!(!db.release_branch_fork("child").unwrap());
    for err in [
        db.reset_branch("child", ResetTarget::ForkPoint, false).unwrap_err(),
        db.compare_branches_since_fork("main", "child").unwrap_err(),
    ] {
        assert_eq!(err.sqlstate.code(), "55000");
        assert_eq!(err.message, "the fork point of branch \"child\" was released");
    }
    assert_eq!(ids(&mut session(&db, "child")), expected_ids(&[1, 2, 3]));
}

#[test]
fn reset_to_fork_rewinds_cached_sequences() {
    let db = Database::in_memory().unwrap();
    execute(&mut session(&db, "main"), "CREATE SEQUENCE s");
    execute(&mut session(&db, "main"), "SELECT nextval('s')");
    db.create_branch("child", "main").unwrap();
    let first = rows(&mut session(&db, "child"), "SELECT nextval('s')");
    execute(&mut session(&db, "child"), "SELECT nextval('s')");
    db.reset_branch("child", ResetTarget::ForkPoint, false).unwrap();
    assert_eq!(rows(&mut session(&db, "child"), "SELECT nextval('s')"), first);
}
