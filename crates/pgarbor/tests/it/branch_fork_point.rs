use crate::support;
use pgarbor::{Database, OpenOptions};
use pgarbor_branches::{BranchRecord, BranchRef, ForkBase, ForkStatus, ResetTarget};
use pgarbor_common::{KvRead, PageId};
use support::*;

fn record(db: &Database, name: &str) -> BranchRecord {
    db.engine().branches().list(false).unwrap().into_iter().find(|r| r.name == name).unwrap()
}

fn fork_root(db: &Database, name: &str) -> PageId {
    match record(db, name).fork.map(|f| f.base) {
        Some(ForkBase::Retained { root, .. }) => root,
        other => panic!("no retained fork point: {other:?}"),
    }
}

/// Every key and value of the database tree at `root`.
fn contents(db: &Database, root: PageId) -> Vec<(Vec<u8>, Vec<u8>)> {
    let snap = db.engine().branches().snapshot();
    let tree = snap.tree(root).unwrap();
    let entries = tree.scan_prefix(b"").unwrap().map(|e| e.map(|(k, v)| (k.to_vec(), v.to_vec())));
    entries.collect::<Result<_, _>>().unwrap()
}

#[test]
fn file_written_before_fork_points_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.pga");
    std::fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/branch-record-v1.pga"), &path).unwrap();
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(record(&db, "main").fork_status(), ForkStatus::NoParent);
    // Written to by the old version: the fork state is unknown, and is never invented.
    assert_eq!(record(&db, "changed").fork_status(), ForkStatus::NotRecorded);
    assert_eq!(ids(&mut session(&db, "changed")), expected_ids(&[1, 2]));
    // Never written to: the branch still is its fork point, and its first commit records it.
    let before = contents(&db, record(&db, "pristine").data_root);
    execute(&mut session(&db, "pristine"), "INSERT INTO t VALUES (7)");
    assert_eq!(contents(&db, fork_root(&db, "pristine")), before);
    db.compact().unwrap();
    db.close().unwrap();
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(contents(&db, fork_root(&db, "pristine")), before);
    assert_eq!(record(&db, "changed").fork_status(), ForkStatus::NotRecorded);
    assert_eq!(ids(&mut session(&db, "pristine")), expected_ids(&[1, 2, 7]));
    assert_eq!(ids(&mut session(&db, "main")), expected_ids(&[1, 2, 3]));
}

#[test]
fn fork_point_outlives_writes_compaction_and_restart_until_released() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fork.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    seed(&mut session(&db, "main"));
    db.create_branch("feature", "main").unwrap();
    let forked = contents(&db, fork_root(&db, "feature"));
    let mut open = session(&db, "feature");
    execute(&mut open, "DELETE FROM t");
    execute(&mut session(&db, "main"), "DROP TABLE t");
    db.compact().unwrap();
    db.close().unwrap();
    drop(open);
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert_eq!(contents(&db, fork_root(&db, "feature")), forked);
    let feature = BranchRef::name("feature");
    let mut open = session(&db, "feature");
    execute(&mut open, "INSERT INTO t VALUES (4)");
    assert!(db.engine().branches().release_fork(&feature).unwrap().released);
    assert!(!db.engine().branches().release_fork(&feature).unwrap().released);
    // Releasing changes no data and does not disturb the open session.
    assert_eq!(ids(&mut open), expected_ids(&[4]));
    db.compact().unwrap();
    db.close().unwrap();
    drop(open);
    drop(db);

    let db = Database::open(&path, OpenOptions::default()).unwrap();
    assert!(matches!(record(&db, "feature").fork.map(|f| f.base), Some(ForkBase::Released { .. })));
    assert_eq!(ids(&mut session(&db, "feature")), expected_ids(&[4]));
    let error = db.engine().branches().release_fork(&BranchRef::name("main")).unwrap_err();
    assert!(error.message.contains("main"), "{error:?}");
}

#[test]
fn reset_moves_the_fork_point_with_the_state_taken_over() {
    let db = Database::in_memory().unwrap();
    seed(&mut session(&db, "main"));
    db.create_branch("feature", "main").unwrap();
    let first = fork_root(&db, "feature");
    execute(&mut session(&db, "feature"), "INSERT INTO t VALUES (3)");
    db.create_snapshot("feature", "work").unwrap();

    execute(&mut session(&db, "main"), "INSERT INTO t VALUES (10)");
    db.reset_branch("feature", ResetTarget::Parent, false).unwrap();
    assert_eq!(fork_root(&db, "feature"), record(&db, "main").data_root);
    assert_ne!(fork_root(&db, "feature"), first);

    // The snapshot's changes are measured from the fork it was taken under.
    db.reset_branch("feature", ResetTarget::Snapshot("work".into()), false).unwrap();
    assert_eq!(fork_root(&db, "feature"), first);
    assert_eq!(ids(&mut session(&db, "feature")), expected_ids(&[1, 2, 3]));
}
