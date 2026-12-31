use super::*;
use pgarbor_storage::{CompactOptions, MemVfs, Vfs};
use std::path::Path;
use std::sync::Arc;

#[test]
fn canonical_history_survives_compact_and_cleans_on_delete_and_purge() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let c = Container::create_with(vfs, Path::new("/hist.pga"), &pgarbor_storage::CreateOptions::default()).unwrap();
    let mgr = BranchManager::open(c).unwrap();
    let main_ref = BranchRef::name("main");

    // Commit tree root `r1` ("v1"), then commit a new head `r2` ("v2") in a separate WriteTxn
    // so copy-on-write preserves `r1` intact.
    let mut w1 = mgr.container().begin_write().unwrap();
    let r1 = w1.put(PageId::NONE, b"k", b"v1").unwrap().root;
    let dir1 = w1.directory_root();
    let ctx1 = OpCtx { commit_seq: w1.commit_seq(), now_unix_ms: 1000 };
    let (main_id, new_dir1) = {
        let mut t = w1.tree(dir1);
        let rec = directory::resolve(&t, &main_ref).unwrap();
        ops::advance_head(&mut t, &ctx1, &rec.id, rec.generation, POSTGRES_DATABASE_OID, r1).unwrap();
        (rec.id, t.root())
    };
    w1.set_directory_root(new_dir1);
    let seq1 = w1.commit().unwrap();

    let mut w2 = mgr.container().begin_write().unwrap();
    let r2 = w2.put(r1, b"k", b"v2").unwrap().root;
    let dir2 = w2.directory_root();
    let ctx2 = OpCtx { commit_seq: w2.commit_seq(), now_unix_ms: 2000 };
    let new_dir2 = {
        let mut t = w2.tree(dir2);
        let rec = directory::resolve(&t, &main_ref).unwrap();
        ops::advance_head(&mut t, &ctx2, &rec.id, rec.generation, POSTGRES_DATABASE_OID, r2).unwrap();
        t.root()
    };
    w2.set_directory_root(new_dir2);
    w2.commit().unwrap();

    // Record the older tree root via `record_history_point` — must use canonical `H` key.
    mgr.record_history_point(
        &main_ref,
        HistoryPoint {
            commit_seq: seq1,
            lsn: history::commit_seq_to_lsn(seq1),
            time_unix_us: 1_000_000,
            data_root: r1,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .unwrap();

    // Confirm no legacy Mhist: key exists and canonical H key does.
    let snap = mgr.snapshot();
    let dir_snap = snap.directory();
    assert!(dir_snap.get(&keys::meta_key(&format!("hist:{}", main_id.to_hyphenated()))).unwrap().is_none());
    assert!(directory::load_history_entry(&dir_snap, &main_id, seq1).unwrap().is_some());
    drop(dir_snap);
    drop(snap);

    // Compact must trace and remap the H entry's root so `create_at` reads "v1".
    mgr.compact(&CompactOptions::default()).unwrap();
    let past = mgr
        .create_at("past", &main_ref, &AtTarget::TimestampUnixMicros(1_000_000), false)
        .unwrap();
    let snap = mgr.snapshot();
    assert_eq!(snap.tree(past.data_root).unwrap().get(b"k").unwrap(), Some(b"v1".to_vec()));
    drop(snap);

    // Delete with !retain removes H entries for the branch.
    let feat = mgr.create("feat", &CreateSource::Branch(main_ref.clone()), &CreateOptions::default()).unwrap();
    mgr.record_history_point(
        &BranchRef::Id(feat.id),
        HistoryPoint {
            commit_seq: CommitSeq(50),
            lsn: history::commit_seq_to_lsn(CommitSeq(50)),
            time_unix_us: 2_000_000,
            data_root: PageId::NONE,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .unwrap();
    mgr.delete(&BranchRef::Id(feat.id), &DeleteOptions { retain: false, allow_default: false }).unwrap();
    assert!(directory::list_history(&mgr.snapshot().directory(), &feat.id).unwrap().is_empty());

    // Delete with retain keeps H entries, then purge_deleted removes them.
    let feat2 = mgr.create("feat2", &CreateSource::Branch(main_ref), &CreateOptions::default()).unwrap();
    mgr.record_history_point(
        &BranchRef::Id(feat2.id),
        HistoryPoint {
            commit_seq: CommitSeq(60),
            lsn: history::commit_seq_to_lsn(CommitSeq(60)),
            time_unix_us: 3_000_000,
            data_root: PageId::NONE,
            extra_databases: Vec::new(),
            kind: "commit".to_string(),
        },
    )
    .unwrap();
    mgr.delete(&BranchRef::Id(feat2.id), &DeleteOptions { retain: true, allow_default: false }).unwrap();
    assert_eq!(directory::list_history(&mgr.snapshot().directory(), &feat2.id).unwrap().len(), 1);
    mgr.purge_deleted(&PurgeFilter::Id(feat2.id)).unwrap();
    assert!(directory::list_history(&mgr.snapshot().directory(), &feat2.id).unwrap().is_empty());
}

#[test]
fn diff_roots_all_rejects_snapshot_with_extra_databases() {
    use crate::record::DatabaseRoot;
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let c = Container::create_with(vfs, Path::new("/diff_all.pga"), &pgarbor_storage::CreateOptions::default()).unwrap();
    let mgr = BranchManager::open(c).unwrap();
    let mut main = mgr.get(&BranchRef::name("main")).unwrap();
    main.extra_databases.push(DatabaseRoot { db_oid: 16400, root: PageId(101) });
    let mut txn = mgr.container().begin_write().unwrap();
    let mut bkey = vec![b'B'];
    bkey.extend_from_slice(main.id.as_bytes());
    let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &main.encode().unwrap()).unwrap().root;
    txn.set_directory_root(dir_root);
    txn.commit().unwrap();

    mgr.create_snapshot(&BranchRef::name("main"), "s1").unwrap();
    let err = match mgr
        .diff_roots_all(&BranchRef::name("main"), &DiffBase::Snapshot("s1".into()))
    {
        Ok(_) => panic!("expected BR-06 for multi-db snapshot diff_roots_all"),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.detail.as_deref().unwrap_or("").contains("BR-06"));
}

#[test]
fn diff_roots_all_allows_snapshot_with_dropped_extra_database() {
    use crate::record::DatabaseRoot;
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let c = Container::create_with(vfs, Path::new("/diff_all_dropped.pga"), &pgarbor_storage::CreateOptions::default()).unwrap();
    let mgr = BranchManager::open(c).unwrap();
    let mut main = mgr.get(&BranchRef::name("main")).unwrap();
    main.extra_databases.push(DatabaseRoot { db_oid: 16400, root: PageId::NONE });
    let mut txn = mgr.container().begin_write().unwrap();
    let mut bkey = vec![b'B'];
    bkey.extend_from_slice(main.id.as_bytes());
    let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &main.encode().unwrap()).unwrap().root;
    txn.set_directory_root(dir_root);
    txn.commit().unwrap();

    mgr.create_snapshot(&BranchRef::name("main"), "s1").unwrap();
    let roots = mgr
        .diff_roots_all(&BranchRef::name("main"), &DiffBase::Snapshot("s1".into()))
        .expect("dropped extra database should not trigger BR-06");
    assert_eq!(roots.len(), 2);
    assert_eq!(roots[0].0, POSTGRES_DATABASE_OID);
    assert_eq!(roots[1].0, 16400);
    assert!(roots[1].1.head_root.is_none());
    assert!(roots[1].1.base_root.is_none());
}
