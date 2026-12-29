use super::*;
use crate::directory;
use crate::ops::{self, OpCtx};
use crate::options::{BranchRef, CreateOptions, CreateSource, ResetOptions, ResetTarget};
use crate::record::{
    BranchRecord, BranchState, NamedSnapshot, SnapshotKind, MAX_SNAPSHOTS_PER_BRANCH,
};
use pgarbor_common::{BranchId, CommitSeq, MemKv};

fn ctx(seq: u64) -> OpCtx {
    OpCtx { commit_seq: CommitSeq(seq), now_unix_ms: 1_000 + seq }
}

/// Fresh directory with a `main` branch whose data root is `PageId(10)`.
fn setup() -> (MemKv, BranchId) {
    let mut kv = MemKv::default();
    let rec = ops::initialize(&mut kv, &ctx(1), "main", PageId(10), None).unwrap();
    (kv, rec.id)
}

fn main_ref() -> BranchRef {
    BranchRef::name("main")
}

fn load(kv: &MemKv, id: &BranchId) -> BranchRecord {
    directory::load_record(kv, id).unwrap().unwrap()
}

/// Move `main`'s data root (database oid 5) to `root` without bumping the generation.
fn set_main_root(kv: &mut MemKv, id: &BranchId, seq: u64, root: u64) {
    let generation = load(kv, id).generation;
    ops::advance_head(kv, &ctx(seq), id, generation, 5, PageId(root)).unwrap();
}

#[test]
fn snapshot_then_reset_restores_root() {
    let (mut kv, id) = setup();
    let snap = create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
    assert_eq!(snap.root, PageId(10));
    assert_eq!(snap.created_seq, CommitSeq(2));
    assert_eq!(snap.kind, SnapshotKind::User);
    set_main_root(&mut kv, &id, 3, 20);
    let rep = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s1".into()), &ResetOptions::default())
        .unwrap();
    assert_eq!(rep.previous_root, PageId(20));
    assert_eq!(rep.new_root, PageId(10));
    assert_eq!(rep.recovery_snapshot, None);
    let after = load(&kv, &id);
    assert_eq!(after.data_root, PageId(10));
    assert_eq!(after.head_seq, CommitSeq(4));
    assert_eq!(after.generation, 2);
    assert_eq!(after.snapshots.len(), 1);
}

#[test]
fn reset_with_recovery_keeps_old_root() {
    let (mut kv, id) = setup();
    create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
    set_main_root(&mut kv, &id, 3, 20);
    let opts = ResetOptions { recovery_snapshot: Some("pre-reset".into()) };
    let rep = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s1".into()), &opts).unwrap();
    assert_eq!(rep.recovery_snapshot.as_deref(), Some("pre-reset"));
    let after = load(&kv, &id);
    let rec_snap = after.snapshot("pre-reset").unwrap();
    assert_eq!(rec_snap.root, PageId(20));
    assert_eq!(rec_snap.kind, SnapshotKind::ResetRecovery);
    assert_eq!(rec_snap.created_seq, CommitSeq(4));
    assert_eq!(after.data_root, PageId(10));
    assert_eq!(after.snapshots.len(), 2);
}

#[test]
fn duplicate_label_is_42710() {
    let (mut kv, id) = setup();
    create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
    let err = create_snapshot(&mut kv, &ctx(3), &main_ref(), "s1").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42710");
    assert_eq!(err.message, "snapshot \"s1\" already exists on branch \"main\"");
    // A recovery label colliding with an existing snapshot fails the same way, unchanged.
    let before = kv.clone();
    let opts = ResetOptions { recovery_snapshot: Some("s1".into()) };
    let err = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s1".into()), &opts).unwrap_err();
    assert_eq!(err.sqlstate.code(), "42710");
    assert_eq!(kv.map, before.map);
    assert_eq!(load(&kv, &id).generation, 1);
}

#[test]
fn invalid_label_is_42602() {
    let (mut kv, _) = setup();
    let err = create_snapshot(&mut kv, &ctx(2), &main_ref(), "bad label").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42602");
}

#[test]
fn drop_snapshot_removes_and_reports_absence() {
    let (mut kv, id) = setup();
    create_snapshot(&mut kv, &ctx(2), &main_ref(), "s1").unwrap();
    let removed = drop_snapshot(&mut kv, &ctx(3), &main_ref(), "s1").unwrap();
    assert_eq!(removed.label, "s1");
    assert!(load(&kv, &id).snapshots.is_empty());
    let err = drop_snapshot(&mut kv, &ctx(4), &main_ref(), "s1").unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "snapshot \"s1\" of branch \"main\" does not exist");
}

#[test]
fn reset_to_parent() {
    let (mut kv, id) = setup();
    let feat = ops::create(&mut kv, &ctx(2), "feat", &CreateSource::branch("main"), &CreateOptions::default())
        .unwrap();
    set_main_root(&mut kv, &id, 3, 30);
    let rep = reset(&mut kv, &ctx(4), &BranchRef::name("feat"), &ResetTarget::Parent, &ResetOptions::default())
        .unwrap();
    assert_eq!(rep.previous_root, PageId(10));
    assert_eq!(rep.new_root, PageId(30));
    let after = load(&kv, &feat.id);
    assert_eq!(after.data_root, PageId(30));
    assert_eq!(after.parent, Some(id));
}

/// Root of the retained fork point and the branch it came from.
fn fork_of(rec: &BranchRecord) -> Option<(BranchId, PageId)> {
    let fork = rec.fork.as_ref()?;
    fork.database_root(crate::record::POSTGRES_DATABASE_OID).map(|root| (fork.source, root))
}

#[test]
fn first_commit_to_an_older_branch_records_its_fork_point() {
    let (mut kv, main) = setup();
    let feat = BranchId([7; 16]);
    // As an older version left it: a parent, but no fork point.
    let old = BranchRecord::new_active(feat, "feat", Some(main), PageId(10), CommitSeq(2), 1_002);
    directory::store_record(&mut kv, &old).unwrap();
    directory::store_name(&mut kv, "feat", &feat).unwrap();
    assert_eq!(fork_of(&load(&kv, &feat)), None);

    ops::advance_head(&mut kv, &ctx(3), &feat, 1, 5, PageId(20)).unwrap();
    let after = load(&kv, &feat);
    assert_eq!(after.data_root, PageId(20));
    assert_eq!(fork_of(&after), Some((main, PageId(10))));
    assert_eq!(after.fork.as_ref().map(|f| f.seq), Some(CommitSeq(2)));
    // Later commits leave it alone, and the parent never gets one.
    ops::advance_head(&mut kv, &ctx(4), &feat, 1, 5, PageId(21)).unwrap();
    assert_eq!(load(&kv, &feat).fork, after.fork);
    set_main_root(&mut kv, &main, 5, 30);
    assert_eq!(load(&kv, &main).fork, None);
}

#[test]
fn reset_to_an_inherited_snapshot_forks_from_it() {
    let (mut kv, main) = setup();
    create_snapshot(&mut kv, &ctx(2), &main_ref(), "release").unwrap();
    set_main_root(&mut kv, &main, 3, 20);
    let opts = CreateOptions { copy_snapshots: true, ..CreateOptions::default() };
    let feat = ops::create(&mut kv, &ctx(4), "feat", &CreateSource::branch("main"), &opts).unwrap();
    assert_eq!(fork_of(&feat), Some((main, PageId(20))));
    let name = BranchRef::name("feat");
    create_snapshot(&mut kv, &ctx(5), &name, "own").unwrap();
    ops::advance_head(&mut kv, &ctx(6), &feat.id, 1, 5, PageId(25)).unwrap();

    // The inherited snapshot is main's state, so none of it counts as a change made by `feat`.
    let to = |label: &str| ResetTarget::Snapshot(label.into());
    reset(&mut kv, &ctx(7), &name, &to("release"), &ResetOptions::default()).unwrap();
    let after = load(&kv, &feat.id);
    assert_eq!(after.data_root, PageId(10));
    assert_eq!(fork_of(&after), Some((main, PageId(10))));
    assert_eq!(after.fork.map(|f| f.seq), Some(CommitSeq(7)));

    // The branch's own snapshot brings back the fork point it was taken under.
    reset(&mut kv, &ctx(8), &name, &to("own"), &ResetOptions::default()).unwrap();
    let after = load(&kv, &feat.id);
    assert_eq!(fork_of(&after), Some((main, PageId(20))));
    assert_eq!(after.fork.map(|f| f.seq), Some(CommitSeq(4)));
}

#[test]
fn moving_fork_point_preserves_older_version_snapshots() {
    let (mut kv, main) = setup();
    let opts = CreateOptions::default();
    let feat = ops::create(&mut kv, &ctx(2), "feat", &CreateSource::branch("main"), &opts).unwrap();
    let initial_fork = feat.fork.clone().expect("fork recorded at create");
    ops::advance_head(&mut kv, &ctx(3), &feat.id, 1, 5, PageId(15)).unwrap();

    // Simulate snapshots written by an older version without a stored fork point:
    // one taken after the fork (must keep `initial_fork`), one older than the fork
    // (must stay `None`), and one inherited (must stay `None` so it still forks from itself).
    let mut rec = load(&kv, &feat.id);
    rec.snapshots.push(NamedSnapshot {
        label: "old-after".into(),
        root: PageId(15),
        created_seq: CommitSeq(3),
        created_unix_ms: 1_003,
        kind: SnapshotKind::User,
        fork: None,
    });
    rec.snapshots.push(NamedSnapshot {
        label: "old-before".into(),
        root: PageId(12),
        created_seq: CommitSeq(1),
        created_unix_ms: 1_001,
        kind: SnapshotKind::User,
        fork: None,
    });
    rec.snapshots.push(NamedSnapshot {
        label: "old-inherited".into(),
        root: PageId(10),
        created_seq: CommitSeq(3),
        created_unix_ms: 1_003,
        kind: SnapshotKind::Inherited,
        fork: None,
    });
    directory::store_record(&mut kv, &rec).unwrap();

    // Advance main and reset `feat` to parent, moving `feat.fork` forward to seq 5.
    set_main_root(&mut kv, &main, 4, 30);
    let name = BranchRef::name("feat");
    reset(&mut kv, &ctx(5), &name, &ResetTarget::Parent, &ResetOptions::default()).unwrap();
    let moved = load(&kv, &feat.id);
    assert_eq!(moved.fork.as_ref().map(|f| f.seq), Some(CommitSeq(5)));
    assert_eq!(moved.snapshot("old-after").unwrap().fork, Some(initial_fork.clone()));
    assert_eq!(moved.snapshot("old-before").unwrap().fork, None);
    assert_eq!(moved.snapshot("old-inherited").unwrap().fork, None);

    // Resetting back to the older snapshot must restore its original fork point.
    reset(&mut kv, &ctx(6), &name, &ResetTarget::Snapshot("old-after".into()), &ResetOptions::default()).unwrap();
    let restored = load(&kv, &feat.id);
    assert_eq!(restored.data_root, PageId(15));
    assert_eq!(restored.fork, Some(initial_fork));
}

#[test]
fn reset_to_parent_errors() {
    let (mut kv, id) = setup();
    let err = reset(&mut kv, &ctx(2), &main_ref(), &ResetTarget::Parent, &ResetOptions::default()).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "branch \"main\" has no parent");

    ops::create(&mut kv, &ctx(3), "feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    // Tombstone the parent directly (its name index is left alone; only `feat` is resolved).
    let mut parent = load(&kv, &id);
    parent.state = BranchState::Deleted;
    parent.roots_retained = true;
    parent.deleted_at_seq = CommitSeq(4);
    directory::store_record(&mut kv, &parent).unwrap();
    let before = kv.clone();
    let err = reset(&mut kv, &ctx(5), &BranchRef::name("feat"), &ResetTarget::Parent, &ResetOptions::default())
        .unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert_eq!(err.message, "parent of branch \"feat\" has been deleted");
    assert_eq!(kv.map, before.map);
}

#[test]
fn reset_to_another_branch_copies_root() {
    let (mut kv, id) = setup();
    let other = ops::create(&mut kv, &ctx(2), "other", &CreateSource::branch("main"), &CreateOptions::default())
        .unwrap();
    set_main_root(&mut kv, &id, 3, 40);
    ops::advance_head(&mut kv, &ctx(4), &other.id, 1, 5, PageId(50)).unwrap();
    let rep = reset(
        &mut kv,
        &ctx(5),
        &main_ref(),
        &ResetTarget::Branch(BranchRef::name("other")),
        &ResetOptions::default(),
    )
    .unwrap();
    assert_eq!(rep.new_root, PageId(50));
    assert_eq!(load(&kv, &id).data_root, PageId(50));
    // Resetting to itself only bumps the generation.
    let rep = reset(
        &mut kv,
        &ctx(6),
        &main_ref(),
        &ResetTarget::Branch(BranchRef::Id(id)),
        &ResetOptions::default(),
    )
    .unwrap();
    assert_eq!(rep.previous_root, rep.new_root);
    assert_eq!(load(&kv, &id).generation, 3);
}

#[test]
fn snapshot_limit_is_54000() {
    let (mut kv, _) = setup();
    for i in 0..MAX_SNAPSHOTS_PER_BRANCH {
        create_snapshot(&mut kv, &ctx(2), &main_ref(), &format!("s{i}")).unwrap();
    }
    let err = create_snapshot(&mut kv, &ctx(3), &main_ref(), "one-too-many").unwrap_err();
    assert_eq!(err.sqlstate.code(), "54000");
    assert_eq!(err.detail.as_deref(), Some("The limit is 1024."));
    let before = kv.clone();
    let opts = ResetOptions { recovery_snapshot: Some("recovery".into()) };
    let err = reset(&mut kv, &ctx(4), &main_ref(), &ResetTarget::Snapshot("s0".into()), &opts).unwrap_err();
    assert_eq!(err.sqlstate.code(), "54000");
    assert_eq!(kv.map, before.map);
}

#[test]
fn failed_reset_leaves_directory_unchanged() {
    let (mut kv, _) = setup();
    let before = kv.clone();
    let err = reset(
        &mut kv,
        &ctx(2),
        &main_ref(),
        &ResetTarget::Snapshot("missing".into()),
        &ResetOptions { recovery_snapshot: Some("rec".into()) },
    )
    .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
    assert_eq!(err.message, "snapshot \"missing\" of branch \"main\" does not exist");
    assert_eq!(kv.map, before.map);
}

#[test]
fn reset_unknown_branch_is_42704() {
    let (mut kv, _) = setup();
    let err = reset(
        &mut kv,
        &ctx(2),
        &BranchRef::name("nope"),
        &ResetTarget::Parent,
        &ResetOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.sqlstate.code(), "42704");
}

#[test]
fn history_entry_roundtrip_and_strict_decode() {
    let id = BranchId([0x42; 16]);
    let e = HistoryEntry {
        branch: id,
        commit_seq: CommitSeq(7),
        time_us: 1_700_000_000_123_456,
        data_root: PageId(19),
        extra_databases: vec![DatabaseRoot { db_oid: 16384, root: PageId(20) }],
    };
    let key = e.key();
    let val = e.encode_value().unwrap();
    assert_eq!(key.len(), HISTORY_KEY_LEN);
    assert_eq!(HistoryEntry::decode_key_value(&key, &val).unwrap(), e);
    assert_eq!(e.live_roots().len(), 2);

    // Truncated, trailing, wrong version, bad oid 5, malformed key all fail with XX001.
    assert_eq!(HistoryEntry::decode_key_value(&key, &val[..val.len() - 1]).unwrap_err().sqlstate.code(), "XX001");
    let mut extra = val.clone();
    extra.push(0);
    assert_eq!(HistoryEntry::decode_key_value(&key, &extra).unwrap_err().sqlstate.code(), "XX001");
    let mut bad_ver = val.clone();
    bad_ver[0] = 9;
    assert_eq!(HistoryEntry::decode_key_value(&key, &bad_ver).unwrap_err().sqlstate.code(), "XX001");
    assert_eq!(HistoryEntry::decode_key_value(b"Hshort", &val).unwrap_err().sqlstate.code(), "XX001");

    let mut bad_oid = e.clone();
    bad_oid.extra_databases = vec![DatabaseRoot { db_oid: POSTGRES_DATABASE_OID, root: PageId(1) }];
    assert!(bad_oid.encode_value().is_err());
}

#[test]
fn timestamp_requires_offset_and_lsn_roundtrips() {
    let t_utc = parse_timestamp_with_offset("2026-12-23 10:14:05+00").unwrap();
    let t_z = parse_timestamp_with_offset("2026-12-23T10:14:05.000000Z").unwrap();
    let t_pos = parse_timestamp_with_offset("2026-12-23T12:14:05+02:00").unwrap();
    assert_eq!(t_utc, t_z);
    assert_eq!(t_utc, t_pos);
    assert_eq!(format_unix_us_rfc3339(t_utc), "2026-12-23T10:14:05.000000+00:00");

    // Bare timestamp without offset is rejected with 22007.
    let err = parse_timestamp_with_offset("2026-12-23 10:14:05").unwrap_err();
    assert_eq!(err.sqlstate.code(), "22007");

    let lsn = commit_seq_to_lsn(CommitSeq(0x1A));
    assert_eq!(lsn, 0x1A * 4096);
    assert_eq!(format_lsn(lsn), "0/1A000");
    assert_eq!(parse_lsn("0/1A000").unwrap(), lsn);
    assert_eq!(lsn_to_commit_seq(lsn), CommitSeq(0x1A));
}

#[test]
fn advance_head_writes_monotonic_history_and_supports_branch_and_reset_at() {
    let (mut kv, id) = setup();
    let base_us = 1_700_000_000_000_000u64;
    // Clock moves backwards between commit 2 and 3; timestamp must still be prev + 1us.
    let (_, h2) = advance_head_with_history(&mut kv, &ctx(2), &id, 1, 5, PageId(20), base_us).unwrap();
    let (_, h3) = advance_head_with_history(&mut kv, &ctx(3), &id, 1, 5, PageId(30), base_us - 500).unwrap();
    let (_, h4) = advance_head_with_history(&mut kv, &ctx(4), &id, 1, 5, PageId(40), base_us + 100).unwrap();
    assert_eq!(h2.time_us, base_us);
    assert_eq!(h3.time_us, base_us + 1);
    assert_eq!(h4.time_us, base_us + 100);

    // Before oldest retained entry errors naming the oldest time (no nearest match).
    let err = directory::lookup_history_at_time(&kv, &id, "main", base_us - 1).unwrap_err();
    assert_eq!(err.sqlstate.code(), "55000");
    assert!(err.message.contains(&format_unix_us_rfc3339(base_us)), "{}", err.message);

    // Lookup returns last commit at or before T.
    assert_eq!(directory::lookup_history_at_time(&kv, &id, "main", base_us + 50).unwrap().commit_seq, CommitSeq(3));

    // Branch create --at LSN.
    let (look, _) = create_branch_at(
        &mut kv,
        &ctx(5),
        "look",
        &main_ref(),
        &HistoryTarget::Lsn(commit_seq_to_lsn(CommitSeq(2))),
        &CreateOptions::default(),
    )
    .unwrap();
    assert_eq!(look.data_root, PageId(20));

    // Reset --at with recovery snapshot keeps old head.
    let opts = ResetOptions { recovery_snapshot: Some("undo-1".into()) };
    let (rep, new_h) = reset_at(&mut kv, &ctx(6), &main_ref(), &HistoryTarget::TimeUs(base_us + 1), &opts, base_us + 200).unwrap();
    assert_eq!(rep.previous_root, PageId(40));
    assert_eq!(rep.new_root, PageId(30));
    assert_eq!(rep.recovery_snapshot.as_deref(), Some("undo-1"));
    assert_eq!(rep.branch.snapshot("undo-1").unwrap().root, PageId(40));
    assert_eq!(new_h.data_root, PageId(30));
    assert_eq!(new_h.commit_seq, CommitSeq(6));
}

#[test]
fn retention_enforces_floor_window_size_and_emergency_purge() {
    let (mut kv, id) = setup();
    let now = 200_000_000_000u64;
    let hour = 3_600_000_000u64;
    // 30h ago (expired by 24h window), 2h ago (eligible for size/disk pressure), 5m ago (protected by 10m floor), now (head).
    advance_head_with_history(&mut kv, &ctx(2), &id, 1, 5, PageId(10), now - 30 * hour).unwrap();
    advance_head_with_history(&mut kv, &ctx(3), &id, 1, 5, PageId(20), now - 2 * hour).unwrap();
    advance_head_with_history(&mut kv, &ctx(4), &id, 1, 5, PageId(30), now - 5 * 60 * 1_000_000).unwrap();
    advance_head_with_history(&mut kv, &ctx(5), &id, 1, 5, PageId(40), now).unwrap();

    let policy = HistoryPolicy {
        window_us: 24 * hour,
        max_size_bytes: 1_000,
        floor_us: 1, // must be clamped to 10 minutes
        enabled: true,
    };
    assert_eq!(policy.effective_floor_us(), HISTORY_FLOOR_US);

    let rep = trim_history(&mut kv, &policy, now, 900, false).unwrap();
    assert_eq!(rep.reason, TrimReason::Time);
    assert_eq!(rep.removed_entries, 1);
    assert_eq!(rep.floor_protected_entries, 2);
    assert!(rep.warnings.iter().any(|w| w.contains("90%")));

    // Size cap + disk pressure still cannot remove entries inside the 10-minute floor.
    let rep2 = trim_history(&mut kv, &policy, now, 5_000, true).unwrap();
    assert_eq!(rep2.reason, TrimReason::Size);
    assert_eq!(rep2.removed_entries, 1); // only commit 3 (2h ago); commits 4 and 5 stay!
    assert_eq!(directory::list_history(&kv, &id).unwrap().len(), 2);

    let rep3 = trim_history(&mut kv, &policy, now, 5_000, true).unwrap();
    assert_eq!(rep3.removed_entries, 0);
    assert_eq!(rep3.floor_protected_entries, 2);

    // Emergency purge --before T explicitly bypasses the 10-minute floor with a warning.
    let purge = purge_history_before(&mut kv, Some(&id), now, now).unwrap();
    assert_eq!(purge.removed_entries, 1); // removes commit 4; keeps branch head commit 5
    assert!(purge.bypassed_floor);
    assert!(purge.warning.contains("bypassed the 10-minute floor"));
    assert_eq!(directory::list_history(&kv, &id).unwrap().len(), 1);
}

#[test]
fn diff_roots_populates_extra_databases_and_retains_br06_only_for_snapshot() {
    use pgarbor_storage::{Container, MemVfs, SyncMode};
    use std::path::Path;
    use std::sync::Arc;

    let opts = pgarbor_storage::CreateOptions { sync: SyncMode::Off, page_size: 4096, ..Default::default() };
    let c = Container::create_with(Arc::new(MemVfs::new()), Path::new("d.pga"), &opts).unwrap();
    let mgr = crate::manager::BranchManager::open(c).unwrap();

    // Add an extra database root on main, then fork feat from main.
    let extra_main = DatabaseRoot { db_oid: 16400, root: PageId(101) };
    let extra_feat = DatabaseRoot { db_oid: 16400, root: PageId(202) };
    let extra_only_feat = DatabaseRoot { db_oid: 16401, root: PageId(303) };

    let mut main = mgr.get(&BranchRef::name("main")).unwrap();
    main.extra_databases.push(extra_main);
    let mut txn = mgr.container().begin_write().unwrap();
    let mut bkey = vec![b'B'];
    bkey.extend_from_slice(main.id.as_bytes());
    let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &main.encode().unwrap()).unwrap().root;
    txn.set_directory_root(dir_root);
    txn.commit().unwrap();

    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    let mut feat = mgr.get(&BranchRef::name("feat")).unwrap();
    feat.extra_databases = vec![extra_feat, extra_only_feat];
    let mut txn = mgr.container().begin_write().unwrap();
    let mut bkey = vec![b'B'];
    bkey.extend_from_slice(feat.id.as_bytes());
    let dir_root = txn.put(mgr.snapshot().directory_root(), &bkey, &feat.encode().unwrap()).unwrap().root;
    txn.set_directory_root(dir_root);
    txn.commit().unwrap();

    // ForkPoint diff populates head and base extra_databases without BR-06.
    let fp = diff_roots(mgr.snapshot(), &BranchRef::name("feat"), &DiffBase::ForkPoint).unwrap();
    assert_eq!(fp.head_extra_databases, vec![extra_feat, extra_only_feat]);
    assert_eq!(fp.base_extra_databases, vec![extra_main]);

    // Branch diff populates head and base extra_databases without BR-06.
    let br = diff_roots(mgr.snapshot(), &BranchRef::name("feat"), &DiffBase::Branch(BranchRef::name("main"))).unwrap();
    assert_eq!(br.head_extra_databases, vec![extra_feat, extra_only_feat]);
    assert_eq!(br.base_extra_databases, vec![extra_main]);

    // Snapshot diff retains BR-06 when extra_databases is non-empty.
    mgr.create_snapshot(&BranchRef::name("feat"), "s1").unwrap();
    let err = match diff_roots(mgr.snapshot(), &BranchRef::name("feat"), &DiffBase::Snapshot("s1".into())) {
        Ok(_) => panic!("expected BR-06 for multi-db snapshot diff"),
        Err(e) => e,
    };
    assert_eq!(err.sqlstate.code(), "0A000");
    assert!(err.detail.as_deref().unwrap_or("").contains("BR-06"));
}
