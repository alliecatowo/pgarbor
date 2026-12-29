use super::*;
use pgarbor::{OpenOptions, SessionOptions, StatementResult};
use pgarbor_storage::container::handle::Container;
use pgarbor_storage::container::options::CreateOptions;
use pgarbor_storage::io::{EncryptedVfs, EncryptionKey, OsVfs};
use std::sync::Arc;

fn dump_rows(db: &Database, sql: &str) -> Vec<Vec<String>> {
    let mut s = db.session("main", SessionOptions::default()).unwrap();
    s.simple_query(sql).unwrap().into_iter()
        .filter_map(|o| match o.result { StatementResult::Rows { rows, .. } => Some(rows), _ => None })
        .flatten().map(|r| r.into_iter().map(|d| format!("{d:?}")).collect()).collect()
}

#[test]
fn snapshot_incremental_pitr_and_full_restore_match_live_db() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalObjectStore::new(dir.path().join("objstore"));
    let db = Database::create(dir.path().join("live.pga"), OpenOptions::default()).unwrap();
    {
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE t (id int primary key, body text)").unwrap();
        s.simple_query("INSERT INTO t VALUES (1, 'alpha'), (2, 'beta')").unwrap();
    }
    let seq1 = db.engine().container().commit_seq().0;
    let rows_at_seq1 = dump_rows(&db, "SELECT id, body FROM t ORDER BY id");
    assert_eq!(rows_at_seq1.len(), 2);
    let r1 = sync_database(&store, &db).unwrap();
    assert!(r1.committed && r1.kind == Some(SegmentKind::Base) && r1.commit_seq == seq1);
    assert!(!sync_database(&store, &db).unwrap().committed);
    {
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("INSERT INTO t VALUES (3, 'gamma')").unwrap();
        s.simple_query("UPDATE t SET body = 'alpha-v2' WHERE id = 1").unwrap();
    }
    let seq2 = db.engine().container().commit_seq().0;
    assert_eq!(sync_database(&store, &db).unwrap().kind, Some(SegmentKind::Incremental));
    {
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("DELETE FROM t WHERE id = 2").unwrap();
        s.simple_query("INSERT INTO t VALUES (4, 'delta')").unwrap();
    }
    let seq3 = db.engine().container().commit_seq().0;
    let r3 = sync_database(&store, &db).unwrap();
    assert!(r3.committed && r3.kind == Some(SegmentKind::Incremental) && r3.commit_seq == seq3 && seq2 < seq3);
    assert_eq!(verify_store(&store).unwrap().segments_verified, 3);

    let pitr_path = dir.path().join("pitr.pga");
    assert_eq!(restore_to(&store, &pitr_path, Some(seq1)).unwrap().segments_applied, 1);
    let pitr_db = Database::open(&pitr_path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    assert_eq!(dump_rows(&pitr_db, "SELECT id, body FROM t ORDER BY id"), rows_at_seq1);
    pitr_db.close().unwrap();

    let live_rows = dump_rows(&db, "SELECT id, body FROM t ORDER BY id");
    assert_eq!(live_rows.len(), 3);
    assert_ne!(live_rows, rows_at_seq1);
    let full_path = dir.path().join("full.pga");
    assert_eq!(restore_to(&store, &full_path, None).unwrap().commit_seq, seq3);
    let full_db = Database::open(&full_path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    assert_eq!(dump_rows(&full_db, "SELECT id, body FROM t ORDER BY id"), live_rows);
    full_db.close().unwrap();
    db.close().unwrap();
}

#[test]
fn tamper_and_missing_objects_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalObjectStore::new(dir.path().join("objstore"));
    let db = Database::create(dir.path().join("live.pga"), OpenOptions::default()).unwrap();
    {
        let mut s = db.session("main", SessionOptions::default()).unwrap();
        s.simple_query("CREATE TABLE items (id int primary key, v text)").unwrap();
        s.simple_query("INSERT INTO items VALUES (1, 'hello')").unwrap();
    }
    sync_database(&store, &db).unwrap();
    let manifest = read_manifest(&store).unwrap().unwrap();
    let manifest_raw = store.get(MANIFEST_KEY).unwrap().unwrap();
    let seg_path = store.resolve(&manifest.segments[0].key).unwrap();
    let seg_orig = fs::read(&seg_path).unwrap();
    let seg = decode_segment(&seg_orig, &manifest.segments[0], &manifest).unwrap();
    let obj_path = store.resolve(&object_key(&seg.entries[0].1)).unwrap();
    let out = dir.path().join("corrupt.pga");

    let mut raw = fs::read(&obj_path).unwrap();
    raw[10] ^= 0xFF;
    fs::write(&obj_path, &raw).unwrap();
    assert!(verify_store(&store).is_err() && restore_to(&store, &out, None).is_err() && !out.exists());
    raw[10] ^= 0xFF;
    fs::write(&obj_path, &raw).unwrap();

    let mut bad_seg = seg_orig.clone();
    bad_seg[0] ^= 0xFF;
    fs::write(&seg_path, &bad_seg).unwrap();
    assert!(verify_store(&store).is_err() && restore_to(&store, &out, None).is_err());
    fs::write(&seg_path, &seg_orig).unwrap();

    let bad_manifest = String::from_utf8(manifest_raw.clone())
        .unwrap()
        .replace(&manifest.segments[0].sha256, &"0".repeat(64));
    store.put_atomic(MANIFEST_KEY, bad_manifest.as_bytes()).unwrap();
    assert!(verify_store(&store).is_err() && restore_to(&store, &out, None).is_err());
    store.put_atomic(MANIFEST_KEY, &manifest_raw).unwrap();

    fs::remove_file(&obj_path).unwrap();
    assert!(restore_to(&store, &out, None).is_err() && !out.exists());
    assert!(store.put("../escape", b"x").is_err() && store.get("/abs").is_err());
    db.close().unwrap();
}

#[test]
fn rejects_encrypted_container_with_0a000() {
    let dir = tempfile::tempdir().unwrap();
    let enc_vfs = Arc::new(EncryptedVfs::new(Arc::new(OsVfs), EncryptionKey::from_raw([7u8; 32])));
    let c = Container::create_with(enc_vfs, &dir.path().join("enc.pga"), &CreateOptions::default()).unwrap();
    let store = LocalObjectStore::new(dir.path().join("objstore"));
    let err = sync_snapshot(&store, &c.snapshot(), true).unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.detail.as_deref().unwrap_or("").contains("REPL-OBJSTORE-ENC"));
}

#[test]
fn restore_refuses_overwrite_and_resolve_rejects_symlinks_and_bad_keys() {
    let dir = tempfile::tempdir().unwrap();
    let store = LocalObjectStore::new(dir.path().join("objstore"));
    let db = Database::create(dir.path().join("live.pga"), OpenOptions::default()).unwrap();
    sync_database(&store, &db).unwrap();
    let target = dir.path().join("out.pga");
    restore_to(&store, &target, None).unwrap();
    assert_eq!(restore_to(&store, &target, None).unwrap_err().sqlstate, SqlState(*b"58P02"));
    let wal_path = wal_path_for(&target);
    let wal_tmp_path = wal_tmp_path_for(&target);
    fs::write(&wal_path, b"stale-wal").unwrap();
    fs::write(&wal_tmp_path, b"stale-wal-tmp").unwrap();
    assert!(restore_to_with_overwrite(&store, &target, None, true).is_ok());
    assert!(!wal_path.exists() && !wal_tmp_path.exists());

    // Non-overwrite restore must fail with 58P02 without deleting an existing DB's WAL sidecar.
    fs::write(&wal_path, b"keep-wal").unwrap();
    assert_eq!(restore_to(&store, &target, None).unwrap_err().sqlstate, SqlState(*b"58P02"));
    assert!(wal_path.exists());
    fs::remove_file(&wal_path).unwrap();

    // Non-overwrite restore into a new path still cleans orphaned stale WAL sidecars.
    let orphan_target = dir.path().join("orphan.pga");
    let orphan_wal = wal_path_for(&orphan_target);
    let orphan_wal_tmp = wal_tmp_path_for(&orphan_target);
    fs::write(&orphan_wal, b"stale").unwrap();
    fs::write(&orphan_wal_tmp, b"stale-tmp").unwrap();
    assert!(restore_to(&store, &orphan_target, None).is_ok());
    assert!(!orphan_wal.exists() && !orphan_wal_tmp.exists());

    // Reject control chars, quotes, symlinks, empty segments, and mismatched latest_commit_seq.
    assert!(validate_key("a\nb").is_err() && validate_key("a\"b").is_err());
    #[cfg(unix)] {
        let link_target = dir.path().join("outside.txt");
        fs::write(&link_target, b"x").unwrap();
        std::os::unix::fs::symlink(&link_target, store.root().join("evil")).unwrap();
        assert!(store.get("evil").unwrap_err().message.contains("symlink"));
    }
    let mut m = read_manifest(&store).unwrap().unwrap();
    m.latest_commit_seq += 1;
    store.put_atomic(MANIFEST_KEY, encode_manifest_json(&m).as_bytes()).unwrap();
    assert!(verify_store(&store).is_err());
    m.segments.clear();
    store.put_atomic(MANIFEST_KEY, encode_manifest_json(&m).as_bytes()).unwrap();
    assert!(verify_store(&store).is_err());
    db.close().unwrap();
}

#[test]
fn rejects_unflushed_deferred_snapshot_with_55000() {
    use pgarbor_common::KvWrite;
    let dir = tempfile::tempdir().unwrap();
    let store = LocalObjectStore::new(dir.path().join("objstore"));
    let db = Database::create(dir.path().join("def.pga"), OpenOptions::default()).unwrap();
    let c = db.engine().container();
    let mut wt = c.begin_write().unwrap();
    let nr = { let mut t = wt.tree(wt.directory_root()); t.put(b"k", b"deferred").unwrap(); t.root() };
    wt.set_directory_root(nr);
    wt.commit_deferred().unwrap();
    assert!(c.snapshot().pager().deferred_page_count() > 0);
    let err = sync_snapshot(&store, &c.snapshot(), false).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
    assert!(sync_database(&store, &db).unwrap().committed);
    assert_eq!(c.snapshot().pager().deferred_page_count(), 0);
    db.close().unwrap();
}

#[test]
fn sync_database_waits_for_durable_seq_and_clears_pending_durable() {
    use pgarbor_common::{KvRead, KvWrite};
    let dir = tempfile::tempdir().unwrap();
    let store = LocalObjectStore::new(dir.path().join("objstore"));
    let db = Database::create(dir.path().join("dur.pga"), OpenOptions::default()).unwrap();
    let c = db.engine().container();
    let mut wt = c.begin_write().unwrap();
    let nr = { let mut t = wt.tree(wt.directory_root()); t.put(b"dur_k", b"v1").unwrap(); t.root() };
    wt.set_directory_root(nr);
    let deferred_seq = wt.commit_deferred().unwrap();
    assert!(c.has_pending_durable());
    assert!(c.snapshot().pager().deferred_page_count() > 0);

    let report = sync_database(&store, &db).unwrap();
    assert!(report.committed);
    assert!(report.commit_seq >= deferred_seq.0);
    assert!(!c.has_pending_durable());
    let durable_seq = c.flush_durable_seq().unwrap();
    assert!(c.snapshot().commit_seq() <= durable_seq);
    assert_eq!(c.snapshot().pager().deferred_page_count(), 0);

    // Synced manifest reflects the durable snapshot commit_seq.
    let manifest = read_manifest(&store).unwrap().unwrap();
    assert_eq!(manifest.latest_commit_seq, report.commit_seq);
    assert!(manifest.latest_commit_seq <= durable_seq.0);

    // Restoring from the synced object store yields a valid, readable database containing dur_k.
    let restored_path = dir.path().join("restored_dur.pga");
    restore_to(&store, &restored_path, None).unwrap();
    let restored = Database::open(&restored_path, OpenOptions { read_only: true, ..OpenOptions::default() }).unwrap();
    let snap = restored.engine().container().snapshot();
    assert_eq!(snap.tree(snap.directory_root()).unwrap().get(b"dur_k").unwrap(), Some(b"v1".to_vec()));
    drop(snap);
    restored.close().unwrap();
    db.close().unwrap();
}
