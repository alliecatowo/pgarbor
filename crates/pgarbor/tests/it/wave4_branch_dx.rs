//! Integration tests for Wave 4B: branch DX, port allocator, auth policy, protection/undo,
//! multi-database compare/export, expiry sweep, and copy-only marker-leak checks.
use pgarbor_branches::compare::{compare, compare_since_fork};
use pgarbor_branches::detach::{detach_branch, StrategyUsed};
use pgarbor_branches::export::export_branch;
use pgarbor_branches::options::{
    AtTarget, BranchPortRange, BranchRef, BranchRoleSource, CompareOptions, CreateOptions,
    CreateSource, DeleteOptions, DetachOptions, DetachStrategy, EPHEMERAL_EXPIRY_MS, RUN_EXPIRY_MS,
};
use pgarbor_branches::record::DatabaseRoot;
use pgarbor_branches::{directory, ops, BranchManager, ResetTarget};
use pgarbor_common::{stats_keys, KvWrite, PageId};
use pgarbor_storage::{Container, CreateOptions as StoreCreate, MemVfs, OpenOptions, SyncMode, Vfs};
use pgarbor_wire::listener::BranchPortAllocator;
use pgarbor_wire::registry::ConnRegistry;
use std::path::Path;
use std::sync::Arc;

fn fast() -> StoreCreate {
    StoreCreate { sync: SyncMode::Off, ..StoreCreate::default() }
}

fn put_kv(c: &Container, branch: &str, entries: &[(&[u8], &[u8])]) {
    let mut w = c.begin_write().unwrap();
    let mut rec = directory::resolve(&c.snapshot().directory(), &BranchRef::name(branch)).unwrap();
    let root = {
        let mut t = w.tree(rec.data_root);
        for (k, v) in entries {
            t.put(k, v).unwrap();
        }
        t.root()
    };
    rec.data_root = root;
    rec.head_seq = w.commit_seq();
    let dir = w.directory_root();
    let new_dir = {
        let mut d = w.tree(dir);
        directory::store_record(&mut d, &rec).unwrap();
        d.root()
    };
    w.set_directory_root(new_dir);
    w.commit().unwrap();
}

fn put_extra_db_kv(c: &Container, branch: &str, db_oid: u32, entries: &[(&[u8], &[u8])]) {
    let mut w = c.begin_write().unwrap();
    let mut rec = directory::resolve(&c.snapshot().directory(), &BranchRef::name(branch)).unwrap();
    let existing = rec.database_root(db_oid).unwrap_or(PageId::NONE);
    let root = {
        let mut t = w.tree(existing);
        for (k, v) in entries {
            t.put(k, v).unwrap();
        }
        t.root()
    };
    if rec.database_root(db_oid).is_some() {
        rec.set_database_root(db_oid, root);
    } else {
        rec.extra_databases.push(DatabaseRoot { db_oid, root });
        rec.extra_databases.sort_by_key(|d| d.db_oid);
    }
    rec.head_seq = w.commit_seq();
    let dir = w.directory_root();
    let new_dir = {
        let mut d = w.tree(dir);
        directory::store_record(&mut d, &rec).unwrap();
        d.root()
    };
    w.set_directory_root(new_dir);
    w.commit().unwrap();
}

fn stats_row_key(suffix: &[u8]) -> Vec<u8> {
    let mut k = pgarbor_common::SpaceId::CATALOG.prefix().to_vec();
    k.push(stats_keys::STATS_KIND);
    k.extend_from_slice(suffix);
    k
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn detach_and_export_default_to_copy_and_leak_no_markers() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src.pga");
    let c = Container::create(&src, &fast()).unwrap();
    let mgr = BranchManager::open(c).unwrap();

    let old_marker = b"PGARBOR_OLD_HISTORY_SECRET_991122";
    let stats_marker = b"PGARBOR_STATS_SAMPLE_SECRET_882233";
    let other_marker = b"PGARBOR_OTHER_BRANCH_SECRET_773344";
    let live_marker = b"PGARBOR_LIVE_CURRENT_DATA_664455";

    let sk = stats_row_key(b"tbl1");
    put_kv(mgr.container(), "main", &[
        (b"\x00\x00\x40\x00k1", old_marker),
        (sk.as_slice(), stats_marker),
    ]);
    // Overwrite k1 so old_marker exists only in historical unreachable pages.
    put_kv(mgr.container(), "main", &[(b"\x00\x00\x40\x00k1", live_marker)]);
    mgr.create("secret_branch", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    put_kv(mgr.container(), "secret_branch", &[(b"\x00\x00\x40\x00k2", other_marker)]);

    // Default strategy MUST be Copy (never reflink history or other branches).
    assert_eq!(DetachOptions::default().strategy, DetachStrategy::Copy);

    let detached = dir.path().join("detached.pga");
    let det_opts = DetachOptions { os_filesystem: true, sync: SyncMode::Off, ..DetachOptions::default() };
    let det_report = detach_branch(mgr.container(), &BranchRef::name("main"), &detached, &det_opts).unwrap();
    assert_eq!(det_report.strategy_used, StrategyUsed::Copy);
    let det_bytes = std::fs::read(&detached).unwrap();
    assert!(contains_bytes(&det_bytes, live_marker));
    assert!(!contains_bytes(&det_bytes, old_marker), "old history marker leaked into detach");
    assert!(!contains_bytes(&det_bytes, other_marker), "other branch marker leaked into detach");

    let exported = dir.path().join("exported_nostats.pga");
    let exp_opts = DetachOptions {
        include_statistics: false,
        os_filesystem: true,
        sync: SyncMode::Off,
        ..DetachOptions::default()
    };
    let exp_report = export_branch(mgr.container(), &BranchRef::name("main"), &exported, &exp_opts).unwrap();
    assert_eq!(exp_report.strategy_used, StrategyUsed::Copy);
    let exp_bytes = std::fs::read(&exported).unwrap();
    assert!(contains_bytes(&exp_bytes, live_marker));
    assert!(!contains_bytes(&exp_bytes, old_marker), "old history marker leaked into export");
    assert!(!contains_bytes(&exp_bytes, other_marker), "other branch marker leaked into export");
    assert!(!contains_bytes(&exp_bytes, stats_marker), "stats sample marker leaked with --no-statistics");
}

#[test]
fn multi_database_compare_since_fork_and_export_round_trip() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let c = Container::create_with(vfs.clone(), Path::new("/db/multi.pga"), &fast()).unwrap();
    let mgr = BranchManager::open(c).unwrap();
    put_kv(mgr.container(), "main", &[(b"\x00\x00\x40\x00m1", b"main-v1")]);
    put_extra_db_kv(mgr.container(), "main", 16384, &[(b"\x00\x00\x40\x00e1", b"extra-v1")]);

    mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    put_kv(mgr.container(), "feat", &[(b"\x00\x00\x40\x00m2", b"feat-main")]);
    put_extra_db_kv(mgr.container(), "feat", 16384, &[(b"\x00\x00\x40\x00e2", b"feat-extra")]);

    let rep = compare(&mgr.snapshot(), &BranchRef::name("main"), &BranchRef::name("feat"), &CompareOptions::default()).unwrap();
    assert!(!rep.identical);
    assert_eq!(rep.spaces.len(), 1);
    assert_eq!(rep.extra_databases.len(), 1);
    assert_eq!(rep.extra_databases[0].db_oid, 16384);
    assert!(!rep.extra_databases[0].identical);
    assert_eq!(rep.extra_databases[0].spaces[0].only_in_b, 1);

    let sf = compare_since_fork(&mgr.snapshot(), &BranchRef::name("main"), &BranchRef::name("feat"), &CompareOptions::default()).unwrap();
    assert_eq!(sf.extra_databases.len(), 1);
    assert_eq!(sf.extra_databases[0].db_oid, 16384);
    assert_eq!(sf.extra_databases[0].b_spaces[0].added, 1);

    let out = Path::new("/db/feat_export.pga");
    let exp = export_branch(mgr.container(), &BranchRef::name("feat"), out, &DetachOptions { sync: SyncMode::Off, ..DetachOptions::default() }).unwrap();
    assert!(exp.verified);
    let reopened = Container::open_with(vfs, out, &OpenOptions { sync: SyncMode::Off, ..OpenOptions::default() }).unwrap();
    let rec = directory::resolve(&reopened.snapshot().directory(), &BranchRef::name("main")).unwrap();
    assert_eq!(rec.extra_databases.len(), 1);
    assert_eq!(rec.extra_databases[0].db_oid, 16384);
}

#[test]
fn port_mapping_protection_undo_reset_history_auth_and_sweep() {
    let vfs: Arc<dyn Vfs> = Arc::new(MemVfs::new());
    let c = Container::create_with(vfs, Path::new("/db/dx.pga"), &fast()).unwrap();
    let mgr = BranchManager::open(c).unwrap();
    let main = mgr.default_branch().unwrap().unwrap();
    let feat = mgr.create("feat", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();

    // B1: stable recorded port allocation.
    let range = BranchPortRange::parse("5433-5435").unwrap();
    let p1 = mgr.assign_branch_port(&feat.id, range, |_| false).unwrap();
    assert_eq!(p1, 5433);
    assert_eq!(mgr.assign_branch_port(&feat.id, range, |_| false).unwrap(), 5433);
    assert_eq!(mgr.branch_port(&feat.id).unwrap(), Some(5433));

    // B1: wire port allocator.
    let alloc = BranchPortAllocator::parse_range("0-10");
    assert!(alloc.is_err());

    // B3: default branch is protected from delete and reset until unprotected.
    assert!(mgr.is_protected(&main.id).unwrap());
    assert!(mgr.delete_checked(&BranchRef::name("main"), &DeleteOptions::default()).is_err());
    assert!(mgr.reset_with_undo(&BranchRef::name("main"), &ResetTarget::Branch(BranchRef::name("feat")), "main-undo", false).is_err());

    mgr.set_protected(&BranchRef::name("main"), false).unwrap();
    let (_rep, undo) = mgr.reset_with_undo(&BranchRef::name("main"), &ResetTarget::Branch(BranchRef::name("feat")), "main-undo", false).unwrap();
    assert_eq!(undo.name, "main-undo");

    // B3: history + --at strict matching + B2 past-time superuser-only auth.
    assert!(AtTarget::parse("2026-12-23 10:14:05").is_err());
    let t1 = AtTarget::parse("2026-12-23 10:14:05+00").unwrap();
    let ts_us = match t1 { AtTarget::TimestampUnixMicros(us) => us, _ => unreachable!() };
    mgr.record_history_point(&BranchRef::name("feat"), pgarbor_branches::manager::HistoryPoint {
        commit_seq: pgarbor_common::CommitSeq(10),
        lsn: 10 * 4096,
        time_unix_us: ts_us,
        data_root: feat.data_root,
        extra_databases: Vec::new(),
        kind: "commit".to_string(),
    }).unwrap();
    assert!(mgr.resolve_at(&BranchRef::name("feat"), &AtTarget::parse("2026-12-23 09:00:00+00").unwrap()).is_err());
    let past = mgr.create_at("past", &BranchRef::name("feat"), &t1, false).unwrap();
    assert!(mgr.authorize_branch_role(&past.id, Some(10), false).is_err());
    assert_eq!(mgr.authorize_branch_role(&past.id, Some(10), true).unwrap(), BranchRoleSource::BranchLocal);

    // B2: inherited role vs branch-local role.
    mgr.mark_inherited_roles(&BranchRef::name("feat"), vec![16384]).unwrap();
    assert_eq!(mgr.authorize_branch_role(&feat.id, Some(16384), false).unwrap(), BranchRoleSource::DefaultBranch);
    assert_eq!(mgr.authorize_branch_role(&feat.id, Some(16385), false).unwrap(), BranchRoleSource::BranchLocal);

    // B5: expiry sweep (ephemeral 24h, run 7d) respects active sessions and children.
    let eph = mgr.create("ephemeral/job1", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    mgr.set_expiry(&BranchRef::Id(eph.id), Some(1_000 + EPHEMERAL_EXPIRY_MS), true).unwrap();
    let run_b = mgr.create("run/job2", &CreateSource::branch("main"), &CreateOptions::default()).unwrap();
    mgr.set_expiry(&BranchRef::Id(run_b.id), Some(1_000 + RUN_EXPIRY_MS), false).unwrap();

    let s1 = mgr.sweep_expired(1_000 + EPHEMERAL_EXPIRY_MS, |id| *id == eph.id).unwrap();
    assert!(s1.deleted.is_empty());
    assert_eq!(s1.skipped.len(), 1);

    let s2 = mgr.sweep_expired_with_window(1_000 + EPHEMERAL_EXPIRY_MS, 500, |_| false).unwrap();
    assert_eq!(s2.deleted, vec!["ephemeral/job1".to_string()]);
    assert!(s2.purged.is_empty());

    let s3 = mgr.sweep_expired_with_window(1_000 + EPHEMERAL_EXPIRY_MS + 500, 500, |_| false).unwrap();
    assert_eq!(s3.purged, vec!["ephemeral/job1".to_string()]);

    // Suppress unused warning on ops import if none called.
    let _ = ops::new_branch_id();
    let _ = ConnRegistry::new();
}
