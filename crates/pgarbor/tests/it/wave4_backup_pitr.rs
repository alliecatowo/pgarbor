//! Integration tests for Wave 4 unit 4C: backup, incremental, `.pgarc` archive, PITR restore,
//! diverged source refusal, and archive tool refusal.
//!
//! Register in `crates/pgarbor/tests/it/main.rs`: `mod wave4_backup_pitr;`

use std::sync::Arc;

use crate::support::{execute, rows, session};
use pgarbor::{Database, OpenOptions as DbOpenOptions};
use pgarbor_branches::{BranchRootResolver, ResetTarget};
use pgarbor_common::SqlState;
use pgarbor_storage::backup::{
    bump_page_generation, check_archive_command, record_writable_open, restore_from_backups,
    write_archive_segment, write_backup, BackupKind, BackupOptions, RecoveryTarget, RestoreOptions,
};
use pgarbor_storage::{OsVfs, SyncMode, VerifyLevel};
use pgarbor_types::Datum;

#[test]
fn backup_under_writes_restores_equal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("live.pga");
    let full_path = dir.path().join("full.pgbak");
    let restore_path = dir.path().join("restored.pga");
    let vfs = Arc::new(OsVfs::default());

    let db = Database::create(&db_path, DbOpenOptions::default()).expect("create");
    record_writable_open(db.engine().container()).expect("record writer");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE items (id int PRIMARY KEY, body text)");
    for i in 0..10 {
        execute(&mut main, &format!("INSERT INTO items VALUES ({i}, 'row-{i}')"));
    }

    // Take a snapshot, then continue writing to the live database.
    let snap = db.engine().container().snapshot();
    for i in 10..20 {
        execute(&mut main, &format!("INSERT INTO items VALUES ({i}, 'row-{i}')"));
    }

    let rep = write_backup(
        vfs.clone(),
        &snap,
        &full_path,
        None,
        &BackupOptions { sync: SyncMode::Full, ..Default::default() },
    )
    .expect("full backup");
    assert_eq!(rep.kind, BackupKind::Full);
    assert_eq!(rep.commit_seq, snap.commit_seq().0);

    let rrep = restore_from_backups(
        vfs,
        &restore_path,
        &full_path,
        &[],
        &[],
        &BranchRootResolver,
        &RestoreOptions { verify: VerifyLevel::Full, ..Default::default() },
    )
    .expect("restore");
    assert_eq!(rrep.commit_seq, snap.commit_seq().0);

    let restored = Database::open(&restore_path, DbOpenOptions { read_only: true, ..Default::default() })
        .expect("open restored");
    let mut rmain = session(&restored, "main");
    assert_eq!(rows(&mut rmain, "SELECT count(*) FROM items"), vec![vec![Datum::Int8(10)]]);
    assert_eq!(
        rows(&mut rmain, "SELECT id, body FROM items ORDER BY id DESC LIMIT 1"),
        vec![vec![Datum::Int4(9), Datum::Text("row-9".into())]]
    );
}

#[test]
fn incremental_after_branch_reset_and_pitr_archive() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("live.pga");
    let full_path = dir.path().join("full.pgbak");
    let inc_path = dir.path().join("inc.pgbak");
    let seg1_path = dir.path().join("seg1.pgarc");
    let seg2_path = dir.path().join("seg2.pgarc");
    let out_inc = dir.path().join("restored_inc.pga");
    let out_pitr = dir.path().join("restored_pitr.pga");
    let vfs = Arc::new(OsVfs::default());

    let db = Database::create(&db_path, DbOpenOptions::default()).expect("create");
    record_writable_open(db.engine().container()).expect("record writer");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE log (id int PRIMARY KEY, note text)");
    execute(&mut main, "INSERT INTO log VALUES (1, 'initial')");
    db.create_snapshot("main", "s1").expect("snapshot s1");
    execute(&mut main, "INSERT INTO log VALUES (2, 'before-reset')");

    write_backup(
        vfs.clone(),
        &db.engine().container().snapshot(),
        &full_path,
        None,
        &BackupOptions { created_unix_ms: Some(10_000), ..Default::default() },
    )
    .expect("full");

    // Reset main back to s1, then write new rows.
    db.reset_branch("main", ResetTarget::Snapshot("s1".into()), true).expect("reset");
    execute(&mut main, "INSERT INTO log VALUES (3, 'after-reset')");

    let inc_rep = write_backup(
        vfs.clone(),
        &db.engine().container().snapshot(),
        &inc_path,
        Some(&full_path),
        &BackupOptions { created_unix_ms: Some(20_000), ..Default::default() },
    )
    .expect("incremental");
    assert_eq!(inc_rep.kind, BackupKind::Incremental);

    // Archive two more commits beyond the incremental backup.
    let s1 = write_archive_segment(
        vfs.clone(),
        &db.engine().container().snapshot(),
        &seg1_path,
        None,
        1,
        &BackupOptions { created_unix_ms: Some(30_000), ..Default::default() },
    )
    .expect("seg1");

    execute(&mut main, "INSERT INTO log VALUES (4, 'after-seg1')");
    write_archive_segment(
        vfs.clone(),
        &db.engine().container().snapshot(),
        &seg2_path,
        Some(&seg1_path),
        2,
        &BackupOptions { created_unix_ms: Some(40_000), ..Default::default() },
    )
    .expect("seg2");

    // Restore full + incremental (verifies revived row 1 + new row 3, without row 2).
    restore_from_backups(
        vfs.clone(),
        &out_inc,
        &full_path,
        &[inc_path.clone()],
        &[],
        &BranchRootResolver,
        &RestoreOptions::default(),
    )
    .expect("restore inc");
    let r_inc = Database::open(&out_inc, DbOpenOptions { read_only: true, ..Default::default() })
        .expect("open inc");
    let mut r_inc_main = session(&r_inc, "main");
    assert_eq!(
        rows(&mut r_inc_main, "SELECT id, note FROM log ORDER BY id"),
        vec![
            vec![Datum::Int4(1), Datum::Text("initial".into())],
            vec![Datum::Int4(3), Datum::Text("after-reset".into())],
        ]
    );

    // PITR restore to seg1 LSN excludes row 4.
    restore_from_backups(
        vfs,
        &out_pitr,
        &full_path,
        &[inc_path],
        &[seg2_path, seg1_path],
        &BranchRootResolver,
        &RestoreOptions {
            target: Some(RecoveryTarget::Lsn(s1.commit_lsn)),
            ..Default::default()
        },
    )
    .expect("restore pitr");
    let r_pitr = Database::open(&out_pitr, DbOpenOptions { read_only: true, ..Default::default() })
        .expect("open pitr");
    let mut r_pitr_main = session(&r_pitr, "main");
    assert_eq!(rows(&mut r_pitr_main, "SELECT count(*) FROM log"), vec![vec![Datum::Int8(2)]]);
}

#[test]
fn diverged_source_and_pg_archive_tools_refused() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("live.pga");
    let full_path = dir.path().join("full.pgbak");
    let inc_path = dir.path().join("inc.pgbak");
    let vfs = Arc::new(OsVfs::default());

    let db = Database::create(&db_path, DbOpenOptions::default()).expect("create");
    record_writable_open(db.engine().container()).expect("record writer");
    let mut main = session(&db, "main");
    execute(&mut main, "CREATE TABLE t (id int PRIMARY KEY)");
    execute(&mut main, "INSERT INTO t VALUES (1)");
    write_backup(
        vfs.clone(),
        &db.engine().container().snapshot(),
        &full_path,
        None,
        &BackupOptions::default(),
    )
    .expect("full");

    // Compacting and bumping page_generation must refuse incremental backups against `full_path`.
    db.compact().expect("compact");
    bump_page_generation(db.engine().container()).expect("bump generation");
    let err = write_backup(
        vfs,
        &db.engine().container().snapshot(),
        &inc_path,
        Some(&full_path),
        &BackupOptions::default(),
    )
    .expect_err("incremental after compaction must fail");
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);

    // Known PostgreSQL physical archive tools are refused with 0A000.
    for cmd in ["pgbackrest archive-push %p", "wal-g wal-push %p", "pg_basebackup -D /x"] {
        let e = check_archive_command(cmd).expect_err("must refuse PG physical tool");
        assert_eq!(e.sqlstate.code(), "0A000");
    }
}
