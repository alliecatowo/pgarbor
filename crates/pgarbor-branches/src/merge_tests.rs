use super::*;
use crate::manager::BranchManager;
use crate::options::{CreateOptions, CreateSource};
use pgarbor_common::CommitSeq;
use pgarbor_storage::{Container, MemVfs, SyncMode};
use std::path::Path;
use std::sync::Arc;

fn open_mgr() -> BranchManager {
    let opts = pgarbor_storage::CreateOptions { sync: SyncMode::Off, page_size: 4096, ..Default::default() };
    let c = Container::create_with(Arc::new(MemVfs::new()), Path::new("m.pga"), &opts).unwrap();
    BranchManager::open(c).unwrap()
}

fn key(space: u32, n: u32) -> Vec<u8> {
    let mut k = space.to_be_bytes().to_vec();
    k.extend_from_slice(&n.to_be_bytes());
    k
}

fn put_keys(mgr: &BranchManager, branch: &str, puts: &[(&[u8], &[u8])], dels: &[&[u8]]) {
    let br = mgr.get(&BranchRef::name(branch)).unwrap();
    let mut txn = mgr.container().begin_write().unwrap();
    let mut root = br.data_root;
    for (k, v) in puts {
        root = txn.put(root, k, v).unwrap().root;
    }
    for k in dels {
        root = txn.delete(root, k).unwrap().root;
    }
    let seq = CommitSeq(br.head_seq.0 + 1);
    let mut updated = br;
    updated.data_root = root;
    updated.head_seq = seq;
    let mut dir_root = mgr.snapshot().directory_root();
    let encoded = updated.encode().unwrap();
    let mut bkey = vec![b'B'];
    bkey.extend_from_slice(updated.id.as_bytes());
    dir_root = txn.put(dir_root, &bkey, &encoded).unwrap().root;
    txn.set_directory_root(dir_root);
    txn.commit().unwrap();
}

fn row_bytes(xmin: u64, slot: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 16);
    RowHeader::new(xmin, 0, slot).encode(1, &mut out);
    out.extend_from_slice(payload);
    out
}

#[test]
fn self_merge_is_rejected() {
    let mgr = open_mgr();
    let snap = mgr.snapshot();
    let main = mgr.get(&BranchRef::name("main")).unwrap();
    let err = find_merge_base(&snap.directory(), &main, &main).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);
}

#[test]
fn direct_fork_fast_forward_and_diverged() {
    let mgr = open_mgr();
    put_keys(&mgr, "main", &[(&key(16384, 1), &row_bytes(1, 1, b"v1"))], &[]);
    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    put_keys(&mgr, "feat", &[(&key(16384, 2), &row_bytes(2, 2, b"v2"))], &[]);

    // Fast-forward: main did not move.
    let r = three_way_diff(&mgr.snapshot(), &BranchRef::name("feat"), &BranchRef::name("main"), 10).unwrap();
    assert!(r.base.fast_forward);
    assert!(!r.base.already_up_to_date);
    assert_eq!(r.conflict_count, 0);
    assert_eq!(r.spaces.len(), 1);
    assert_eq!(r.spaces[0].theirs_only, 1);

    // Reverse: merging main into feat is already up to date.
    let rev = three_way_diff(&mgr.snapshot(), &BranchRef::name("main"), &BranchRef::name("feat"), 10).unwrap();
    assert!(rev.base.already_up_to_date);
    assert_eq!(rev.conflict_count, 0);

    // Diverge main on a disjoint key -> no conflict.
    put_keys(&mgr, "main", &[(&key(16384, 3), &row_bytes(3, 3, b"v3"))], &[]);
    let div = three_way_diff(&mgr.snapshot(), &BranchRef::name("feat"), &BranchRef::name("main"), 10).unwrap();
    assert!(!div.base.fast_forward);
    assert_eq!(div.conflict_count, 0);
    assert_eq!(div.spaces[0].theirs_only, 1);
    assert_eq!(div.spaces[0].ours_only, 1);

    // RowHeader-only difference on the same key is NOT a conflict.
    put_keys(&mgr, "main", &[(&key(16384, 1), &row_bytes(10, 99, b"v1"))], &[]);
    put_keys(&mgr, "feat", &[(&key(16384, 1), &row_bytes(20, 88, b"v1"))], &[]);
    let hdr_only = three_way_diff(&mgr.snapshot(), &BranchRef::name("feat"), &BranchRef::name("main"), 10).unwrap();
    assert_eq!(hdr_only.conflict_count, 0);
}

#[test]
fn sibling_branches_find_earlier_fork_point_as_merge_base() {
    let mgr = open_mgr();
    put_keys(&mgr, "main", &[(&key(16384, 1), &row_bytes(1, 1, b"base"))], &[]);
    mgr.create("a", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    // main moves forward before b forks.
    put_keys(&mgr, "main", &[(&key(16384, 2), &row_bytes(2, 2, b"mid"))], &[]);
    mgr.create("b", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();

    put_keys(&mgr, "a", &[(&key(16384, 10), &row_bytes(3, 3, b"from-a"))], &[]);
    put_keys(&mgr, "b", &[(&key(16384, 20), &row_bytes(4, 4, b"from-b"))], &[]);

    let snap = mgr.snapshot();
    let a = mgr.get(&BranchRef::name("a")).unwrap();
    let b = mgr.get(&BranchRef::name("b")).unwrap();
    let base = find_merge_base(&snap.directory(), &a, &b).unwrap();
    assert_eq!(base.kind, MergeBaseKind::CommonAncestor);
    // Must pick `a`'s earlier fork point (before main wrote key 2).
    assert_eq!(base.source, MergeBaseSource::ForkPointOf(a.id));

    let report = three_way_diff(&snap, &BranchRef::name("a"), &BranchRef::name("b"), 10).unwrap();
    assert_eq!(report.conflict_count, 0);
    assert_eq!(report.spaces[0].theirs_only, 1); // key 10
    assert_eq!(report.spaces[0].ours_only, 2); // key 2 + key 20
}

#[test]
fn detects_modify_modify_delete_modify_and_convergent_edits() {
    let mgr = open_mgr();
    // Use space 3 (BranchMeta) so raw bytes are compared without RowHeader wrapping.
    let k_mm = key(3, 1);
    let k_dm = key(3, 2);
    let k_md = key(3, 3);
    let k_same = key(3, 4);
    let k_ii = key(3, 5);
    put_keys(
        &mgr,
        "main",
        &[(&k_mm, b"0"), (&k_dm, b"0"), (&k_md, b"0"), (&k_same, b"0")],
        &[],
    );
    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();

    // main (ours): modifies mm, deletes dm, modifies md, sets same=X, inserts ii=A
    put_keys(&mgr, "main", &[(&k_mm, b"ours"), (&k_md, b"ours"), (&k_same, b"X"), (&k_ii, b"A")], &[&k_dm]);
    // feat (theirs): modifies mm, modifies dm, deletes md, sets same=X, inserts ii=B
    put_keys(&mgr, "feat", &[(&k_mm, b"theirs"), (&k_dm, b"theirs"), (&k_same, b"X"), (&k_ii, b"B")], &[&k_md]);

    let r = three_way_diff(&mgr.snapshot(), &BranchRef::name("feat"), &BranchRef::name("main"), 10).unwrap();
    assert_eq!(r.conflict_count, 4);
    assert_eq!(r.spaces[0].convergent, 1);
    assert_eq!(r.spaces[0].conflicts, 4);
    let kinds: Vec<ConflictKind> = r.conflicts.iter().map(|c| c.kind).collect();
    assert!(kinds.contains(&ConflictKind::ModifyModify));
    assert!(kinds.contains(&ConflictKind::DeleteModify));
    assert!(kinds.contains(&ConflictKind::ModifyDelete));
    assert!(kinds.contains(&ConflictKind::InsertInsert));
}

#[test]
fn released_fork_point_errors_with_55000() {
    let mgr = open_mgr();
    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    mgr.release_fork(&BranchRef::name("feat")).unwrap();
    let snap = mgr.snapshot();
    let main = mgr.get(&BranchRef::name("main")).unwrap();
    let feat = mgr.get(&BranchRef::name("feat")).unwrap();
    let err = find_merge_base(&snap.directory(), &feat, &main).unwrap_err();
    assert_eq!(err.sqlstate, SqlState::OBJECT_NOT_IN_PREREQUISITE_STATE);
}

fn put_extra_db_keys(
    mgr: &BranchManager,
    branch: &str,
    db_oid: Oid,
    puts: &[(&[u8], &[u8])],
    dels: &[&[u8]],
) {
    let mut br = mgr.get(&BranchRef::name(branch)).unwrap();
    let mut txn = mgr.container().begin_write().unwrap();
    let mut root = br.database_root(db_oid).unwrap_or(PageId::NONE);
    for (k, v) in puts {
        root = txn.put(root, k, v).unwrap().root;
    }
    for k in dels {
        root = txn.delete(root, k).unwrap().root;
    }
    if let Some(entry) = br.extra_databases.iter_mut().find(|d| d.db_oid == db_oid) {
        entry.root = root;
    } else {
        br.extra_databases.push(DatabaseRoot { db_oid, root });
        br.extra_databases.sort_by_key(|d| d.db_oid);
    }
    br.head_seq = CommitSeq(br.head_seq.0 + 1);
    let dir_root = mgr.snapshot().directory_root();
    let encoded = br.encode().unwrap();
    let mut bkey = vec![b'B'];
    bkey.extend_from_slice(br.id.as_bytes());
    let dir_root = txn.put(dir_root, &bkey, &encoded).unwrap().root;
    txn.set_directory_root(dir_root);
    txn.commit().unwrap();
}

#[test]
fn extra_databases_three_way_diff_handles_ff_and_non_colliding_conflicts() {
    let mgr = open_mgr();
    let shared_k = key(3, 1);
    let extra_oid: Oid = 16400;
    let new_db_oid: Oid = 16401;

    // Seed both postgres (OID 5) and extra DB 16400 before forking.
    put_keys(&mgr, "main", &[(&shared_k, b"base-pg")], &[]);
    put_extra_db_keys(&mgr, "main", extra_oid, &[(&shared_k, b"base-ext")], &[]);
    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();

    // Fast-forward only in extra DBs (postgres root unchanged).
    put_extra_db_keys(&mgr, "feat", extra_oid, &[(&shared_k, b"ff-ext")], &[]);
    put_extra_db_keys(&mgr, "feat", new_db_oid, &[(&key(3, 9), b"only-feat-db")], &[]);
    let ff = three_way_diff(&mgr.snapshot(), &BranchRef::name("feat"), &BranchRef::name("main"), 10).unwrap();
    assert!(ff.base.fast_forward);
    assert_eq!(ff.conflict_count, 0);
    assert_eq!(ff.spaces.len(), 2);
    assert_eq!(ff.spaces.iter().map(|s| s.theirs_only).sum::<u64>(), 2);

    // Diverge on the exact same key in BOTH postgres and extra_oid -> two distinct conflicts!
    put_keys(&mgr, "main", &[(&shared_k, b"ours-pg")], &[]);
    put_keys(&mgr, "feat", &[(&shared_k, b"theirs-pg")], &[]);
    put_extra_db_keys(&mgr, "main", extra_oid, &[(&shared_k, b"ours-ext")], &[]);

    let div = three_way_diff(&mgr.snapshot(), &BranchRef::name("feat"), &BranchRef::name("main"), 10).unwrap();
    assert!(!div.base.fast_forward);
    assert_eq!(div.conflict_count, 2);
    assert_eq!(div.conflicts.len(), 2);
    let pg_hex = hex_key(&shared_k);
    let ext_hex = format!("db:{extra_oid}:{pg_hex}");
    let keys: Vec<&str> = div.conflicts.iter().map(|c| c.key_hex.as_str()).collect();
    assert!(keys.contains(&pg_hex.as_str()), "missing postgres conflict in {keys:?}");
    assert!(keys.contains(&ext_hex.as_str()), "missing extra db conflict in {keys:?}");
    // Per-DB SpaceThreeWay entries do not collapse distinct DBs with the same SpaceKind.
    assert_eq!(div.spaces.len(), 3);
    assert_eq!(div.spaces.iter().map(|s| s.conflicts).sum::<u64>(), 2);
    assert_eq!(div.spaces.iter().map(|s| s.theirs_only).sum::<u64>(), 1);
}

#[test]
fn reject_extra_databases_helper_still_reports_br_merge() {
    let mgr = open_mgr();
    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let main = mgr.get(&BranchRef::name("main")).unwrap();
    let mut feat = mgr.get(&BranchRef::name("feat")).unwrap();
    feat.extra_databases.push(DatabaseRoot { db_oid: 16400, root: PageId::NONE });
    let base = find_merge_base(&mgr.snapshot().directory(), &feat, &main).unwrap();
    let err = reject_extra_databases(&feat, &main, &base).unwrap_err();
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.detail.as_deref().unwrap_or("").contains("BR-MERGE"));
}

#[test]
fn same_extra_roots_normalizes_none_and_absent_entries() {
    let none_entry = DatabaseRoot { db_oid: 16400, root: PageId::NONE };
    let live_a = DatabaseRoot { db_oid: 16401, root: PageId(42) };
    let live_b = DatabaseRoot { db_oid: 16402, root: PageId(99) };
    let live_a_diff = DatabaseRoot { db_oid: 16401, root: PageId(43) };

    assert!(same_extra_roots(&[], &[none_entry]));
    assert!(same_extra_roots(&[none_entry], &[]));
    assert!(same_extra_roots(&[none_entry, live_a, live_b], &[live_b, live_a]));
    assert!(!same_extra_roots(&[none_entry, live_a], &[live_a_diff]));
    assert!(!same_extra_roots(&[live_a], &[]));
}
