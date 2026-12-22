//! Branch operations on a database that stays open: every copy of a branch (fork, snapshot, export,
//! recovery snapshot, retained tombstone) carries the sequence state a reader sees at that moment,
//! and sessions of one branch never see or count sessions of another.
use crate::support;
use pgarbor::{Database, OpenOptions, Session, SessionOptions};
use pgarbor_branches::{BranchRef, DetachOptions, DetachStrategy, ResetTarget};
use pgarbor_types::Datum;
use support::*;

fn next(s: &mut Session) -> i64 {
    match rows(s, "SELECT nextval('s')").as_slice() {
        [row] => match row.as_slice() {
            [Datum::Int8(v)] => *v,
            other => panic!("nextval returned {other:?}"),
        },
        other => panic!("nextval returned {other:?}"),
    }
}

/// `main` with a sequence that has returned 1, 2 and 3 in this process.
fn advanced(db: &Database) {
    let mut main = session(db, "main");
    execute(&mut main, "CREATE SEQUENCE s");
    for want in 1..=3 {
        assert_eq!(next(&mut main), want);
    }
}

#[test]
fn named_snapshot_keeps_the_visible_sequence_value() {
    let db = Database::in_memory().unwrap();
    advanced(&db);
    db.create_snapshot("main", "at3").unwrap();
    assert_eq!(next(&mut session(&db, "main")), 4, "taking a snapshot must not skip values on the source");
    db.create_branch_from_snapshot("copy", "main", "at3").unwrap();
    assert_eq!(next(&mut session(&db, "copy")), 4);
}

#[test]
fn export_and_detach_keep_the_visible_sequence_value() {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::create(dir.path().join("source.pga"), OpenOptions::default()).unwrap();
    advanced(&db);
    let exported = dir.path().join("export.pga");
    db.export_branch("main", &exported, &DetachOptions::default()).unwrap();
    let copied = dir.path().join("copy.pga");
    let copy = DetachOptions { strategy: DetachStrategy::Copy, ..DetachOptions::default() };
    db.detach_branch("main", &copied, &copy).unwrap();
    let detached = dir.path().join("detach.pga");
    db.detach_branch("main", &detached, &DetachOptions::default()).unwrap();
    assert_eq!(next(&mut session(&db, "main")), 4);
    for file in [exported, copied, detached] {
        let other = Database::open(&file, OpenOptions::default()).unwrap();
        assert_eq!(next(&mut session(&other, "main")), 4, "{}", file.display());
    }
}

#[test]
fn reset_copies_visible_sequence_values_of_target_and_recovery_snapshot() {
    let db = Database::in_memory().unwrap();
    advanced(&db);
    db.create_branch("feature", "main").unwrap();
    let mut feature = session(&db, "feature");
    for want in 4..=9 {
        assert_eq!(next(&mut feature), want);
    }
    drop(feature);
    assert_eq!(next(&mut session(&db, "main")), 4);
    db.reset_branch_with_recovery("feature", ResetTarget::Parent, Some("before"), false).unwrap();
    assert_eq!(next(&mut session(&db, "feature")), 5, "the parent had returned 4");
    db.create_branch_from_snapshot("recovered", "feature", "before").unwrap();
    assert_eq!(next(&mut session(&db, "recovered")), 10);
    db.reset_branch("feature", ResetTarget::Branch(BranchRef::name("recovered")), false).unwrap();
    assert_eq!(next(&mut session(&db, "feature")), 11);
}

#[test]
fn deleted_and_restored_branch_continues_its_sequence() {
    let db = Database::in_memory().unwrap();
    advanced(&db);
    db.create_branch("feature", "main").unwrap();
    assert_eq!(next(&mut session(&db, "feature")), 4);
    db.delete_branch("feature", false).unwrap();
    db.restore_branch("feature", None).unwrap();
    assert_eq!(next(&mut session(&db, "feature")), 5);
}

#[test]
fn refused_branch_operations_do_not_skip_sequence_values() {
    let db = Database::in_memory().unwrap();
    advanced(&db);
    assert_eq!(db.create_branch("main", "main").unwrap_err().sqlstate.code(), "42710");
    assert_eq!(db.create_snapshot("main", "bad label").unwrap_err().sqlstate.code(), "42602");
    assert_eq!(db.delete_branch("main", false).unwrap_err().sqlstate.code(), "55000");
    assert_eq!(next(&mut session(&db, "main")), 4);
}

#[test]
fn notifications_stay_inside_a_branch() {
    let db = Database::in_memory().unwrap();
    db.create_branch("feature", "main").unwrap();
    let (mut a, mut b) = (session(&db, "main"), session(&db, "main"));
    let mut other = session(&db, "feature");
    execute(&mut a, "LISTEN ch");
    execute(&mut other, "LISTEN ch");
    execute(&mut b, "NOTIFY ch, 'from main'");
    assert_eq!(a.take_notifications().len(), 1);
    assert!(other.take_notifications().is_empty(), "a notification crossed into another branch");
    execute(&mut other, "NOTIFY ch, 'from feature'");
    let own = other.take_notifications();
    assert_eq!(own.len(), 1, "the sender listens too");
    assert_eq!((own[0].payload.as_str(), own[0].pid), ("from feature", other.pid()));
    assert!(a.take_notifications().is_empty());
}

fn login(db: &Database, branch: &str, user: &str) -> Result<Session, String> {
    let opts = SessionOptions { user: user.to_string(), ..SessionOptions::default() };
    db.session(branch, opts).map_err(|e| format!("{} {}", e.sqlstate.code(), e.message))
}

#[test]
fn connection_limits_count_only_sessions_of_the_same_branch() {
    let db = Database::in_memory().unwrap();
    execute(&mut session(&db, "main"), "CREATE ROLE app LOGIN CONNECTION LIMIT 1");
    db.create_branch("feature", "main").unwrap();
    let held = login(&db, "main", "app").unwrap();
    let refused = "53300 too many connections for role \"app\"".to_string();
    assert_eq!(login(&db, "main", "app").err(), Some(refused.clone()));
    let on_feature = login(&db, "feature", "app").expect("another branch has its own count");
    assert_eq!(login(&db, "feature", "app").err(), Some(refused));
    drop((held, on_feature));

    let mut main = session(&db, "main");
    execute(&mut main, "ALTER ROLE app CONNECTION LIMIT -1");
    execute(&mut main, "ALTER DATABASE postgres CONNECTION LIMIT 1");
    db.create_branch("limited", "main").unwrap();
    // The superuser session on main uses its only slot; `limited` has none in use.
    assert_eq!(
        login(&db, "main", "app").err(),
        Some("53300 too many connections for database \"postgres\"".to_string())
    );
    login(&db, "limited", "app").expect("another branch has its own count");
}

#[test]
fn snapshot_of_an_open_database_holds_the_visible_value_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("db.pga");
    let db = Database::create(&path, OpenOptions::default()).unwrap();
    advanced(&db);
    db.create_snapshot("main", "at3").unwrap();
    db.close().unwrap();
    drop(db);
    let db = Database::open(&path, OpenOptions::default()).unwrap();
    db.create_branch_from_snapshot("copy", "main", "at3").unwrap();
    assert_eq!(next(&mut session(&db, "copy")), 4);
}

#[test]
fn snapshots_taken_beside_a_running_session_neither_skip_nor_repeat() {
    let db = Database::in_memory().unwrap();
    advanced(&db);
    std::thread::scope(|scope| {
        let caller = scope.spawn(|| {
            let mut main = session(&db, "main");
            for want in 4..=60 {
                assert_eq!(next(&mut main), want);
            }
        });
        for i in 0..20 {
            db.create_snapshot("main", &format!("s{i}")).unwrap();
        }
        caller.join().unwrap();
    });
}

#[test]
fn notifications_keep_working_after_a_branch_rename() {
    let db = Database::in_memory().unwrap();
    db.create_branch("feature", "main").unwrap();
    let mut listener = session(&db, "feature");
    execute(&mut listener, "LISTEN ch");
    db.rename_branch("feature", "renamed").unwrap();
    execute(&mut session(&db, "renamed"), "NOTIFY ch");
    assert_eq!(listener.take_notifications().len(), 1);
}
